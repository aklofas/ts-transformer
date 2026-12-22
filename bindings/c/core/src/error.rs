//! Thread-local last-error storage and the TST_E_* code enum.
//!
//! Mirrors libsrt's idiom: every fallible C function returns 0 on success
//! and a negative TST_E_* code on failure, with a thread-local detail
//! string available via tst_get_last_error_str(). The detail string is
//! stable until the next tst-c call on the same thread.

use alloc::borrow::ToOwned;
use alloc::ffi::CString;
use alloc::string::ToString;
use core::cell::RefCell;

/// Negative codes returned by every fallible tst-c entry point.
///
/// `Success = 0` is the only non-negative variant. Codes are stable
/// across tst-c versions; new codes append at the end.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TstError {
    Success = 0,
    InvalidConfig = -1,
    InvalidNal = -2,
    InvalidTs = -3,
    BufferFull = -4,
    KlvTooLarge = -5,
    TooLarge = -6,
    Closed = -7,
    Transport = -8,
    InvalidUsage = -9,
    Internal = -10,
    /// Internal panic caught at the FFI boundary. After a panic inside a
    /// MUTATING call the handle is in an indeterminate state and its shell
    /// is dropped: subsequent calls fail with `Closed`; the caller should
    /// free the handle. A panic inside a read-only accessor (stats,
    /// `is_alive`) reports this code and leaves the handle usable.
    PanicCaught = -11,
    /// Peer disconnected gracefully (received TCP-style FIN / SRT clean close).
    /// Distinguished from `Closed` (caller-side cancel/close) so receive loops
    /// can branch on the shutdown reason. After this code the handle is dead;
    /// subsequent calls return `Closed`.
    EndOfStream = -12,
    /// (-13) Resource temporarily unavailable; retry later.
    ///
    /// Returned by stats/socket_stats accessors on a managed handle while
    /// the underlying transport is reconnecting. The same call may
    /// succeed once reconnect completes — bindings should expose this as
    /// a transient signal that does not require user intervention.
    ///
    /// Returned today by the `tst_*_get_socket_stats` family when the
    /// inner transport's `socket_stats()` returns `None` (mid-reconnect
    /// or after close).
    ///
    /// **Contract:** transient. The next call on the same handle may
    /// succeed.
    ///
    /// See [`TstError::NotFound`] for the persistent counterpart, and
    /// [`TstError::InvalidUsage`] for the wrong-handle-state case.
    NotAvailable = -13,
    /// (-14) Resource not found; the request will not succeed on this handle.
    ///
    /// Returned by per-PID accessors (codec stats, stream info) when the
    /// PID has never been observed on this stream. Distinct from
    /// `NotAvailable` (which is transient — same call may later succeed)
    /// and from `InvalidUsage` (which means the handle is in a
    /// fundamentally wrong state for the call entirely).
    ///
    /// Returned today by the `tst_*_get_stream_codec_stats` family when
    /// the caller asks for a PID that has never been observed on this
    /// handle.
    ///
    /// **Contract:** persistent. The next call on the same handle with
    /// the same key will return the same error. Retry is futile unless
    /// the caller knows the key has since started being observed.
    ///
    /// See [`TstError::NotAvailable`] for the transient counterpart.
    NotFound = -14,
    /// (-15) RTP socket / transport error (bind/connect/send/recv).
    /// Distinct from `Transport` which covers SRT shell errors; RTP has
    /// no concept of a libsrt-flavored shell so it routes directly here.
    RtpTransport = -15,
    /// (-16) Malformed RTSP wire format or unexpected status from peer.
    /// Generic protocol-error bucket.
    RtspProtocol = -16,
    /// (-17) RTSP authentication exhausted (bad credentials, or server
    /// challenged after retry).
    RtspAuthFailed = -17,
    /// (-18) RTSP server requires authentication but client has no
    /// credentials, or the offered auth scheme is unsupported.
    RtspAuthRequired = -18,
    /// (-19) RTSP 404 from server, or no uniquely-identified SDP media
    /// found (MP2T or H.264 — none present, or more than one).
    RtspNotFound = -19,
    /// (-20) RTSP 461 Unsupported Transport — all transport preferences
    /// (UDP + TCP-interleaved) exhausted by server. Also fires when the
    /// H.264 media advertises an unsupported RFC 6184 packetization-mode
    /// (interleaved mode 2).
    RtspUnsupported = -20,
    /// (-21) rustls TLS handshake or certificate validation failure
    /// (only emitted for rtsps:// connections; feature `tls`).
    RtspTls = -21,
    /// (-22) socket I/O failure during an RTSP exchange (TCP close, etc.).
    RtspIo = -22,
    /// (-23) keepalive or request timeout on an RTSP connection.
    RtspTimeout = -23,
    /// (-24) RTSP server lifecycle misuse: started twice or not started. An
    /// ended server (stopped or hard-cancelled) is `TST_E_CLOSED`.
    RtspServer = -24,
    /// (-25) MountError variants from RtspServer mount surface
    /// (underlying MuxError, backpressure, closed).
    RtspMount = -25,

    // UDP error codes (-26..=-29).
    /// (-26) UDP transport I/O failure (bind, connect, send, recv).
    /// Maps from `tst_udp::UdpError::Io`.
    UdpIo = -26,
    /// (-27) UDP URL/config parse failure or invalid host literal.
    /// Maps from `UdpError::{Url, InvalidConfig}`.
    UdpConfig = -27,
    /// (-28) UDP payload too large for the configured MTU / pkt_size.
    /// Reserved; not currently produced (no `UdpError` variant maps here).
    UdpPayloadTooLarge = -28,
    /// (-29) UDP multicast interface not supported (e.g., requested
    /// `?iface=<IPv4 literal>` on a platform where `tst-udp` can't apply it).
    /// Reserved; not currently produced (no `UdpError` variant maps here).
    UdpIfaceUnsupported = -29,

    // TCP error codes (-30..=-33).
    /// (-30) TCP transport I/O failure (connect, accept, send, recv).
    /// Maps from `tst_tcp::TcpError::Io`.
    TcpIo = -30,
    /// (-31) TCP URL/config parse failure.
    /// Maps from `TcpError::{Url, InvalidConfig}`.
    TcpConfig = -31,
    /// (-32) TCP connect timeout (default 10s, override via `?connect_timeout=`).
    /// Maps from `TcpError::ConnectTimeout`.
    TcpConnectTimeout = -32,
    /// (-33) TCP TLS handshake or certificate validation failure;
    /// or TLS requested but `tst-tcp` built without `tls` feature.
    /// Maps from `TcpError::{Tls, TlsDisabled}`.
    TcpTls = -33,

    // HLS error codes (-34..=-37).
    /// (-34) HLS HTTP server bind/listen failure.
    /// Maps from `tst_hls::HlsError::{BindFailed, Io}`.
    HlsIo = -34,
    /// (-35) HLS configuration invalid (bad output_dir, segment duration < 500 ms, etc.).
    /// Maps from `HlsUrlError` and `HlsError::{InvalidConfig, UnalignedPushTs}`.
    HlsConfig = -35,
    /// (-36) HLS publisher already finished (terminal state after
    /// `tst_hls_publisher_finish`); subsequent push/cut calls fail here.
    /// Maps from `HlsError::Finished`.
    HlsFinished = -36,
    /// (-37) HLS TLS error (cert load, handshake) or TLS requested
    /// but disabled at build time.
    /// Maps from `HlsError::{Tls, TlsDisabled}`.
    HlsTls = -37,

    // RIST error codes (-38..=-43).
    /// (-38) RIST librist FFI failure; check the message for the
    /// underlying librist function name + error code.
    /// Maps from `tst_rist::RistError::{Ffi, ContextCreateFailed, PeerCreateFailed}`.
    RistFfi = -38,
    /// (-39) RIST URL/config parse failure or invalid AES type.
    /// Maps from `RistError::{Url, InvalidConfig}`.
    RistConfig = -39,
    /// (-40) RIST payload too large for the configured pkt_size
    /// (default 1316 bytes; STANAG-4609-aligned).
    /// Reserved; not currently produced (no `RistError` variant maps here).
    RistPayloadTooLarge = -40,
    /// (-41) RIST encryption requested but `tst-rist` built without
    /// `mbedtls` feature (uncrypted librist build cannot apply AES).
    /// Maps from `RistError::EncryptionDisabled`.
    RistEncryptionDisabled = -41,
    /// (-42) RIST receive timeout exceeded the session_timeout.
    /// Reserved; not currently produced (no `RistError` variant maps here).
    RistRecvTimeout = -42,
    /// (-43) RIST socket I/O failure underlying the librist transport.
    /// Reserved; not currently produced (no `RistError` variant maps here).
    RistIo = -43,

    /// (-44) AV1 OBU input is not a well-formed elementary OBU stream;
    /// the wrapping push rejected it. Returned when the caller feeds
    /// already-carried (binding-framed) wire bytes to `push_video_to`
    /// instead of raw elementary OBUs.
    /// Maps from `MuxError::InvalidAv1Obu`.
    InvalidAv1Obu = -44,
    /// (-45) A MISP-timestamp push could not build/splice the ST 0604
    /// SEI (nano on H.264, AV1/H.266 stream, or no VCL NAL in the AU).
    /// Maps from `MuxError::MispTime`.
    MispTime = -45,
    /// (-46) `tst_misp_time_extract` matched a MISP SEI identifier but
    /// the payload is malformed (truncated / bad 0xFF guard byte).
    /// Maps from `codec::misp_time::MispTimeExtractError`.
    MispTimeMalformed = -46,
    /// (-47) A `tst_st0601_get_f64` / `tst_st0601_get_u64` accessor was
    /// called for a tag whose corresponding `UasDatalinkLs` field has a
    /// different native Rust type than the accessor requests (e.g.
    /// `tst_st0601_get_f64` on tag 2, whose typed field is `u64`). The
    /// getter refuses to lossily cast; call the correctly-typed accessor
    /// instead.
    WrongType = -47,
    /// (-48) `tst_st0601_decode` could not parse the input bytes as a
    /// MISB ST 0601 UAS Datalink Local Set. Maps from
    /// `tst_core::error::KlvDecodeError`; see the message for the
    /// specific structural failure (truncated buffer, malformed BER
    /// length/tag, checksum mismatch, ...).
    KlvDecode = -48,
}

