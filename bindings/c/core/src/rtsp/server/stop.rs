//! Server-level lifecycle: stats, cancel, stop, free.
//!
//! The entry points covering the back half of the `TstRtspServer` lifecycle
//! (opened + started earlier; these query, cancel, stop, and free it):
//!
//! ```text
//! tst_rtsp_server_get_stats(server, *out)   — snapshot aggregate counters
//! tst_rtsp_server_local_addr(server, buf, buf_len) — the bound listen address
//! tst_rtsp_server_cancel_handle(server)     — obtain a hard-cancel handle
//! tst_rtsp_cancel_handle_cancel(cancel)     — fire the hard cancel
//! tst_rtsp_cancel_handle_free(cancel)       — drop the cancel handle
//! tst_rtsp_server_stop(server, drain_ms)    — graceful shutdown (two-phase)
//! tst_rtsp_server_free(server)              — drop the Box after stop
//! ```
//!
//! # Two-phase server lifecycle
//!
//! Mirrors the `tst_publisher_finish` / `tst_publisher_free` pattern:
//! 1. `tst_rtsp_server_stop` — sends the `Notice: 5402` `ANNOUNCE`
//!    ("Server-Initiated TEARDOWN"; a convention of deployed servers, in no
//!    RFC) to each session, cancels all sessions,
//!    fires the global cancel, waits for the sessions to end, and shuts
//!    each session's write half. The phases and their bounds are listed on
//!    `tst_rtsp_server_stop`. Sets the inner `Option` to `None`.
//! 2. `tst_rtsp_server_free` — drops the `Box<TstRtspServer>`. Safe to call
//!    either directly (hard-cancel via Drop) or after `_stop` (inner is already
//!    None; Drop's hard-cancel is idempotent via the AtomicBool).
//!
//! # Hard-cancel handle
//!
//! `tst_rtsp_server_cancel_handle` clones the `RtspServerCancelHandle` stored
//! on `TstRtspServer.cancel` without acquiring the inner Mutex. This guarantees
//! that the cancel can fire even when `_stop` is holding the lock (cross-thread
//! interrupt pattern). The returned `TstRtspCancelHandle` is a heap-allocated
//! opaque handle freed with `tst_rtsp_cancel_handle_free`.

use crate::error::{TstError, set_last_error};
use crate::panic::ffi_catch;
use crate::rtsp::server::types::TstRtspServer;
use crate::stats::{TstServerStats, fill_server_stats};

/// Opaque cancel handle for an RTSP server.
///
/// Obtained from [`tst_rtsp_server_cancel_handle`]. Clone-free — each call to
/// `_cancel_handle` allocates a new heap-boxed copy of the underlying
/// `RtspServerCancelHandle`, which carries a cheap `Arc<AtomicBool>`.
/// Multiple outstanding handles can race `cancel()` calls — all are
/// idempotent.
///
/// Free with [`tst_rtsp_cancel_handle_free`].
pub struct TstRtspCancelHandle {
    pub(crate) inner: tst_rtp::RtspServerCancelHandle,
}

/// Snapshot aggregate server stats into `*out`.
///
/// `out` must be a non-NULL pointer to a caller-allocated
/// `tst_server_stats_t` struct (the caller owns the memory). The fields are
/// read one by one from the running server's counters, so they need not all
/// describe the same moment.
///
/// While `tst_rtsp_server_stop` runs on another thread this call waits for
/// it to end, and after a stop it returns `TST_E_CLOSED`: read the last
/// numbers before the stop. Three counters neither wait nor end with the
/// server: `tst_rtsp_server_connections_reset_undelivered`,
/// `tst_rtsp_server_write_timeouts` and
/// `tst_rtsp_server_connections_reset_send_memory`.
///
/// Returns 0 (`TST_E_SUCCESS`) on success, negative `TST_E_*` on failure.
///
/// # Safety
///
/// - `server` must be a non-NULL, non-freed pointer from
///   `tst_rtsp_server_builder_start`.
/// - `out` must be a non-NULL, writable pointer to a `tst_server_stats_t`
///   that is valid for this call. The caller retains ownership.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_server_get_stats(
    server: *mut TstRtspServer,
    out: *mut TstServerStats,
) -> libc::c_int {
    ffi_catch(TstError::Internal as libc::c_int, || {
        if out.is_null() {
            set_last_error(TstError::InvalidConfig, "out is null");
            return TstError::InvalidConfig as libc::c_int;
        }
        let Some(handle) = (unsafe { server.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "server is null");
            return TstError::InvalidConfig as libc::c_int;
        };
        let guard = match handle.inner.lock() {
            Ok(g) => g,
            Err(_) => {
                set_last_error(TstError::Internal, "server mutex poisoned");
                return TstError::Internal as libc::c_int;
            }
        };
        let server_ref = match guard.as_ref() {
            Some(s) => s,
            None => {
                set_last_error(TstError::Closed, "server is stopped or freed");
                return TstError::Closed as libc::c_int;
            }
        };
        let snapshot = server_ref.stats();
        // SAFETY: caller guarantees out is a valid, writable pointer.
        let dst = unsafe { &mut *out };
        fill_server_stats(dst, &snapshot);
        TstError::Success as libc::c_int
    })
}

