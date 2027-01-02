//! `TstTcpMuxSender` handle type and data-path entry points.
//!
//! Open a TCP-backed `MuxSender` with `tst_tcp_mux_sender_open`.
//! Push encoded video/KLV/audio/subtitle with the `push_*` family.
//! Free with `tst_tcp_mux_sender_close`.
//!
//! Data-path bodies (push_*, get_*_stats, reset_stats) are thin
//! forwarders to generic impls in `crate::transport_impls`. The
//! literal `extern "C"` signature and doc-comment are preserved here
//! so cbindgen can see and emit them to `tstrans.h`.
//!
//! **Single transport type:** TCP uses one `TcpTransport` that implements
//! both `Transport` and `RecvTransport`. `MuxSender<TcpTransport>` uses
//! the `Transport` side for sending.
//!
//! **Cancel:** `tst_tcp_mux_sender_cancel` (ABI 0.22) fires the transport's
//! `TcpCancelHandle`; a `push_*` parked on another thread returns
//! `TST_E_CLOSED`. That entry point is what unblocks a push against a peer
//! that has stopped reading: such a push blocks until the peer resumes, the
//! peer resets the connection, or the handle is cancelled — there
//! is no short send deadline that returns `TST_E_TRANSPORT`. `_cancel` may be
//! called from any thread. The sequence is `_cancel`, wait for the parked
//! call to return, then `_close`. `_close` is implemented cancel-first as a
//! defence, not as a contract, and is called only once no call is in flight.

use std::os::raw::c_char;

use tst_pipeline::MuxSender;
use tst_tcp::TcpTransport;

use crate::config::TstMuxConfig;
use crate::error::{TstError, set_last_error};
use crate::handle::{
    CHandle, TstAudioStreamHandle, TstKlvStreamHandle, TstSubtitleStreamHandle,
    TstVideoStreamHandle,
};

// ---------------------------------------------------------------------------
// Handle type
// ---------------------------------------------------------------------------

/// Opaque handle for a TCP-backed mux sender.
///
/// Returned by [`tst_tcp_mux_sender_open`]. Freed with
/// [`tst_tcp_mux_sender_close`].
pub struct TstTcpMuxSender {
    pub(crate) inner: CHandle<MuxSender<TcpTransport>>,
}

// ---------------------------------------------------------------------------
// Open
// ---------------------------------------------------------------------------

/// Open a TCP-backed `MuxSender` that muxes MPEG-TS in real time and
/// sends over TCP. `mux_cfg` must be a valid `tst_mux_config_t`
/// (constructed via `tst_mux_config_new`). Returns `NULL` on error.
///
/// The mux config is borrowed — the caller still owns it and must free
/// it. The returned handle is independent of the config after this call.
///
/// The TCP connection is established synchronously before this function
/// returns. Default connect timeout is 10 seconds.
///
/// URL grammar:
/// - `tcp://host:port` — connect to a plain TCP listener
/// - `tcps://host:port` — connect with TLS (works in a `tls` build, `TST_HAS_TLS`;
///   refused without it)
/// - Query params: `?nodelay=1`, `?rcvbuf=N`, `?sndbuf=N`,
///   `?connect_timeout=N` (seconds)
///
/// # Safety
///
/// `url` is a NUL-terminated C string. `mux_cfg` must be a non-null
/// pointer to a `tst_mux_config_t` valid for this call. The returned
/// handle must eventually be freed with `tst_tcp_mux_sender_close`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_open(
    url: *const c_char,
    mux_cfg: *const TstMuxConfig,
) -> *mut TstTcpMuxSender {
    crate::panic::ffi_catch(std::ptr::null_mut(), || {
        let url = unsafe { crate::c_str::parse_c_str(url, TstError::TcpConfig, "url") };
        match unsafe { crate::transport_impls::open_mux_sender(url, mux_cfg, super::connect) } {
            Some(inner) => Box::into_raw(Box::new(TstTcpMuxSender { inner })),
            None => std::ptr::null_mut(),
        }
    })
}