/// `TST_E_BY_CODE[i]` is the `TstError` whose code is `-i` (index 0 is
/// `Success`). The initializer checks, at compile time, that every entry
/// sits at its own code and that every row of the binding kind table
/// projects onto a code in `-48..=-1` — onto its own discriminant when the
/// row is C-frozen. `TstError` above stays the one declaration of the
/// numbers (it is what cbindgen renders as `TST_E_*`); this table is its
/// inverse, and the kind table cannot drift from it without a build error.
pub(crate) const TST_E_BY_CODE: [TstError; 49] = {
    use TstError::*;
    let t = [
        Success,
        InvalidConfig,
        InvalidNal,
        InvalidTs,
        BufferFull,
        KlvTooLarge,
        TooLarge,
        Closed,
        Transport,
        InvalidUsage,
        Internal,
        PanicCaught,
        EndOfStream,
        NotAvailable,
        NotFound,
        RtpTransport,
        RtspProtocol,
        RtspAuthFailed,
        RtspAuthRequired,
        RtspNotFound,
        RtspUnsupported,
        RtspTls,
        RtspIo,
        RtspTimeout,
        RtspServer,
        RtspMount,
        UdpIo,
        UdpConfig,
        UdpPayloadTooLarge,
        UdpIfaceUnsupported,
        TcpIo,
        TcpConfig,
        TcpConnectTimeout,
        TcpTls,
        HlsIo,
        HlsConfig,
        HlsFinished,
        HlsTls,
        RistFfi,
        RistConfig,
        RistPayloadTooLarge,
        RistEncryptionDisabled,
        RistRecvTimeout,
        RistIo,
        InvalidAv1Obu,
        MispTime,
        MispTimeMalformed,
        WrongType,
        KlvDecode,
    ];
    let mut i = 0;
    while i < t.len() {
        assert!(t[i] as i32 == -(i as i32), "TST_E table: index != -code");
        i += 1;
    }
    let kinds = tst_pipeline::binding::BindingErrorKind::ALL;
    let mut j = 0;
    while j < kinds.len() {
        let p = kinds[j].c_projection();
        assert!(
            p >= -48 && p <= -1,
            "a binding kind projects outside -48..=-1"
        );
        assert!(
            !kinds[j].is_c_frozen() || kinds[j].c_code() == p,
            "a C-frozen kind folds"
        );
        j += 1;
    }
    t
};

