//! `CHandle<T, S>` — every C-side opaque handle that owns a value, over
//! `tst_pipeline::binding::Owned` (the one handle state machine shared with
//! the Python and JVM bindings): the slot, the lock-free cancel handle, the
//! construction-time snapshot `S`, and one panic policy (a mutator panic
//! drops the value, a reader panic keeps it).
//!
//! The offline handles (`TstMuxer`, `TstDemuxer`, `TstSt0601`) use
//! `CHandle::offline` and build without `std`. Under `no_std` the slot
//! lock is a spin lock — no priority inheritance, no interrupt masking —
//! and a panic aborts, so each C handle must be driven from a single task
//! (one-handle-per-task), the contract `tst-pipeline` documents for its
//! shells. Sharing one handle across preemptive tasks can livelock a
//! higher-priority task against a preempted lock holder.

use alloc::sync::Arc;

use tst_core::cancel::FlagCancel;
use tst_core::transport::TransportCancel;
#[cfg(feature = "std")]
use tst_core::transport::{EndReason, EndReasonHandle};
use tst_pipeline::binding::view::BlockingReason;
use tst_pipeline::binding::{BindingError, Close, Owned};

use crate::error::record_binding_error;

/// Newtype over [`Owned`] that projects the handle state machine onto
/// the C `int` + last-error contract. The `with_inner_*` names are the call
/// shape the `extern-c-ffi-catch-coverage.sh` rail looks for.
pub(crate) struct CHandle<T, S = ()>(Owned<T, S>);

impl<T, S> CHandle<T, S> {
    #[allow(dead_code)] // consumed by every `_open`
    pub(crate) fn new(inner: T, cancel: Arc<dyn TransportCancel>, snapshot: S) -> Self {
        Self(Owned::new(inner, cancel, snapshot))
    }

    /// Receivers only: attach the end-reason cell read by `_end_reason`.
    #[cfg(feature = "std")]
    #[allow(dead_code)] // consumed by the receiver families
    pub(crate) fn with_end_reason(self, h: EndReasonHandle) -> Self {
        Self(self.0.with_end_reason(h))
    }

    /// Run `f` against `&mut T`. Closed / poisoned / panicked handles are
    /// recorded through the ONE error path (`record_binding_error`):
    /// `Closed` → TST_E_CLOSED, `Poisoned` → TST_E_INTERNAL,
    /// `Panicked` → TST_E_PANIC_CAUGHT. A caught panic in a MUTATOR drops
    /// the inner (later calls are `Closed`); [`Self::with_inner_ref`] keeps it.
    #[allow(dead_code)] // consumed by the data-path entry points
    pub(crate) fn with_inner_mut(&self, f: impl FnOnce(&mut T) -> i32) -> i32 {
        match self.0.with_mut(f) {
            Ok(rc) => rc,
            Err(state) => record_binding_error(BindingError::from(state)),
        }
    }