// ---------------------------------------------------------------------------
// Close
// ---------------------------------------------------------------------------

/// Close and free a `tst_tcp_mux_sender_t`.
///
/// Safe to call with `NULL` (no-op).
///
/// Close is cancel-first and abortive: packets still buffered are
/// discarded. Call `tst_tcp_mux_sender_finish` first and check its result:
/// it sends what is still buffered and reports the loss it can see.
///
/// The connection then closes in order: the close waits for the receiver
/// to take what was sent, up to twice the round trip (250 ms to 5 s; 250 ms on
/// Android),
/// counted over `tcps://` from the last bytes the kernel took, and blocks
/// 5 s at most. After `tst_tcp_mux_sender_cancel`,
/// the close resets the connection instead when bytes the sender wrote
/// have not left the machine (on Linux and Android, the kernel holds bytes
/// it has not sent; on macOS and Windows, the last send met a full send buffer; a
/// `tcps://` connection still holds TLS records), and the receiver reads a
/// reset. A `tst_tcp_mux_sender_finish` before the cancel keeps the
/// in-order end.
///
/// # Safety
///
/// `p` must be NULL or a valid non-freed `*mut TstTcpMuxSender` returned
/// by `tst_tcp_mux_sender_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_close(p: *mut TstTcpMuxSender) {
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

/// Interrupt a `tst_tcp_mux_sender_push_*` parked on another thread; that call
/// returns `TST_E_CLOSED`. Callable from any thread, lock-free (never takes
/// the handle's slot), idempotent. The handle must still be freed with
/// `tst_tcp_mux_sender_close`.
///
/// The cancel is terminal: the call that observes it and every later
/// `push_*` on this handle return `TST_E_CLOSED`. The
/// `tst_tcp_mux_sender_close` after it resets the connection when bytes
/// the sender wrote have not left the machine.
///
/// Returns 0, or `TST_E_INVALID_CONFIG` if `p` is null.
///
/// # Safety
///
/// `p` must be NULL or a valid, not-yet-closed `*mut TstTcpMuxSender`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_cancel(p: *mut TstTcpMuxSender) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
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
// Finish
// ---------------------------------------------------------------------------

/// Drain every byte the muxer still holds to the transport, report the
/// error that says why something was left, then close the transport (`MuxSender::finish`).
///
/// Returns 0 when everything reached the transport, or the negative
/// `TST_E_*` code that says why something was left (the remaining bytes are
/// abandoned; the sender is closed either way). Without a drain failure,
/// `TST_E_TRANSPORT` when the close (which waits as
/// `tst_tcp_mux_sender_close` does) could not deliver what was sent: TLS
/// records the receiver had not taken when the close gave up (it took
/// none for its bound, or 5 s had passed), or what the
/// kernel still held when the receiver reset the connection during the
/// close or kept sending past the close's limit (16 MiB, where a read counts
/// as at least 1 KiB); the last-error string names the bytes. For TLS records
/// the number is the bytes of those records; for the rest, on Linux and Android,
/// it is the kernel's count of bytes it had not sent: bytes the receiver
/// had acknowledged but not read are not counted, and a reset that loses
/// only those returns 0. macOS and Windows give no count: there a reset
/// during the close, or a receiver that kept sending past that limit,
/// returns `TST_E_TRANSPORT` whenever the last send met a full send buffer
/// or, over `tcps://`, the close began with TLS records still to write, also
/// when the receiver had read everything. Call it once:
/// after a `_finish` that failed every later one returns `TST_E_CLOSED`. A
/// second call after one that returned 0 returns 0, unless the sender has
/// been cancelled: after `_cancel` every `_finish` returns `TST_E_CLOSED`.
/// Unlike `tst_tcp_mux_sender_close`, this does NOT cancel first: a `push_*`
/// parked on another thread holds the sender and `_finish` waits behind
/// it — call `tst_tcp_mux_sender_cancel` first if that is not wanted. The
/// handle must still be freed with `tst_tcp_mux_sender_close`.
///
/// After a send that returned `TST_E_TRANSPORT` this call returns it too, and
/// the last-error string counts what was not sent.
///
/// Returns `TST_E_INVALID_CONFIG` on a null pointer. Like every entry
/// point, a call after `tst_tcp_mux_sender_close` has freed the pointer is a
/// use-after-free, not an error code — `_close` consumes the handle.
///
/// After `_cancel`, this call returns `TST_E_CLOSED` even when packets or
/// bytes are still buffered; a call already past its send when the
/// cancel lands may still return its result.
///
/// # Safety
///
/// `p` must be NULL or a valid, not-yet-closed `*mut tst_tcp_mux_sender_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_finish(p: *mut TstTcpMuxSender) -> libc::c_int {
    crate::panic::ffi_catch(TstError::PanicCaught as i32, || {
        let Some(handle) = (unsafe { p.as_ref() }) else {
            set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
            return TstError::InvalidConfig as i32;
        };
        // `CHandle::with_inner_ref_unless_cancelled(impl FnOnce(&T) -> i32) -> i32`: the
        // closure returns the C code and `CHandle` folds `HandleState`
        // (already-closed / cancelled) into `record_binding_error` itself,
        // so there is no `Err(state)` arm here.
        handle
            .inner
            .with_inner_ref_unless_cancelled(|s| match s.finish() {
                Ok(()) => 0,
                Err(e) => crate::error::record_shell_error(e),
            })
    })
}