impl TstError {
    /// The inverse of the `#[repr(i32)]` discriminants: a lookup in
    /// [`TST_E_BY_CODE`], whose initializer proves every entry sits at its
    /// own code.
    pub(crate) fn from_c_code(code: i32) -> Option<TstError> {
        let idx = usize::try_from(code.checked_neg()?).ok()?;
        TST_E_BY_CODE.get(idx).copied()
    }

    /// THE C projection of the binding-shared kind table:
    /// `c_projection()` is the frozen TST_E number every kind folds to (its
    /// own discriminant for the 41 C-numbered kinds, the retired converter's
    /// code for the 57 new ones — the fold table lives in tst-pipeline, not
    /// here). NOT a `match`: `BindingErrorKind` is a foreign
    /// `#[non_exhaustive]` enum, so a match would need a wildcard. The
    /// `unwrap_or` is unreachable for every table entry — the
    /// `TST_E_BY_CODE` initializer proves it at compile time.
    pub(crate) fn from_kind(k: tst_pipeline::binding::BindingErrorKind) -> TstError {
        Self::from_c_code(k.c_projection()).unwrap_or(TstError::Internal)
    }
}

// ---------------------------------------------------------------------------
// Per-thread (std) / per-context (no_std) last-error storage
// ---------------------------------------------------------------------------

#[cfg(feature = "std")]
thread_local! {
    static LAST_ERROR: RefCell<(i32, CString)> = RefCell::new((0, CString::new("").unwrap()));
}
/// Run `f` on this thread's slot, or return `None` when the slot is
/// unreachable: its TLS destructor already ran (a host TLS destructor calling
/// tst-c late in thread exit) or it is already borrowed (re-entrant call).
/// Panicking there would escape `ffi_catch`'s recording path and abort.
#[cfg(feature = "std")]
fn with_last_error<R>(f: impl FnOnce(&mut (i32, CString)) -> R) -> Option<R> {
    LAST_ERROR
        .try_with(|cell| cell.try_borrow_mut().ok().map(|mut slot| f(&mut slot)))
        .ok()
        .flatten()
}

// Under no_std (bare-metal, single-core): use critical-section to
// protect a static Option<(i32, CString)>.
// The Option is required because CString::new("") is NOT const-evaluable
// on Rust 1.85, so the static must be initialised to None and lazily
// filled via get_or_insert_with on the first access.
#[cfg(not(feature = "std"))]
static LAST_ERROR: critical_section::Mutex<RefCell<Option<(i32, CString)>>> =
    critical_section::Mutex::new(RefCell::new(None));
#[cfg(not(feature = "std"))]
fn with_last_error<R>(f: impl FnOnce(&mut (i32, CString)) -> R) -> Option<R> {
    critical_section::with(|cs| {
        let mut slot = LAST_ERROR.borrow(cs).borrow_mut();
        let inner = slot.get_or_insert_with(|| (0, CString::new("").unwrap()));
        Some(f(inner))
    })
}

/// Set the per-thread last-error code + message. Internal helper used by
/// every fallible entry point on its error path.
pub(crate) fn set_last_error(code: TstError, msg: &str) {
    let cstr = CString::new(msg).unwrap_or_else(|_| CString::new("<message had nul>").unwrap());
    with_last_error(|slot| *slot = (code as i32, cstr));
}

/// Record `TST_E_INVALID_CONFIG` for an enum-valued `int32_t` argument
/// outside its constant family, e.g.
/// `"codec 99 is not a TST_VIDEO_CODEC_* value"`.
pub(crate) fn record_bad_enum(name: &str, value: i32, family: &str) {
    set_last_error(
        TstError::InvalidConfig,
        &alloc::format!("{name} {value} is not a {family} value"),
    );
}

#[cfg(test)]
pub(crate) fn clear_last_error_for_test() {
    with_last_error(|slot| *slot = (0, CString::new("").unwrap()));
}

/// Read the most recent error code on this thread. Returns `0`
/// (`TST_E_SUCCESS`) if no error has been recorded on this thread yet.
/// The value is not cleared by successful calls; it reflects the most
/// recent failure on this thread (or `TST_E_SUCCESS` if there has been
/// none since thread start).
///
/// **Exception — the RTP end-reason getters:** `tst_rtp_receiver_end_reason`
/// and `tst_rtp_demux_receiver_end_reason` reset this to `TST_E_SUCCESS`
/// (with a detail message on [`tst_get_last_error_str`], possibly empty)
/// EVERY time they report an actually-recorded end reason — even though
/// they are not themselves failing; see their doc for the full contract.
/// A pending failure from an earlier call must be read before calling
/// one of those getters, or it is overwritten.
///
/// **Storage:** per-thread (`thread_local!`) under the default `std` build
/// (the desktop cdylib/staticlib — the per-thread wording above is exact).
/// In a `no_std` build the slot is instead a single **process-global**
/// behind a `critical-section` lock, so the value — and the pointer from
/// [`tst_get_last_error_str`] — may be overwritten by a tst-c call from any
/// task/core; a multi-task `no_std` consumer must read it before the next
/// tst-c call from anywhere.
///
/// **After thread teardown:** once the calling thread's thread-local storage
/// has been destroyed (a host TLS destructor calling in after ours ran),
/// writes are dropped and this returns `TST_E_INTERNAL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_get_last_error() -> crate::c_types::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        with_last_error(|slot| slot.0).unwrap_or(TstError::Internal as i32)
    })
}