/// Write the server's bound listen address (`"ip:port"`, `"[v6]:port"` for
/// IPv6) as a NUL-terminated string into `buf` (capacity `buf_len`).
///
/// The address is the one the listener actually bound, so a server built
/// on port `0` reports the port the kernel picked. 64 bytes holds any IPv4
/// or IPv6 socket address.
///
/// Returns the number of
/// bytes written **excluding** the NUL terminator on success, or a negative
/// `TST_E_*` code: `TST_E_INVALID_CONFIG` if `server` or `buf` is NULL,
/// `TST_E_INVALID_CONFIG` with a "buffer too small" message if `buf_len`
/// cannot hold the address plus its NUL terminator (`buf_len == 0`
/// included; nothing is written; `tst_hls_publisher_local_addr` answers
/// `TST_E_HLS_CONFIG` there), or `TST_E_CLOSED` after
/// `tst_rtsp_server_stop`. It waits for a stop in progress on another
/// thread.
///
/// # Safety
///
/// - `server` must be NULL or a live pointer from
///   `tst_rtsp_server_builder_start`.
/// - `buf` must be NULL or writable for `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_server_local_addr(
    server: *const TstRtspServer,
    buf: *mut libc::c_char,
    buf_len: usize,
) -> libc::c_int {
    ffi_catch(TstError::Internal as libc::c_int, || {
        let Some(handle) = (unsafe { server.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null server pointer");
            return TstError::InvalidConfig as libc::c_int;
        };
        if buf.is_null() {
            set_last_error(TstError::InvalidConfig, "null buf pointer");
            return TstError::InvalidConfig as libc::c_int;
        }
        let guard = match handle.inner.lock() {
            Ok(g) => g,
            Err(_) => {
                set_last_error(TstError::Internal, "server mutex poisoned");
                return TstError::Internal as libc::c_int;
            }
        };
        // `local_addr()` is `None` only before the listener has bound,
        // which `tst_rtsp_server_builder_start` waits out; treat it like
        // a stopped server.
        let Some(addr) = guard.as_ref().and_then(|s| s.local_addr()) else {
            set_last_error(TstError::Closed, "server is stopped or freed");
            return TstError::Closed as libc::c_int;
        };
        let text = addr.to_string();
        let bytes = text.as_bytes();
        // Need room for the string plus the trailing NUL.
        if buf_len <= bytes.len() {
            set_last_error(
                TstError::InvalidConfig,
                &format!(
                    "buffer too small: need {} bytes (incl. NUL), have {buf_len}",
                    bytes.len() + 1
                ),
            );
            return TstError::InvalidConfig as libc::c_int;
        }
        // SAFETY: `buf` is writable for `buf_len` bytes per the contract,
        // and `bytes.len() + 1 <= buf_len` from the guard above.
        let dst = match unsafe { crate::ffi_slice::ffi_slice_mut(buf.cast::<u8>(), buf_len, "buf") }
        {
            Ok(d) => d,
            Err(rc) => return rc,
        };
        dst[..bytes.len()].copy_from_slice(bytes);
        dst[bytes.len()] = 0;
        bytes.len() as libc::c_int
    })
}

/// Obtain a hard-cancel handle for this server.
///
/// The returned handle is heap-allocated and must be freed with
/// [`tst_rtsp_cancel_handle_free`]. Cloning is cheap — the underlying
/// `Arc<AtomicBool>` is shared with the server's internal cancel flag.
/// Multiple outstanding handles can race `_cancel` calls (all idempotent).
///
/// Unlike `tst_rtsp_server_stop`, cancel does NOT wait for sessions to
/// drain, does NOT send RTSP Notice 5402, and does NOT block. It is the
/// async / signal-handler–safe interrupt path.
///
/// Returns a non-NULL `tst_rtsp_cancel_handle_t*` on success, NULL on
/// failure with last-error set.
///
/// # Safety
///
/// - `server` must be a non-NULL, non-freed pointer from
///   `tst_rtsp_server_builder_start`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_server_cancel_handle(
    server: *mut TstRtspServer,
) -> *mut TstRtspCancelHandle {
    ffi_catch(std::ptr::null_mut(), || {
        let Some(handle) = (unsafe { server.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "server is null");
            return std::ptr::null_mut();
        };
        // Clone the cancel handle WITHOUT acquiring the inner Mutex —
        // the cancel field is separate precisely for this pattern.
        let cancel = handle.cancel.clone();
        Box::into_raw(Box::new(TstRtspCancelHandle { inner: cancel }))
    })
}