// ---------------------------------------------------------------------------
// Push — single-stream variants
// ---------------------------------------------------------------------------

/// Push one Annex-B NAL through the muxer's single video stream and
/// out the TCP transport (single-stream shorthand).
///
/// `nal` must point to `len` bytes of Annex-B NAL data. `pts_90khz` is
/// the presentation timestamp in 90 kHz ticks. `key_frame` is `true`
/// for IDR / key frames (used to set the random-access indicator in the
/// MPEG-TS adaptation field).
///
/// Resolves only when exactly one video stream is configured; otherwise
/// rejects with `TST_E_INVALID_USAGE`.
///
/// After `_cancel`, this call returns `TST_E_CLOSED` even when packets or
/// bytes are still buffered; a call already past its send when the
/// cancel lands may still return its result.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstTcpMuxSender`. `nal` must be
/// readable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_push_video(
    p: *mut TstTcpMuxSender,
    nal: *const u8,
    len: usize,
    pts_90khz: i64,
    key_frame: bool,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe {
        crate::transport_impls::mux_sender_push_video(&handle.inner, nal, len, pts_90khz, key_frame)
    }
}

/// Push one raw KLV blob through the muxer's single KLV stream and out
/// the TCP transport (single-stream shorthand).
///
/// `klv` must point to **raw MISB Local Set bytes**. For streams
/// configured as `TST_KLV_STREAM_TYPE_SYNCHRONOUS_METADATA`, the muxer
/// prepends a 5-byte `Metadata_AU_cell` header per ITU-T H.222.0 V9
/// §2.12.4.2. **Do not pre-wrap the AU cell on the caller side.**
/// `pts_90khz` is the presentation timestamp in 90 kHz ticks.
///
/// After `_cancel`, this call returns `TST_E_CLOSED` even when packets or
/// bytes are still buffered; a call already past its send when the
/// cancel lands may still return its result.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstTcpMuxSender`. `klv` must be
/// readable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_push_klv(
    p: *mut TstTcpMuxSender,
    klv: *const u8,
    len: usize,
    pts_90khz: i64,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe { crate::transport_impls::mux_sender_push_klv(&handle.inner, klv, len, pts_90khz) }
}

