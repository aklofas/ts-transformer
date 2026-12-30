//! `TstPublisher` handle type + the universal `tst_publisher_*` data-path
//! entry points + the HLS-specific `tst_hls_publisher_*` accessors.
//!
//! A `Publisher` is **not a transport** — it is an outbound-only,
//! segment-aware sink (see `tst_core::publisher::Publisher`). The only
//! concrete publisher is the HLS publisher, which runs an internal
//! tokio HTTP server serving the rolling `.m3u8` playlist + `.ts`
//! segments. Dropping a live `TstPublisher` shuts that server down.
//!
//! The four universal symbols — `tst_publisher_push_ts`,
//! `tst_publisher_cut_segment`, `tst_publisher_finish`, and
//! `tst_publisher_get_stats` — cover the wall-clock-cut path; the raw C
//! surface intentionally exposes only `tst_publisher_cut_segment` (wall-clock
//! hint) and not the media-presentation-derived `cut_segment_with_duration`
//! method of the `Publisher` trait. Media-derived `#EXTINF`
//! durations flow through the `tst_mux_publisher_*` path, which derives them
//! from PTS span internally. A new `tst_publisher_cut_segment_with_duration`
//! C symbol would require a C ABI bump and is deferred until there is a
//! consumer for the raw-push media-accurate path. `tst_publisher_get_kind`
//! discriminates the concrete kind; the `tst_hls_publisher_*` accessors
//! reach the HLS-specific surface (richer stats, the bound socket address,
//! the rendered playlist).
//!
//! `TstPublisher` is a `CHandle<PublisherImpl>` like every other handle:
//! each entry point takes the handle lock, so a `tst_publisher_push_ts`
//! racing a `tst_publisher_finish` from another thread is serialized.
//! `Publisher::finish` consumes the inner publisher by value, so the
//! consuming entry points (`_finish`, `_finish_serving`) use
//! `CHandle::take`. After them the slot is empty (terminal) — subsequent
//! push/cut/stats calls return `HlsFinished` (the accessors that already
//! answered `HlsConfig` for a finished handle keep doing so).
//!
//! The bound address and the HTTP server's statistics handle are read at
//! construction into the handle's snapshot: `tst_hls_publisher_local_addr`
//! and `tst_hls_publisher_get_server_stats` answer from it without the slot
//! a push or cut holds.

use std::os::raw::c_char;

use tst_core::cancel::FlagCancel;
use tst_core::publisher::Publisher;

use crate::error::{TstError, set_last_error};
use crate::handle::CHandle;
use crate::stats::{TstHlsServerStats, TstHlsStats, TstPublisherStats};

// ---------------------------------------------------------------------------
// Handle type + concrete-publisher enum
// ---------------------------------------------------------------------------

/// Concrete publisher behind a `TstPublisher`. One variant per publisher
/// kind; today only HLS. Mux-publisher-driven and builder-driven paths
/// both produce this same enum.
pub(crate) enum PublisherImpl {
    /// HLS publisher (internal tokio HTTP server + on-disk segments).
    Hls(tst_hls::HlsPublisher),
}

/// Discriminator for the concrete publisher behind a `TstPublisher`,
/// returned by [`tst_publisher_get_kind`].
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TstPublisherKind {
    /// HLS publisher.
    Hls = 0,
}

/// Opaque handle for a segment-aware publisher sink.
///
/// Returned by [`crate::hls::builder::tst_hls_publisher_builder_build`] (and
/// by `tst_mux_publisher_finish_into_publisher`). Freed with
/// [`tst_publisher_free`].
///
/// `inner` is `None` only after [`tst_publisher_finish`] consumes the
/// publisher (terminal state); push/cut/stats on a finished handle return
/// `TST_E_HLS_FINISHED`.
pub struct TstPublisher {
    pub(crate) inner: CHandle<PublisherImpl, PublisherSnapshot>,
}

/// What a `TstPublisher` reads without its slot, fixed at construction.
pub(crate) struct PublisherSnapshot {
    /// The bound server address (`None` without a server).
    addr: Option<std::net::SocketAddr>,
    /// The HTTP server's counters (`None` without a server).
    server_stats: Option<tst_hls::HlsServerStatsHandle>,
}

