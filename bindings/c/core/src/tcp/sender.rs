//! `TstTcpSender` handle type and data-path entry points.
//!
//! Open a TCP-backed raw TS byte sender with `tst_tcp_sender_open`.
//! Push pre-muxed TS bytes with `tst_tcp_sender_send_ts`. Free the
//! handle with `tst_tcp_sender_close`.
//!
//! Data-path bodies (send_ts, get_stats, get_socket_stats, reset_stats)
//! are thin forwarders to generic impls in `crate::transport_impls`.
//!
//! **Single transport type:** unlike UDP which has separate `UdpTransport`
//! and `UdpRecvTransport`, TCP has one `TcpTransport` that implements both
//! `Transport` and `RecvTransport`. The role is determined by which pipeline
//! shell consumes it. Here `Sender<TcpTransport>` uses it as a sender.
//!
//! **Cancel:** `tst_tcp_sender_cancel` (ABI 0.22) fires the transport's
//! `TcpCancelHandle` and may be called from any thread; a
//! `tst_tcp_sender_send_ts` parked on another thread then returns
//! `TST_E_CLOSED`. Cancel is what unblocks a send against a peer that has
//! stopped reading: such a send blocks until the peer resumes, the peer
//! resets the connection, or the handle is cancelled — there is no short
//! send deadline that returns `TST_E_TRANSPORT`. The sequence is `_cancel`,
//! wait for the parked call to return, then `_close`. `_close` is
//! implemented cancel-first as a defence, not as a contract, and is called
//! only once no call is in flight.

use std::os::raw::c_char;

use tst_pipeline::Sender;
use tst_tcp::TcpTransport;

use crate::error::{TstError, set_last_error};
use crate::handle::CHandle;
use crate::stats::TstSenderStats;

// ---------------------------------------------------------------------------
// Handle type
// ---------------------------------------------------------------------------

/// Opaque handle for a TCP-backed raw TS byte sender.
///
/// Returned by [`tst_tcp_sender_open`]. Freed with
/// [`tst_tcp_sender_close`].
pub struct TstTcpSender {
    pub(crate) inner: CHandle<Sender<TcpTransport>>,
}

// ---------------------------------------------------------------------------
// Open
// ---------------------------------------------------------------------------

/// Open a TCP sender to the endpoint described by `url`. Returns `NULL`
/// on error; check `tst_get_last_error()` for the negative error code and
/// `tst_get_last_error_str()` for a detail message.
///
/// URL grammar:
/// - `tcp://host:port` — plain TCP caller
/// - `tcps://host:port` — TLS caller (works in a `tls` build, `TST_HAS_TLS`; refused without it)
/// - Query params: `?nodelay=1`, `?rcvbuf=N`, `?sndbuf=N`,
///   `?connect_timeout=N` (seconds)
///
/// The connection is established synchronously. Default connect timeout is
/// 10 seconds; override via `?connect_timeout=N` (integer seconds).
///
/// # Safety
///
/// `url` must be a NUL-terminated C string valid for the duration of
/// this call. The returned handle must eventually be freed with
/// `tst_tcp_sender_close`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_sender_open(url: *const c_char) -> *mut TstTcpSender {
    crate::panic::ffi_catch(std::ptr::null_mut(), || {
        let url = unsafe { crate::c_str::parse_c_str(url, TstError::TcpConfig, "url") };
        match crate::transport_impls::open_sender(url, super::connect) {
            Some(inner) => Box::into_raw(Box::new(TstTcpSender { inner })),
            None => std::ptr::null_mut(),
        }
    })
}

// ---------------------------------------------------------------------------
// Close
// ---------------------------------------------------------------------------

/// Close and free a `tst_tcp_sender_t`.
///
/// Safe to call with `NULL` (no-op). After this call the pointer is
/// invalid; passing the same non-null pointer twice is undefined
/// behavior (use-after-free on the consumed `Box`).
///
/// Close is cancel-first and abortive: it discards what no
/// `tst_tcp_sender_flush` has sent, which is up to six packets that have
/// not yet formed a bundle, plus any bundles a failed send left queued
/// for the next call. Call `_flush` first to send what is buffered.
///
/// The connection then closes in order: the receiver reads what it takes
/// within the close's bound, then the end of the stream. The close waits
/// for it up to twice the round trip (250 ms to 5 s; 250 ms on Android),
/// counted over
/// `tcps://` from the last bytes the kernel took, and 5 s at most in all.
/// After
/// `tst_tcp_sender_cancel`, the
/// close resets the connection instead when bytes the sender wrote have
/// not left the machine (on Linux and Android, the kernel holds bytes it
/// has not sent; on macOS and Windows, the last send met a full send buffer; a
/// `tcps://` connection still holds TLS records), and the receiver reads a
/// reset.
///
/// # Safety
///
/// `p` must be NULL or a valid non-freed `*mut TstTcpSender` returned
/// by `tst_tcp_sender_open` or `tst_tcp_listener_accept_sender`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_sender_close(p: *mut TstTcpSender) {
    crate::panic::ffi_catch((), || {
        if p.is_null() {
            return;
        }
        let boxed = unsafe { Box::from_raw(p) };
        boxed.inner.close();
        drop(boxed);
    });
}