/// Push one audio frame buffer through the muxer's single audio stream
/// and out the TCP transport (single-stream shorthand).
///
/// `frames` must point to `len` bytes of pre-framed audio data (one or
/// more ADTS frames or MPEG audio frames concatenated). `pts_90khz` is
/// the presentation timestamp in 90 kHz ticks.
///
/// After `_cancel`, this call returns `TST_E_CLOSED` even when packets or
/// bytes are still buffered; a call already past its send when the
/// cancel lands may still return its result.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstTcpMuxSender`. `frames` must
/// be readable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_push_audio(
    p: *mut TstTcpMuxSender,
    frames: *const u8,
    len: usize,
    pts_90khz: i64,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe { crate::transport_impls::mux_sender_push_audio(&handle.inner, frames, len, pts_90khz) }
}

/// Push one subtitle PES unit through the muxer's single subtitle stream
/// and out the TCP transport (single-stream shorthand).
///
/// `payload` is one complete logical subtitle unit. `pts_90khz` is the
/// presentation timestamp in 90 kHz ticks.
///
/// After `_cancel`, this call returns `TST_E_CLOSED` even when packets or
/// bytes are still buffered; a call already past its send when the
/// cancel lands may still return its result.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstTcpMuxSender`. `payload` must
/// be readable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_push_subtitle(
    p: *mut TstTcpMuxSender,
    payload: *const u8,
    len: usize,
    pts_90khz: i64,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe {
        crate::transport_impls::mux_sender_push_subtitle(&handle.inner, payload, len, pts_90khz)
    }
}

// ---------------------------------------------------------------------------
// Push — multi-stream (_to) variants
// ---------------------------------------------------------------------------

/// Push one Annex-B NAL targeting a specific video elementary stream.
///
/// `stream_handle` is obtained from `tst_mux_config_add_video_stream` at
/// config time and is stable across the config→open boundary. Out-of-range
/// handles surface as `TST_E_INVALID_USAGE`.
///
/// On a single-stream sender, prefer `tst_tcp_mux_sender_push_video` —
/// same effect, no handle required.
///
/// After `_cancel`, this call returns `TST_E_CLOSED` even when packets or
/// bytes are still buffered; a call already past its send when the
/// cancel lands may still return its result.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstTcpMuxSender`. `nal` must be
/// readable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_push_video_to(
    p: *mut TstTcpMuxSender,
    stream_handle: TstVideoStreamHandle,
    nal: *const u8,
    len: usize,
    pts_90khz: i64,
    key_frame: bool,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe {
        crate::transport_impls::mux_sender_push_video_to(
            &handle.inner,
            stream_handle,
            nal,
            len,
            pts_90khz,
            key_frame,
        )
    }
}

/// Push one KLV blob targeting a specific KLV elementary stream.
///
/// For `KlvStreamType::SynchronousMetadata` streams the muxer auto-wraps
/// the caller's bytes in a `Metadata_AU_cell` header (do not pre-wrap).
/// On a single-stream sender, prefer `tst_tcp_mux_sender_push_klv`.
///
/// After `_cancel`, this call returns `TST_E_CLOSED` even when packets or
/// bytes are still buffered; a call already past its send when the
/// cancel lands may still return its result.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstTcpMuxSender`. `klv` must be
/// readable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_push_klv_to(
    p: *mut TstTcpMuxSender,
    stream_handle: TstKlvStreamHandle,
    klv: *const u8,
    len: usize,
    pts_90khz: i64,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe {
        crate::transport_impls::mux_sender_push_klv_to(
            &handle.inner,
            stream_handle,
            klv,
            len,
            pts_90khz,
        )
    }
}

/// Push one audio frame buffer targeting a specific audio elementary stream.
///
/// On a single-stream sender, prefer `tst_tcp_mux_sender_push_audio`.
///
/// After `_cancel`, this call returns `TST_E_CLOSED` even when packets or
/// bytes are still buffered; a call already past its send when the
/// cancel lands may still return its result.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstTcpMuxSender`. `frames` must
/// be readable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_push_audio_to(
    p: *mut TstTcpMuxSender,
    stream_handle: TstAudioStreamHandle,
    frames: *const u8,
    len: usize,
    pts_90khz: i64,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe {
        crate::transport_impls::mux_sender_push_audio_to(
            &handle.inner,
            stream_handle,
            frames,
            len,
            pts_90khz,
        )
    }
}