impl TstPublisher {
    pub(crate) fn new(inner: PublisherImpl) -> Self {
        let PublisherImpl::Hls(h) = &inner;
        let snapshot = PublisherSnapshot {
            addr: h.local_addr(),
            server_stats: h.server_stats_handle(),
        };
        Self {
            inner: CHandle::new(inner, std::sync::Arc::new(FlagCancel::new()), snapshot),
        }
    }
}

/// A closed slot (finished, or dropped by a caught panic) keeps the
/// documented per-entry code instead of the generic `TST_E_CLOSED` the
/// handle reports: `code` + `msg` replace it, anything else passes through.
fn closed_as(rc: i32, code: TstError, msg: &str) -> i32 {
    if rc == TstError::Closed as i32 {
        set_last_error(code, msg);
        return code as i32;
    }
    rc
}

fn finished(rc: i32) -> i32 {
    closed_as(rc, TstError::HlsFinished, "publisher already finished")
}

fn not_hls(rc: i32) -> i32 {
    closed_as(
        rc,
        TstError::HlsConfig,
        "publisher is finished or not an HLS publisher",
    )
}

// ---------------------------------------------------------------------------
// Universal Publisher-trait-mirror entry points
// ---------------------------------------------------------------------------

/// Push pre-muxed MPEG-TS bytes for the current segment.
///
/// `bytes` MUST be a whole multiple of 188 (one or more MPEG-TS packets);
/// the HLS publisher rejects unaligned buffers with `TST_E_HLS_CONFIG`.
/// `(NULL, 0)` is accepted and is a no-op.
///
/// Returns 0 on success, a negative `TST_E_*` code on failure.
/// `TST_E_HLS_FINISHED` (-36) if the publisher has been finished.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstPublisher`. `bytes` must be
/// readable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_publisher_push_ts(
    p: *mut TstPublisher,
    bytes: *const u8,
    len: usize,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null publisher pointer");
            return TstError::InvalidConfig as i32;
        };
        let slice = match unsafe { crate::ffi_slice::ffi_slice(bytes, len, "bytes") } {
            Ok(s) => s,
            Err(code) => return code,
        };
        finished(handle.inner.with_inner_mut(|imp| match imp {
            PublisherImpl::Hls(_) if slice.is_empty() => 0,
            PublisherImpl::Hls(h) => match h.push_ts(slice) {
                Ok(()) => 0,
                Err(e) => crate::error::record_with_context(e, "hls push_ts"),
            },
        }))
    })
}

/// Hint that the next `tst_publisher_push_ts` should start a new segment.
///
/// Call this on keyframe boundaries so segments are decodable from byte
/// zero. May be a no-op for publishers that segment purely on duration.
/// The HLS playlist lists the time the segment was open, or the target
/// duration when that would round above it; C has no counter for such cuts,
/// so cut before `segment_duration` has passed.
///
/// Returns 0 on success, `TST_E_HLS_FINISHED` if finished, or another
/// negative `TST_E_*` code on failure.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstPublisher`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_publisher_cut_segment(p: *mut TstPublisher) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null publisher pointer");
            return TstError::InvalidConfig as i32;
        };
        finished(handle.inner.with_inner_mut(|imp| match imp {
            PublisherImpl::Hls(h) => match h.cut_segment() {
                Ok(()) => 0,
                Err(e) => crate::error::record_with_context(e, "hls cut_segment"),
            },
        }))
    })
}

/// Cleanly finalize the publisher: flush the pending segment, write the
/// terminating playlist tag (HLS `#EXT-X-ENDLIST`), and tear down the
/// internal HTTP server + file handles.
///
/// This consumes the inner publisher but leaves the handle allocated —
/// the caller must still `tst_publisher_free` it. After finish the handle
/// is terminal: subsequent push and cut calls and `tst_publisher_get_stats`
/// return `TST_E_HLS_FINISHED`, the `tst_hls_publisher_*` getters
/// `TST_E_HLS_CONFIG`. Calling `_finish` twice returns
/// `TST_E_HLS_FINISHED` the second time.
///
/// Returns 0 on success, a negative `TST_E_*` code on failure.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstPublisher`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_publisher_finish(p: *mut TstPublisher) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null publisher pointer");
            return TstError::InvalidConfig as i32;
        };
        match handle.inner.take() {
            Some(PublisherImpl::Hls(h)) => match h.finish() {
                Ok(()) => 0,
                Err(e) => crate::error::record_with_context(e, "hls finish"),
            },
            None => {
                set_last_error(TstError::HlsFinished, "publisher already finished");
                TstError::HlsFinished as i32
            }
        }
    })
}