    /// Reader twin of [`Self::with_inner_mut`] (recovers a poisoned lock,
    /// and a caught panic leaves the inner in place).
    #[allow(dead_code)] // consumed by the stats/is_alive getters
    pub(crate) fn with_inner_ref(&self, f: impl FnOnce(&T) -> i32) -> i32 {
        // Every C reader is a stats / `is_alive` getter: no answer without the slot.
        match self
            .0
            .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, f)
        {
            Ok(rc) => rc,
            Err(state) => record_binding_error(BindingError::from(state)),
        }
    }

    /// [`Self::with_inner_mut`] for a data-plane entry (receive, send,
    /// flush, finish): after `_cancel` it returns `TST_E_CLOSED` without
    /// running `f`, even when the shell still buffers packets or bytes
    /// (`Owned::with_mut_unless_cancelled`).
    #[allow(dead_code)] // consumed by the data-path entry points
    pub(crate) fn with_inner_mut_unless_cancelled(&self, f: impl FnOnce(&mut T) -> i32) -> i32 {
        match self.0.with_mut_unless_cancelled(f) {
            Ok(rc) => rc,
            Err(state) => record_binding_error(BindingError::from(state)),
        }
    }

    /// Reader twin of [`Self::with_inner_mut_unless_cancelled`], for the
    /// muxing shells' `&self` sends and `_finish`. Those wait behind a send
    /// in flight, which is the call's own blocking, not a getter's.
    #[allow(dead_code)] // consumed by the mux-sender push and finish entry points
    pub(crate) fn with_inner_ref_unless_cancelled(&self, f: impl FnOnce(&T) -> i32) -> i32 {
        match self
            .0
            .with_ref_blocking_unless_cancelled(BlockingReason::IsItselfBlocking, f)
        {
            Ok(rc) => rc,
            Err(state) => record_binding_error(BindingError::from(state)),
        }
    }

    /// Run `f` against `&T` WITHOUT touching the last-error channel on
    /// any path: a closed handle or a caught panic returns `default`. For
    /// side-channel queries documented never to clobber a caller's
    /// pending last-error (`tst_st0601_state`). A caught panic keeps the
    /// value, as every reader does.
    pub(crate) fn with_inner_ref_silent<R>(&self, default: R, f: impl FnOnce(&T) -> R) -> R {
        // A side-channel getter: no answer without the slot.
        self.0
            .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, f)
            .unwrap_or(default)
    }

    /// Move the value out under the slot lock (`finish`-style consuming
    /// entry points). `None` once taken or released, so a second consuming
    /// call (or a data-path call after it) reports a closed handle instead
    /// of touching freed state.
    #[allow(dead_code)] // consumed by the HLS publisher handles
    pub(crate) fn take(&self) -> Option<T> {
        self.0.take()
    }

    /// Lock-free: never touches the slot a parked call holds, so the
    /// cancel always reaches the call it must stop.
    #[allow(dead_code)] // consumed by the `_cancel` entry points
    pub(crate) fn cancel(&self) {
        self.0.cancel();
    }

    #[allow(dead_code)] // consumed by the recv-side CLOSED relabellers
    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    /// Construction-constant state (side-channel handles, addresses).
    /// Getters that are constant after `_open` read HERE, never the slot
    /// (`scripts/check/c/snapshot-getters.sh`).
    #[allow(dead_code)] // consumed by the snapshot-bearing families
    pub(crate) fn snapshot(&self) -> &S {
        self.0.snapshot()
    }

    /// The construction-time snapshot while the handle is open, `None`
    /// once it is closed. Never takes the slot, so it answers while a
    /// parked call holds it.
    #[allow(dead_code)] // consumed by the snapshot getters that also report closed
    pub(crate) fn open_snapshot(&self) -> Option<&S> {
        self.0.open_snapshot()
    }

    #[cfg(feature = "std")]
    #[allow(dead_code)] // consumed by the `_end_reason` getters
    pub(crate) fn end_reason(&self) -> Option<EndReason> {
        self.0.end_reason()
    }
}

impl<T: Close, S> CHandle<T, S> {
    /// Cancel-first close. `_close` returns `void`, so a close failure
    /// is recorded to last-error and otherwise swallowed; a second
    /// close is `Ok(())` in `Owned`. `From<CloseFailure<E>>` is the
    /// shared rendering (`Inner` → INTERNAL, `Panicked` → PANIC_CAUGHT).
    #[allow(dead_code)] // consumed by the `_close` entry points
    pub(crate) fn close(&self) {
        if let Err(f) = self.0.close() {
            record_binding_error(BindingError::from(f));
        }
    }
}

impl<T> CHandle<T, ()> {
    /// An offline handle (muxer, demuxer, ST 0601 state): nothing to cancel,
    /// so the cancel handle is a plain latch.
    pub(crate) fn offline(inner: T) -> Self {
        Self::new(inner, Arc::new(FlagCancel::new()), ())
    }

    /// Release the value by dropping it. The offline types have no `Close`
    /// impl (dropping them is their whole teardown), so the `_free` paths
    /// cannot use [`Self::close`]. Idempotent.
    pub(crate) fn release(&self) {
        drop(self.0.take());
    }
}

/// The shells' `cancel_handle()` returns an `Option`; every C open path
/// resolves it through the bindings' shared resolver (`None` → a plain
/// `FlagCancel` latch that records the request and wakes nothing).
#[allow(unused_imports)] // consumed by the per-feature `_open` paths
pub(crate) use tst_pipeline::binding::opened::cancel_or_latch;

// ---------------------------------------------------------------------------
// RTSP client builder opaque handle (rtp feature)
// ---------------------------------------------------------------------------