/// Fire the hard cancel on a cancel handle.
///
/// One atomic store, safe from a signal handler. From then on mount
/// registration and every `tst_rtsp_mount_push_*` are refused at once
/// with `TST_E_CLOSED`, and a parked `tst_rtsp_server_next_publisher`
/// returns `TST_E_CLOSED` within 100 ms. Within 100 ms a task on the
/// server's runtime notices the cancel and ends the rest: the listener
/// stops accepting and drains the sessions for the builder's
/// graceful-shutdown drain, sessions and multicast senders end, and every
/// publish mount is closed (a bound receiver reads `TST_E_END_OF_STREAM`).
/// No Notice 5402 or other TEARDOWN-style message is sent to connected
/// clients; they see the connection close. A later `tst_rtsp_server_stop`
/// returns 0 without the Notice and without the drain wait; like every
/// stop it releases the server's runtime, whose shutdown may take up to
/// 5 s when that is the last reference.
///
/// A cancel fired while a `tst_rtsp_server_stop` runs closes the publish
/// mounts and ends each connection the server still reads after its
/// last message, both within 100 ms, but does not otherwise shorten that stop:
/// its Notice writes, its drain wait and its write-half shutdowns do not
/// read it. For an end without the Notice, cancel before the stop.
///
/// Idempotent — repeated calls are a no-op. Safe to call on NULL (no-op).
///
/// # Safety
///
/// - `handle` must be NULL, or a non-freed pointer from
///   `tst_rtsp_server_cancel_handle`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_cancel_handle_cancel(handle: *mut TstRtspCancelHandle) {
    ffi_catch((), || {
        let Some(h) = (unsafe { handle.as_ref() }) else {
            return;
        };
        h.inner.cancel();
    });
}

/// Free a cancel handle obtained from `tst_rtsp_server_cancel_handle`.
///
/// Drops the `TstRtspCancelHandle`. After this call the pointer is invalid.
/// NULL is a no-op. Does NOT cancel the server — fire
/// [`tst_rtsp_cancel_handle_cancel`] before this call if you want to
/// cancel first.
///
/// # Safety
///
/// - `handle` must be NULL, or a non-freed pointer from
///   `tst_rtsp_server_cancel_handle`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_cancel_handle_free(handle: *mut TstRtspCancelHandle) {
    ffi_catch((), || {
        if handle.is_null() {
            return;
        }
        // SAFETY: caller guarantees valid, unaliased, un-freed pointer.
        let _ = unsafe { Box::from_raw(handle) };
    });
}