/// Snapshot the universal cross-publisher stats into `*out`.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null,
/// or `TST_E_HLS_FINISHED` if the publisher has been finished.
///
/// # Safety
///
/// `p` must be a valid `*mut TstPublisher`. `out` must point to a writable
/// `TstPublisherStats`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_publisher_get_stats(
    p: *mut TstPublisher,
    out: *mut TstPublisherStats,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null publisher pointer");
            return TstError::InvalidConfig as i32;
        };
        if out.is_null() {
            set_last_error(TstError::InvalidConfig, "null out pointer");
            return TstError::InvalidConfig as i32;
        }
        finished(handle.inner.with_inner_ref(|imp| match imp {
            PublisherImpl::Hls(h) => {
                let stats = TstPublisherStats::from(&h.stats());
                unsafe { *out = stats };
                0
            }
        }))
    })
}

/// Return the concrete publisher kind ([`TstPublisherKind`]) as a `u32`.
///
/// Returns `0` (`TstPublisherKind::Hls`) for an HLS publisher. On a null
/// or finished handle, still returns `0` and records nothing — the kind is
/// a static property of the handle's construction, not its liveness.
///
/// # Safety
///
/// `p` must be NULL or a valid non-freed `*mut TstPublisher`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_publisher_get_kind(p: *mut TstPublisher) -> u32 {
    crate::panic::ffi_catch(TstPublisherKind::Hls as u32, || {
        // Only one kind exists today; even a finished (inner == None)
        // handle was built as HLS. Future kinds will branch here.
        let _ = unsafe { p.as_ref() };
        TstPublisherKind::Hls as u32
    })
}

/// Close and free a `tst_publisher_t`.
///
/// If the publisher has not been finished, dropping it shuts down the
/// internal HTTP server (no `#EXT-X-ENDLIST` is written — call
/// `tst_publisher_finish` first for a clean VOD/event close).
///
/// Safe to call with `NULL` (no-op). After this call the pointer is
/// invalid; passing the same non-null pointer twice is undefined behavior
/// (use-after-free on the consumed `Box`).
///
/// # Safety
///
/// `p` must be NULL or a valid non-freed `*mut TstPublisher` returned by a
/// builder-build or mux-publisher-finish entry point.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_publisher_free(p: *mut TstPublisher) {
    crate::panic::ffi_catch((), || {
        if p.is_null() {
            return;
        }
        // Dropping the boxed TstPublisher drops Option<PublisherImpl>;
        // dropping a live HlsPublisher tears down its tokio HTTP server.
        drop(unsafe { Box::from_raw(p) });
    });
}

// ---------------------------------------------------------------------------
// HLS-specific accessors
// ---------------------------------------------------------------------------

/// Snapshot the HLS-specific richer stats into `*out`.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null,
/// or `TST_E_HLS_CONFIG` if the publisher is not an HLS publisher / has
/// been finished.
///
/// # Safety
///
/// `p` must be a valid `*mut TstPublisher`. `out` must point to a writable
/// `TstHlsStats`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_get_hls_stats(
    p: *mut TstPublisher,
    out: *mut TstHlsStats,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null publisher pointer");
            return TstError::InvalidConfig as i32;
        };
        if out.is_null() {
            set_last_error(TstError::InvalidConfig, "null out pointer");
            return TstError::InvalidConfig as i32;
        }
        not_hls(handle.inner.with_inner_ref(|imp| match imp {
            PublisherImpl::Hls(h) => {
                let stats = TstHlsStats::from(&h.hls_stats());
                unsafe { *out = stats };
                0
            }
        }))
    })
}