/// Configuration accumulator for the RTSP client.
///
/// Allocated by `tst_rtsp_client_builder_new` and consumed (or freed) by
/// `tst_rtsp_client_builder_connect` / `tst_rtsp_client_builder_free`.
///
/// Fields are stored independently rather than wrapping `RtspClientBuilder`
/// directly because `RtspClientBuilder` uses consuming `mut self -> Self`
/// chain setters, making in-place C mutation cumbersome.  The connect path
/// constructs the final `RtspClientBuilder` from these fields.
// `#[allow(dead_code)]`: fields are read by the RTSP connect path which is
// gated behind the `rtp` feature; they appear unused in minimal builds.
#[cfg(feature = "rtp")]
#[allow(dead_code)]
pub struct TstRtspClientBuilder {
    /// Parsed `rtsp://` or `rtsps://` URL.  Transport preference is
    /// embedded via `url.transport_preference`; `transport_pref` below
    /// overrides it if the caller explicitly called `_transport_pref`.
    pub(crate) url: tst_rtp::url::RtspUrl,
    /// Override for `url.transport_preference` set via
    /// `tst_rtsp_client_builder_transport_pref`.  `None` means use the
    /// preference already encoded in the URL (default: `PreferUdp`).
    pub(crate) transport_pref: Option<tst_rtp::url::RtspTransportPref>,
    /// Credentials supplied via any `_auth_*` entry point.
    pub(crate) username: Option<String>,
    /// Held as a `SecretString` from the setter on: zeroed when the builder
    /// is freed, replaced or consumed by `connect`.
    pub(crate) password: Option<secrecy::SecretString>,
    /// When `true` (the default), `connect` starts the automatic keepalive
    /// pings.  Set to `false` by `tst_rtsp_client_builder_keepalive(b, false)`.
    pub(crate) auto_keepalive: bool,
    /// Raw PEM bytes for `rtsps://` connections.  Parsed into a
    /// `rustls::RootCertStore` at connect time.  `None` → system trust store.
    pub(crate) tls_root_cert_pem: Option<Vec<u8>>,
    /// Set via `tst_rtsp_client_builder_media_source`; default the SETUP
    /// reply's `source=`.
    pub(crate) media_source: tst_rtp::RtspMediaSource,
    /// Set via `tst_rtsp_client_builder_udp_port_range`; `None` lets the
    /// operating system pick the pair.
    pub(crate) udp_port_range: Option<(u16, u16)>,
    /// Set via `tst_rtsp_client_builder_connect_to`; `None` resolves the
    /// URL's host.
    pub(crate) connect_to: Option<Vec<std::net::IpAddr>>,
}

#[cfg(feature = "rtp")]
impl TstRtspClientBuilder {
    /// Construct from a parsed URL string.
    ///
    /// # Errors
    ///
    /// Returns `Err(String)` with a user-facing message if the URL cannot
    /// be parsed as an RTSP URL.
    pub(crate) fn from_url(url_str: &str) -> Result<Self, String> {
        let url = tst_rtp::url::RtspUrl::parse(url_str).map_err(|e| e.to_string())?;
        Ok(Self {
            url,
            transport_pref: None,
            username: None,
            password: None,
            auto_keepalive: true,
            tls_root_cert_pem: None,
            media_source: tst_rtp::RtspMediaSource::SetupReply,
            udp_port_range: None,
            connect_to: None,
        })
    }

    /// Leak the `Box` and return a raw pointer suitable for FFI.
    pub(crate) fn into_raw(b: Box<Self>) -> *mut Self {
        Box::into_raw(b)
    }

    /// Reconstruct the `Box` from a raw pointer.
    ///
    /// # Safety
    ///
    /// Caller must ensure `p` was returned by `into_raw` and has not
    /// yet been freed or consumed.
    pub(crate) unsafe fn from_raw(p: *mut Self) -> Box<Self> {
        // SAFETY: forwarded from caller.
        unsafe { Box::from_raw(p) }
    }
}

// ---------------------------------------------------------------------------
// RTSP server builder opaque handle (rtp feature)
// ---------------------------------------------------------------------------