// ---------------------------------------------------------------------------
// Cancel
// ---------------------------------------------------------------------------

/// Interrupt a `tst_tcp_sender_send_ts` parked on another thread; that call
/// returns `TST_E_CLOSED`. Callable from any thread, lock-free (never takes
/// the handle's slot), idempotent. The handle must still be freed with
/// `tst_tcp_sender_close`.
///
/// The cancel is terminal: the call that observes it and every later
/// `_send_*` on this handle return `TST_E_CLOSED`. The
/// `tst_tcp_sender_close` after it resets the connection when bytes the
/// sender wrote have not left the machine.
///
/// Returns 0, or `TST_E_INVALID_CONFIG` if `p` is null.
///
/// # Safety
///
/// `p` must be NULL or a valid, not-yet-closed `*mut TstTcpSender`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_sender_cancel(p: *mut TstTcpSender) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null tcp sender pointer");
            return TstError::InvalidConfig as i32;
        };
        // `CHandle::cancel` → `Owned::cancel`: fires the transport's
        // `TcpCancelHandle` without taking the slot, so it answers while a
        // data-path call is parked.
        handle.inner.cancel();
        0
    })
}

// ---------------------------------------------------------------------------
// Data-path entry points
// ---------------------------------------------------------------------------

/// Push pre-muxed TS bytes through the TCP sender.
///
/// `bytes` must point to a buffer of `len` bytes. `len` SHOULD be a
/// multiple of 188 (one or more MPEG-TS packets); the underlying
/// sender will accept any non-zero length but non-aligned buffers
/// may cause sync issues at the receiver.
///
/// TCP is a reliable bytestream: the library writes whole bundles to the
/// socket before returning (or returns an error); a partial bundle stays
/// buffered until a later send fills it or `_flush` sends it. Unlike UDP
/// there is no datagram boundary, so the receiver MUST have its own
/// framing; this library's TCP receiver re-synchronises on the 0x47 sync
/// byte.
///
/// Returns 0 on success, a negative `TST_E_*` code on failure.
///
/// After `_cancel`, this call returns `TST_E_CLOSED` even when packets or
/// bytes are still buffered; a call already past its send when the
/// cancel lands may still return its result.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstTcpSender`. `bytes` must be
/// readable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_sender_send_ts(
    p: *mut TstTcpSender,
    bytes: *const u8,
    len: usize,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe { crate::transport_impls::sender_send_ts(&handle.inner, bytes, len) }
}

/// Send any buffered partial bundle now.
///
/// In the default recover mode the sender holds a stream's first packets
/// back until three consecutive sync bytes 188 bytes apart confirm them.
/// `_flush` sends the whole packets it holds, a stream of one or two packets
/// included, when no byte has been skipped and every packet boundary held
/// reads the sync byte (`0x47`); once bytes were skipped it sends nothing
/// until three consecutive sync bytes confirm the alignment again. `_close`
/// discards what is held. C has no end-of-stream pass for this sender, so what
/// a flush cannot verify (a partial last packet, bytes that are not TS, packets
/// behind skipped bytes that fewer than three consecutive sync bytes confirm)
/// is lost without a report.
///
/// A flush is the caller's word that what was sent so far is a stream. If
/// the first 188 to 376 bytes only look aligned (`0x47` at offset 0, and at
/// offset 188 when more are held) and are flushed before a third boundary
/// could refute them, they are sent although they are not packets, and when
/// they were the head of a real stream lying off that grid every real
/// packet that starts inside them is lost with them (one for 188 bytes, two
/// for 376). A later send or flush can then put a further 188 bytes that are
/// not a packet on the wire, each costing the real packet that starts inside
/// it, until a boundary fails and the sender resyncs. A flush of such a
/// start with fewer than 188 bytes held sends nothing.
///
/// Call before `tst_tcp_sender_close`: `_close` is cancel-first and
/// discards what is buffered: up to six packets not yet bundled, plus any
/// bundles a failed send left queued.
///
/// Returns 0, `TST_E_CLOSED` after `_cancel`, `TST_E_INVALID_CONFIG` on a
/// NULL pointer, or the transport's negative `TST_E_*` code.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstTcpSender`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_sender_flush(p: *mut TstTcpSender) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null tcp sender pointer");
            return TstError::InvalidConfig as i32;
        };
        crate::transport_impls::sender_flush(&handle.inner)
    })
}