/// Snapshot what the built-in HTTP server has done since it started into
/// `*out`.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null,
/// or `TST_E_HLS_CONFIG` if the publisher is finished, not an HLS
/// publisher, or was built without a server. It never waits for a push or
/// cut in progress on another thread: the counters are the server's, read
/// one by one, and none ever decreases. Once the publisher has gone into a
/// mux publisher, read `tst_mux_publisher_get_server_stats`.
///
/// # Safety
///
/// `p` must be a valid `*mut TstPublisher`. `out` must point to a writable
/// `TstHlsServerStats`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_get_server_stats(
    p: *mut TstPublisher,
    out: *mut TstHlsServerStats,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null publisher pointer");
            return TstError::InvalidConfig as i32;
        };
        if out.is_null() {
            set_last_error(TstError::InvalidConfig, "null out pointer");
            return TstError::InvalidConfig as i32;
        }
        // The snapshot never takes the slot a push or cut holds; it is
        // `None` once the publisher is finished.
        match handle.inner.open_snapshot() {
            Some(snap) => match &snap.server_stats {
                Some(h) => {
                    unsafe { *out = TstHlsServerStats::from(&h.stats()) };
                    0
                }
                None => {
                    set_last_error(TstError::HlsConfig, "publisher was built without a server");
                    TstError::HlsConfig as i32
                }
            },
            None => not_hls(TstError::Closed as i32),
        }
    })
}

/// Write the bound HTTP server socket address (`"ip:port"`) as a
/// NUL-terminated string into `buf` (capacity `buf_len`).
///
/// Returns the number of bytes written **excluding** the NUL terminator on
/// success, or a negative `TST_E_*` code on failure: `TST_E_INVALID_CONFIG`
/// if `buf` is null, `TST_E_HLS_CONFIG` if the address is unavailable
/// (server not bound / publisher finished / not an HLS publisher), or
/// `TST_E_HLS_CONFIG` with a "buffer too small" message if `buf_len` cannot
/// hold the address plus its NUL terminator.
///
/// Useful when the publisher was bound to an ephemeral port (`:0`) and the
/// caller needs the OS-assigned port to hand out the playlist URL.
///
/// # Safety
///
/// `p` must be a valid `*mut TstPublisher`. `buf` must be writable for
/// `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_local_addr(
    p: *mut TstPublisher,
    buf: *mut c_char,
    buf_len: usize,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null publisher pointer");
            return TstError::InvalidConfig as i32;
        };
        if buf.is_null() {
            set_last_error(TstError::InvalidConfig, "null buf pointer");
            return TstError::InvalidConfig as i32;
        }
        // The address is a construction-time snapshot; open/finished is
        // observed without the slot a push or cut may hold.
        let addr = handle.inner.open_snapshot().and_then(|s| s.addr);
        match addr {
            Some(a) => unsafe { write_cstr_to_buf(&a.to_string(), buf, buf_len) },
            None => {
                set_last_error(
                    TstError::HlsConfig,
                    "local address unavailable (server not bound or publisher finished)",
                );
                TstError::HlsConfig as i32
            }
        }
    })
}

/// Render the current playlist as a NUL-terminated string into `buf`
/// (capacity `buf_len`).
///
/// `is_event` selects the terminal-tag flavor: pass `true` to render the
/// final playlist with `#EXT-X-ENDLIST` (as `finish` would write), `false`
/// for the live rolling playlist.
///
/// Returns the number of bytes written **excluding** the NUL terminator on
/// success, or a negative `TST_E_*` code: `TST_E_INVALID_CONFIG` if `buf`
/// is null, `TST_E_HLS_CONFIG` if the publisher is finished / not HLS, or
/// `TST_E_HLS_CONFIG` with a "buffer too small" message if `buf_len` cannot
/// hold the playlist plus its NUL terminator.
///
/// # Safety
///
/// `p` must be a valid `*mut TstPublisher`. `buf` must be writable for
/// `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_render_playlist(
    p: *mut TstPublisher,
    is_event: bool,
    buf: *mut c_char,
    buf_len: usize,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null publisher pointer");
            return TstError::InvalidConfig as i32;
        };
        if buf.is_null() {
            set_last_error(TstError::InvalidConfig, "null buf pointer");
            return TstError::InvalidConfig as i32;
        }
        not_hls(handle.inner.with_inner_ref(|imp| match imp {
            PublisherImpl::Hls(h) => {
                let playlist = h.render_playlist(is_event);
                unsafe { write_cstr_to_buf(&playlist, buf, buf_len) }
            }
        }))
    })
}