/// Configuration accumulator for the RTSP server.
///
/// Allocated by `tst_rtsp_server_builder_new` and consumed (or freed) by
/// `tst_rtsp_server_builder_start` / `tst_rtsp_server_builder_free`.
///
/// Fields are stored independently rather than wrapping `RtspServerBuilder`
/// directly.  Even though `RtspServerBuilder` uses `&mut self -> &mut Self`
/// chain setters (which are in-place friendly), storing fields independently
/// keeps the opaque struct layout stable across future Rust API changes and
/// matches the `TstRtspClientBuilder` pattern.  The server-start path
/// constructs the final `RtspServerBuilder` from these fields.
// `#[allow(dead_code)]`: fields are read by the RTSP server-start path which
// is gated behind the `rtp` feature; they appear unused in minimal builds.
#[cfg(feature = "rtp")]
#[allow(dead_code)]
pub struct TstRtspServerBuilder {
    /// Parsed bind URL. Replaced by `tst_rtsp_server_builder_bind`.
    pub(crate) bind_url: tst_rtp::url::RtspUrl,
    /// Auth scheme — `None` means no auth required (default).
    pub(crate) auth_scheme: Option<crate::rtsp::server::builder::TstRtspServerAuthScheme>,
    /// Auth realm — set to `"tst-rtp"` by any `_auth_*` setter.
    pub(crate) auth_realm: String,
    /// Username supplied via any `_auth_*` entry point.
    pub(crate) auth_username: Option<String>,
    /// Held as a `SecretString` from the setter on: zeroed when the builder
    /// is freed, replaced or consumed by `start`.
    pub(crate) auth_password: Option<secrecy::SecretString>,
    /// Cap on concurrent client sessions. Floored to 1. Default: 64.
    pub(crate) max_sessions: u32,
    /// Session timeout in seconds. Default: 60.
    pub(crate) session_timeout_secs: u32,
    /// Per-mount broadcast channel capacity (frame count). Floored to 1.
    /// Default: 256.
    pub(crate) fanout_capacity: u32,
    /// Graceful-shutdown drain window in milliseconds. Default: 100.
    pub(crate) graceful_shutdown_drain_ms: u32,
    /// Raw PEM bytes for the TLS certificate chain. Handed to the server in a
    /// `tls` build; without it `build_server` refuses to start when this is
    /// `Some` (the server would otherwise come up PLAINTEXT with the certs
    /// ignored).
    pub(crate) tls_cert_pem: Option<Vec<u8>>,
    /// Raw PEM bytes for the TLS private key. Same contract as
    /// [`Self::tls_cert_pem`]: handed to the server in a `tls` build;
    /// refused at start otherwise. Held as a `SecretSlice` from the setter on:
    /// zeroed when the builder is freed or the key replaced.
    pub(crate) tls_key_pem: Option<secrecy::SecretSlice<u8>>,
    /// Whether an ANNOUNCE to an unregistered path creates a publish mount
    /// on demand. Default: false.
    pub(crate) accept_unregistered_publishers: bool,
    /// Server-wide default: a publish mount's receiver ends when a
    /// publisher that reached RECORD leaves. Default: false.
    pub(crate) end_publish_mount_on_publisher_exit: bool,
    /// Seconds without media that end a recording publisher; 0 = unset.
    pub(crate) publish_idle_timeout_secs: u32,
    /// How long an ended connection keeps undelivered bytes, in ms.
    pub(crate) undelivered_timeout_ms: u32,
    /// How long a peer may take nothing while a write waits, in ms.
    pub(crate) write_timeout_ms: u32,
    /// Receive buffer of a recording publisher's connection; 0 = the kernel's
    /// own sizing, or a fixed size where a buffer cannot go back to that.
    pub(crate) publisher_recv_buffer: u64,
    /// Send buffer of a playing reader's connection; 0 as above.
    pub(crate) reader_send_buffer: u64,
    /// Whether media may travel over UDP; `None` = the scheme decides (yes on
    /// `rtsp://`, no on `rtsps://`).
    pub(crate) allow_udp_media: Option<bool>,
    /// Whether a Digest answer without `qop` is accepted. Default: false.
    pub(crate) accept_digest_without_qop: bool,
    /// Cap on reader sessions; `None` = no cap besides `max_sessions`.
    pub(crate) max_readers: Option<u32>,
}

#[cfg(feature = "rtp")]
impl TstRtspServerBuilder {
    /// Construct from a parsed URL string.
    ///
    /// Runs `validate_for_server_bind` to reject DNS names — the OS bind
    /// requires an IP literal.
    ///
    /// # Errors
    ///
    /// Returns `Err(String)` with a user-facing message if the URL cannot
    /// be parsed or fails the server-bind validation.
    pub(crate) fn from_url(url_str: &str) -> Result<Self, String> {
        use tst_rtp::url::RtspUrl;
        let url = RtspUrl::parse(url_str).map_err(|e| e.to_string())?;
        url.validate_for_server_bind().map_err(|e| e.to_string())?;
        Ok(Self {
            bind_url: url,
            auth_scheme: None,
            auth_realm: String::new(),
            auth_username: None,
            auth_password: None,
            max_sessions: 64,
            session_timeout_secs: 60,
            fanout_capacity: 256,
            graceful_shutdown_drain_ms: 100,
            tls_cert_pem: None,
            tls_key_pem: None,
            accept_unregistered_publishers: false,
            end_publish_mount_on_publisher_exit: false,
            publish_idle_timeout_secs: 0,
            undelivered_timeout_ms: 10_000,
            write_timeout_ms: 30_000,
            publisher_recv_buffer: 0,
            reader_send_buffer: 0,
            allow_udp_media: None,
            accept_digest_without_qop: false,
            max_readers: None,
        })
    }