/// Pointer to the most recent error message on this thread. Valid until
/// the next tst-c call on the same thread. Never NULL — empty string when
/// no error.
///
/// **Exception — the RTP end-reason getters:** see the note on
/// [`tst_get_last_error`] — `tst_rtp_receiver_end_reason` and
/// `tst_rtp_demux_receiver_end_reason` overwrite this message (to the
/// recorded reason's detail, or an empty string when the reason carries
/// none) on every call that reports an actually-recorded reason.
///
/// **`no_std` builds:** the backing slot is process-global rather than
/// per-thread (see [`tst_get_last_error`]), so "the next tst-c call"
/// means the next call from **any** task — copy the message out before
/// another task can make a tst-c call if it must be retained.
///
/// **After thread teardown:** once the calling thread's thread-local storage
/// has been destroyed (a host TLS destructor calling in after ours ran),
/// writes are dropped and this returns `""`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_get_last_error_str() -> *const crate::c_types::c_char {
    // The thread-local CString is unreachable after this thread's TLS
    // teardown or during a re-entrant borrow. Fall back to a static empty C
    // string so the never-NULL contract above is preserved.
    static EMPTY: &[u8] = b"\0";
    crate::panic::ffi_catch(EMPTY.as_ptr() as *const crate::c_types::c_char, || {
        let fallback = EMPTY.as_ptr() as *const crate::c_types::c_char;
        with_last_error(|slot| slot.1.as_ptr()).unwrap_or(fallback)
    })
}

/// Clears the thread-local last-error slot, resetting it to
/// `(TST_E_SUCCESS, "")`.
///
/// Most callers should NOT need this — every fallible `tst_*` function
/// returns its result code directly (0 on success, negative on failure),
/// so checking the return value is the idiomatic pattern. The
/// thread-local last-error slot is a side-channel for the **message
/// string** corresponding to the most recent failure, useful for
/// logging and diagnostics.
///
/// Use this function when:
///
/// 1. Chaining checks through code that doesn't propagate return values
///    (e.g., a series of `tst_mux_config_add_*_stream` calls in a
///    higher-level helper that returns a single combined status).
/// 2. Discriminating "the most recent call succeeded" from "the most
///    recent call failed and set an error" using `tst_get_last_error()
///    == 0` as the post-call check.
///
/// **Thread-locality:** clears only the calling thread's slot. Other
/// threads' last-error values are unaffected. Matches the libsrt
/// `srt_clearlasterror()` semantic.
///
/// # Safety
///
/// Sound under any caller invocation — no pointer arguments. Under `std`
/// the per-thread slot is mutated without locks; under `no_std` a single
/// process-global slot is mutated inside a brief `critical-section` (which
/// disables interrupts on single-core targets). The `unsafe extern "C"`
/// annotation matches the convention of every other `tst_*` entry point.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_clear_last_error() {
    crate::panic::ffi_catch((), || {
        set_last_error(TstError::Success, "");
    });
}

use tst_core::error::{DemuxError, KlvDecodeError, MuxError};
#[cfg(test)]
use tst_core::mpegts::mux::MuxStreamKind;
use tst_pipeline::binding::BindingError;

/// THE error path for every data-path failure: writes the kind's frozen C
/// code + the error's detail to the thread-local slot and returns the code.
pub(crate) fn record_binding_error(e: BindingError) -> i32 {
    let code = TstError::from_kind(e.kind);
    set_last_error(code, &e.detail);
    code as i32
}

/// Record a shell error: the frozen code of its kind in the binding table
/// (`BindingError::from`, the projection Python and the JVM use) and the
/// shell error's own message. Used by every transport-bearing C ABI entry
/// point's error path. Returns the code.
#[cfg(feature = "std")]
pub(crate) fn record_shell_error<E>(e: E) -> i32
where
    E: core::fmt::Display,
    BindingError: From<E>,
{
    let detail = e.to_string();
    let kind = BindingError::from(e).kind;
    record_binding_error(BindingError::new(kind, detail))
}

/// Open-path shape: the callers used to write
/// `set_last_error(code, &format!("tcp connect: {e}"))` — same message,
/// one path.
#[cfg(feature = "std")]
#[allow(dead_code)] // transport-feature-gated callers; unused in minimal builds
pub(crate) fn record_with_context(e: impl Into<BindingError>, ctx: &str) -> i32 {
    let e = e.into();
    record_binding_error(BindingError::new(
        e.kind,
        alloc::format!("{ctx}: {}", e.detail),
    ))
}

/// Standalone-muxer path (`tst_muxer_*`, `tst_mux_config_*`): the
/// per-variant routing lives in `tst_pipeline::binding::kind::kind_of_mux`
/// (`InvalidNal` -2, `KlvTooLarge` -5, `InvalidAv1Obu` -44, `MispTime`
/// -45 keep their precise codes; everything else folds through
/// `MuxError::kind()`). `Display` still carries the spec-rich diagnostic.
/// Returns the code it stored, ready to hand back from the C entry point.
pub(crate) fn record_mux_error(e: &MuxError) -> i32 {
    let code = TstError::from_kind(tst_pipeline::binding::kind::kind_of_mux(e));
    set_last_error(code, &e.to_string());
    code as i32
}

/// Map a [`DemuxError`] to a code + message and record it to the per-thread
/// last-error slot (the standalone offline demuxer path, `tst_demuxer_feed`).
///
/// The per-variant routing lives in `tst_pipeline::binding::kind::kind_of_demux`
/// (1:1 over the five variants); the transport-coupled
/// `tst_demux_receiver_*` surface reaches the same table through
/// `record_shell_error`.
pub(crate) fn record_demux_error(e: &DemuxError) -> i32 {
    record_binding_error(BindingError::new(
        tst_pipeline::binding::kind::kind_of_demux(e),
        e.to_string(),
    ))
}

/// Helper for entry points that catch panics or Mutex poison.
#[allow(dead_code)] // transport-feature-gated callers; unused in minimal builds
pub(crate) fn record_internal(detail: &str) {
    set_last_error(
        TstError::Internal,
        &alloc::format!("internal error: {detail}"),
    );
}

/// Helper for the `catch_unwind` arm of `CHandle::with_inner_*`. Records
/// a `PanicCaught` last-error with a useful detail message extracted
/// from the panic payload.
pub(crate) fn record_panic_caught(detail: &str) {
    set_last_error(
        TstError::PanicCaught,
        &alloc::format!("panic caught at FFI boundary: {detail}"),
    );
}

/// Record an end-of-stream condition. Used by receivers when the transport
/// reports a graceful peer close and the call was not caller-initiated.
#[allow(dead_code)] // transport-feature-gated callers; unused in minimal builds
pub(crate) fn record_eos() {
    set_last_error(TstError::EndOfStream, "end of stream (peer disconnected)");
}