/// Graceful shutdown — two-phase (stop then free).
///
/// From the moment `stop` begins the server accepts no new connection, apart
/// from at most the one accept already in progress, which is ended with the
/// sessions. `stop` waits up to 500 ms for the listening socket to close, so
/// after a graceful stop it is closed when `stop` returns, unless the
/// server's runtime was too busy to close it in that time (it then closes as
/// soon as the runtime gets to it); after a hard cancel it closes a moment
/// after the runtime notices the cancel, which it looks for every 100 ms. A
/// connection still waiting in the socket's backlog when it closes is reset
/// without an answer.
///
/// 1. For each active session: sends the `Notice: 5402`
///    `ANNOUNCE` ("Server-Initiated TEARDOWN"; a convention of deployed servers,
///    in no RFC) over the session's TCP
///    control channel (best-effort, at most 1 s per session, sessions
///    notified serially), then cancels the per-session token.
/// 2. Fires the global cancel token, which ends the sessions.
/// 3. Waits for the session tasks to end, bounded by the builder's
///    `graceful_shutdown_drain_ms` (default 100 ms) plus a 500 ms
///    scheduling margin.
/// 4. Shuts each session's write half (at most 500 ms per session, serially).
/// 5. Sets the inner `Option` to `None` (other calls on this handle
///    then return `TST_E_CLOSED`; a second `stop` returns `TST_E_SUCCESS`,
///    and `tst_rtsp_server_cancel_handle` and the three counters
///    `tst_rtsp_server_connections_reset_undelivered`,
///    `tst_rtsp_server_write_timeouts` and
///    `tst_rtsp_server_connections_reset_send_memory` go on working).
///
/// A call made on this handle while the stop runs waits for it to end, but
/// for the same four. A `tst_rtsp_server_next_publisher` that was already
/// waiting wakes with `TST_E_CLOSED`.
///
/// `stop` retires the server and releases its runtime, whose shutdown may
/// take up to 5 s more inside this call. When another call still uses the
/// server at that moment (a `tst_rtsp_server_next_publisher` that is just
/// waking, a `tst_rtsp_server_remove_mount`), the shutdown runs inside that
/// call instead.
///
/// `drain_ms` is ignored: the drain is the one set with
/// `tst_rtsp_server_builder_graceful_shutdown_drain_ms`. The parameter is
/// kept for ABI stability.
///
/// Idempotent — a second call after shutdown completes returns
/// `TST_E_SUCCESS` immediately.
///
/// # Safety
///
/// - `server` must be a non-NULL, non-freed pointer from
///   `tst_rtsp_server_builder_start`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_server_stop(
    server: *mut TstRtspServer,
    _drain_ms: u32,
) -> libc::c_int {
    ffi_catch(TstError::Internal as libc::c_int, || {
        let Some(handle) = (unsafe { server.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "server is null");
            return TstError::InvalidConfig as libc::c_int;
        };
        let mut guard = match handle.inner.lock() {
            Ok(g) => g,
            Err(_) => {
                set_last_error(TstError::Internal, "server mutex poisoned");
                return TstError::Internal as libc::c_int;
            }
        };
        let server_ref = match guard.as_ref() {
            Some(s) => s,
            // Already stopped — idempotent.
            None => return TstError::Success as libc::c_int,
        };
        // Delegate to RtspServer::stop() which performs:
        //   - Notice 5402 ANNOUNCE per active session
        //   - per-session cancel + global cancel
        //   - bounded wait for the session tasks (graceful_shutdown_drain +
        //     500 ms), then a write-half shutdown per session (<= 500 ms each)
        if let Err(e) = server_ref.stop() {
            return crate::error::record_with_context(e, "server stop failed");
        }
        // Mark the handle as stopped so subsequent calls return Closed.
        *guard = None;
        TstError::Success as libc::c_int
    })
}