    /// Leak the `Box` and return a raw pointer suitable for FFI.
    pub(crate) fn into_raw(b: Box<Self>) -> *mut Self {
        Box::into_raw(b)
    }

    /// Reconstruct the `Box` from a raw pointer.
    ///
    /// # Safety
    ///
    /// Caller must ensure `p` was returned by `into_raw` and has not
    /// yet been freed or consumed.
    pub(crate) unsafe fn from_raw(p: *mut Self) -> Box<Self> {
        // SAFETY: forwarded from caller.
        unsafe { Box::from_raw(p) }
    }

    /// Construct a `tst_rtp::RtspServer` from this accumulator's fields.
    /// Called by `tst_rtsp_server_builder_start` after consuming the
    /// builder via `from_raw`.
    ///
    /// TLS cert + key PEM bytes: with the `tls` feature the PEM bytes are
    /// handed to the server; without it, stored bytes return
    /// `RtspServerError::Tls` rather than starting plaintext (see the guard
    /// below).
    pub(crate) fn build_server(
        self: Box<Self>,
    ) -> Result<tst_rtp::RtspServer, tst_rtp::RtspServerError> {
        use crate::rtsp::server::builder::TstRtspServerAuthScheme;
        use std::time::Duration;

        let mut b = tst_rtp::RtspServerBuilder::with_url(self.bind_url);

        if let (Some(scheme), Some(user), Some(secret)) =
            (self.auth_scheme, self.auth_username, self.auth_password)
        {
            let realm = if self.auth_realm.is_empty() {
                "tst-rtp"
            } else {
                &self.auth_realm
            };
            match scheme {
                TstRtspServerAuthScheme::Basic => {
                    b.auth_basic(realm, &user, secret);
                }
                TstRtspServerAuthScheme::DigestMd5 => {
                    b.auth_digest_md5(realm, &user, secret);
                }
                TstRtspServerAuthScheme::DigestSha256 => {
                    b.auth_digest_sha256(realm, &user, secret);
                }
            }
        }

        b.max_sessions(self.max_sessions.max(1) as usize);
        b.session_timeout(Duration::from_secs(self.session_timeout_secs as u64));
        b.fanout_capacity(self.fanout_capacity.max(1) as usize);
        b.graceful_shutdown_drain(Duration::from_millis(
            self.graceful_shutdown_drain_ms as u64,
        ));
        b.accept_unregistered_publishers(self.accept_unregistered_publishers);
        b.end_publish_mount_on_publisher_exit(self.end_publish_mount_on_publisher_exit);
        if self.publish_idle_timeout_secs > 0 {
            b.publish_idle_timeout(Duration::from_secs(self.publish_idle_timeout_secs as u64));
        }
        b.undelivered_timeout(Duration::from_millis(self.undelivered_timeout_ms as u64));
        b.write_timeout(Duration::from_millis(self.write_timeout_ms as u64));
        b.publisher_recv_buffer(self.publisher_recv_buffer);
        b.reader_send_buffer(self.reader_send_buffer);
        // Unset leaves the scheme's default in place.
        if let Some(yes) = self.allow_udp_media {
            b.allow_udp_media(yes);
        }
        b.accept_digest_without_qop(self.accept_digest_without_qop);
        if let Some(n) = self.max_readers {
            b.max_readers(n as usize);
        }

        // TLS bytes from tst_rtsp_server_builder_tls_cert_pem. With the `tls`
        // feature they are handed to the server, which loads them at start()
        // and refuses a plaintext rtsp:// bind that carries them. Without it
        // they cannot take effect: refuse rather than start PLAINTEXT while
        // the caller believes TLS is armed.
        #[cfg(feature = "tls")]
        if let (Some(cert), Some(key)) = (&self.tls_cert_pem, &self.tls_key_pem) {
            use secrecy::ExposeSecret;
            // The clone handed to the Rust builder is not zeroed; only the copy
            // this handle owns is.
            b.tls_cert_pem(cert.clone(), key.expose_secret().to_vec());
        }
        #[cfg(not(feature = "tls"))]
        if self.tls_cert_pem.is_some() || self.tls_key_pem.is_some() {
            return Err(tst_rtp::RtspServerError::Tls(
                "tst_rtsp_server_builder_tls_cert_pem was called, but this tst-c \
                 build has no `tls` feature — the server would start PLAINTEXT \
                 with the supplied certs ignored; rebuild with --features tls \
                 (TST_HAS_TLS) or drop the call"
                    .into(),
            ));
        }

        b.build()
    }
}