/// Push one subtitle PES unit targeting a specific subtitle elementary stream.
///
/// On a single-stream sender, prefer `tst_tcp_mux_sender_push_subtitle`.
///
/// After `_cancel`, this call returns `TST_E_CLOSED` even when packets or
/// bytes are still buffered; a call already past its send when the
/// cancel lands may still return its result.
///
/// # Safety
///
/// `p` must be a valid non-freed `*mut TstTcpMuxSender`. `payload` must
/// be readable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_push_subtitle_to(
    p: *mut TstTcpMuxSender,
    stream_handle: TstSubtitleStreamHandle,
    payload: *const u8,
    len: usize,
    pts_90khz: i64,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe {
        crate::transport_impls::mux_sender_push_subtitle_to(
            &handle.inner,
            stream_handle,
            payload,
            len,
            pts_90khz,
        )
    }
}

// ---------------------------------------------------------------------------
// Stats
// ---------------------------------------------------------------------------

/// Snapshot mux-sender-level stats for a `tst_tcp_mux_sender_t` into `*out`.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is
/// null, or `TST_E_CLOSED` if a caught panic retired the shell.
///
/// # Safety
///
/// `p` must be a valid `*mut TstTcpMuxSender` opened via
/// `tst_tcp_mux_sender_open`. `out` must point to a writable
/// `TstMuxSenderStats`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_get_mux_sender_stats(
    p: *mut TstTcpMuxSender,
    out: *mut crate::stats::TstMuxSenderStats,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe { crate::transport_impls::mux_sender_get_mux_sender_stats(&handle.inner, out) }
}

/// Read wire-level transport stats for the underlying TCP socket.
///
/// `out` MUST point to a writable `TstSocketStats`; the function zeros
/// the struct on failure.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null,
/// `TST_E_NOT_AVAILABLE` if no live stats are available, or
/// `TST_E_CLOSED` if a caught panic retired the shell.
///
/// # Safety
///
/// `p` must be a valid `*mut TstTcpMuxSender` opened via
/// `tst_tcp_mux_sender_open`. `out` must point to a writable
/// `TstSocketStats`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_get_socket_stats(
    p: *mut TstTcpMuxSender,
    out: *mut crate::stats::TstSocketStats,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe {
        crate::transport_impls::mux_sender_get_socket_stats(
            &handle.inner,
            out,
            "tcp mux sender socket stats unavailable (transport not connected or closed)",
        )
    }
}

/// Snapshot codec-specific stats for one PID on a `tst_tcp_mux_sender_t`.
///
/// The returned struct is a tagged union — read `out->kind` first, then
/// the matching `out->u.<arm>` field.
///
/// # Errors
///
/// * `TST_E_INVALID_CONFIG` — `p` or `out` is null
/// * `TST_E_CLOSED` — a caught panic retired the shell
/// * `TST_E_NOT_FOUND` — `pid` has never been observed on this handle
/// * `TST_E_PANIC_CAUGHT` — a panic was caught at the FFI boundary
///
/// # Safety
///
/// `p` must be a valid pointer obtained from `tst_tcp_mux_sender_open`.
/// `out` must be a writable `tst_stream_codec_stats_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_get_stream_codec_stats(
    p: *mut TstTcpMuxSender,
    pid: u16,
    out: *mut crate::stats::TstStreamCodecStats,
) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
        return TstError::InvalidConfig as i32;
    };
    unsafe {
        crate::transport_impls::mux_sender_get_stream_codec_stats(
            &handle.inner,
            pid,
            out,
            "tcp mux sender",
        )
    }
}