/// Read the HLS `forced_cuts` counter into `*out`.
///
/// `forced_cuts` is the number of segments cut on the wall clock because the
/// cuts that drive the stream did not come: no video access unit reached the
/// mux publisher for a whole target duration while metadata or audio went
/// on, or a caller that cuts by itself let a segment outlive
/// `max_segment_duration`. A GOP longer than the target does not count; the
/// mux publisher cuts it in media time. Nor do the clock's cuts of a mux
/// publisher that has had no video, whether or not its caller cuts as well,
/// or of a relay whose caller never cuts.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null,
/// or `TST_E_HLS_CONFIG` if the publisher is finished / not an HLS
/// publisher.
///
/// # Safety
///
/// `p` must be a valid `*mut TstPublisher`. `out` must point to a writable
/// `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_get_forced_cuts(
    p: *mut TstPublisher,
    out: *mut u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null publisher pointer");
            return TstError::InvalidConfig as i32;
        };
        if out.is_null() {
            set_last_error(TstError::InvalidConfig, "null out pointer");
            return TstError::InvalidConfig as i32;
        }
        not_hls(handle.inner.with_inner_ref(|imp| match imp {
            PublisherImpl::Hls(h) => {
                unsafe { *out = h.hls_stats().forced_cuts };
                0
            }
        }))
    })
}

// ---------------------------------------------------------------------------
// finish_serving + TstHlsServerHandle
// ---------------------------------------------------------------------------

/// Opaque handle that keeps a finished HLS stream's playlist and segments
/// served by the built-in HTTP server until it is shut down or freed.
///
/// Returned by [`tst_hls_publisher_finish_serving`]. Query the bound
/// address with [`tst_hls_server_handle_local_addr`], stop serving with
/// [`tst_hls_server_handle_shutdown`], and release with
/// [`tst_hls_server_handle_free`] (which also stops serving if still live,
/// without waiting).
///
/// Unlike the slot-backed handles, a serving handle has no internal lock.
/// [`tst_hls_server_handle_local_addr`], [`tst_hls_server_handle_shutdown`]
/// and [`tst_hls_server_handle_free`] must not run concurrently on one
/// handle: call them from one thread, or hold a lock of your own around
/// every call. A `_shutdown` racing `_local_addr` is undefined behaviour.
///
/// `inner` is `None` only after [`tst_hls_server_handle_shutdown`] has
/// taken it (idempotent terminal state).
pub struct TstHlsServerHandle {
    inner: Option<tst_hls::HlsServerHandle>,
}

/// Cleanly finalize the HLS publisher (flush the pending segment, write the
/// `#EXT-X-ENDLIST` terminal playlist) but keep the built-in HTTP server
/// serving the completed playlist + segments, returning a
/// [`TstHlsServerHandle`] into `*out`.
///
/// This is how a VOD or EVENT stream becomes observable after the stream
/// ends: the server stays up so clients can request the full playlist and
/// all segment files until the returned handle is shut down or freed.
///
/// With `p` and `out` both non-null it consumes the publisher's inner on
/// **both success and failure** — the
/// `TstPublisher` handle is left allocated but terminal regardless of the
/// return code (subsequent push and cut calls and `tst_publisher_get_stats`
/// return `TST_E_HLS_FINISHED`, the `tst_hls_publisher_*` getters
/// `TST_E_HLS_CONFIG`);
/// the caller must still `tst_publisher_free` it and must not reuse it after
/// a failure return. A null `p` or `out` consumes nothing: the publisher
/// goes on as before.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `p` or `out` is null,
/// `TST_E_HLS_FINISHED` if the publisher was already finished,
/// `TST_E_HLS_CONFIG` if it was built without a server (the terminal
/// playlist is written all the same), or another
/// negative `TST_E_*` code on failure (e.g. a filesystem error writing the
/// terminal playlist). The
/// returned handle (written to `*out` only on success) must eventually be
/// freed with [`tst_hls_server_handle_free`].
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstPublisher`. `out` must point to a
/// writable `*mut TstHlsServerHandle`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_finish_serving(
    p: *mut TstPublisher,
    out: *mut *mut TstHlsServerHandle,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null publisher pointer");
            return TstError::InvalidConfig as i32;
        };
        if out.is_null() {
            set_last_error(TstError::InvalidConfig, "null out pointer");
            return TstError::InvalidConfig as i32;
        }
        // Defensively null `*out` up front so every failure path leaves the
        // caller's out-pointer with a well-defined value (a caller that passed
        // a garbage-initialized slot cannot mistake it for a live handle and
        // double-free). `*out` is overwritten with the real handle only on the
        // success path below.
        unsafe { *out = core::ptr::null_mut() };
        // Take the inner unconditionally — finish_serving consumes by value on
        // both Ok and Err paths, so it cannot be restored on failure.  The
        // publisher handle is terminal after this call regardless of outcome.
        match handle.inner.take() {
            Some(PublisherImpl::Hls(h)) => match h.finish_serving() {
                Ok(server) => {
                    let boxed = Box::into_raw(Box::new(TstHlsServerHandle {
                        inner: Some(server),
                    }));
                    unsafe { *out = boxed };
                    0
                }
                Err(e) => {
                    // finish_serving consumed the publisher by value on the
                    // error path too — the inner cannot be restored, so the
                    // handle stays terminal (subsequent calls: HlsFinished).
                    crate::error::record_with_context(e, "hls finish_serving")
                }
            },
            None => {
                set_last_error(TstError::HlsFinished, "publisher already finished");
                TstError::HlsFinished as i32
            }
        }
    })
}

/// Write the bound HTTP server socket address (`"ip:port"`) of a live
/// [`TstHlsServerHandle`] as a NUL-terminated string into `buf` (capacity
/// `buf_len`).
///
/// Returns the number of bytes written **excluding** the NUL terminator on
/// success, or a negative `TST_E_*` code: `TST_E_INVALID_CONFIG` if `h` or
/// `buf` is null, `TST_E_HLS_CONFIG` if the handle has already been shut
/// down, or `TST_E_HLS_CONFIG` with a "buffer too small" message if
/// `buf_len` cannot hold the address plus its NUL terminator.
///
/// Not synchronised with the other calls on `h`: see [`TstHlsServerHandle`].
///
/// # Safety
///
/// `h` must be a valid non-freed `*mut TstHlsServerHandle`. `buf` must be
/// writable for `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_server_handle_local_addr(
    h: *mut TstHlsServerHandle,
    buf: *mut c_char,
    buf_len: usize,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { h.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null server handle pointer");
            return TstError::InvalidConfig as i32;
        };
        if buf.is_null() {
            set_last_error(TstError::InvalidConfig, "null buf pointer");
            return TstError::InvalidConfig as i32;
        }
        match &handle.inner {
            Some(server) => unsafe {
                write_cstr_to_buf(&server.local_addr().to_string(), buf, buf_len)
            },
            None => {
                set_last_error(TstError::HlsConfig, "server handle already shut down");
                TstError::HlsConfig as i32
            }
        }
    })
}