// ---------------------------------------------------------------------------
// Stream handle types (multi-stream `mpegts::mux` fan-out)
// ---------------------------------------------------------------------------

/// Opaque per-program ordinal for a video elementary stream. Obtained from
/// `tst_mux_config_add_video_stream` at config time and reused with the
/// `_video_to` push siblings on every muxer-owning C variant.
///
/// Handles are stable across the config→open boundary and across managed
/// reconnects. They encode `(program_index, within_program_index)` as a
/// packed `u32` (bits 4..=7 = program, bits 0..=3 = within). They are NOT
/// interchangeable between muxers.
pub type TstVideoStreamHandle = u32;

/// Opaque per-program ordinal for a KLV elementary stream. Same packed
/// encoding as [`TstVideoStreamHandle`].
pub type TstKlvStreamHandle = u32;

/// Opaque per-program ordinal for an audio elementary stream. Same packed
/// encoding as [`TstVideoStreamHandle`].
pub type TstAudioStreamHandle = u32;

/// Opaque per-program ordinal for a subtitle elementary stream. Same packed
/// encoding as [`TstVideoStreamHandle`].
pub type TstSubtitleStreamHandle = u32;

/// Opaque per-program ordinal for a private/application data elementary
/// stream. Same packed encoding as [`TstVideoStreamHandle`].
pub type TstDataStreamHandle = u32;