/// A receive entry point observed the stream end (`Ok(None)`, `Closed`,
/// `EndOfStream`): a caller-initiated cancel/close is `TST_E_CLOSED`,
/// a peer close is `TST_E_END_OF_STREAM`. `cancelled` comes from
/// `CHandle::is_cancelled()` — the binding-shared flag, no per-handle copy.
#[cfg(feature = "std")]
#[allow(dead_code)] // transport-feature-gated callers; unused in minimal builds
pub(crate) fn record_recv_closed(cancelled: bool) -> i32 {
    if cancelled {
        set_last_error(
            TstError::Closed,
            "receiver was cancelled or closed by caller",
        );
        TstError::Closed as i32
    } else {
        record_eos();
        TstError::EndOfStream as i32
    }
}

/// Receive-side error projection shared by every `_recv_*` / `_next_event`.
///
/// `broken_is_eos` is `true` only for plain SRT shells. libsrt reports a
/// peer close and an abort as the same `SRT_ECONNLOST`, so `tst-srt` maps
/// both to `Broken` and, at the C boundary of a handle nobody cancelled, that
/// is read as end of stream. No other transport has that ambiguity (a clean
/// FIN arrives as `Broken { cause: CleanEof }`, which the kind table projects
/// to `EndOfStream`), so they pass `false` and any other `Broken` is a hard
/// `TST_E_TRANSPORT`. Managed shells also pass `false`: their decorator
/// already retried on `Broken`.
///
/// A cancelled plain-SRT operation arrives as `ExplicitClose` → kind
/// `Closed` and takes the first arm (-7) — unconditionally, not via the
/// latch: `SrtTransport` reads its cancel latch after the libsrt failure and
/// reports the cancel rather than the broken connection `srt_close` provoked.
#[cfg(feature = "std")]
#[allow(dead_code)] // transport-feature-gated callers; unused in minimal builds
pub(crate) fn record_recv_error<E>(e: E, cancelled: bool, broken_is_eos: bool) -> i32
where
    E: core::fmt::Display,
    BindingError: From<E>,
{
    use tst_pipeline::binding::BindingErrorKind as K;
    let detail = e.to_string();
    let kind = BindingError::from(e).kind;
    match kind {
        // A typed caller-side close (`ExplicitClose` → `Closed`) is -7
        // whether or not the C-side latch saw the cancel: the inner or
        // factory transport can report it on its own at process exit.
        // On the receive direction a peer EOS is
        // `EndOfStream`, never `Closed`, so this arm is never a disconnect.
        K::Closed => {
            set_last_error(
                TstError::Closed,
                "receiver was cancelled or closed by caller",
            );
            TstError::Closed as i32
        }
        // The ambiguous end of stream still consults the latch so a caller
        // close and a peer EOS can be told apart.
        K::EndOfStream => record_recv_closed(cancelled),
        // A cancel can land between the transport's failure and its own
        // latch read, so the failure surfaces as `Broken` although the
        // caller cancelled. With the C-side latch set it is the caller's
        // close, never a transport failure.
        K::Broken if cancelled => {
            set_last_error(
                TstError::Closed,
                "receiver was cancelled or closed by caller",
            );
            TstError::Closed as i32
        }
        K::Broken if broken_is_eos => {
            record_eos();
            TstError::EndOfStream as i32
        }
        _ => record_binding_error(BindingError::new(kind, detail)),
    }
}

/// Record `NotAvailable` (-13) with a per-call message and return the
/// negative code. Use this from C ABI entry points that hit a transient
/// "unavailable" condition (typically `socket_stats() -> None` mid-reconnect
/// or after close).
///
/// Returning `TstError::NotAvailable as i32` directly would leave a stale
/// last-error state visible to `tst_get_last_error()`.
pub(crate) fn record_not_available(msg: &str) -> i32 {
    set_last_error(TstError::NotAvailable, msg);
    TstError::NotAvailable as i32
}

/// Record `NotFound` (-14) with a per-call message and return the negative
/// code. Use this from C ABI per-PID / per-key accessors when the requested
/// key has never been observed on this handle.
///
/// Replaces the direct `TstError::NotFound as i32` pattern that leaves
/// stale last-error state visible to `tst_get_last_error()`.
#[allow(dead_code)] // transport-feature-gated callers; unused in minimal builds
pub(crate) fn record_not_found(msg: &str) -> i32 {
    set_last_error(TstError::NotFound, msg);
    TstError::NotFound as i32
}

/// Record `WrongType` (-47) with a per-call message and return the
/// negative code. Use this from C ABI accessors that refuse a lossy
/// cast between the caller's requested native type and the mapped
/// field's actual Rust type (see [`TstError::WrongType`]).
pub(crate) fn record_wrong_type(msg: &str) -> i32 {
    set_last_error(TstError::WrongType, msg);
    TstError::WrongType as i32
}

/// Map a [`KlvDecodeError`] to its code + message and record it to the
/// per-thread last-error slot. Every mapped variant projects to
/// `TST_E_KLV_DECODE` (-48) — `tst_st0601_decode` is a single
/// structural-parse entry point with no per-variant C-side branching — but
/// the six kinds the table distinguishes are what Python and the JVM
/// raise, so the routing lives in `tst_pipeline::binding::kind::kind_of_klv_decode`
/// rather than here. The `Display` impl still carries the spec-rich
/// diagnostic (offset, expected/found bytes, ...) into the message.
pub(crate) fn record_klv_decode_error(e: &KlvDecodeError) -> i32 {
    record_binding_error(BindingError::new(
        tst_pipeline::binding::kind::kind_of_klv_decode(e),
        e.to_string(),
    ))
}

/// Expose `record_shell_error` to integration tests that cannot access
/// `pub(crate)` items. Integration tests in `bindings/c/tests/` are
/// separate crates that can only reach `pub` items on the rlib.
///
/// These functions are NOT `extern "C"` and therefore do NOT appear in the
/// cbindgen-generated C header (`tstrans.h`). They are only reachable from
/// Rust tests that link the rlib. Named with a `test_` prefix so call sites
/// are self-documenting about their test-only status.
#[cfg(feature = "std")]
pub fn test_record_shell_error<E>(e: E) -> i32
where
    E: core::fmt::Display,
    BindingError: From<E>,
{
    record_shell_error(e)
}

/// Expose the offline muxer's projection to integration tests (not
/// `extern "C"`; not in the header).
#[cfg(feature = "std")]
pub fn test_record_mux_error(e: &MuxError) -> i32 {
    record_mux_error(e)
}