/// Snapshot what the HTTP server of a live [`TstHlsServerHandle`] has done
/// since it started into `*out`.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `h` or `out` is null, or
/// `TST_E_HLS_CONFIG` if the handle has already been shut down.
///
/// Not synchronised with the other calls on `h`: see [`TstHlsServerHandle`].
///
/// # Safety
///
/// `h` must be a valid non-freed `*mut TstHlsServerHandle`. `out` must point
/// to a writable `TstHlsServerStats`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_server_handle_get_server_stats(
    h: *mut TstHlsServerHandle,
    out: *mut TstHlsServerStats,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { h.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null server handle pointer");
            return TstError::InvalidConfig as i32;
        };
        if out.is_null() {
            set_last_error(TstError::InvalidConfig, "null out pointer");
            return TstError::InvalidConfig as i32;
        }
        match &handle.inner {
            Some(server) => {
                unsafe { *out = TstHlsServerStats::from(&server.server_stats()) };
                0
            }
            None => {
                set_last_error(TstError::HlsConfig, "server handle already shut down");
                TstError::HlsConfig as i32
            }
        }
    })
}

/// Stop serving and drain the runtime for a [`TstHlsServerHandle`]: cancel
/// the server, then wait up to 2 s for its thread to finish.
///
/// Idempotent: takes the inner handle, so calling it a second time (or
/// after the server was already dropped) is a no-op that returns 0. The
/// handle pointer stays allocated — the caller must still call
/// [`tst_hls_server_handle_free`].
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `h` is null.
///
/// Not synchronised with the other calls on `h`: see [`TstHlsServerHandle`].
///
/// # Safety
///
/// `h` must be a valid non-freed `*mut TstHlsServerHandle`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_server_handle_shutdown(h: *mut TstHlsServerHandle) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { h.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null server handle pointer");
            return TstError::InvalidConfig as i32;
        };
        if let Some(server) = handle.inner.take() {
            server.shutdown();
        }
        0
    })
}