/// Sentinel returned by `tst_mux_config_add_*_stream` on failure.
/// On failure, the last-error is also populated; check
/// `tst_get_last_error()` for the negative `TST_E_*` code.
pub const TST_INVALID_STREAM_HANDLE: u32 = u32::MAX;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::TstError;

    #[test]
    fn with_inner_runs_when_live() {
        let h = CHandle::offline(7i32);
        let rc = h.with_inner_mut(|n| {
            *n += 1;
            0
        });
        assert_eq!(rc, 0);
        let final_value = h.with_inner_ref(|n| *n);
        assert_eq!(final_value, 8);
    }

    #[test]
    fn with_inner_after_close_returns_closed_code() {
        let h = CHandle::offline(7i32);
        h.release();
        let rc = h.with_inner_mut(|_| 0);
        assert_eq!(rc, TstError::Closed as i32);
    }

    #[test]
    fn close_is_idempotent() {
        let h = CHandle::offline(7i32);
        h.release();
        h.release();
    }

    #[cfg(feature = "std")] // exercises catch_unwind; no_std has no unwinding
    #[test]
    fn panic_in_inner_closure_is_caught() {
        use crate::error::clear_last_error_for_test;
        clear_last_error_for_test();
        let h = CHandle::offline(7i32);
        let rc = h.with_inner_mut(|_| panic!("test panic"));
        assert_eq!(rc, TstError::PanicCaught as i32);
        // After a caught panic, the inner is dropped: subsequent calls
        // see a closed handle.
        let rc2 = h.with_inner_mut(|_| 0);
        assert_eq!(rc2, TstError::Closed as i32);
    }

    #[cfg(feature = "std")] // exercises catch_unwind; no_std has no unwinding
    #[test]
    fn offline_handle_reader_panic_keeps_the_value() {
        use crate::error::clear_last_error_for_test;
        clear_last_error_for_test();
        let h: CHandle<i32> = CHandle::offline(7);
        let rc = h.with_inner_ref(|_| panic!("test panic ref"));
        assert_eq!(rc, TstError::PanicCaught as i32);
        // One policy for every handle (Owned's): a reader panic keeps the
        // value, a mutator panic drops it.
        assert_eq!(h.with_inner_ref(|n| *n), 7);
    }

    #[test]
    fn with_inner_ref_silent_runs_when_live_and_does_not_touch_last_error() {
        use crate::error::{clear_last_error_for_test, tst_get_last_error};
        clear_last_error_for_test();
        let h = CHandle::offline(7i32);
        let value = h.with_inner_ref_silent(-1, |n| *n);
        assert_eq!(value, 7);
        assert_eq!(unsafe { tst_get_last_error() }, 0);
    }

    #[test]
    fn with_inner_ref_silent_on_closed_handle_returns_default_without_recording() {
        use crate::error::{clear_last_error_for_test, tst_get_last_error};
        clear_last_error_for_test();
        let h = CHandle::offline(7i32);
        h.release();
        let value = h.with_inner_ref_silent(-1, |n| *n);
        assert_eq!(value, -1);
        // The whole point of the _silent variant: unlike with_inner_ref,
        // a closed handle must NOT set last-error to Closed here.
        assert_eq!(unsafe { tst_get_last_error() }, 0);
    }

    #[cfg(feature = "std")] // exercises catch_unwind; no_std has no unwinding
    #[test]
    fn with_inner_ref_silent_panic_is_caught_without_recording() {
        use crate::error::{clear_last_error_for_test, tst_get_last_error};
        clear_last_error_for_test();
        let h = CHandle::offline(7i32);
        let rc = h.with_inner_ref_silent(-1, |_| panic!("test silent panic"));
        assert_eq!(rc, -1);
        // Unlike with_inner_ref, a caught panic here must NOT record
        // PanicCaught to last-error.
        assert_eq!(unsafe { tst_get_last_error() }, 0);
        // A caught panic keeps the value, as every reader does.
        let rc2 = h.with_inner_ref_silent(-1, |_| 0);
        assert_eq!(rc2, 0);
    }

    // ---- CHandle (the std transport-handle shape over tst_pipeline::binding::Owned) ----

    #[cfg(feature = "std")]
    mod chandle {
        use super::super::{CHandle, cancel_or_latch};
        use crate::error::{
            TstError, clear_last_error_for_test, test_last_error_code, test_last_error_msg,
        };
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tst_core::transport::TransportCancel;

        /// Local probe (not `FlagCancel`: this one is inspected
        /// through its own field so the test does not depend on `is_set`).
        struct ProbeCancel(AtomicBool);
        impl TransportCancel for ProbeCancel {
            fn cancel(&self) {
                self.0.store(true, Ordering::SeqCst);
            }
            fn is_cancelled(&self) -> bool {
                self.0.load(Ordering::SeqCst)
            }
        }

        fn fresh() -> (CHandle<i32>, Arc<ProbeCancel>) {
            let flag = Arc::new(ProbeCancel(AtomicBool::new(false)));
            let c: Arc<dyn TransportCancel> = flag.clone();
            (CHandle::new(7i32, c, ()), flag)
        }

        #[test]
        fn with_inner_mut_runs_and_returns_closure_code() {
            let (h, _) = fresh();
            assert_eq!(
                h.with_inner_mut(|n| {
                    *n += 1;
                    0
                }),
                0
            );
            assert_eq!(h.with_inner_ref(|n| *n), 8);
        }

        /// `cancel()` must never touch the slot: a parked call holds it, so a
        /// slot-taking cancel would block behind the call it must wake.
        ///
        /// Latch-and-poll, never a bare blocking call: the cancel runs on its
        /// OWN thread with a `done` latch, and this thread polls that latch
        /// against a bounded watchdog. A `cancel()` that took the lock would
        /// block behind the parked `with_inner_mut` forever, and the assert
        /// below FAILS the test at the watchdog instead of hanging until the
        /// harness kills the whole binary. The parked thread is released and
        /// joined on every exit path, including the failing one.
        #[test]
        fn cancel_is_lock_free_and_observable() {
            let (h, flag) = fresh();
            let h = Arc::new(h);
            let h2 = Arc::clone(&h);
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
            // Park a thread INSIDE the slot and keep it there until released.
            let parked = std::thread::spawn(move || {
                h2.with_inner_mut(|_| {
                    entered_tx.send(()).ok();
                    release_rx.recv().ok();
                    0
                })
            });
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("parked thread never entered with_inner_mut");

            let h3 = Arc::clone(&h);
            let done = Arc::new(AtomicBool::new(false));
            let done_w = Arc::clone(&done);
            let canceller = std::thread::spawn(move || {
                h3.cancel();
                done_w.store(true, Ordering::SeqCst);
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !done.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let returned = done.load(Ordering::SeqCst);

            // Release the parked thread FIRST so the join below cannot hang,
            // then assert — a failure must be a failure, not a wedge.
            release_tx.send(()).ok();
            assert_eq!(parked.join().unwrap(), 0);
            canceller.join().expect("cancel thread");

            assert!(
                returned,
                "cancel() did not return while another thread held the slot — it took the lock"
            );
            assert!(h.is_cancelled(), "is_cancelled must flip after cancel()");
            assert!(
                flag.0.load(Ordering::SeqCst),
                "cancel() must reach the transport handle"
            );
        }

        #[test]
        fn panic_in_mutator_records_panic_caught_and_closes_the_handle() {
            clear_last_error_for_test();
            let (h, _) = fresh();
            let rc = h.with_inner_mut(|_| panic!("boom-chandle"));
            assert_eq!(rc, TstError::PanicCaught as i32);
            assert_eq!(test_last_error_code(), TstError::PanicCaught as i32);
            assert!(
                test_last_error_msg().contains("boom-chandle"),
                "got {}",
                test_last_error_msg()
            );
            // A MUTATOR panic drops the slot (as a mutator always does —
            // see `panic_in_inner_closure_is_caught` above); later calls are
            // Closed.
            assert_eq!(h.with_inner_ref(|n| *n), TstError::Closed as i32);
            assert_eq!(test_last_error_code(), TstError::Closed as i32);
        }

        #[test]
        fn panic_in_reader_records_panic_caught_and_keeps_the_handle() {
            clear_last_error_for_test();
            let (h, _) = fresh();
            let rc = h.with_inner_ref(|_| panic!("boom-reader"));
            assert_eq!(rc, TstError::PanicCaught as i32);
            assert_eq!(
                h.with_inner_ref(|n| *n),
                7,
                "reader panics keep the slot (a reader panic must not drop the inner value)"
            );
        }

        #[test]
        fn flag_cancel_stand_in_only_latches() {
            clear_last_error_for_test();
            let h: CHandle<i32> = CHandle::new(1, cancel_or_latch(None), ());
            assert!(!h.is_cancelled());
            h.cancel();
            assert!(h.is_cancelled());
            // The handle itself keeps working: nothing was closed.
            assert_eq!(h.with_inner_ref(|n| *n), 1);
        }

        #[test]
        fn cancel_or_latch_passes_a_real_handle_through() {
            let flag = Arc::new(ProbeCancel(AtomicBool::new(false)));
            let some: Option<Arc<dyn TransportCancel + Send + Sync>> = Some(flag.clone());
            let c = cancel_or_latch(some);
            c.cancel();
            assert!(flag.0.load(Ordering::SeqCst));
        }
    }
}

#[cfg(all(test, feature = "rtp"))]
mod secret_password_tests {
    use crate::rtsp::client::auth::tst_rtsp_client_builder_auth_basic;
    use crate::rtsp::client::builder::{tst_rtsp_client_builder_free, tst_rtsp_client_builder_new};
    use crate::rtsp::server::builder::{
        tst_rtsp_server_builder_auth_basic, tst_rtsp_server_builder_free,
        tst_rtsp_server_builder_new,
    };

    /// The PEM private key is zeroed on release like the passwords: the
    /// field's type is the contract.
    #[test]
    fn builder_tls_key_is_a_secret_slice() {
        use crate::rtsp::server::builder::tst_rtsp_server_builder_tls_cert_pem;
        fn is_secret(_: &Option<secrecy::SecretSlice<u8>>) {}
        unsafe {
            let s = tst_rtsp_server_builder_new(c"rtsps://127.0.0.1:0/".as_ptr());
            tst_rtsp_server_builder_tls_cert_pem(s, b"c".as_ptr(), 1, b"k".as_ptr(), 1);
            is_secret(&(*s).tls_key_pem);
            assert!((*s).tls_key_pem.is_some());
            tst_rtsp_server_builder_free(s);
        }
    }

    /// A dropped or replaced password must go through secrecy's zeroizing drop:
    /// the field's type is the contract (no test can read freed memory).
    #[test]
    fn builder_passwords_are_secret_strings() {
        use secrecy::ExposeSecret;
        fn is_secret(_: &Option<secrecy::SecretString>) {}
        unsafe {
            let b = tst_rtsp_client_builder_new(c"rtsp://127.0.0.1:1/x".as_ptr());
            tst_rtsp_client_builder_auth_basic(b, c"u".as_ptr(), c"p".as_ptr());
            is_secret(&(*b).password);
            assert_eq!((*b).password.as_ref().map(|s| s.expose_secret()), Some("p"));
            tst_rtsp_client_builder_free(b);

            let s = tst_rtsp_server_builder_new(c"rtsp://127.0.0.1:0/".as_ptr());
            tst_rtsp_server_builder_auth_basic(s, c"u".as_ptr(), c"q".as_ptr());
            is_secret(&(*s).auth_password);
            assert_eq!(
                (*s).auth_password.as_ref().map(|s| s.expose_secret()),
                Some("q")
            );
            tst_rtsp_server_builder_free(s);
        }
    }
}