/// Reset stats counters for a `tst_tcp_mux_sender_t` to zero.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if the pointer is null,
/// or `TST_E_CLOSED` if a caught panic retired the shell.
///
/// # Safety
///
/// `p` must be a valid `*mut TstTcpMuxSender` opened via
/// `tst_tcp_mux_sender_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_tcp_mux_sender_reset_stats(p: *mut TstTcpMuxSender) -> libc::c_int {
    let Some(handle) = (unsafe { p.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null tcp mux sender pointer");
        return TstError::InvalidConfig as i32;
    };
    crate::transport_impls::mux_sender_reset_stats(&handle.inner)
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::*;
    use crate::test_support::null_entry_tests;

    null_entry_tests! {
        null_close_is_safe => no_crash { tst_tcp_mux_sender_close(std::ptr::null_mut()) };
        null_push_video_returns_invalid_config => invalid_config {
            let nal = [0u8; 4];
            tst_tcp_mux_sender_push_video(std::ptr::null_mut(), nal.as_ptr(), nal.len(), 0, false)
        };
        null_push_klv_returns_invalid_config => invalid_config {
            let klv = [0u8; 4];
            tst_tcp_mux_sender_push_klv(std::ptr::null_mut(), klv.as_ptr(), klv.len(), 0)
        };
        null_get_mux_sender_stats_returns_invalid_config => invalid_config {
            let mut stats = crate::stats::TstMuxSenderStats::default();
            tst_tcp_mux_sender_get_mux_sender_stats(std::ptr::null_mut(), &mut stats)
        };
        null_reset_stats_returns_invalid_config => invalid_config {
            tst_tcp_mux_sender_reset_stats(std::ptr::null_mut())
        };
        open_with_null_config_returns_null => null {
            let url = std::ffi::CString::new("tcp://127.0.0.1:54422").unwrap();
            tst_tcp_mux_sender_open(url.as_ptr(), std::ptr::null())
        };
    }

    #[test]
    fn open_with_null_url_returns_null() {
        unsafe {
            let cfg = tst_mux_config_new();
            let prog = tst_mux_config_add_program(cfg, 1, 0x1000);
            tst_mux_config_add_video_stream(cfg, prog, 0x1011, TstVideoCodec::H264 as i32);
            let p = tst_tcp_mux_sender_open(std::ptr::null(), cfg as *const _);
            assert!(p.is_null());
            tst_mux_config_free(cfg);
        }
    }

    #[test]
    fn a_panic_while_push_video_prepares_its_arguments_is_caught_and_the_sender_still_pushes() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url =
            std::ffi::CString::new(format!("tcp://{}", listener.local_addr().unwrap())).unwrap();
        let p = unsafe {
            let cfg = tst_mux_config_new();
            let prog = tst_mux_config_add_program(cfg, 1, 0x1000);
            tst_mux_config_add_video_stream(cfg, prog, 0x1011, TstVideoCodec::H264 as i32);
            let p = tst_tcp_mux_sender_open(url.as_ptr(), cfg as *const _);
            tst_mux_config_free(cfg);
            p
        };
        assert!(!p.is_null(), "the mux sender did not open");
        let _peer = listener.accept().unwrap();
        // An IDR slice behind an Annex B start code.
        let nal = [0u8, 0, 0, 1, 0x65, 0x88, 0x84, 0x00];

        crate::ffi_slice::fault::panic_at_the_next_slice();
        let rc = unsafe { tst_tcp_mux_sender_push_video(p, nal.as_ptr(), nal.len(), 0, true) };
        assert_eq!(rc, TstError::Internal as i32);
        assert_eq!(
            crate::error::test_last_error_code(),
            TstError::PanicCaught as i32
        );

        // The panic came before the sender was entered: it still pushes.
        assert_eq!(
            unsafe { tst_tcp_mux_sender_push_video(p, nal.as_ptr(), nal.len(), 3000, true) },
            0
        );
        unsafe { tst_tcp_mux_sender_close(p) };
    }
}