/// Expose the receive-side projection to integration tests.
#[cfg(feature = "std")]
pub fn test_record_recv_error<E>(e: E, cancelled: bool, broken_is_eos: bool) -> i32
where
    E: core::fmt::Display,
    BindingError: From<E>,
{
    record_recv_error(e, cancelled, broken_is_eos)
}

/// Read the thread-local last-error code for test assertions. Equivalent to
/// `tst_get_last_error()` but callable without `unsafe`. Not `extern "C"`;
/// does not appear in the C header.
pub fn test_last_error_code() -> i32 {
    with_last_error(|slot| slot.0).unwrap_or(TstError::Internal as i32)
}

/// Read the thread-local last-error message string for test assertions. Not
/// `extern "C"`; does not appear in the C header.
pub fn test_last_error_msg() -> alloc::string::String {
    with_last_error(|slot| slot.1.to_str().unwrap_or("<invalid utf8>").to_owned())
        .unwrap_or_default()
}

/// Clear the thread-local last-error for test isolation. Not `extern "C"`;
/// does not appear in the C header.
pub fn test_clear_last_error() {
    with_last_error(|slot| *slot = (0, CString::new("").unwrap()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};
    use tst_pipeline::TransportError;

    /// A typed caller-side close on the receive path
    /// is -7 even when the C-side cancel latch never saw a cancel — the
    /// inner or factory transport reports `ExplicitClose` on its own at
    /// process exit. Only the ambiguous end-of-stream consults the latch.
    #[cfg(feature = "std")]
    #[test]
    fn explicit_close_is_closed_even_without_an_outer_cancel_latch() {
        let closed = || tst_pipeline::ReceiverError::from(TransportError::ExplicitClose);
        assert_eq!(
            record_recv_error(closed(), false, false),
            TstError::Closed as i32
        );
        assert_eq!(
            record_recv_error(closed(), false, true),
            TstError::Closed as i32
        );
        let eos = || tst_pipeline::ReceiverError::from(TransportError::Closed);
        assert_eq!(
            record_recv_error(eos(), false, false),
            TstError::EndOfStream as i32
        );
        assert_eq!(
            record_recv_error(eos(), true, false),
            TstError::Closed as i32
        );
    }

    /// A cancel landing between the transport's failure and its own latch
    /// read reaches here as `Broken` with the C-side latch set: the caller
    /// cancelled, so it is -7, not a transport failure.
    #[cfg(feature = "std")]
    #[test]
    fn record_recv_error_maps_broken_with_the_latch_set_to_closed() {
        use tst_pipeline::BrokenCause;
        let broken = tst_pipeline::ReceiverError::from(TransportError::Broken {
            msg: "x".into(),
            errno_code: None,
            cause: BrokenCause::Unspecified,
        });
        assert_eq!(
            record_recv_error(broken, true, false),
            TstError::Closed as i32
        );
        assert_eq!(unsafe { tst_get_last_error() }, TstError::Closed as i32);
    }

    /// With the fold off a `Broken` is a transport failure that keeps the
    /// transport's own message.
    #[cfg(feature = "std")]
    #[test]
    fn broken_is_transport_when_the_fold_is_off() {
        use tst_pipeline::BrokenCause;
        let e = tst_pipeline::ReceiverError::from(TransportError::Broken {
            msg: "reset".into(),
            errno_code: None,
            cause: BrokenCause::Unspecified,
        });
        assert_eq!(
            record_recv_error(e, false, false),
            TstError::Transport as i32
        );
        assert!(
            test_last_error_msg().contains("reset"),
            "{}",
            test_last_error_msg()
        );
    }

    #[test]
    fn set_then_get_roundtrips() {
        set_last_error(TstError::InvalidConfig, "bad pid");
        assert_eq!(
            unsafe { tst_get_last_error() },
            TstError::InvalidConfig as i32
        );
        let s_ptr = unsafe { tst_get_last_error_str() };
        let s = unsafe { core::ffi::CStr::from_ptr(s_ptr) };
        assert_eq!(s.to_str().unwrap(), "bad pid");
    }

    #[test]
    fn default_is_success_with_empty_string() {
        clear_last_error_for_test();
        assert_eq!(unsafe { tst_get_last_error() }, 0);
        let s_ptr = unsafe { tst_get_last_error_str() };
        let s = unsafe { core::ffi::CStr::from_ptr(s_ptr) };
        assert_eq!(s.to_str().unwrap(), "");
    }

    #[test]
    fn tst_clear_last_error_resets_to_success_state() {
        // Defensive baseline: ensure we start from success state regardless
        // of any test ordering. set_last_error in Step 1 then primes the
        // specific non-success state we're testing the clear of.
        clear_last_error_for_test();

        // Step 1: prime the thread-local with a non-success error.
        set_last_error(TstError::InvalidConfig, "stale failure");
        assert_eq!(
            unsafe { tst_get_last_error() },
            TstError::InvalidConfig as i32,
            "precondition: error should be set before clear"
        );
        let s_ptr = unsafe { tst_get_last_error_str() };
        let s = unsafe { core::ffi::CStr::from_ptr(s_ptr) };
        assert_eq!(
            s.to_str().unwrap(),
            "stale failure",
            "precondition: message should be 'stale failure' before clear"
        );

        // Step 2: call the new public C entry under test.
        unsafe { tst_clear_last_error() };

        // Step 3: assert both code and message are reset.
        assert_eq!(
            unsafe { tst_get_last_error() },
            0,
            "after tst_clear_last_error(), code should be TST_E_SUCCESS (0)"
        );
        let s_ptr = unsafe { tst_get_last_error_str() };
        let s = unsafe { core::ffi::CStr::from_ptr(s_ptr) };
        assert_eq!(
            s.to_str().unwrap(),
            "",
            "after tst_clear_last_error(), message should be empty"
        );
    }

    #[test]
    fn tst_clear_last_error_idempotent_when_already_clear() {
        // Reset baseline, then clear twice — must remain in success state.
        clear_last_error_for_test();
        assert_eq!(
            unsafe { tst_get_last_error() },
            0,
            "baseline: expected TST_E_SUCCESS (0) after clear_last_error_for_test()"
        );

        unsafe { tst_clear_last_error() };
        assert_eq!(unsafe { tst_get_last_error() }, 0);
        unsafe { tst_clear_last_error() };
        assert_eq!(unsafe { tst_get_last_error() }, 0);
    }

    #[test]
    fn ambiguous_target_message_points_to_to_siblings() {
        let e = MuxError::AmbiguousTarget {
            kind: MuxStreamKind::Video,
            count: 2,
        };
        record_mux_error(&e);
        let s_ptr = unsafe { tst_get_last_error_str() };
        let msg = unsafe { core::ffi::CStr::from_ptr(s_ptr) }
            .to_str()
            .unwrap();
        // The message is the MuxError Display impl output which says
        // "call push_video_to(handle, ...) instead" — the key is that
        // it points to a disambiguation API, not the deferred path.
        assert!(msg.contains("push_video_to"), "got: {msg}");
        assert!(!msg.contains("deferred"), "got: {msg}");
    }

    #[test]
    fn end_of_stream_code_is_negative_twelve() {
        assert_eq!(TstError::EndOfStream as i32, -12);
    }

    #[test]
    fn not_available_code_is_negative_thirteen() {
        assert_eq!(TstError::NotAvailable as i32, -13);
    }

    #[test]
    fn end_of_stream_records_distinct_from_closed() {
        clear_last_error_for_test();
        super::record_eos();
        assert_eq!(
            unsafe { tst_get_last_error() },
            TstError::EndOfStream as i32
        );
        let s_ptr = unsafe { tst_get_last_error_str() };
        let s = unsafe { core::ffi::CStr::from_ptr(s_ptr) };
        assert!(s.to_str().unwrap().contains("end of stream"));
    }

    #[test]
    fn every_known_mux_error_variant_maps_to_expected_code() {
        use tst_core::mpegts::mux::{MuxStreamKind, TeletextField};

        // (variant, expected TstError code). Cover every variant of MuxError.
        // Expected codes come from reading record_mux_error's explicit match
        // arms above.
        let cases: Vec<(MuxError, TstError)> = vec![
            (MuxError::InvalidConfig("test"), TstError::InvalidConfig),
            (
                MuxError::ConfigInvalid {
                    reason: "test".into(),
                },
                TstError::InvalidConfig,
            ),
            (MuxError::InvalidNal, TstError::InvalidNal),
            (MuxError::InvalidAv1Obu, TstError::InvalidAv1Obu),
            (
                MuxError::MispTime(
                    tst_core::codec::misp_time::MispTimeError::UnsupportedCodec {
                        codec: tst_core::mpegts::mux::VideoCodec::Av1,
                    },
                ),
                TstError::MispTime,
            ),
            (
                MuxError::BufferFull {
                    capacity_packets: 1,
                },
                TstError::BufferFull,
            ),
            (
                MuxError::KlvTooLarge { size: 100, max: 50 },
                TstError::KlvTooLarge,
            ),
            (
                MuxError::InvalidStreamHandle {
                    kind: MuxStreamKind::Video,
                    index: 0,
                },
                TstError::InvalidUsage,
            ),
            (
                MuxError::AmbiguousTarget {
                    kind: MuxStreamKind::Video,
                    count: 2,
                },
                TstError::InvalidUsage,
            ),
            (MuxError::NoKlvStreamsConfigured, TstError::InvalidUsage),
            (MuxError::NoAudioStreamsConfigured, TstError::InvalidUsage),
            (
                MuxError::NoSubtitleStreamsConfigured,
                TstError::InvalidUsage,
            ),
            (
                MuxError::TooManyVideoStreams { count: 17, cap: 16 },
                TstError::InvalidConfig,
            ),
            (
                MuxError::TooManyKlvStreams { count: 17, cap: 16 },
                TstError::InvalidConfig,
            ),
            (
                MuxError::TooManyAudioStreams { count: 17, cap: 16 },
                TstError::InvalidConfig,
            ),
            (
                MuxError::PmtTooLarge {
                    used_bytes: 200,
                    max_bytes: 183,
                },
                TstError::InvalidConfig,
            ),
            (
                MuxError::MalformedDescriptor {
                    stream_index: 0,
                    descriptor_index: 0,
                    reason: "test",
                },
                TstError::InvalidConfig,
            ),
            (
                MuxError::TooManyPrograms { count: 17, cap: 16 },
                TstError::InvalidConfig,
            ),
            (
                MuxError::EmptyProgram { program_number: 1 },
                TstError::InvalidConfig,
            ),
            (
                MuxError::DuplicateProgramNumber { program_number: 1 },
                TstError::InvalidConfig,
            ),
            (
                MuxError::DuplicatePmtPid {
                    pid: 0x100,
                    programs: [1, 2],
                },
                TstError::InvalidConfig,
            ),
            (
                MuxError::DuplicatePidAcrossPrograms {
                    pid: 0x100,
                    programs: [1, 2],
                },
                TstError::InvalidConfig,
            ),
            (
                MuxError::ProgramNotFound { program_number: 1 },
                TstError::InvalidUsage,
            ),
            (
                MuxError::PmtPidConflictsWithStream {
                    pmt_pid: 0x100,
                    program_number: 1,
                },
                TstError::InvalidConfig,
            ),
            (
                MuxError::AudioTooLarge { size: 100, max: 50 },
                TstError::InvalidTs,
            ),
            (
                MuxError::TooManySubtitleStreams { count: 17, cap: 16 },
                TstError::InvalidConfig,
            ),
            (
                MuxError::SubtitleTooLarge { size: 100, max: 50 },
                TstError::InvalidTs,
            ),
            (
                MuxError::SubtitlePidUsedAsPcrPid { pid: 0x100 },
                TstError::InvalidConfig,
            ),
            (
                MuxError::KlvPidUsedAsPcrPid { pid: 0x100 },
                TstError::InvalidConfig,
            ),
            (
                MuxError::InvalidLanguageCode {
                    code: [b'X', b'X', b'X'],
                },
                TstError::InvalidConfig,
            ),
            (
                MuxError::InvalidTeletextField {
                    field: TeletextField::MagazineNumber,
                    value: 99,
                    max: 7,
                },
                TstError::InvalidConfig,
            ),
            (
                MuxError::UnassignedSubtitleType {
                    descriptor_tag: 0x56,
                    value: 0x00,
                },
                TstError::InvalidConfig,
            ),
            (
                MuxError::NoPcrEligibleStream { program_number: 1 },
                TstError::InvalidConfig,
            ),
            (
                MuxError::DescriptorIndexOutOfRange {
                    kind: MuxStreamKind::Video,
                    index: 5,
                    program_number: 1,
                },
                TstError::InvalidUsage,
            ),
            (
                MuxError::AbsIndexOutOfRange {
                    abs_idx: 99,
                    len: 3,
                    program_number: 1,
                },
                TstError::InvalidUsage,
            ),
            (MuxError::NoDataStreamsConfigured, TstError::InvalidUsage),
            (
                MuxError::UndeclaredMetadataService {
                    pid: 0x0101,
                    service_id: 3,
                },
                TstError::InvalidUsage,
            ),
            (
                MuxError::TooManyDataStreams { count: 17, cap: 16 },
                TstError::InvalidConfig,
            ),
            (
                MuxError::DataTooLarge { size: 100, max: 50 },
                TstError::InvalidTs,
            ),
            (
                MuxError::DataPidUsedAsPcrPid { pid: 0x100 },
                TstError::InvalidConfig,
            ),
        ];

        for (case, expected) in cases {
            clear_last_error_for_test();
            record_mux_error(&case);
            let code = unsafe { tst_get_last_error() };
            assert_eq!(
                code, expected as i32,
                "MuxError variant mapped to wrong code: {case:?} -> got {code}, expected {}",
                expected as i32
            );
        }
    }

    /// The projection is total over `BindingErrorKind`: every kind's
    /// `c_projection()` (the fold table, always in -48..=-1) names a real
    /// `TstError` variant, a C-frozen kind projects to its own discriminant,
    /// and `from_kind` never falls back to `Internal` for a table entry.
    #[test]
    fn from_kind_is_total_over_the_kind_table() {
        use tst_pipeline::binding::BindingErrorKind;
        assert_eq!(
            BindingErrorKind::ALL.len(),
            101,
            "the binding error-kind table has 101 variants"
        );
        for k in BindingErrorKind::ALL {
            let v = TstError::from_c_code(k.c_projection()).unwrap_or_else(|| {
                panic!(
                    "kind {} projects to {}, which is not a TstError",
                    k.name(),
                    k.c_projection()
                )
            });
            assert_eq!(TstError::from_kind(*k), v);
        }
    }

    #[test]
    fn from_c_code_round_trips_every_tst_error_variant() {
        for code in -48..=0 {
            let v = TstError::from_c_code(code).unwrap_or_else(|| panic!("no TstError for {code}"));
            assert_eq!(v as i32, code);
        }
        assert!(TstError::from_c_code(-49).is_none());
        assert!(TstError::from_c_code(1).is_none());
    }

    /// One path, one answer: `TransportError::Backpressure` projects to -4;
    /// a second (raw) projection path would let it surface as -8.
    #[test]
    fn backpressure_projects_to_buffer_full_on_the_one_path() {
        use tst_pipeline::binding::BindingError;
        clear_last_error_for_test();
        let e = BindingError::from(TransportError::Backpressure {
            msg: "x".into(),
            errno_code: None,
        });
        assert_eq!(record_binding_error(e), TstError::BufferFull as i32);
        assert_eq!(test_last_error_code(), TstError::BufferFull as i32);
        clear_last_error_for_test();
        let e = BindingError::from(TransportError::ExplicitClose);
        assert_eq!(record_binding_error(e), TstError::Closed as i32);
        assert_eq!(test_last_error_msg(), "cancelled from another thread");
    }

    #[test]
    fn record_not_available_sets_last_error_code() {
        test_clear_last_error();
        let rc = record_not_available("socket stats unavailable (reconnecting)");
        assert_eq!(rc, TstError::NotAvailable as i32);
        assert_eq!(test_last_error_code(), TstError::NotAvailable as i32);
    }

    #[test]
    fn record_not_available_overwrites_prior_error() {
        test_clear_last_error();
        // Seed a stale unrelated error (simulating a prior failing call).
        set_last_error(TstError::InvalidConfig, "stale config error");
        assert_eq!(test_last_error_code(), TstError::InvalidConfig as i32);

        // record_not_available must overwrite both code AND message.
        let _ = record_not_available("socket stats unavailable");
        assert_eq!(test_last_error_code(), TstError::NotAvailable as i32);
        assert!(
            test_last_error_msg().contains("socket stats unavailable"),
            "last-error message did not overwrite; got: {:?}",
            test_last_error_msg()
        );
    }

    #[test]
    fn record_not_found_sets_last_error_code() {
        test_clear_last_error();
        let rc = record_not_found("pid 0x100 not observed on this handle");
        assert_eq!(rc, TstError::NotFound as i32);
        assert_eq!(test_last_error_code(), TstError::NotFound as i32);
    }

    #[test]
    fn record_not_found_overwrites_prior_error() {
        test_clear_last_error();
        set_last_error(TstError::InvalidUsage, "stale usage error");
        assert_eq!(test_last_error_code(), TstError::InvalidUsage as i32);

        let _ = record_not_found("pid not observed");
        assert_eq!(test_last_error_code(), TstError::NotFound as i32);
        assert!(
            test_last_error_msg().contains("pid not observed"),
            "last-error message did not overwrite; got: {:?}",
            test_last_error_msg()
        );
    }

    /// A host thread whose TLS destructor runs after ours calls into tst-c: the
    /// record must be dropped, not panic outside ffi_catch (which aborts).
    #[cfg(all(feature = "std", target_os = "linux"))]
    #[test]
    fn last_error_after_tls_teardown_is_best_effort() {
        struct LateCaller;
        impl Drop for LateCaller {
            fn drop(&mut self) {
                let rc: i32 = crate::panic::ffi_catch(-10, || panic!("late"));
                assert_eq!(rc, -10);
                assert_eq!(unsafe { tst_get_last_error() }, TstError::Internal as i32);
            }
        }
        thread_local!(static LATE: LateCaller = const { LateCaller });
        std::thread::spawn(|| {
            LATE.with(|_| {}); // registered first → destroyed after LAST_ERROR
            set_last_error(TstError::Closed, "x");
        })
        .join()
        .expect("thread exited cleanly");
    }
}