/// Free a `TstHlsServerHandle`.
///
/// If the handle is still live, freeing it cancels the server and returns
/// at once; the listener closes a moment later. Unlike
/// [`tst_hls_server_handle_shutdown`], it does not wait for the server's
/// thread. Safe to call with `NULL` (no-op).
/// After this call the pointer is invalid; passing the same non-null
/// pointer twice is undefined behavior (use-after-free on the consumed
/// `Box`).
///
/// Not synchronised with the other calls on `h`: see [`TstHlsServerHandle`].
///
/// # Safety
///
/// `h` must be NULL or a valid non-freed `*mut TstHlsServerHandle` returned
/// by [`tst_hls_publisher_finish_serving`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_server_handle_free(h: *mut TstHlsServerHandle) {
    crate::panic::ffi_catch((), || {
        if !h.is_null() {
            // Dropping the boxed handle drops Option<HlsServerHandle>;
            // dropping a live HlsServerHandle stops the HTTP server.
            drop(unsafe { Box::from_raw(h) });
        }
    });
}

/// Copy `s` plus a NUL terminator into the C buffer `buf` of capacity
/// `buf_len`. Returns the byte count written (excluding the NUL) on
/// success, or a negative `TST_E_HLS_CONFIG` code (with a recorded
/// last-error) if the buffer is too small. The caller has already null-
/// checked `buf`.
///
/// SAFETY: `buf` must be a valid writable pointer for `buf_len` bytes.
unsafe fn write_cstr_to_buf(s: &str, buf: *mut c_char, buf_len: usize) -> libc::c_int {
    let bytes = s.as_bytes();
    // Need room for the string plus the trailing NUL.
    if buf_len <= bytes.len() {
        set_last_error(
            TstError::HlsConfig,
            &format!(
                "buffer too small: need {} bytes (incl. NUL), have {buf_len}",
                bytes.len() + 1
            ),
        );
        return TstError::HlsConfig as i32;
    }
    // SAFETY: buf is valid for buf_len bytes (caller contract) and
    // bytes.len() + 1 <= buf_len from the guard above.
    // `.cast()` rather than `as *mut u8`: `c_char` is `u8` on linux-aarch64,
    // where that `as` is a same-type cast clippy rejects (`unnecessary_cast`).
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.cast::<u8>(), bytes.len());
        *buf.add(bytes.len()) = 0;
    }
    bytes.len() as libc::c_int
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::null_entry_tests;

    null_entry_tests! {
        null_free_is_safe => no_crash { tst_publisher_free(std::ptr::null_mut()) };
        null_push_ts_returns_invalid_config => invalid_config {
            tst_publisher_push_ts(std::ptr::null_mut(), std::ptr::null(), 0)
        };
        null_cut_segment_returns_invalid_config => invalid_config {
            tst_publisher_cut_segment(std::ptr::null_mut())
        };
        null_finish_returns_invalid_config => invalid_config {
            tst_publisher_finish(std::ptr::null_mut())
        };
        null_get_stats_returns_invalid_config => invalid_config {
            let mut stats = TstPublisherStats::default();
            tst_publisher_get_stats(std::ptr::null_mut(), &mut stats)
        };
        null_get_forced_cuts_returns_invalid_config => invalid_config {
            let mut out: u64 = 0;
            tst_hls_publisher_get_forced_cuts(std::ptr::null_mut(), &mut out)
        };
        null_server_handle_local_addr_returns_invalid_config => invalid_config {
            let mut buf = [0 as c_char; 8];
            tst_hls_server_handle_local_addr(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len())
        };
        null_server_handle_shutdown_returns_invalid_config => invalid_config {
            tst_hls_server_handle_shutdown(std::ptr::null_mut())
        };
        null_server_handle_free_is_safe => no_crash {
            tst_hls_server_handle_free(std::ptr::null_mut())
        };
    }

    #[test]
    fn kind_is_hls() {
        assert_eq!(TstPublisherKind::Hls as u32, 0);
        // A null pointer still reports the (static) HLS kind.
        assert_eq!(unsafe { tst_publisher_get_kind(std::ptr::null_mut()) }, 0);
    }

    #[test]
    fn null_finish_serving_returns_invalid_config() {
        let mut out: *mut TstHlsServerHandle = std::ptr::null_mut();
        let rc = unsafe { tst_hls_publisher_finish_serving(std::ptr::null_mut(), &mut out) };
        assert_eq!(rc, TstError::InvalidConfig as i32);
        assert!(out.is_null());
    }

    #[test]
    fn write_cstr_too_small_rejected() {
        // `c_char`, not `i8`: c_char is u8 on aarch64, so a hard-coded i8
        // buffer fails to coerce to the `*mut c_char` parameter there.
        let mut buf = [0 as c_char; 3];
        let rc = unsafe { write_cstr_to_buf("hello", buf.as_mut_ptr(), buf.len()) };
        assert_eq!(rc, TstError::HlsConfig as i32);
    }

    #[test]
    fn write_cstr_exact_fit_writes_and_nul_terminates() {
        // "hi" needs 3 bytes (2 + NUL); a 3-byte buffer is exactly enough.
        // `c_char` (u8 on aarch64), not `i8` — see write_cstr_too_small_rejected.
        let mut buf = [0 as c_char; 3];
        let rc = unsafe { write_cstr_to_buf("hi", buf.as_mut_ptr(), buf.len()) };
        assert_eq!(rc, 2);
        assert_eq!(buf[0], b'h' as c_char);
        assert_eq!(buf[1], b'i' as c_char);
        assert_eq!(buf[2], 0);
    }

    #[test]
    fn server_stats_answer_while_the_slot_is_held() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Barrier, mpsc};

        let dir = std::env::temp_dir().join(format!("tst-c-hls-sstats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut b = tst_hls::HlsPublisherBuilder::new();
        b.bind("127.0.0.1:0".parse().unwrap()).output_dir(&dir);
        let publisher = b.build().unwrap();
        let addr = publisher.local_addr().unwrap();
        let handle = Arc::new(TstPublisher::new(PublisherImpl::Hls(publisher)));
        // One request, so the read below has a count to report.
        let mut c = std::net::TcpStream::connect(addr).unwrap();
        c.write_all(b"GET /playlist.m3u8 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut reply = Vec::new();
        c.read_to_end(&mut reply).unwrap();

        let held = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let holder = {
            let (handle, held, release) = (handle.clone(), held.clone(), release.clone());
            std::thread::spawn(move || {
                handle.inner.with_inner_mut(|_| {
                    held.wait();
                    release.wait();
                    0
                })
            })
        };
        held.wait();

        let (tx, rx) = mpsc::channel();
        let getter = {
            let handle = handle.clone();
            std::thread::spawn(move || {
                let mut s = TstHlsServerStats::default();
                let p = Arc::as_ptr(&handle) as *mut TstPublisher;
                let rc = unsafe { tst_hls_publisher_get_server_stats(p, &mut s) };
                let _ = tx.send((rc, s.connections_accepted));
            })
        };
        let got = rx.recv_timeout(std::time::Duration::from_secs(5));
        release.wait();
        holder.join().unwrap();
        getter.join().unwrap();
        assert!(matches!(got, Ok((0, 1))), "getter result: {got:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_addr_answers_while_the_slot_is_held() {
        use std::sync::{Arc, Barrier, mpsc};

        let dir = std::env::temp_dir().join(format!("tst-c-hls-addr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut b = tst_hls::HlsPublisherBuilder::new();
        b.bind("127.0.0.1:0".parse().unwrap()).output_dir(&dir);
        let publisher = b.build().unwrap();
        let handle = Arc::new(TstPublisher::new(PublisherImpl::Hls(publisher)));

        let held = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let holder = {
            let (handle, held, release) = (handle.clone(), held.clone(), release.clone());
            std::thread::spawn(move || {
                handle.inner.with_inner_mut(|_| {
                    held.wait();
                    release.wait();
                    0
                })
            })
        };
        held.wait();

        // The getter runs on its own thread so a regression (blocking on the
        // slot) fails the bounded wait instead of hanging the suite.
        let (tx, rx) = mpsc::channel();
        let getter = {
            let handle = handle.clone();
            std::thread::spawn(move || {
                let mut buf = [0 as c_char; 64];
                let p = Arc::as_ptr(&handle) as *mut TstPublisher;
                let rc = unsafe { tst_hls_publisher_local_addr(p, buf.as_mut_ptr(), buf.len()) };
                let _ = tx.send(rc);
            })
        };
        let rc = rx.recv_timeout(std::time::Duration::from_secs(30));
        release.wait();
        holder.join().unwrap();
        getter.join().unwrap();
        assert!(matches!(rc, Ok(n) if n > 0), "getter result: {rc:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