/// Free the RTSP server handle.
///
/// Drops the `Box<TstRtspServer>`. After a `tst_rtsp_server_stop` that
/// succeeded no runtime is left for `_free` to shut down. If `_free` is
/// called WITHOUT a prior `_stop`, Drop takes the hard-cancel path: it
/// closes the publish side, fires the sessions' cancel, then shuts the
/// tokio Runtime down with a 5 s budget, which drops the tasks still
/// running. No RTSP TEARDOWN is sent to connected clients in this case
/// (they observe TCP RST or half-close).
///
/// NULL is a no-op. After this call the pointer is invalid.
///
/// # Safety
///
/// - `server` must be NULL, or a non-freed pointer from
///   `tst_rtsp_server_builder_start`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_server_free(server: *mut TstRtspServer) {
    ffi_catch((), || {
        if server.is_null() {
            return;
        }
        // SAFETY: caller guarantees valid, unaliased, un-freed pointer.
        let _ = unsafe { Box::from_raw(server) };
        // Box drops: if inner is Some, RtspServer::drop fires hard-cancel
        // + runtime shutdown_timeout(5s). If inner is None (already stopped),
        // the drop is a no-op.
    });
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handle::TstRtspServerBuilder;
    use crate::test_support::null_entry_tests;

    null_entry_tests! {
        null_server_get_stats_returns_error => invalid_config {
            let mut out = TstServerStats::default();
            tst_rtsp_server_get_stats(std::ptr::null_mut(), &mut out)
        };
        null_cancel_handle_is_noop => no_crash {
            tst_rtsp_cancel_handle_cancel(std::ptr::null_mut());
            tst_rtsp_cancel_handle_free(std::ptr::null_mut());
        };
        null_server_cancel_handle_returns_null => null {
            tst_rtsp_server_cancel_handle(std::ptr::null_mut())
        };
        server_free_null_is_noop => no_crash { tst_rtsp_server_free(std::ptr::null_mut()) };
    }

    /// Helper: start a server on 127.0.0.1:0 and return the raw handle.
    fn start_test_server() -> *mut TstRtspServer {
        let b = TstRtspServerBuilder::from_url("rtsp://127.0.0.1:0").expect("test url parses");
        let raw_b = TstRtspServerBuilder::into_raw(Box::new(b));
        unsafe { crate::rtsp::server::start::tst_rtsp_server_builder_start(raw_b) }
    }

    #[test]
    fn null_out_get_stats_returns_error() {
        let server = start_test_server();
        assert!(!server.is_null());
        let rc = unsafe { tst_rtsp_server_get_stats(server, std::ptr::null_mut()) };
        assert_eq!(rc, TstError::InvalidConfig as libc::c_int);
        unsafe { tst_rtsp_server_free(server) };
    }

    #[test]
    fn get_stats_on_live_server_succeeds() {
        let server = start_test_server();
        assert!(!server.is_null());
        let mut out = TstServerStats::default();
        let rc = unsafe { tst_rtsp_server_get_stats(server, &mut out) };
        assert_eq!(rc, TstError::Success as libc::c_int);
        assert_eq!(out.active_sessions, 0);
        assert_eq!(out.mounts, 0);
        assert_eq!(out.total_rtp_packets_sent, 0);
        assert_eq!(out.total_rtp_bytes_sent, 0);
        unsafe { tst_rtsp_server_free(server) };
    }

    #[test]
    fn cancel_handle_round_trip() {
        let server = start_test_server();
        assert!(!server.is_null());
        let ch = unsafe { tst_rtsp_server_cancel_handle(server) };
        assert!(!ch.is_null());
        // Verify cancel is observable.
        unsafe { tst_rtsp_cancel_handle_cancel(ch) };
        assert!(unsafe { (*ch).inner.is_cancelled() });
        unsafe { tst_rtsp_cancel_handle_free(ch) };
        unsafe { tst_rtsp_server_free(server) };
    }

    #[test]
    fn local_addr_reports_bound_port_and_rejects_small_buffers() {
        let server = start_test_server();
        assert!(!server.is_null());
        let mut buf = [0x7f as libc::c_char; 64];
        let rc = unsafe { tst_rtsp_server_local_addr(server, buf.as_mut_ptr(), buf.len()) };
        let s = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(rc, s.len() as libc::c_int, "returns the bytes written");
        let port: u16 = s
            .strip_prefix("127.0.0.1:")
            .expect("loopback address")
            .parse()
            .unwrap();
        assert_ne!(port, 0, "the kernel-picked port, not the requested 0");
        let inv = TstError::InvalidConfig as libc::c_int;
        // Exactly the string length: no room for the NUL, nothing written.
        let mut small = [0x7f as libc::c_char; 64];
        let rc = unsafe { tst_rtsp_server_local_addr(server, small.as_mut_ptr(), s.len()) };
        assert_eq!(rc, inv);
        assert!(small.iter().all(|&b| b == 0x7f as libc::c_char));
        // One more byte fits.
        let rc = unsafe { tst_rtsp_server_local_addr(server, small.as_mut_ptr(), s.len() + 1) };
        assert_eq!(rc, s.len() as libc::c_int);
        // NULL / zero-length arguments.
        assert_eq!(
            unsafe { tst_rtsp_server_local_addr(server, std::ptr::null_mut(), 64) },
            inv
        );
        assert_eq!(
            unsafe { tst_rtsp_server_local_addr(server, buf.as_mut_ptr(), 0) },
            inv
        );
        assert_eq!(
            unsafe { tst_rtsp_server_local_addr(std::ptr::null(), buf.as_mut_ptr(), 64) },
            inv
        );
        // After stop: CLOSED.
        assert_eq!(
            unsafe { tst_rtsp_server_stop(server, 0) },
            TstError::Success as libc::c_int
        );
        assert_eq!(
            unsafe { tst_rtsp_server_local_addr(server, buf.as_mut_ptr(), buf.len()) },
            TstError::Closed as libc::c_int
        );
        unsafe { tst_rtsp_server_free(server) };
    }

    #[test]
    fn server_free_live_server_succeeds() {
        let server = start_test_server();
        assert!(!server.is_null());
        // Hard-cancel via free (no prior stop).
        unsafe { tst_rtsp_server_free(server) };
        // No panic / hang means the Drop fired cleanly.
    }
}