/// Snapshot stats for a `tst_tcp_sender_t` into `*out`.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is
/// null, or `TST_E_CLOSED` if a caught panic retired the shell.
///
/// # Safety
///
/// `p` must be a valid `*mut TstTcpSender` opened via `tst_tcp_sender_open`
/// or `tst_tcp_listener_accept_sender`.
/// `out` must point to a writable `TstSenderStats`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_sender_get_stats(
    p: *mut TstTcpSender,
    out: *mut TstSenderStats,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe { crate::transport_impls::sender_get_stats(&handle.inner, out) }
}

/// Read wire-level transport stats for the underlying TCP socket.
///
/// `out` MUST point to a writable `TstSocketStats`; the function zeros
/// the struct on failure.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null,
/// `TST_E_NOT_AVAILABLE` if the transport has no live stats
/// (e.g., socket not yet connected or already closed), or
/// `TST_E_CLOSED` if a caught panic retired the shell.
///
/// # Safety
///
/// `p` must be a valid `*mut TstTcpSender` opened via `tst_tcp_sender_open`
/// or `tst_tcp_listener_accept_sender`.
/// `out` must point to a writable `TstSocketStats`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_sender_get_socket_stats(
    p: *mut TstTcpSender,
    out: *mut crate::stats::TstSocketStats,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe {
        crate::transport_impls::sender_get_socket_stats(
            &handle.inner,
            out,
            "tcp sender socket stats unavailable (transport not connected or closed)",
        )
    }
}

/// Reset stats counters for a `tst_tcp_sender_t` to zero.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if the pointer is null,
/// or `TST_E_CLOSED` if a caught panic retired the shell.
///
/// # Safety
///
/// `p` must be a valid `*mut TstTcpSender` opened via `tst_tcp_sender_open`
/// or `tst_tcp_listener_accept_sender`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_sender_reset_stats(p: *mut TstTcpSender) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp sender pointer");
        return TstError::InvalidConfig as i32;
    };
    crate::transport_impls::sender_reset_stats(&handle.inner)
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::null_entry_tests;

    null_entry_tests! {
        null_close_is_safe => no_crash { tst_tcp_sender_close(std::ptr::null_mut()) };
        null_send_ts_returns_invalid_config => invalid_config {
            tst_tcp_sender_send_ts(std::ptr::null_mut(), std::ptr::null(), 0)
        };
        null_get_stats_returns_invalid_config => invalid_config {
            let mut stats = TstSenderStats::default();
            tst_tcp_sender_get_stats(std::ptr::null_mut(), &mut stats)
        };
        null_reset_stats_returns_invalid_config => invalid_config {
            tst_tcp_sender_reset_stats(std::ptr::null_mut())
        };
    }

    #[test]
    fn a_panic_while_send_ts_prepares_its_arguments_is_caught_and_the_sender_still_sends() {
        use std::io::Read;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url =
            std::ffi::CString::new(format!("tcp://{}", listener.local_addr().unwrap())).unwrap();
        let p = unsafe { tst_tcp_sender_open(url.as_ptr()) };
        assert!(!p.is_null(), "the sender did not open");
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let mut packet = [0xffu8; 188];
        packet[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);

        crate::ffi_slice::fault::panic_at_the_next_slice();
        let rc = unsafe { tst_tcp_sender_send_ts(p, packet.as_ptr(), packet.len()) };
        assert_eq!(rc, TstError::Internal as i32);
        assert_eq!(
            crate::error::test_last_error_code(),
            TstError::PanicCaught as i32
        );

        // The panic came before the sender was entered: it still sends.
        assert_eq!(
            unsafe { tst_tcp_sender_send_ts(p, packet.as_ptr(), packet.len()) },
            0
        );
        assert_eq!(unsafe { tst_tcp_sender_flush(p) }, 0);
        let mut got = [0u8; 188];
        peer.read_exact(&mut got).unwrap();
        assert_eq!(got, packet);
        unsafe { tst_tcp_sender_close(p) };
    }
}
