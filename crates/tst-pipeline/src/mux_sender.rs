//! `MuxSender<T: Transport>` — composes `mpegts::mux::Muxer` with a
//! `Transport` for the canonical NAL+KLV → TS → SRT send path.
//!
//! **Stability: Stable** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
//!
//! Internally synchronized: `send_video` and `send_klv` may be called
//! from different threads concurrently. The lock is held across push →
//! mux drain → transport send for correct back-pressure.
//!
//! Lossless on transport errors: drained-but-not-yet-sent bytes are
//! retained in `pending_bytes` and drained first on the next call. Every
//! transport error, backpressure included, retains whatever the muxer had
//! already produced and is returned to the caller; wrap the transport in
//! `ManagedTransport` when Broken/Closed should reconnect instead.
//!
//! # Input consumption and retry
//!
//! Every error reports whether this call's input was consumed via
//! [`MuxSenderError::input_consumed`]:
//!
//! - `Some(false)` — input NOT consumed (muxer state unchanged): a
//!   mux-side rejection, a closed transport, or a failure while draining
//!   bytes retained by a PREVIOUS call. Retrying the same input after
//!   fixing the cause cannot duplicate data.
//! - `Some(true)` — input consumed: muxed (continuity counters advanced)
//!   and retained in the pending queue, which drains first on the next
//!   `send_*` call, exactly once, in order. Do NOT push the same input
//!   again — the stream would carry duplicate access units.
//! - `None` — not a `send_*` input-path error (e.g. poisoned lock).
//!
//! ```
//! # use tst_pipeline::{MuxSender, MuxSenderError};
//! # fn retry_policy<T: tst_core::transport::Transport>(
//! #     sender: &MuxSender<T>, nal: &[u8], pts: tst_core::mpegts::common::Pts90khz,
//! # ) {
//! match sender.send_video(nal, pts, true) {
//!     Ok(()) => {}
//!     Err(e) if e.input_consumed == Some(false) => {
//!         // safe to retry the same input after fixing the cause
//!     }
//!     Err(_) => {
//!         // consumed (or indeterminate): do not resend this input;
//!         // pending bytes drain on the next send_* call
//!     }
//! }
//! # }
//! ```
//!
//! Callers that must not drop access units across repeated transport
//! failures should wrap the transport in [`crate::ManagedTransport`]
//! rather than hand-rolling recovery on the bare shell.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use tracing::info_span;
use tst_core::error::MuxError;
use tst_core::mpegts::common::{Pts90khz, TS_PACKET_SIZE};
use tst_core::mpegts::mux::{
    AudioStreamHandle, DataStreamHandle, KlvStreamHandle, Muxer, MuxerConfig, SubtitleStreamHandle,
    VideoStreamHandle,
};
use tst_core::transport::{BrokenCause, Transport, TransportError};

use crate::binding::kind::{coarsen, kind_of_mux, kind_of_transport};
use crate::ending::{self, Ending};
use crate::mutex::ShellMutex;
use crate::shell_error::ShellErrorKind;
use core::sync::atomic::{AtomicU8, Ordering};

/// Stats snapshot for [`MuxSender`].
#[must_use]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MuxSenderStats {
    /// Cumulative bytes successfully handed off to the transport.
    pub bytes_sent: u64,
    /// Cumulative chunk count successfully handed off to the transport.
    /// Each chunk is one `transport.send_bytes` call that returned `Ok`.
    pub packets_sent: u64,
    /// Live gauge — bytes currently buffered in `pending_bytes` after
    /// a transport flap, excluding the part of the front chunk the
    /// transport already accepted. NOT a counter; reflects current state.
    pub pending_bytes_queued: u64,
    /// Live gauge — chunk count currently in the pending buffer. A
    /// partly sent front chunk still counts as one.
    pub pending_chunks_queued: u64,
    /// Number of programs (PAT entries) in the muxer configuration.
    /// Delegated from the inner `MuxerStats`.
    pub programs_configured: u32,
    /// Pushes on a PID other than the program's PCR PID whose PTS was
    /// already behind the PCR. Delegated from the inner `MuxerStats`.
    pub late_metadata_pushes: u64,
    /// Per-stream push counters, keyed by PID. Delegated from the wrapped
    /// `Muxer`; not double-booked here.
    pub per_stream: BTreeMap<u16, tst_core::mpegts::stats::StreamStats>,
}

/// Composes [`Muxer`] with a [`Transport`] for the canonical NAL+KLV → TS →
/// transport send path. See the module docs for shape and back-pressure
/// behavior.
///
/// # Panics
///
/// No method panics on a poisoned inner mutex. If a prior call panicked
/// mid-mutation and poisoned the lock, each method falls back gracefully:
/// fallible methods (`send_*`, `*_handles_for_program`) return a typed
/// [`MuxSenderError`] with kind [`ShellErrorKind::TransportBroken`] (or
/// [`MuxError::ProgramNotFound`]); infallible methods (`*_handles`,
/// `stats`, `socket_stats`, `stream_codec_stats`, `reset_stats`,
/// `is_alive`) return the corresponding safe default (`Vec::new()`,
/// `MuxSenderStats::default()`, `None`, silent no-op, `false`). `close`
/// and `Drop` skip the inner work on a poisoned lock.
///
/// # Closing
///
/// `MuxSender` is `Send + Sync` (when `T: Transport + Send + Sync`) and
/// supports four shutdown patterns:
///
/// 1. **Drop** — the [`Drop`] impl best-effort drains `pending_bytes` and
///    closes the underlying transport, with no cancel first, or abandons
///    it ([`Transport::abandon`]) when the caller fired the cancel
///    before the drop. What the transport did not take leaves one `tracing`
///    warning with the count. Synchronous:
///    it takes as long as the drain sends (which wait for room on a
///    transport that bounds them, [`Transport::begin_end`]) and the
///    transport's own close
///    take; see the transport's docs.
/// 2. **Explicit close** — call [`Self::close`]. Ends like a drop, unless
///    another thread is inside the sender: then it cancels the
///    transport *before* taking the inner lock, so a peer thread parked
///    in `send_video` / `send_klv` returns
///    [`MuxSenderErrorSource::Transport`]`(`[`TransportError::ExplicitClose`]`)`
///    once the transport observes the cancel: SRT closes the socket, the
///    others notice at their next poll tick; see
///    [the cancel coverage table](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/srt-cancel-handle.md#cancel-coverage-by-transport).
///    Idempotent. The price of cancelling first is that `pending_bytes`
///    retained from a prior transient send error are abandoned; the same
///    holds on a transport that does not bound the sends of an end. That
///    cancel is not the caller's: the transport is closed, or abandoned
///    when the caller had fired the cancel before `close`.
/// 3. **Graceful finish** — call [`Self::finish`]. Drains
///    `pending_bytes` to the still-live transport FIRST (fallible — the
///    caller learns whether the tail was delivered), then closes. Its error
///    is final. May
///    block like `Drop`; a watchdog with [`Self::cancel_handle`] can
///    unblock it.
/// 4. **Cross-thread cancel** — call [`Self::cancel_handle`] to obtain a
///    `Send + Sync` [`tst_core::transport::TransportCancel`] handle,
///    then `cancel()` from any thread. Wakes a parked send without
///    closing the `MuxSender` itself; the same cancel `close()` fires
///    internally, except that a later `close()` or Drop then abandons
///    the transport (a `tcp://` one resets a connection whose written
///    bytes have not left the machine). A `finish()` closes it.
///
/// ## Per-language idiom
///
/// | Language | Idiom |
/// |----------|-------|
/// | Rust | `drop(sender);` (Drop) or `sender.cancel_handle().map(\|c\| c.cancel());` (cross-thread) |
/// | Java | Wrap as `AutoCloseable`; `try-with-resources` calls `close()` on exit |
/// | Kotlin | Wrap as `AutoCloseable`; `.use { }` calls `close()` on exit |
/// | Swift | `deinit` calls drop; `defer { handle.cancel() }` for explicit cross-thread |
/// | Python | Wrap as `__enter__`/`__exit__`; `with ... as sender:` calls `close()` on exit |
/// | C | `tst_mux_sender_close(sender)` (explicit; mirrors [`Self::close`] — but always prompt: it cancels first and abandons the retained tail) or `tst_mux_sender_finish(sender)` (mirrors [`Self::finish`]) |
///
/// See [`docs/reference/srt-cancel-handle.md`](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/srt-cancel-handle.md) for the full cancel-handle pattern.
///
/// # `no_std` concurrency
///
/// Under `--no-default-features` (`no_std`) the inner lock is a
/// `spin::Mutex` with no priority inheritance and no interrupt masking.
/// **Drive each `MuxSender` from a single task** (one-sender-per-task).
/// The type still implements `Sync`, but sharing one instance across
/// preemptive tasks (e.g. FreeRTOS tasks at different priorities) can
/// livelock: a higher-priority task spins on the lock while the preempted
/// holder never runs. Under `std` this section does not apply — the lock
/// is `std::sync::Mutex` and cross-thread sharing is fully supported.
pub struct MuxSender<T: Transport> {
    inner: ShellMutex<Inner<T>>,
    /// Cancel handle snapshot, taken from the transport at construction
    /// time. Held outside the inner Mutex so `close()` can fire it
    /// without competing with a concurrent `send_*` for the lock.
    cancel: Option<Arc<dyn tst_core::transport::TransportCancel + Send + Sync>>,
    /// How every end ends the transport, decided once by the first `close`
    /// or the drop (`decide_ending`): `UNDECIDED` until then.
    ending: AtomicU8,
    /// Lifetime span — see [`crate::shell_error::ShellSpan`] for the
    /// unwind-safe rationale. Private; never exposed publicly.
    _span: crate::shell_error::ShellSpan,
}

impl<T: Transport> core::fmt::Debug for MuxSender<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Acquire the inner Mutex briefly to read identity + lifecycle.
        // If poisoned (a panic happened mid-send), report poisoned-state
        // rather than panicking the formatter.
        match self.inner.lock() {
            Ok(inner) => f
                .debug_struct("MuxSender")
                .field("closed", &inner.closed)
                .field("video_streams", &inner.muxer.video_handles().len())
                .field("klv_streams", &inner.muxer.klv_handles().len())
                .field("audio_streams", &inner.muxer.audio_handles().len())
                .field("subtitle_streams", &inner.muxer.subtitle_handles().len())
                .field("pending_chunks", &inner.pending_bytes.len())
                .field("transport_kind", &core::any::type_name::<T>())
                .finish(),
            Err(_) => f
                .debug_struct("MuxSender")
                .field("inner", &"<poisoned>")
                .field("transport_kind", &core::any::type_name::<T>())
                .finish(),
        }
    }
}

struct Inner<T: Transport> {
    muxer: Muxer,
    transport: T,
    /// Drained-but-not-yet-sent TS chunks, oldest first. Drained on each
    /// send_* call before any new push.
    ///
    /// Unbounded across repeated transport failures — the bare `MuxSender`
    /// has no cap. Callers expecting prolonged transport unavailability
    /// should wrap with `ManagedTransport`, which adds a gap-buffer with
    /// overflow policy.
    pending_bytes: VecDeque<Vec<u8>>,
    /// Bytes of the front `pending_bytes` chunk the transport already
    /// accepted. Always below the front chunk's length; `0` when the queue
    /// is empty.
    pending_front_sent: usize,
    closed: bool,
    /// The transport read alive when this sender took it.
    taken_alive: bool,
    /// The end was a `finish` that returned an error: every later one says
    /// so, never `Ok`.
    finish_failed: bool,
    bytes_sent: u64,
    packets_sent: u64,
    /// Last back-pressure state sampled by `maybe_warn_backpressure`.
    /// Used to fire `tracing::warn!` only on threshold-crossing
    /// (Ok→Warn or Warn→Overflow), not on every `send_*` call. Recovery
    /// transitions (Warn→Ok / Overflow→Warn) are silent.
    last_backpressure_state: BackpressureState,
    /// Reusable scratch buffer for `drain_muxer`. Sized to
    /// `transport.max_payload()` and grown lazily. Avoids a fresh
    /// heap allocation on every muxer drain call.
    scratch: Vec<u8>,
}

/// Back-pressure tier on the muxer's internal packet queue. Ordering
/// matters: `Ok < Warn < Overflow`, so a strictly-greater comparison
/// (`new > last`) gives the threshold-crossing semantics that suppress
/// log spam at high pps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum BackpressureState {
    /// `pending / cap < 0.8`.
    Ok,
    /// `0.8 <= pending / cap < 1.0` — one warn fires on entry.
    Warn,
    /// `pending / cap >= 1.0` — one warn fires on entry; the next
    /// `push_*` will return `MuxError::BufferFull`.
    Overflow,
}

/// Why [`MuxSender::with_parts`] could not run its closure.
#[cfg(feature = "std")]
pub(crate) enum PartsError {
    Poisoned,
    Closed,
    /// Bytes retained from an earlier failed push could not all be sent.
    Drain(MuxSenderError),
}

/// The values of `MuxSender::ending`.
const UNDECIDED: u8 = 0;
const CLOSE: u8 = 1;
const ABANDON: u8 = 2;

/// Build the poisoned-lock error for a named `send_*` site.
///
/// Called when `self.inner.lock()` returns `Err` (the Mutex is poisoned
/// because a previous `send_*` call panicked mid-mutation). Routes to
/// `MuxSenderError` with kind `TransportBroken` and a site-specific message
/// so the C ABI surfaces a useful diagnostic via `tst_get_last_error_str()`.
fn lock_poisoned(site: &'static str) -> MuxSenderError {
    MuxSenderError::from(TransportError::Broken {
        msg: alloc::format!("mux_sender: inner lock poisoned during {site}"),
        errno_code: None,
        cause: BrokenCause::Unspecified,
    })
}

impl<T: Transport> MuxSender<T> {
    pub fn new(transport: T, config: MuxerConfig) -> Result<Self, MuxError> {
        let span = info_span!(
            target: "tst_pipeline::mux_sender",
            "mux_sender",
            program_count = config.programs.len(),
            transport_kind = core::any::type_name::<T>(),
        );
        let _enter = span.enter();
        let muxer = Muxer::new(config)?;
        let cancel = transport.cancel_handle();
        tracing::info!("MuxSender opened");
        drop(_enter);
        Ok(Self {
            inner: ShellMutex::new(Inner {
                muxer,
                taken_alive: transport.is_alive(),
                transport,
                pending_bytes: VecDeque::new(),
                pending_front_sent: 0,
                closed: false,
                finish_failed: false,
                bytes_sent: 0,
                packets_sent: 0,
                last_backpressure_state: BackpressureState::Ok,
                scratch: Vec::new(),
            }),
            cancel,
            ending: AtomicU8::new(UNDECIDED),
            _span: core::panic::AssertUnwindSafe(span),
        })
    }

    /// Lock the inner state and run one muxer push through the shared drain
    /// cycle ([`Inner::push_then_drain`]).
    ///
    /// Mutex-poisoning policy (recoverable path): a poisoned inner lock means
    /// a previous panic happened mid-mutation. `lock_poisoned` routes it to a
    /// `MuxSenderError` of kind `TransportBroken` whose message names `site`,
    /// so the C ABI surfaces a useful diagnostic via
    /// `tst_get_last_error_str()`. Precedent: the gap-buffer policy in
    /// `ManagedTransport::send_managed` / `drain_gap_if_alive` in
    /// reconnect/mod.rs.
    fn push(
        &self,
        site: &'static str,
        push: impl FnOnce(&mut Muxer) -> Result<(), MuxError>,
    ) -> Result<(), MuxSenderError> {
        let mut inner = self.inner.lock().map_err(|_| lock_poisoned(site))?;
        inner.push_then_drain(|_| Ok(false), push)
    }

    /// [`Self::push`] for a shell whose transport may cut a segment before
    /// the push: `before` runs once, under the same lock, and answers whether
    /// the muxer must repeat PAT and PMT ahead of the unit.
    #[cfg(feature = "std")]
    pub(crate) fn push_after(
        &self,
        site: &'static str,
        before: impl FnOnce(&mut T) -> Result<bool, TransportError>,
        push: impl FnOnce(&mut Muxer) -> Result<(), MuxError>,
    ) -> Result<(), MuxSenderError> {
        let mut inner = self.inner.lock().map_err(|_| lock_poisoned(site))?;
        inner.push_then_drain(before, push)
    }

    /// [`Self::push`] for a video access unit: the transport's
    /// [`Transport::on_video_au`] hook runs once, before the push.
    fn push_video_au(
        &self,
        site: &'static str,
        pts: Pts90khz,
        key_frame: bool,
        push: impl FnOnce(&mut Muxer) -> Result<(), MuxError>,
    ) -> Result<(), MuxSenderError> {
        let mut inner = self.inner.lock().map_err(|_| lock_poisoned(site))?;
        inner.push_then_drain(|t| t.on_video_au(pts, key_frame), push)
    }

    /// Run `f` over the muxer and the transport under the inner lock, for a
    /// shell that owns this sender and needs both at once (a segment cut
    /// that must also re-emit PSI).
    ///
    /// Retained bytes and any muxer output are sent first, so `f` sees a
    /// transport that has been offered everything muxed so far. If they
    /// cannot all be sent, `f` is not called.
    #[cfg(feature = "std")]
    pub(crate) fn with_parts<R>(
        &self,
        f: impl FnOnce(&mut Muxer, &mut T) -> R,
    ) -> Result<R, PartsError> {
        let mut inner = self.inner.lock().map_err(|_| PartsError::Poisoned)?;
        if inner.closed {
            return Err(PartsError::Closed);
        }
        inner
            .drain_pending()
            .map_err(|e| PartsError::Drain(e.into()))?;
        inner.drain_muxer().map_err(PartsError::Drain)?;
        let inner = &mut *inner;
        Ok(f(&mut inner.muxer, &mut inner.transport))
    }

    /// Run `f` over the transport under the inner lock, recovering a
    /// poisoned lock (the last observed state is what a stats read wants).
    #[cfg(feature = "std")]
    pub(crate) fn with_transport<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut inner.transport)
    }

    /// Whether a previous call panicked while holding the inner lock.
    #[cfg(feature = "std")]
    pub(crate) fn is_poisoned(&self) -> bool {
        self.inner.is_poisoned()
    }

    /// Send one video access unit. Annex-B framing is required.
    /// `pts` is in 90 kHz ticks (the TS clock); `key_frame` should
    /// be true for IDR.
    ///
    /// Resolves only when exactly one video stream is configured; with
    /// multiple video streams the muxer surfaces
    /// [`MuxError::AmbiguousTarget`] inside [`MuxSenderErrorSource::Mux`] —
    /// use [`Self::send_video_to`] in that case.
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_send_video` — see `bindings/c/include/tstrans.h`.
    ///
    /// # Typed PTS
    ///
    /// `pts: Pts90khz` is a newtype around the raw 90 kHz tick count. Construct
    /// from raw ticks with [`Pts90khz::new`] or from milliseconds with
    /// [`Pts90khz::from_millis`]. Internal arithmetic across the workspace still
    /// uses raw `i64`; a deferred item tracked in `docs/project/deferred-features.md`
    /// will design wrap-vs-saturate semantics on `Pts90khz` and do the full
    /// internal sweep.
    ///
    /// [`Pts90khz::new`]: tst_core::mpegts::common::Pts90khz::new
    /// [`Pts90khz::from_millis`]: tst_core::mpegts::common::Pts90khz::from_millis
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the underlying
    ///   muxer (e.g. `AmbiguousTarget` when more than one video stream
    ///   is configured, `InvalidStreamHandle` from `send_video_to`).
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    ///
    /// # Example
    /// ```
    /// use tst_pipeline::MuxSender;
    /// use tst_core::mpegts::common::Pts90khz;
    /// use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
    /// use tst_core::transport::{Transport, TransportError};
    ///
    /// // In-memory sink; real callers plug in `tst_srt::SrtTransport`.
    /// struct Sink(Vec<u8>);
    /// impl Transport for Sink {
    ///     fn send_bytes(&mut self, b: &[u8]) -> Result<(), TransportError> {
    ///         self.0.extend_from_slice(b);
    ///         Ok(())
    ///     }
    ///     fn max_payload(&self) -> usize { 1316 }
    ///     fn close(&mut self) {}
    ///     fn is_alive(&self) -> bool { true }
    /// }
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
    /// prog.add_video(0x1011, VideoCodec::H264);
    /// let mut b = MuxerConfig::builder();
    /// b.add_program(prog.build());
    /// let cfg = b.build()?;
    /// let sender = MuxSender::new(Sink(Vec::new()), cfg)?;
    ///
    /// // Minimal Annex-B H.264 IDR NAL (start code + nal_unit_type=5).
    /// let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 0xBB];
    /// sender.send_video(&nal, Pts90khz::new(0), true)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn send_video(
        &self,
        nal: &[u8],
        pts: Pts90khz,
        key_frame: bool,
    ) -> Result<(), MuxSenderError> {
        self.push_video_au("send_video", pts, key_frame, |m| {
            m.push_video(nal, pts, key_frame)
        })
    }

    /// Send one pre-built KLV blob. `pts` is in 90 kHz units (the
    /// TS clock); ignored unless the configured KLV stream carries PTS.
    ///
    /// `metadata_service_id` is written into the AU cell header per
    /// ITU-T H.222.0 V9 §2.12.4.2 / ST 1402.2 App. B Table 2 only for
    /// [`tst_core::mpegts::mux::KlvStreamType::SynchronousMetadata`] streams;
    /// ignored on [`tst_core::mpegts::mux::KlvStreamType::PrivateData`]
    /// streams. On a synchronous stream it must be an id the stream's PMT
    /// entry declares (`0x00` with the automatic `metadata_descriptor`).
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_send_klv` — see `bindings/c/include/tstrans.h`.
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the inner muxer:
    ///   [`MuxError::NoKlvStreamsConfigured`] if no KLV streams exist;
    ///   [`MuxError::AmbiguousTarget`] when more than one is configured
    ///   (use [`Self::send_klv_to`]); [`MuxError::UndeclaredMetadataService`]
    ///   if the stream is synchronous and does not declare
    ///   `metadata_service_id`; [`MuxError::KlvTooLarge`] if the
    ///   blob would overflow `PES_packet_length`;
    ///   [`MuxError::BufferFull`] if the muxer's outbound queue is at
    ///   `MuxerConfig::buffer_packets`.
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    pub fn send_klv(
        &self,
        klv: &[u8],
        pts: Pts90khz,
        metadata_service_id: u8,
    ) -> Result<(), MuxSenderError> {
        self.push("send_klv", |m| m.push_klv(klv, pts, metadata_service_id))
    }

    /// Replace the running muxer's program list in place.
    ///
    /// Runs under the sender's lock and drains any resulting muxer output
    /// to the transport, like every `send_*`. The contract (what may
    /// change, the refusal reasons, the PAT/PMT emitted by the next push)
    /// is that of [`Muxer::reconfigure`].
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps the [`MuxError`] from the
    ///   muxer, [`MuxError::ConfigInvalid`] on a refused change; the muxer
    ///   is left unchanged.
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]
    ///   from the drain.
    ///
    /// When the drain of this call's output fails, the reconfigure has
    /// already taken effect and the error's `input_consumed` is
    /// `Some(true)`; a refusal, a closed sender or a failed drain of an
    /// earlier call's pending output leaves the muxer unchanged with
    /// `Some(false)`.
    pub fn reconfigure(&self, config: MuxerConfig) -> Result<(), MuxSenderError> {
        self.push("reconfigure", |m| m.reconfigure(config))
    }

    /// Advance a program's clock to `now` and send the PSI and the PCR-only
    /// packet that are due: [`Muxer::tick`] followed by a drain. A source
    /// whose PCR stream carries fewer than ten access units a second calls
    /// this between sends to keep the PCR interval within 100 ms.
    ///
    /// # Errors
    /// As [`Self::send_video`]; [`MuxError::ProgramNotFound`] for a program
    /// number the muxer does not carry.
    pub fn tick(&self, program_number: u16, now: Pts90khz) -> Result<(), MuxSenderError> {
        self.push("tick", |m| m.tick(program_number, now))
    }

    /// Send one video access unit to a specific configured video stream.
    /// `handle` is obtained from [`Self::video_handles`]. Handles are
    /// positional: one from another sender or muxer with the same layout
    /// addresses the same position here, and one whose position this
    /// sender lacks surfaces as [`MuxError::InvalidStreamHandle`] inside
    /// [`MuxSenderErrorSource::Mux`].
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_send_video_to` — see `bindings/c/include/tstrans.h`.
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the inner muxer:
    ///   [`MuxError::InvalidStreamHandle`] if `handle`'s index is out of
    ///   range for this muxer's video streams; [`MuxError::InvalidNal`]
    ///   if `nal` does not begin with an Annex-B start code (H.264 /
    ///   H.265 / H.266 only — AV1 OBU payloads skip this check);
    ///   [`MuxError::BufferFull`] if the muxer's outbound queue is at
    ///   `MuxerConfig::buffer_packets`.
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    pub fn send_video_to(
        &self,
        handle: VideoStreamHandle,
        nal: &[u8],
        pts: Pts90khz,
        key_frame: bool,
    ) -> Result<(), MuxSenderError> {
        self.push_video_au("send_video_to", pts, key_frame, |m| {
            m.push_video_to(handle, nal, pts, key_frame)
        })
    }

    /// Send one access unit with explicit composition (PTS) and decode (DTS)
    /// timestamps. Required for reordered codecs (H.264/H.265/H.266/AV1
    /// streams with B-frames).
    ///
    /// Mirrors [`tst_core::mpegts::mux::Muxer::push_video_to_with_dts`]:
    /// the muxer emits PES with `PTS_DTS_flags = '11'` per
    /// ISO/IEC 13818-1 §2.4.3.6, carrying both timestamps. When
    /// `pts == dts`, prefer [`Self::send_video_to`] for the smaller
    /// 5-byte PTS-only PES encoding.
    ///
    /// **Caller invariant:** `dts <= pts` per §2.4.3.6. The muxer does
    /// not enforce this; receivers will reject inverted timestamps.
    ///
    /// # C ABI
    ///
    /// Not yet exposed via the C ABI. Callers needing B-frame support
    /// from C should bridge through the Rust API or open an issue
    /// requesting the C entry.
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the inner
    ///   muxer (same variants as [`Self::send_video_to`]).
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    pub fn send_video_to_with_dts(
        &self,
        handle: VideoStreamHandle,
        nal: &[u8],
        pts: Pts90khz,
        dts: Pts90khz,
        key_frame: bool,
    ) -> Result<(), MuxSenderError> {
        self.push_video_au("send_video_to_with_dts", pts, key_frame, |m| {
            m.push_video_to_with_dts(handle, nal, pts, dts, key_frame)
        })
    }

    /// Send one video access unit with an ST 0604 MISP timestamp SEI spliced
    /// before the first VCL NAL. Annex-B framing is required.
    ///
    /// Splices the ST 0604 MISP SEI — see `Muxer::push_video_misp_to`.
    /// See [`Self::send_video_to`] for the input-consumption/retry contract.
    ///
    /// # C ABI — not exposed
    ///
    /// Not yet exposed via the C ABI. Open an issue if C support is needed.
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the inner
    ///   muxer (same variants as [`Self::send_video_to`], plus
    ///   [`tst_core::error::MuxError::MispTime`] when the SEI cannot be built).
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    pub fn send_video_misp_to(
        &self,
        handle: VideoStreamHandle,
        nal: &[u8],
        pts: Pts90khz,
        key_frame: bool,
        misp: &tst_core::codec::misp_time::MispTimestamp,
    ) -> Result<(), MuxSenderError> {
        self.push_video_au("send_video_misp_to", pts, key_frame, |m| {
            m.push_video_misp_to(handle, nal, pts, key_frame, misp)
        })
    }

    /// PTS+DTS variant of [`Self::send_video_misp_to`] for reordered codecs.
    ///
    /// Splices the ST 0604 MISP SEI — see `Muxer::push_video_misp_to`.
    /// See [`Self::send_video_to_with_dts`] for the DTS contract and the
    /// input-consumption/retry pointer.
    ///
    /// **Caller invariant:** `dts <= pts` per ISO/IEC 13818-1 §2.4.3.6.
    ///
    /// # C ABI — not exposed
    ///
    /// Not yet exposed via the C ABI. Open an issue if C support is needed.
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the inner
    ///   muxer (same variants as [`Self::send_video_to`], plus
    ///   [`tst_core::error::MuxError::MispTime`] when the SEI cannot be built).
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    pub fn send_video_misp_to_with_dts(
        &self,
        handle: VideoStreamHandle,
        nal: &[u8],
        pts: Pts90khz,
        dts: Pts90khz,
        key_frame: bool,
        misp: &tst_core::codec::misp_time::MispTimestamp,
    ) -> Result<(), MuxSenderError> {
        self.push_video_au("send_video_misp_to_with_dts", pts, key_frame, |m| {
            m.push_video_misp_to_with_dts(handle, nal, pts, dts, key_frame, misp)
        })
    }

    /// Send one KLV blob to a specific configured KLV stream.
    ///
    /// `metadata_service_id` is written into the AU cell header per
    /// ITU-T H.222.0 V9 §2.12.4.2 / ST 1402.2 App. B Table 2 only for
    /// [`tst_core::mpegts::mux::KlvStreamType::SynchronousMetadata`] streams;
    /// ignored on [`tst_core::mpegts::mux::KlvStreamType::PrivateData`]
    /// streams. On a synchronous stream it must be an id the stream's PMT
    /// entry declares (`0x00` with the automatic `metadata_descriptor`).
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_send_klv_to` — see `bindings/c/include/tstrans.h`.
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the inner muxer:
    ///   [`MuxError::InvalidStreamHandle`] if `handle`'s index is out of
    ///   range for this muxer's KLV streams;
    ///   [`MuxError::UndeclaredMetadataService`] if the stream is
    ///   synchronous and does not declare `metadata_service_id`;
    ///   [`MuxError::KlvTooLarge`]
    ///   if the blob would overflow `PES_packet_length` (with a 5-byte
    ///   AU cell header reservation for `SynchronousMetadata` streams);
    ///   [`MuxError::BufferFull`] if the muxer's outbound queue is at
    ///   `MuxerConfig::buffer_packets`.
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    pub fn send_klv_to(
        &self,
        handle: KlvStreamHandle,
        klv: &[u8],
        pts: Pts90khz,
        metadata_service_id: u8,
    ) -> Result<(), MuxSenderError> {
        self.push("send_klv_to", |m| {
            m.push_klv_to(handle, klv, pts, metadata_service_id)
        })
    }

    /// Send one audio frame buffer. `pts` is in 90 kHz ticks (the
    /// TS clock); audio always carries PTS (no DTS). `frames` is one or
    /// more pre-framed audio frames concatenated by the caller.
    ///
    /// Resolves only when exactly one audio stream is configured; with
    /// zero or multiple audio streams the muxer surfaces
    /// [`MuxError::AmbiguousTarget`] inside [`MuxSenderErrorSource::Mux`] — use
    /// [`Self::send_audio_to`] in that case.
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_send_audio` — see `bindings/c/include/tstrans.h`.
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the inner muxer:
    ///   [`MuxError::NoAudioStreamsConfigured`] if no audio streams exist;
    ///   [`MuxError::AmbiguousTarget`] when more than one is configured;
    ///   [`MuxError::AudioTooLarge`] if `frames.len()` would overflow
    ///   `PES_packet_length`; [`MuxError::BufferFull`] if the muxer's
    ///   outbound queue is at `MuxerConfig::buffer_packets`.
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    pub fn send_audio(&self, frames: &[u8], pts: Pts90khz) -> Result<(), MuxSenderError> {
        self.push("send_audio", |m| m.push_audio(frames, pts))
    }

    /// Send one audio frame buffer to a specific configured audio stream.
    /// `handle` is obtained from [`Self::audio_handles`]. Handles are
    /// positional: one from another sender or muxer with the same layout
    /// addresses the same position here, and one whose position this
    /// sender lacks surfaces as [`MuxError::InvalidStreamHandle`] inside
    /// [`MuxSenderErrorSource::Mux`].
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_send_audio_to` — see `bindings/c/include/tstrans.h`.
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the inner muxer:
    ///   [`MuxError::InvalidStreamHandle`] if `handle`'s index is out of
    ///   range for this muxer's audio streams;
    ///   [`MuxError::AudioTooLarge`] if `frames.len()` would overflow
    ///   `PES_packet_length`; [`MuxError::BufferFull`] if the muxer's
    ///   outbound queue is at `MuxerConfig::buffer_packets`.
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    pub fn send_audio_to(
        &self,
        handle: AudioStreamHandle,
        frames: &[u8],
        pts: Pts90khz,
    ) -> Result<(), MuxSenderError> {
        // The muxer takes (handle, pts, frames); this API keeps data first, like send_video.
        self.push("send_audio_to", |m| m.push_audio_to(handle, pts, frames))
    }

    /// Send one subtitle PES unit. `pts` is in 90 kHz ticks (the
    /// TS clock); subtitles carry PTS only. `payload` is one complete
    /// logical subtitle unit (DVB-sub composition page, teletext data
    /// field, CEA-708 service block, or WebVTT cue) — fragmentation
    /// across PES is not used.
    ///
    /// Resolves only when exactly one subtitle stream is configured;
    /// with zero or multiple subtitle streams the muxer surfaces
    /// [`MuxError::AmbiguousTarget`] inside [`MuxSenderErrorSource::Mux`] — use
    /// [`Self::send_subtitle_to`] in that case.
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_send_subtitle` — see `bindings/c/include/tstrans.h`.
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the inner muxer:
    ///   [`MuxError::NoSubtitleStreamsConfigured`] if no subtitle streams
    ///   exist; [`MuxError::AmbiguousTarget`] when more than one is
    ///   configured; [`MuxError::SubtitleTooLarge`] if `payload.len()`
    ///   would overflow `PES_packet_length`; [`MuxError::BufferFull`] if
    ///   the muxer's outbound queue is at `MuxerConfig::buffer_packets`.
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    pub fn send_subtitle(&self, payload: &[u8], pts: Pts90khz) -> Result<(), MuxSenderError> {
        // The muxer takes (pts, payload); this API keeps data first, like send_video.
        self.push("send_subtitle", |m| m.push_subtitle(pts, payload))
    }

    /// Send one subtitle PES unit to a specific configured subtitle stream.
    /// `handle` is obtained from [`Self::subtitle_handles`]. Handles are
    /// positional: one from another sender or muxer with the same layout
    /// addresses the same position here, and one whose position this
    /// sender lacks surfaces as [`MuxError::InvalidStreamHandle`] inside
    /// [`MuxSenderErrorSource::Mux`].
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_send_subtitle_to` — see `bindings/c/include/tstrans.h`.
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the inner muxer:
    ///   [`MuxError::InvalidStreamHandle`] if `handle`'s index is out of
    ///   range for this muxer's subtitle streams;
    ///   [`MuxError::SubtitleTooLarge`] if `payload.len()` would overflow
    ///   `PES_packet_length`; [`MuxError::BufferFull`] if the muxer's
    ///   outbound queue is at `MuxerConfig::buffer_packets`.
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    pub fn send_subtitle_to(
        &self,
        handle: SubtitleStreamHandle,
        payload: &[u8],
        pts: Pts90khz,
    ) -> Result<(), MuxSenderError> {
        self.push("send_subtitle_to", |m| {
            m.push_subtitle_to(handle, pts, payload)
        })
    }

    /// Send one data payload on the muxer's single data stream. `pts` is
    /// in 90 kHz units (the TS clock); written into the PES header only
    /// when the stream was configured with `carries_pts: true`, and
    /// always used for PSI/PCR pacing decisions.
    ///
    /// Data streams are a PES **pass-through** — no AU-cell wrap, no
    /// framing, no payload inspection.
    /// [`tst_core::mpegts::mux::Muxer::push_data_to`] is the contract
    /// holder; see its docs for the full pass-through guarantees and the
    /// no-PTS-stream behavior.
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_send_data` — see `bindings/c/include/tstrans.h`.
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the inner muxer:
    ///   [`MuxError::NoDataStreamsConfigured`] if no data streams exist;
    ///   [`MuxError::AmbiguousTarget`] when more than one is configured
    ///   (use [`Self::send_data_to`]); [`MuxError::DataTooLarge`] if the
    ///   payload would overflow `PES_packet_length`;
    ///   [`MuxError::BufferFull`] if the muxer's outbound queue is at
    ///   `MuxerConfig::buffer_packets`.
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    pub fn send_data(&self, data: &[u8], pts: Pts90khz) -> Result<(), MuxSenderError> {
        self.push("send_data", |m| m.push_data(data, pts))
    }

    /// Send one data payload to a specific configured data stream.
    /// `handle` is obtained from [`Self::data_handles`]. Handles are
    /// positional: one from another sender or muxer with the same layout
    /// addresses the same position here, and one whose position this
    /// sender lacks surfaces as [`MuxError::InvalidStreamHandle`] inside
    /// [`MuxSenderErrorSource::Mux`].
    ///
    /// Data streams are a PES **pass-through** — no AU-cell wrap, no
    /// framing, no payload inspection.
    /// [`tst_core::mpegts::mux::Muxer::push_data_to`] is the contract
    /// holder; see its docs for the full pass-through guarantees and the
    /// no-PTS-stream behavior.
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_send_data_to` — see `bindings/c/include/tstrans.h`.
    ///
    /// # Errors
    /// - [`MuxSenderErrorSource::Mux`] wraps [`MuxError`] from the inner muxer:
    ///   [`MuxError::InvalidStreamHandle`] if `handle`'s index is out of
    ///   range for this muxer's data streams; [`MuxError::DataTooLarge`]
    ///   if the payload would overflow `PES_packet_length`;
    ///   [`MuxError::BufferFull`] if the muxer's outbound queue is at
    ///   `MuxerConfig::buffer_packets`.
    /// - [`MuxSenderErrorSource::Transport`] wraps a [`TransportError`]; the
    ///   module-level *Input consumption and retry* section says whether to resend.
    pub fn send_data_to(
        &self,
        handle: DataStreamHandle,
        data: &[u8],
        pts: Pts90khz,
    ) -> Result<(), MuxSenderError> {
        self.push("send_data_to", |m| m.push_data_to(handle, data, pts))
    }

    /// Snapshot all video stream handles for this sender's muxer, in
    /// declaration order. Allocates an owned Vec so callers don't need
    /// to hold the lock.
    pub fn video_handles(&self) -> Vec<VideoStreamHandle> {
        // Safe-default on poison: a poisoned inner lock returns an empty
        // handle list — matches the "no live muxer state" answer.
        // Precedent: `ManagedTransport::socket_stats` → None on poison (reconnect/mod.rs).
        if let Ok(inner) = self.inner.lock() {
            inner.muxer.video_handles()
        } else {
            Vec::new()
        }
    }

    /// Snapshot all KLV stream handles for this sender's muxer.
    pub fn klv_handles(&self) -> Vec<KlvStreamHandle> {
        // Mutex-poisoning policy (safe-default on poison) — see video_handles for rationale.
        if let Ok(inner) = self.inner.lock() {
            inner.muxer.klv_handles()
        } else {
            Vec::new()
        }
    }

    /// Snapshot all audio stream handles for this sender's muxer, in
    /// declaration order.
    pub fn audio_handles(&self) -> Vec<AudioStreamHandle> {
        // Mutex-poisoning policy (safe-default on poison) — see video_handles for rationale.
        if let Ok(inner) = self.inner.lock() {
            inner.muxer.audio_handles()
        } else {
            Vec::new()
        }
    }

    /// Audio stream handles for the named program, in declaration order.
    /// Returns `Err(MuxError::ProgramNotFound)` if no program with the
    /// given number exists in this sender's muxer configuration.
    pub fn audio_handles_for_program(
        &self,
        program_number: u16,
    ) -> Result<Vec<AudioStreamHandle>, MuxError> {
        // Mutex-poisoning policy (recoverable path / closest-semantic mapping):
        // poisoned inner lock returns ProgramNotFound since the muxer state is
        // unreachable — the closest existing semantic for "no programs available"
        // given the function's narrow MuxError surface. The alternative — a new
        // MuxError::LockPoisoned variant — was rejected due to the public-api
        // baseline bump + binding-surface ripple.
        self.inner
            .lock()
            .map_err(|_| MuxError::ProgramNotFound { program_number })?
            .muxer
            .audio_handles_for_program(program_number)
    }

    /// Snapshot all subtitle stream handles for this sender's muxer.
    pub fn subtitle_handles(&self) -> Vec<SubtitleStreamHandle> {
        // Mutex-poisoning policy (safe-default on poison) — see video_handles for rationale.
        if let Ok(inner) = self.inner.lock() {
            inner.muxer.subtitle_handles()
        } else {
            Vec::new()
        }
    }

    /// Subtitle stream handles for the named program, in declaration
    /// order. Returns `Err(MuxError::ProgramNotFound)` if no program
    /// with the given number exists in this sender's muxer
    /// configuration.
    pub fn subtitle_handles_for_program(
        &self,
        program_number: u16,
    ) -> Result<Vec<SubtitleStreamHandle>, MuxError> {
        // Mutex-poisoning policy (recoverable path / closest-semantic mapping) —
        // see audio_handles_for_program for rationale.
        self.inner
            .lock()
            .map_err(|_| MuxError::ProgramNotFound { program_number })?
            .muxer
            .subtitle_handles_for_program(program_number)
    }

    /// Snapshot all data stream handles for this sender's muxer.
    pub fn data_handles(&self) -> Vec<DataStreamHandle> {
        // Mutex-poisoning policy (safe-default on poison) — see video_handles for rationale.
        if let Ok(inner) = self.inner.lock() {
            inner.muxer.data_handles()
        } else {
            Vec::new()
        }
    }

    /// Return a point-in-time stats snapshot. `per_stream` is delegated from
    /// the inner `Muxer`; `pending_*` fields are live gauges.
    pub fn stats(&self) -> MuxSenderStats {
        // Mutex-poisoning policy (safe-default on poison): zeroed stats matches
        // "no live state available."
        let Ok(inner) = self.inner.lock() else {
            return MuxSenderStats::default();
        };
        let mux_stats = inner.muxer.stats();
        let pending_bytes_queued: u64 = inner
            .pending_bytes
            .iter()
            .map(|c| c.len() as u64)
            .sum::<u64>()
            - inner.pending_front_sent as u64;
        let pending_chunks_queued = inner.pending_bytes.len() as u64;
        MuxSenderStats {
            bytes_sent: inner.bytes_sent,
            packets_sent: inner.packets_sent,
            pending_bytes_queued,
            pending_chunks_queued,
            programs_configured: mux_stats.programs_configured,
            late_metadata_pushes: mux_stats.late_metadata_pushes,
            per_stream: mux_stats.per_stream,
        }
    }

    /// Wire-level transport stats (RTT, packet loss, bandwidth, queue
    /// depths) sourced from the underlying [`Transport::socket_stats`]
    /// implementation. Returns `None` when the transport doesn't expose
    /// comparable telemetry (test mocks) or when a managed wrapper has
    /// no live inner socket (mid-reconnect).
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_get_socket_stats` — see
    /// `bindings/c/include/tstrans.h`.
    pub fn socket_stats(&self) -> Option<tst_core::transport::SocketStats> {
        // Mutex-poisoning policy (safe-default on poison): mirrors reconnect/mod.rs
        // verbatim — None on poison, indistinguishable from "no live socket."
        // C ABI surfaces this as TST_E_NOT_AVAILABLE (-13).
        self.inner
            .lock()
            .ok()
            .and_then(|i| i.transport.socket_stats())
    }

    /// Per-PID codec-specific counters. Delegates to the inner
    /// [`tst_core::mpegts::mux::Muxer::stream_codec_stats`].
    ///
    /// See [`tst_core::mpegts::stats::StreamCodecStats`] for the
    /// semantics of the return value (`None` vs `Some(Unknown)` vs
    /// typed variant).
    ///
    /// Result does NOT vary with transport reconnect state — the
    /// Muxer's per-PID state is independent of the live socket. The C
    /// ABI's `tst_managed_mux_sender_get_stream_codec_stats` returns
    /// the same values as `tst_mux_sender_get_stream_codec_stats`
    /// during reconnect; no `TST_E_NOT_AVAILABLE` is returned for
    /// codec stats.
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_get_stream_codec_stats` (plain) +
    /// `tst_managed_mux_sender_get_stream_codec_stats` (managed wrapper) —
    /// see `bindings/c/include/tstrans.h`.
    pub fn stream_codec_stats(
        &self,
        pid: u16,
    ) -> Option<tst_core::mpegts::stats::StreamCodecStats> {
        // Mutex-poisoning policy (safe-default on poison): None on poison —
        // same shape as socket_stats.
        self.inner
            .lock()
            .ok()
            .and_then(|i| i.muxer.stream_codec_stats(pid))
    }

    /// Zero all flow counters and delegate to `Muxer::reset_stats`.
    /// `pending_bytes_queued` / `pending_chunks_queued` are live gauges and
    /// are NOT cleared.
    pub fn reset_stats(&self) {
        // Mutex-poisoning policy (silent no-op on poison): reset_stats on a
        // poisoned state is naturally a no-op since the stats are already
        // lost. Matches close() + Drop shape verbatim.
        if let Ok(mut inner) = self.inner.lock() {
            inner.bytes_sent = 0;
            inner.packets_sent = 0;
            inner.muxer.reset_stats();
        }
    }

    /// Close the sender without a report. Idempotent.
    ///
    /// With no other call on this sender in progress, the bytes retained
    /// from an earlier refused send (`pending_bytes`) are offered first, as
    /// [`Self::finish`] does: a transport that bounds the sends of an end
    /// ([`Transport::begin_end`]) waits for room while its receiver makes
    /// progress. What it did not take leaves one `tracing` warning with the
    /// count. Use [`Self::finish`] to learn what was not delivered.
    ///
    /// It does not wait like that, and the retained bytes are ABANDONED
    /// after one attempt on a transport that is already woken, when
    ///
    /// - another thread is inside this sender (parked in `send_video` /
    ///   `send_klv` / `send_*_to` or in `finish`). `close` then wakes the
    ///   transport
    ///   ([`TransportCancel::wake`](tst_core::transport::TransportCancel::wake),
    ///   the library's cancel) before it takes the inner lock, so the parked
    ///   call returns [`TransportError::ExplicitClose`] once the transport
    ///   observes the cancel, and `close` never deadlocks against it. A
    ///   getter counts too for the moment it holds the lock (`stats`,
    ///   `is_alive`): stop polling before the `close`, or call
    ///   [`Self::finish`], which waits for the lock;
    /// - the transport does not bound the sends of an end;
    /// - a cancel was fired before (a binding's close fires one first), or a
    ///   panic unwinds.
    ///
    /// Either way the cancel handle reads as cancelled afterwards.
    ///
    /// The transport is closed, or abandoned ([`Transport::abandon`]) when
    /// the caller had fired the cancel ([`Self::cancel_handle`]) before the
    /// sender's first `close` or its drop began: a `tcp://` or `tcps://`
    /// connection whose written bytes have not left the machine is then
    /// reset. That first end decides for every later one, on any thread: the
    /// wake a `close` fires itself, and a caller's cancel fired after the
    /// first `close` or the drop began, abandon nothing (that cancel ends the
    /// end's waits at once, and the transport is closed in order). After [`Self::finish`] the transport is
    /// closed.
    ///
    /// The end runs under the sender's lock, as in `finish`
    /// and the drop: the wait for room, and a `tcp://` / `tcps://` close that
    /// waits for its peer (up to twice the round trip, 250 ms to 5 s,
    /// counted over `tcps://` from the last bytes the kernel took, and 5 s
    /// at most in all), hold every other call
    /// on this sender from another thread, a getter or a send, until it
    /// returns. The cancel handle never waits for the lock.
    ///
    /// Poisoned-lock handling: if a prior panic poisoned the inner
    /// mutex, `close` still cancels (waking any parked peer) and skips
    /// the drain/close bookkeeping rather than panicking — parity with
    /// `Drop`.
    pub fn close(&self) {
        // Before this call's own wake and before the lock a parked send
        // holds.
        let ending = self.decide_ending();
        let ended = self.close_waiting_for_room(ending);
        // Also after an end that waited: a closed sender's handle reads as
        // cancelled.
        if let Some(c) = &self.cancel {
            c.wake();
        }
        if ended {
            return;
        }
        if let Ok(mut inner) = self.inner.lock() {
            if inner.closed {
                Ending::Close.apply(&mut inner.transport);
            } else {
                inner.end_quietly(ending);
            }
        }
    }

    /// The close of a sender nobody is parked in, over a transport that
    /// waits for room. `false`: nothing was done, wake and close.
    fn close_waiting_for_room(&self, ending: Ending) -> bool {
        // A held lock may be a parked call of another thread, which only the
        // wake frees. A getter looks the same from here.
        let Ok(mut inner) = self.inner.try_lock() else {
            return false;
        };
        if inner.closed || !ending::begin(&mut inner.transport) {
            return false;
        }
        inner.end_quietly(ending);
        true
    }

    /// The ending of this sender's ends, decided once: the first `close` or
    /// the drop reads it here, before it fires its own cancel, and every
    /// later end gets that answer. A later end must not read the latch
    /// itself: an earlier `close` set it to wake a parked send.
    fn decide_ending(&self) -> Ending {
        let now = ending::at_end_of(self.cancel.as_ref());
        let code = match now {
            Ending::Close => CLOSE,
            Ending::Abandon => ABANDON,
        };
        match self
            .ending
            .compare_exchange(UNDECIDED, code, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => now,
            Err(ABANDON) => Ending::Abandon,
            Err(_) => Ending::Close,
        }
    }

    /// Drain any `pending_bytes`, then close: the counterpart to
    /// [`Self::close`] that reports what it could not deliver. Nothing is
    /// cancelled first, so the drain sends go to the still-live transport and
    /// a tail retained from a prior transient send error is delivered rather
    /// than abandoned.
    ///
    /// The transport is told that the end begins ([`Transport::begin_end`]).
    /// One that bounds its last sends waits for room while the receiver makes
    /// progress; one that does not gets one attempt.
    ///
    /// **Make this call once: its error is final.** The sender has ended, so
    /// there is nothing to retry: after a `finish` that failed, every later
    /// one returns [`TransportError::ExplicitClose`] (kind `Closed`), whose
    /// text says that the first one reported why. After one that succeeded,
    /// and after a `close`, a later one returns `Ok(())`.
    ///
    /// **May block.** On a transport that does not bound the sends of an
    /// end, each drain send can take as long as the
    /// transport's send timeout — unbounded for a blocking transport
    /// with no send timeout (the same bound `Drop`'s best-effort drain
    /// has always had). A watchdog holding [`Self::cancel_handle`] can
    /// unblock a stuck `finish` from another thread: it then returns
    /// [`TransportError::ExplicitClose`].
    ///
    /// # Errors
    ///
    /// As [`crate::Sender::finish`], without `UnsentTail` (the muxer only
    /// makes whole packets) and with the pending TS chunks as the count: a
    /// fired cancel when something the end could have sent was left, then a
    /// failed connection or another error of the transport, then
    /// `Backpressure` when time ran out with a connection in place. As there,
    /// an RTSP push's lost queue is not reported. The sender is marked closed
    /// and the transport closed whatever is returned (`finish` never leaves
    /// the sender half-open), never abandoned, also after the caller's
    /// cancel. A poisoned inner lock surfaces as
    /// [`MuxSenderErrorSource::Transport`] with a `finish`-site message,
    /// matching the send-path poisoning policy.
    ///
    /// The transport's close runs under the sender's lock, as in `close`:
    /// another thread's call on this sender waits behind it.
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_finish` / `tst_managed_mux_sender_finish` — see
    /// `bindings/c/include/tstrans.h`.
    ///
    /// The per-transport `tst_{udp,tcp,rtp,rist}_mux_sender_finish` are
    /// feature-gated (`TST_HAS_UDP` / `_TCP` / `_RTP` / `_RIST`). The
    /// committed header is the `srt,rtp` rendering, which defines the absent
    /// features only in its trailing compatibility block — after those
    /// declarations — so their `#if defined(...)` blocks preprocess away
    /// there. Read them in the header cbindgen generates for the build that
    /// enables them (`target/<profile>/include/tstrans.h`).
    pub fn finish(&self) -> Result<(), MuxSenderError> {
        let mut inner = self.inner.lock().map_err(|_| lock_poisoned("finish"))?;
        if inner.finish_failed {
            return Err(MuxSenderError::ended_before());
        }
        if inner.closed {
            return Ok(());
        }
        ending::begin(&mut inner.transport);
        let r = inner.end(|t| t.finish());
        inner.finish_failed = r.is_err();
        r.map_err(Into::into)
    }

    /// Drop the bytes a failed send retained, without offering them to the
    /// transport. A poisoned lock is recovered.
    #[cfg(feature = "std")]
    pub(crate) fn discard_pending(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.pending_bytes.clear();
        inner.pending_front_sent = 0;
    }

    /// Consume the sender and hand back the owned transport.
    ///
    /// Best-effort: `pending_bytes` retained from a prior transient
    /// transport error are drained first (drain failures abandon them,
    /// matching `close`/`Drop`). The transport is **not** closed — the
    /// caller owns it live and is responsible for shutdown. A sender that
    /// has ended (`finish`, also one that failed, or `close`) hands back the
    /// transport its end closed or abandoned. Nothing is offered to that
    /// transport again: what the end left unsent is dropped. Un-drained
    /// muxer state is discarded. If the inner lock was poisoned the
    /// transport is still returned (poison recovered — mirrors
    /// [`MuxPublisher::finish`](crate::mux_publisher::MuxPublisher::finish)).
    ///
    /// `std` only — the sibling std-only shells (`MuxPublisher`) share
    /// this same shape; the `no_std` sender path has no analogous need
    /// to reclaim a live transport mid-mission.
    #[cfg(feature = "std")]
    pub fn into_inner(self) -> T {
        // MuxSender has a Drop impl, so a plain destructuring move out of
        // `self` is rejected by the compiler (E0509) — go through
        // ManuallyDrop + ptr::read instead. COMPLETENESS: every field of
        // MuxSender must be read exactly once below — re-check against the
        // struct definition when editing (a missed field leaks; a double
        // read double-drops).
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: `this` is ManuallyDrop so Drop::drop never runs; each
        // field is moved out exactly once via ptr::read and `this` is
        // never touched afterwards (not even implicitly — it falls out of
        // scope with no destructor to run).
        let (inner, cancel, _ending, span) = unsafe {
            (
                std::ptr::read(&this.inner),
                std::ptr::read(&this.cancel),
                std::ptr::read(&this.ending),
                std::ptr::read(&this._span),
            )
        };
        drop(cancel);
        let mut inner = inner.into_inner().unwrap_or_else(|e| e.into_inner());
        {
            // Keep the sender's span alive and entered across the final
            // drain so its tracing events still attribute to this
            // MuxSender (dropping the span first would orphan the
            // drain's events).
            let _enter = span.0.enter();
            // An ended sender made its last attempt at its end.
            if !inner.closed {
                let _ = inner.drain_pending();
            }
        }
        drop(span);
        inner.transport
    }

    /// Snapshot of the underlying transport's cancel handle, if it
    /// supports cancellation. Equivalent to what `close()` calls
    /// internally; exposed for callers who want to keep the MuxSender
    /// alive but still have an out-of-band wake-up mechanism.
    ///
    /// # C ABI
    ///
    /// `tst_mux_sender_cancel` — see `bindings/c/include/tstrans.h`.
    pub fn cancel_handle(
        &self,
    ) -> Option<Arc<dyn tst_core::transport::TransportCancel + Send + Sync>> {
        self.cancel.clone()
    }

    #[must_use]
    pub fn is_alive(&self) -> bool {
        // Mutex-poisoning policy (safe-default on poison): poisoned state is not
        // alive. False matches the "wrapper unusable" answer.
        if let Ok(inner) = self.inner.lock() {
            !inner.closed && inner.transport.is_alive()
        } else {
            false
        }
    }
}

impl<T: Transport> Drop for MuxSender<T> {
    fn drop(&mut self) {
        let _enter = self._span.0.enter();
        // Best-effort drain of pending_bytes on drop; what the transport does
        // not take is discarded, with a warning. Gate on `!inner.closed` to mirror Sender::Drop —
        // a prior explicit close() already drained + closed, so close-then-drop
        // would otherwise call transport.close() twice. Idempotent in practice,
        // but the gate keeps the contract consistent across the three shells.
        // The first end's decision, as for `close`.
        let ending = self.decide_ending();
        if let Ok(mut inner) = self.inner.lock()
            && !inner.closed
        {
            ending::begin(&mut inner.transport);
            inner.end_quietly(ending);
        }
        tracing::info!("MuxSender closed");
    }
}

impl<T: Transport> Inner<T> {
    /// Shared body for every `send_*` path: closed-check → drain pending →
    /// `before` (whether a segment was cut) → push (via the caller-supplied closure) → back-pressure sample →
    /// drain muxer. Called with a closure so the push arguments (handles,
    /// PTS, data slices) don't need to be marshalled into a common enum.
    fn push_then_drain(
        &mut self,
        before: impl FnOnce(&mut T) -> Result<bool, TransportError>,
        push: impl FnOnce(&mut Muxer) -> Result<(), MuxError>,
    ) -> Result<(), MuxSenderError> {
        if self.closed {
            return Err(MuxSenderError::from(TransportError::Closed).with_input_consumed(false));
        }
        // A ceiling below one TS packet cannot carry any of this call's
        // output; refuse before the input is touched.
        self.packet_step()
            .map_err(|e| MuxSenderError::from(e).with_input_consumed(false))?;
        // Drain any leftover from a previous failed call first. A failure
        // here happens BEFORE this call's input is touched.
        self.drain_pending()
            .map_err(|e| MuxSenderError::from(e).with_input_consumed(false))?;
        // A video access unit first tells the transport, and a segmenting
        // one cuts here, also ahead of other units; a cut asks the muxer to
        // re-emit PAT/PMT so the unit opens the new segment. A failure here
        // is before this call's input is touched.
        let cut = before(&mut self.transport)
            .map_err(|e| MuxSenderError::from(e).with_input_consumed(false))?;
        if cut {
            self.muxer.request_psi();
        }
        // Push new content. Sample back-pressure between the push (queue at
        // peak) and the drain (queue back to zero).
        let push_result = push(&mut self.muxer);
        self.maybe_warn_backpressure(matches!(push_result, Err(MuxError::BufferFull { .. })));
        push_result.map_err(|e| MuxSenderError::from(e).with_input_consumed(false))?;
        // From here the input is muxed and retained: a failure leaves it in
        // the pending queue, draining exactly once on the next call.
        self.drain_muxer().map_err(|e| e.with_input_consumed(true))
    }

    /// Sample muxer queue depth and emit `tracing::warn!` once when the
    /// back-pressure tier transitions UP (`Ok→Warn` at >=80% of cap, or
    /// `Warn→Overflow` at >=100% of cap). Recovery transitions are
    /// silent. Called between `push_*` and `drain_muxer`, when the
    /// queue is at its peak depth for this `send_*` cycle.
    ///
    /// `push_was_buffer_full` flags the case where the just-attempted
    /// `push_*` returned [`MuxError::BufferFull`]: the queue depth is
    /// unchanged from before the failed push (so it may read below the
    /// cap), but the user-observable signal — a push that didn't fit —
    /// is the overflow transition.
    fn maybe_warn_backpressure(&mut self, push_was_buffer_full: bool) {
        let cap = self.muxer.capacity_packets();
        if cap == 0 {
            return;
        }
        let pending = self.muxer.pending_packets();
        // Integer arithmetic: `pending * 5 >= cap * 4` is exactly
        // `pending / cap >= 0.8`, no f64 dependency, no boundary rounding.
        let new_state = if push_was_buffer_full || pending >= cap {
            BackpressureState::Overflow
        } else if pending.saturating_mul(5) >= cap.saturating_mul(4) {
            BackpressureState::Warn
        } else {
            BackpressureState::Ok
        };
        if new_state > self.last_backpressure_state {
            match new_state {
                BackpressureState::Warn => tracing::warn!(
                    target: "tst_pipeline::mux_sender",
                    pending,
                    cap,
                    "back-pressure approaching cap (>=80%)",
                ),
                BackpressureState::Overflow => tracing::warn!(
                    target: "tst_pipeline::mux_sender",
                    pending,
                    cap,
                    "back-pressure at cap — sends will block or fail",
                ),
                BackpressureState::Ok => {}
            }
        }
        self.last_backpressure_state = new_state;
    }

    /// Drain the muxer's internal buffer and forward each chunk to the
    /// transport. On transport error, captures any unsent chunks into
    /// `pending_bytes` and returns the error. A ceiling below one TS packet
    /// moves all muxer output into `pending_bytes` and returns `TooLarge`.
    fn drain_muxer(&mut self) -> Result<(), MuxSenderError> {
        let max = self.transport.max_payload();
        if max < TS_PACKET_SIZE {
            // `pull` produces nothing into a view smaller than one packet,
            // so the output would sit in the muxer. Retain it in 188-byte
            // chunks: one packet is the smallest unit `pull` emits, and any
            // later ceiling of at least one packet sends each chunk whole.
            self.retain_muxer_output(TS_PACKET_SIZE);
            return Err(TransportError::TooLarge {
                len: TS_PACKET_SIZE,
                max,
            }
            .into());
        }
        // Grow the scratch buffer lazily. The Transport trait does not
        // guarantee a fixed max_payload() across calls, so re-check each
        // time and resize only when the current allocation is too small.
        if self.scratch.len() < max {
            self.scratch.resize(max, 0);
        }
        loop {
            // Cap the view at the CURRENT max_payload — the scratch only
            // grows, so after a max_payload shrink the full buffer would
            // let `pull` produce chunks larger than the transport accepts.
            let n = self.muxer.pull(&mut self.scratch[..max]);
            if n == 0 {
                return Ok(());
            }
            match self.transport.send_bytes(&self.scratch[..n]) {
                Ok(()) => {
                    // Happy path: no allocation needed; bytes are in flight.
                    self.bytes_sent += n as u64;
                    self.packets_sent += 1;
                }
                Err(e) => {
                    // Transport rejected the chunk — buffer it; do NOT count as sent.
                    self.pending_bytes.push_back(self.scratch[..n].to_vec());
                    // Drain any further muxer output into pending_bytes too,
                    // so the muxer's internal buffer doesn't fill up while
                    // transport is unavailable.
                    self.retain_muxer_output(max);
                    return Err(e.into());
                }
            }
        }
    }

    /// Move all muxer output into `pending_bytes` in chunks of at most
    /// `chunk` bytes (`chunk` >= one TS packet).
    fn retain_muxer_output(&mut self, chunk: usize) {
        if self.scratch.len() < chunk {
            self.scratch.resize(chunk, 0);
        }
        loop {
            let n = self.muxer.pull(&mut self.scratch[..chunk]);
            if n == 0 {
                return;
            }
            self.pending_bytes.push_back(self.scratch[..n].to_vec());
        }
    }

    /// The largest whole-packet slice the transport's current ceiling
    /// carries, or `TooLarge` when it cannot carry one TS packet.
    fn packet_step(&self) -> Result<usize, TransportError> {
        let max = self.transport.max_payload();
        if max < TS_PACKET_SIZE {
            return Err(TransportError::TooLarge {
                len: TS_PACKET_SIZE,
                max,
            });
        }
        Ok(max / TS_PACKET_SIZE * TS_PACKET_SIZE)
    }

    /// Send the pending chunks oldest first, each from `pending_front_sent`
    /// in whole-packet slices that fit the transport's current ceiling.
    /// Returns on the first failure; the accepted prefix of the front chunk
    /// is never sent again.
    fn drain_pending(&mut self) -> Result<(), TransportError> {
        while let Some(chunk) = self.pending_bytes.front() {
            let step = self.packet_step()?;
            let start = self.pending_front_sent;
            let end = chunk.len().min(start + step);
            self.transport.send_bytes(&chunk[start..end])?;
            // Only count after successful send.
            self.bytes_sent += (end - start) as u64;
            self.packets_sent += 1;
            if end == chunk.len() {
                self.pending_bytes.pop_front();
                self.pending_front_sent = 0;
            } else {
                self.pending_front_sent = end;
            }
        }
        Ok(())
    }

    /// The sender's end, shared by `finish`, `close` and drop: one pass over
    /// the pending chunks, then the sender is closed and the transport with
    /// it (`end_transport`). The caller has told the transport that the end
    /// begins, or that it does not wait.
    fn end(
        &mut self,
        end_transport: impl FnOnce(&mut T) -> Result<(), TransportError>,
    ) -> Result<(), TransportError> {
        let sent = self.drain_pending();
        self.closed = true;
        let cancelled = self
            .transport
            .cancel_handle()
            .is_some_and(|c| c.is_cancelled());
        let ended = end_transport(&mut self.transport);
        let left = self.pending_bytes.len();
        ending::report(sent, ended, left, "chunk", cancelled, self.taken_alive)
    }

    /// [`Self::end`] for `close` and drop: what is left makes one warning.
    fn end_quietly(&mut self, ending: Ending) {
        let ended = self.end(|t| {
            ending.apply(t);
            Ok(())
        });
        if ended.is_err() {
            tracing::warn!(
                chunks = self.pending_bytes.len(),
                "MuxSender closed with TS chunks the transport did not take"
            );
        }
    }
}

/// Error returned by [`MuxSender`] methods.
///
/// # Categorization
///
/// Bindings categorize failures via [`Self::kind`] (one of 6
/// [`ShellErrorKind`] variants); power users inspect [`Self::source`]
/// for the typed inner error.
///
/// # Reachable kinds
///
/// `MuxSender` can produce: `ConfigInvalid`, `InputMalformed`,
/// `Backpressure`, `TransportBroken`, `Closed`. `EndOfStream` is
/// receiver-only.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
#[error("MuxSender error ({kind:?}): {}", ending::text(*.ended_before, .source))]
pub struct MuxSenderError {
    /// Categorical reason for this failure.
    pub kind: ShellErrorKind,
    /// Typed inner error (the actual `MuxError` or `TransportError`
    /// instance produced by the underlying muxer / transport).
    #[source]
    pub source: MuxSenderErrorSource,
    /// Whether THIS call's input was consumed by the muxer.
    ///
    /// - `Some(false)` — not consumed; retrying the same input cannot
    ///   duplicate data.
    /// - `Some(true)` — consumed: muxed and retained in the pending
    ///   queue (drains exactly once on the next `send_*`); do NOT push
    ///   the same input again.
    /// - `None` — the error did not originate from a `send_*` input
    ///   path (e.g. a poisoned internal lock; state indeterminate).
    pub input_consumed: Option<bool>,
    /// A `finish` after one that failed.
    pub(crate) ended_before: bool,
}

impl MuxSenderError {
    /// What every [`MuxSender::finish`] after a failed one returns.
    fn ended_before() -> Self {
        Self {
            ended_before: true,
            ..TransportError::ExplicitClose.into()
        }
    }

    pub(crate) fn with_input_consumed(mut self, consumed: bool) -> Self {
        self.input_consumed = Some(consumed);
        self
    }
}

/// Typed source enum for [`MuxSenderError`]. One variant per error type
/// the underlying `MuxSender` internals can produce.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum MuxSenderErrorSource {
    #[error(transparent)]
    Mux(#[from] MuxError),
    #[error(transparent)]
    Transport(#[from] TransportError),
}

impl From<MuxError> for MuxSenderError {
    fn from(e: MuxError) -> Self {
        Self {
            kind: coarsen(kind_of_mux(&e)),
            source: MuxSenderErrorSource::Mux(e),
            input_consumed: None,
            ended_before: false,
        }
    }
}

impl From<TransportError> for MuxSenderError {
    fn from(e: TransportError) -> Self {
        Self {
            kind: coarsen(kind_of_transport(&e, crate::shell_error::Direction::Send)),
            source: MuxSenderErrorSource::Transport(e),
            input_consumed: None,
            ended_before: false,
        }
    }
}

impl crate::shell_error::ShellError for MuxSenderError {
    fn kind(&self) -> ShellErrorKind {
        self.kind
    }

    fn errno_code(&self) -> Option<i32> {
        match &self.source {
            MuxSenderErrorSource::Transport(t) => crate::shell_error::errno_code_from_transport(t),
            MuxSenderErrorSource::Mux(_) => None,
        }
    }
}

#[cfg(test)]
mod multi_stream_tests {
    use super::*;
    use alloc::string::ToString;
    use tst_core::mpegts::mux::{
        AudioCodec, KlvStreamType, MuxStreamKind, MuxerProgramConfigBuilder, SubtitleCodec,
        VideoCodec,
    };
    use tst_core::transport::{Transport, TransportError};

    /// In-memory transport that records every byte sent.
    struct MemTransport {
        bytes: std::sync::Mutex<Vec<u8>>,
        alive: std::sync::atomic::AtomicBool,
    }
    impl MemTransport {
        fn new() -> Self {
            Self {
                bytes: std::sync::Mutex::new(Vec::new()),
                alive: std::sync::atomic::AtomicBool::new(true),
            }
        }
    }
    impl Transport for MemTransport {
        fn send_bytes(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
            self.bytes.lock().unwrap().extend_from_slice(bytes);
            Ok(())
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn close(&mut self) {
            self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        fn is_alive(&self) -> bool {
            self.alive.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[test]
    fn sender_video_handles_returns_one_per_configured_video_stream() {
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x1011, VideoCodec::H264);
            prog.add_video(0x1021, VideoCodec::H264);
            prog.add_klv(0x1031, KlvStreamType::PrivateData, false);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        assert_eq!(s.video_handles().len(), 2);
        assert_eq!(s.klv_handles().len(), 1);
    }

    #[test]
    fn sender_send_video_to_routes_through() {
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x1011, VideoCodec::H264);
            prog.add_video(0x1021, VideoCodec::H264);
            prog.add_klv(0x1031, KlvStreamType::PrivateData, false);
            prog.pcr_pid(0x1011);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let wire = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = MuxSender::new(SnoopTransport(wire.clone()), cfg).unwrap();
        let ir = s.video_handles()[1];
        let nal = [0x00, 0x00, 0x00, 0x01, 0x67, 0xBB];
        s.send_video_to(ir, &nal, Pts90khz::new(0), true).unwrap();
        drop(s);
        let bytes = wire.lock().unwrap();
        assert_eq!(bytes.len() % 188, 0, "whole TS packets only");
        // A PES start (payload_unit_start_indicator) on each PID tells which
        // stream the access unit went to; PAT/PMT live on other PIDs.
        let starts_on = |want: u16| {
            bytes.chunks_exact(188).any(|p| {
                let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
                pid == want && p[1] & 0x40 != 0
            })
        };
        assert!(starts_on(0x1021), "the AU must start a PES on PID 0x1021");
        assert!(!starts_on(0x1011), "no PES may start on PID 0x1011");
    }

    /// Collects every byte sent to it behind a shared handle — unlike
    /// `MemTransport`, the MISP round-trip tests below need to read the
    /// bytes back out *after* the `MuxSender` (which owns the transport) is
    /// dropped, hence the `Arc<Mutex<..>>` instead of an owned buffer.
    struct SnoopTransport(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl Transport for SnoopTransport {
        fn send_bytes(&mut self, b: &[u8]) -> Result<(), TransportError> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(())
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn close(&mut self) {}
        fn is_alive(&self) -> bool {
            true
        }
    }

    /// AUD + SPS + PPS + IDR — canonical H.264 keyframe AU, used by the MISP
    /// round-trip tests below.
    fn h264_keyframe_au() -> Vec<u8> {
        fn nal(nal_type: u8, nri: u8, body: &[u8]) -> Vec<u8> {
            let mut v = vec![0x00, 0x00, 0x00, 0x01, (nri << 5) | nal_type];
            v.extend_from_slice(body);
            v
        }
        let mut au = Vec::new();
        au.extend(nal(9, 0b00, &[0xF0])); // AUD
        au.extend(nal(7, 0b11, &[0x42, 0xC0, 0x28])); // SPS
        au.extend(nal(8, 0b11, &[0xCE, 0x38])); // PPS
        au.extend(nal(5, 0b11, &[0x88, 0x84, 0x0A])); // IDR
        au
    }

    /// Shared body for the two MISP round-trip tests below: mux a keyframe
    /// AU carrying a MISP timestamp — via `send_video_misp_to`, or
    /// `send_video_misp_to_with_dts` when `dts` is `Some` — then demux the
    /// wire bytes and assert the timestamp survives the round trip.
    fn assert_misp_round_trips(dts: Option<Pts90khz>) {
        use tst_core::codec::misp_time::MispTimestamp;
        use tst_core::mpegts::demux::event::{DemuxEvent, SamplePayload};
        use tst_core::mpegts::demux::{Demuxer, DemuxerConfig};

        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x1011, VideoCodec::H264);
            prog.pcr_pid(0x1011);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };

        // Collect transport bytes via snoop transport.
        let snoop = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let s = MuxSender::new(SnoopTransport(snoop.clone()), cfg).unwrap();
        let handle = s.video_handles()[0];

        let nal = h264_keyframe_au();
        let misp = MispTimestamp::micros(0x0102_0304_0506_0708, 0x1F);
        let pts = Pts90khz::new(90_000);
        match dts {
            Some(dts) => s
                .send_video_misp_to_with_dts(handle, &nal, pts, dts, true, &misp)
                .unwrap(),
            None => s
                .send_video_misp_to(handle, &nal, pts, true, &misp)
                .unwrap(),
        }
        drop(s);

        // Demux the captured TS bytes and extract the MISP timestamp.
        let ts_bytes = snoop.lock().unwrap().clone();
        let mut demuxer = Demuxer::with_config(DemuxerConfig::builder().build());
        let mut found_misp: Option<MispTimestamp> = None;
        demuxer.feed(&ts_bytes).unwrap();
        demuxer.flush();
        loop {
            match demuxer.next_event() {
                Some(DemuxEvent::Sample {
                    payload: SamplePayload::Video { raw, .. },
                    ..
                }) => {
                    let extracted = tst_core::codec::misp_time::extract(
                        &raw,
                        tst_core::mpegts::mux::VideoCodec::H264,
                    )
                    .unwrap();
                    if extracted.is_some() {
                        found_misp = extracted;
                        break;
                    }
                }
                Some(_) => {}
                None => break,
            }
        }
        let recovered = found_misp.expect("MISP timestamp must be present in demuxed AU");
        assert_eq!(recovered.value, misp.value, "timestamp value mismatch");
        assert_eq!(
            recovered.time_status, misp.time_status,
            "status byte mismatch"
        );
    }

    /// `send_video_misp_to` splices the ST 0604 SEI and emits valid TS bytes
    /// that can be demuxed; `misp_time::extract` recovers the timestamp.
    #[test]
    fn sender_send_video_misp_to_recovers_timestamp() {
        assert_misp_round_trips(None);
    }

    #[test]
    fn sender_send_video_misp_to_with_dts_recovers_timestamp() {
        // DTS strictly less than PTS.
        assert_misp_round_trips(Some(Pts90khz::new(87_000)));
    }

    #[test]
    fn stats_starts_with_per_stream_entries_for_configured_streams() {
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            prog.add_klv(0x101, KlvStreamType::PrivateData, false);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        let st = s.stats();
        assert_eq!(st.bytes_sent, 0);
        assert_eq!(st.packets_sent, 0);
        assert_eq!(st.pending_bytes_queued, 0);
        assert_eq!(st.pending_chunks_queued, 0);
        assert_eq!(st.per_stream.len(), 2);
        assert!(st.per_stream.contains_key(&0x100));
    }

    #[test]
    fn stats_count_video_pushes() {
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            prog.add_klv(0x101, KlvStreamType::PrivateData, false);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        let nal: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x67, 0xBB];
        s.send_video(nal, Pts90khz::new(0), true).unwrap();
        let st = s.stats();
        assert_eq!(st.per_stream[&0x100].items, 1);
        assert_eq!(st.per_stream[&0x100].bytes, nal.len() as u64);
        assert!(st.bytes_sent > 0);
        assert!(st.packets_sent > 0);
    }

    #[test]
    fn stats_report_the_muxers_late_metadata_pushes() {
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            prog.add_klv(0x101, KlvStreamType::SynchronousMetadata, true);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        let nal: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x67, 0xBB];
        s.send_video(nal, Pts90khz::new(90_000), true).unwrap();
        // The PCR is at 81 000 now; a KLV unit stamped before it is late.
        s.send_klv(&[0x06, 0x0E, 0x2B, 0x34], Pts90khz::new(36_000), 0)
            .unwrap();
        assert_eq!(s.stats().late_metadata_pushes, 1);
    }

    #[test]
    fn reset_stats_zeros_counters_keeps_per_stream() {
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            prog.add_klv(0x101, KlvStreamType::PrivateData, false);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        let nal: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x67, 0xBB];
        s.send_video(nal, Pts90khz::new(0), true).unwrap();
        s.reset_stats();
        let st = s.stats();
        assert_eq!(st.bytes_sent, 0);
        assert_eq!(st.packets_sent, 0);
        assert_eq!(st.per_stream.len(), 2);
        assert_eq!(st.per_stream[&0x100].items, 0);
    }

    #[test]
    fn send_audio_pushes_through_pipeline() {
        // Single program, video + one audio stream. The bare send_audio
        // shorthand resolves because total_audio == 1 across the muxer.
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            prog.add_audio(0x200, AudioCodec::Aac);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        // Synthetic audio frame bytes — the muxer doesn't validate the
        // codec payload here, so any non-empty buffer suffices.
        let frames = vec![0xFFu8; 64];
        s.send_audio(&frames, Pts90khz::new(90_000)).unwrap();
        let st = s.stats();
        assert_eq!(st.per_stream[&0x200].items, 1);
        assert_eq!(st.per_stream[&0x200].bytes, frames.len() as u64);
        assert!(st.bytes_sent > 0);
        assert!(st.packets_sent > 0);
    }

    #[test]
    fn send_audio_to_routes_by_handle() {
        // Two audio streams — bare send_audio would reject with
        // AmbiguousTarget; send_audio_to disambiguates via handle.
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            prog.add_audio(0x200, AudioCodec::Aac);
            prog.add_audio(0x201, AudioCodec::Mp2);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        let handles = s.audio_handles();
        assert_eq!(handles.len(), 2);
        let frames = vec![0xAAu8; 32];
        s.send_audio_to(handles[1], &frames, Pts90khz::new(90_000))
            .unwrap();
        let st = s.stats();
        assert_eq!(st.per_stream[&0x201].items, 1);
        assert_eq!(st.per_stream[&0x200].items, 0);
        assert!(s.is_alive());
    }

    #[test]
    fn send_subtitle_pushes_through_pipeline() {
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            prog.add_subtitle(0x300, SubtitleCodec::WebVttInTs);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        // A minimal WebVTT-in-TS cue body (the muxer doesn't validate
        // contents — it just frames the bytes into a PES).
        let cue = b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nhello\n";
        s.send_subtitle(cue, Pts90khz::new(90_000)).unwrap();
        let st = s.stats();
        assert_eq!(st.per_stream[&0x300].items, 1);
        assert_eq!(st.per_stream[&0x300].bytes, cue.len() as u64);
        assert!(st.bytes_sent > 0);
        assert!(st.packets_sent > 0);
    }

    #[test]
    fn send_subtitle_to_routes_by_handle() {
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            prog.add_subtitle(0x300, SubtitleCodec::WebVttInTs);
            prog.add_subtitle(0x301, SubtitleCodec::WebVttInTs);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        let handles = s.subtitle_handles();
        assert_eq!(handles.len(), 2);
        let cue = b"WEBVTT\n\n00:00:03.000 --> 00:00:04.000\nrouted\n";
        s.send_subtitle_to(handles[1], cue, Pts90khz::new(90_000))
            .unwrap();
        let st = s.stats();
        assert_eq!(st.per_stream[&0x301].items, 1);
        assert_eq!(st.per_stream[&0x300].items, 0);
        assert!(s.is_alive());
    }

    #[test]
    fn send_data_pushes_through_pipeline() {
        // Single program, video + one data stream. The bare send_data
        // shorthand resolves because total_data == 1 across the muxer.
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            prog.add_data(0x1100, 0xF0, /*carries_pts=*/ true);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        // Synthetic payload bytes — data streams are a pass-through, so
        // any non-empty buffer suffices.
        let payload = vec![0x42u8; 64];
        s.send_data(&payload, Pts90khz::new(90_000)).unwrap();
        let st = s.stats();
        assert_eq!(st.per_stream[&0x1100].items, 1);
        assert_eq!(st.per_stream[&0x1100].bytes, payload.len() as u64);
        assert!(st.bytes_sent > 0);
        assert!(st.packets_sent > 0);
    }

    #[test]
    fn send_data_to_routes_by_handle() {
        // Two data streams — bare send_data would reject with
        // AmbiguousTarget; send_data_to disambiguates via handle.
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            prog.add_data(0x1100, 0xF0, /*carries_pts=*/ true);
            prog.add_data(0x1101, 0xF1, /*carries_pts=*/ true);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        let handles = s.data_handles();
        assert_eq!(handles.len(), 2);
        let payload = vec![0x42u8; 32];
        s.send_data_to(handles[1], &payload, Pts90khz::new(90_000))
            .unwrap();
        let st = s.stats();
        assert_eq!(st.per_stream[&0x1101].items, 1);
        assert_eq!(st.per_stream[&0x1100].items, 0);
        assert!(s.is_alive());
    }

    #[test]
    fn send_data_rejects_oversized_payload() {
        // 70_000 bytes overflows PES_packet_length (ceiling 65527 with
        // PTS); the muxer's DataTooLarge must pass through the shell's
        // error wrapping intact.
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            prog.add_data(0x1100, 0xF0, /*carries_pts=*/ true);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        let payload = vec![0x42u8; 70_000];
        let err = s.send_data(&payload, Pts90khz::new(0)).unwrap_err();
        match err.source {
            MuxSenderErrorSource::Mux(MuxError::DataTooLarge { size: 70_000, .. }) => {}
            other => panic!("expected DataTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn sender_send_video_rejects_when_multiple_video_streams_configured() {
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x1011, VideoCodec::H264);
            prog.add_video(0x1021, VideoCodec::H264);
            prog.add_klv(0x1031, KlvStreamType::PrivateData, false);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = MuxSender::new(MemTransport::new(), cfg).unwrap();
        let nal = [0x00, 0x00, 0x00, 0x01, 0x67];
        let err = s.send_video(&nal, Pts90khz::new(0), true).unwrap_err();
        match err.source {
            MuxSenderErrorSource::Mux(MuxError::AmbiguousTarget {
                kind: MuxStreamKind::Video,
                count: 2,
            }) => {}
            other => panic!("expected AmbiguousTarget, got {other:?}"),
        }
    }

    /// Transport that errors the first N send_bytes calls (back-pressure
    /// simulation), then accepts. Captured bytes are exposed via an external
    /// Arc<Mutex<Vec<u8>>> snoop slot since MuxSender takes the transport by
    /// value (MemTransport above isn't observable post-construction).
    struct BackpressureOnce {
        fail_remaining: std::sync::atomic::AtomicUsize,
        bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }
    impl BackpressureOnce {
        fn new(fail_first: usize, snoop: std::sync::Arc<std::sync::Mutex<Vec<u8>>>) -> Self {
            Self {
                fail_remaining: std::sync::atomic::AtomicUsize::new(fail_first),
                bytes: snoop,
            }
        }
    }
    impl Transport for BackpressureOnce {
        fn send_bytes(&mut self, b: &[u8]) -> Result<(), TransportError> {
            let prev = self
                .fail_remaining
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            if prev > 0 {
                return Err(TransportError::Backpressure {
                    msg: "backpressure-once".to_string(),
                    errno_code: None,
                });
            }
            self.bytes.lock().unwrap().extend_from_slice(b);
            Ok(())
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn close(&mut self) {}
        fn is_alive(&self) -> bool {
            true
        }
    }

    #[test]
    fn finish_drains_pending_bytes() {
        // The lossless explicit-shutdown path: finish() must drain pending_bytes
        // before marking closed — close() is the prompt/lossy primitive
        // and deliberately does not make this guarantee.
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        // Snoop slot exposes BackpressureOnce's captured bytes externally.
        let snoop = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        // Fail first send_bytes: forces the muxer's emitted bundle to land in
        // pending_bytes (Inner::drain_muxer reacts to TransportError::Backpressure).
        let transport = BackpressureOnce::new(1, snoop.clone());
        let sender = MuxSender::new(transport, cfg).unwrap();

        // Minimal Annex-B H.264 IDR NAL.
        let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 0xBB];
        // First send: muxer emits a bundle, transport rejects, bundle lands
        // in pending_bytes. send_video returns Err(Backpressure) — ignore;
        // the relevant assertion is about close's post-condition.
        let _ = sender.send_video(&nal, Pts90khz::new(0), true);

        sender
            .finish()
            .expect("drain succeeds on the healed transport");

        let captured = snoop.lock().unwrap().len();
        assert!(
            captured > 0,
            "MuxSender::finish must drain pending_bytes; captured = {captured}"
        );
    }

    /// finish() on a transport that never heals surfaces the drain error
    /// and still leaves the sender closed (never half-open).
    #[test]
    fn finish_surfaces_drain_failure_and_closes() {
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let snoop = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        // Fails every send: the seeded pending bytes can never drain.
        let transport = BackpressureOnce::new(usize::MAX, snoop.clone());
        let sender = MuxSender::new(transport, cfg).unwrap();
        let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 0xBB];
        let _ = sender.send_video(&nal, Pts90khz::new(0), true);

        let res = sender.finish();
        assert!(res.is_err(), "drain failure must surface, got {res:?}");
        assert!(
            !sender.is_alive(),
            "finish must close even on drain failure"
        );
        assert!(snoop.lock().unwrap().is_empty());
        // The report is made once; a second call never reads as success.
        assert_eq!(sender.finish().unwrap_err().kind, ShellErrorKind::Closed);
    }

    /// Transport whose sends BLOCK until its cancel handle fires — the
    /// blocking-transport-with-pending shape (a ManagedTransport
    /// mid-reconnect after pending_bytes was seeded). close() must return
    /// promptly by cancelling first; a drain-first close() hangs here
    /// indefinitely.
    struct BlocksUntilCancelled {
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        fail_first: std::sync::atomic::AtomicUsize,
        blocked_too_long: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    struct FlagCancel(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl tst_core::transport::TransportCancel for FlagCancel {
        fn cancel(&self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        fn is_cancelled(&self) -> bool {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }
    impl Transport for BlocksUntilCancelled {
        fn send_bytes(&mut self, _b: &[u8]) -> Result<(), TransportError> {
            use std::sync::atomic::Ordering;
            if self.fail_first.fetch_sub(1, Ordering::SeqCst) > 0 {
                return Err(TransportError::Backpressure {
                    msg: "seed pending".into(),
                    errno_code: None,
                });
            }
            // Block until cancelled; bail after 10 s so a regression fails
            // the test instead of hanging the runner.
            let start = std::time::Instant::now();
            while !self.cancelled.load(Ordering::SeqCst) {
                if start.elapsed() > std::time::Duration::from_secs(10) {
                    self.blocked_too_long.store(true, Ordering::SeqCst);
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(TransportError::Broken {
                msg: "cancelled".into(),
                errno_code: None,
                cause: BrokenCause::Unspecified,
            })
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn close(&mut self) {}
        fn is_alive(&self) -> bool {
            true
        }
        fn cancel_handle(
            &self,
        ) -> Option<std::sync::Arc<dyn tst_core::transport::TransportCancel + Send + Sync>>
        {
            Some(std::sync::Arc::new(FlagCancel(self.cancelled.clone())))
        }
    }

    #[test]
    fn close_returns_promptly_on_blocking_transport_with_pending() {
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let blocked_too_long = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let transport = BlocksUntilCancelled {
            cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fail_first: std::sync::atomic::AtomicUsize::new(1),
            blocked_too_long: blocked_too_long.clone(),
        };
        let sender = MuxSender::new(transport, cfg).unwrap();
        let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 0xBB];
        // Seed pending_bytes via the transient failure.
        let _ = sender.send_video(&nal, Pts90khz::new(0), true);

        let t0 = std::time::Instant::now();
        sender.close();
        let elapsed = t0.elapsed();
        assert!(
            !blocked_too_long.load(std::sync::atomic::Ordering::SeqCst),
            "close() drained against an un-cancelled blocking transport"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "close() must be prompt, took {elapsed:?}"
        );
    }
}

#[cfg(test)]
mod input_consumed_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use tst_core::mpegts::mux::{MuxerProgramConfigBuilder, VideoCodec};

    /// Transport that fails while `failing` is set; delivers otherwise.
    struct SwitchableTransport {
        failing: Arc<AtomicBool>,
        sink: Arc<Mutex<Vec<u8>>>,
    }
    impl Transport for SwitchableTransport {
        fn send_bytes(&mut self, b: &[u8]) -> Result<(), TransportError> {
            if self.failing.load(Ordering::SeqCst) {
                return Err(TransportError::Backpressure {
                    msg: "test outage".into(),
                    errno_code: None,
                });
            }
            self.sink.lock().unwrap().extend_from_slice(b);
            Ok(())
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn close(&mut self) {}
        fn is_alive(&self) -> bool {
            true
        }
    }

    fn cfg() -> MuxerConfig {
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x1011, VideoCodec::H264);
        prog.pcr_pid(0x1011);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        b.build().unwrap()
    }

    fn mk_sender(
        failing: Arc<AtomicBool>,
        sink: Arc<Mutex<Vec<u8>>>,
    ) -> MuxSender<SwitchableTransport> {
        MuxSender::new(SwitchableTransport { failing, sink }, cfg()).unwrap()
    }

    const NAL: [u8; 6] = [0x00, 0x00, 0x00, 0x01, 0x67, 0xBB];

    #[test]
    fn tick_drains_pcr_only_packet_to_transport() {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let s = mk_sender(Arc::new(AtomicBool::new(false)), sink.clone());
        s.tick(1, Pts90khz::new(90_000)).unwrap();
        let sent = sink.lock().unwrap().clone();
        assert_eq!(sent.len(), 3 * 188, "PAT, PMT, PCR-only");
        let pcr_only = &sent[2 * 188..];
        assert_eq!(pcr_only[3] & 0x30, 0x20);
        assert_eq!(pcr_only[5], 0x10);
        let err = s.tick(7, Pts90khz::new(90_000)).unwrap_err();
        assert!(matches!(
            err.source,
            MuxSenderErrorSource::Mux(MuxError::ProgramNotFound { program_number: 7 })
        ));
        assert_eq!(err.input_consumed, Some(false));
    }

    /// Phase-2 failure: input muxed, then its bytes fail to send →
    /// `Some(true)`. After healing, the NEXT call drains it exactly once.
    #[test]
    fn transport_failure_after_mux_reports_consumed() {
        let failing = Arc::new(AtomicBool::new(true));
        let sink = Arc::new(Mutex::new(Vec::new()));
        let s = mk_sender(failing.clone(), sink.clone());

        let err = s.send_video(&NAL, Pts90khz::new(0), true).unwrap_err();
        assert_eq!(err.input_consumed, Some(true));

        failing.store(false, Ordering::SeqCst);
        s.send_video(&NAL, Pts90khz::new(3000), true).unwrap();
        // Both AUs delivered, the retained one exactly once: the sink holds
        // what a plain muxer makes of the same two pushes.
        let mut reference = Muxer::new(cfg()).unwrap();
        let mut expected = Vec::new();
        for pts in [0, 3000] {
            reference
                .push_video(&NAL, Pts90khz::new(pts), true)
                .unwrap();
            let mut buf = vec![0u8; 188 * reference.pending_packets() as usize];
            let n = reference.pull(&mut buf);
            expected.extend_from_slice(&buf[..n]);
        }
        assert_eq!(*sink.lock().unwrap(), expected);
    }

    /// Phase-1 failure: retained bytes fail to drain BEFORE the new input
    /// is touched → `Some(false)`; retrying the same input later loses
    /// nothing and duplicates nothing.
    #[test]
    fn drain_phase_failure_reports_not_consumed() {
        let failing = Arc::new(AtomicBool::new(true));
        let sink = Arc::new(Mutex::new(Vec::new()));
        let s = mk_sender(failing.clone(), sink.clone());

        // Seed pending: first call consumes input, fails sending it.
        let e1 = s.send_video(&NAL, Pts90khz::new(0), true).unwrap_err();
        assert_eq!(e1.input_consumed, Some(true));
        // Second call fails in the pending drain — its input NOT consumed.
        let e2 = s.send_video(&NAL, Pts90khz::new(3000), true).unwrap_err();
        assert_eq!(e2.input_consumed, Some(false));
    }

    /// Mux-source rejection is atomic → `Some(false)`.
    #[test]
    fn mux_error_reports_not_consumed() {
        let failing = Arc::new(AtomicBool::new(false));
        let sink = Arc::new(Mutex::new(Vec::new()));
        let s = mk_sender(failing, sink);
        // No KLV stream is configured on `mk_sender`'s program → rejected
        // with `MuxError::NoKlvStreamsConfigured` before any state
        // mutation (checked first thing in `Muxer::push_klv`).
        let err = s.send_klv(&[0u8; 4], Pts90khz::new(0), 0).unwrap_err();
        assert_eq!(err.input_consumed, Some(false));
    }

    /// Closed sender → `Some(false)`.
    #[test]
    fn closed_reports_not_consumed() {
        let failing = Arc::new(AtomicBool::new(false));
        let sink = Arc::new(Mutex::new(Vec::new()));
        let s = mk_sender(failing, sink);
        s.close();
        let err = s.send_video(&NAL, Pts90khz::new(0), true).unwrap_err();
        assert_eq!(err.input_consumed, Some(false));
    }
}

#[cfg(test)]
mod cancel_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tst_core::mpegts::mux::{KlvStreamType, MuxerProgramConfigBuilder, VideoCodec};
    use tst_core::transport::{Transport, TransportCancel, TransportError};

    /// Mock transport whose send_bytes blocks (parks) until cancel is
    /// triggered, simulating libsrt's send buffer being full.
    struct ParkableTransport {
        cancelled: Arc<AtomicBool>,
    }
    struct ParkableCancel {
        cancelled: Arc<AtomicBool>,
    }
    impl TransportCancel for ParkableCancel {
        fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
        }
        fn is_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::SeqCst)
        }
    }
    impl Transport for ParkableTransport {
        fn send_bytes(&mut self, _: &[u8]) -> Result<(), TransportError> {
            // Spin-park until cancelled, then return Broken.
            for _ in 0..1000 {
                if self.cancelled.load(Ordering::SeqCst) {
                    return Err(TransportError::Broken {
                        msg: "cancelled".into(),
                        errno_code: None,
                        cause: BrokenCause::Unspecified,
                    });
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(TransportError::Broken {
                msg: "test timeout (cancel never fired)".into(),
                errno_code: None,
                cause: BrokenCause::Unspecified,
            })
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn close(&mut self) {
            self.cancelled.store(true, Ordering::SeqCst);
        }
        fn is_alive(&self) -> bool {
            !self.cancelled.load(Ordering::SeqCst)
        }
        fn cancel_handle(&self) -> Option<std::sync::Arc<dyn TransportCancel + Send + Sync>> {
            Some(std::sync::Arc::new(ParkableCancel {
                cancelled: self.cancelled.clone(),
            }))
        }
    }

    /// `close()` from another thread unblocks a sender thread parked
    /// inside `send_video()`. Without cancel-first, the close call would
    /// itself block on the inner Mutex held by the parked sender.
    #[test]
    fn close_unblocks_parked_sender_thread() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_video(0x100, VideoCodec::H264);
            prog.add_klv(0x101, KlvStreamType::PrivateData, false);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let s = Arc::new(
            MuxSender::new(
                ParkableTransport {
                    cancelled: cancelled.clone(),
                },
                cfg,
            )
            .unwrap(),
        );
        let s_send = s.clone();

        let nal = vec![0x00, 0x00, 0x00, 0x01, 0x67, 0xBB];
        let send_thread =
            std::thread::spawn(move || s_send.send_video(&nal, Pts90khz::new(0), true));

        // Give the send thread a moment to grab the lock and park.
        std::thread::sleep(std::time::Duration::from_millis(50));

        // close() must NOT itself block on the inner Mutex; it cancels
        // first, the parked send returns Broken, then close lock-acquires.
        let close_start = std::time::Instant::now();
        s.close();
        let close_elapsed = close_start.elapsed();

        // Allow generous slack: the send thread sleeps 1ms between
        // checks, so the parked send returns within ~5ms after cancel.
        assert!(
            close_elapsed < std::time::Duration::from_millis(200),
            "close() blocked for {close_elapsed:?} — should have been near-instant via cancel"
        );

        let result = send_thread.join().unwrap();
        assert!(matches!(
            result,
            Err(ref err) if err.kind == ShellErrorKind::TransportBroken
        ));
    }

    /// Transport that panics on every `send_bytes` call. Used to poison
    /// the inner `Mutex<Inner<T>>` by triggering a panic with the lock
    /// held (the `MutexGuard` drops during unwinding, auto-poisoning).
    struct PanicOnSend;
    impl Transport for PanicOnSend {
        fn send_bytes(&mut self, _b: &[u8]) -> Result<(), TransportError> {
            panic!("intentional poison-the-lock panic for poisoned-lock test")
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn close(&mut self) {}
        fn is_alive(&self) -> bool {
            true
        }
    }

    /// Build a `MuxerConfig` with one stream of every type under program 1.
    /// Shared configuration for the poisoned-lock regression tests (also
    /// used by the send-wrapper forwarding test) — stream handle indices are
    /// deterministic for a given config layout, so those tests can use
    /// handles snapshotted from any sender built from this config.
    fn all_streams_config() -> MuxerConfig {
        use tst_core::mpegts::mux::{AudioCodec, KlvStreamType, SubtitleCodec};
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x100, VideoCodec::H264);
        prog.add_klv(0x101, KlvStreamType::PrivateData, false);
        prog.add_audio(0x102, AudioCodec::Aac);
        prog.add_subtitle(0x103, SubtitleCodec::WebVttInTs);
        prog.add_data(0x104, 0xF0, /*carries_pts=*/ true);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        b.build().unwrap()
    }

    /// Create a `MuxSender<PanicOnSend>` whose inner mutex has been
    /// poisoned. Poison mechanism: a spawned thread calls `send_video`
    /// which reaches `transport.send_bytes`, which panics while holding
    /// the `MutexGuard`, auto-poisoning `Inner` during stack unwinding.
    ///
    /// The returned `Arc` is shared-ownership so callers can invoke
    /// methods on the already-poisoned value without taking ownership.
    fn poison_sender() -> Arc<MuxSender<PanicOnSend>> {
        let sender = Arc::new(MuxSender::new(PanicOnSend, all_streams_config()).unwrap());
        let s = sender.clone();
        let h = std::thread::spawn(move || {
            // Minimal Annex-B IDR NAL — the muxer emits TS packets into
            // drain_muxer, which calls send_bytes, which panics.
            let nal = [0x00, 0x00, 0x00, 0x01, 0x67, 0xBB];
            let _ = s.send_video(&nal, Pts90khz::new(0), true);
        });
        let _ = h.join(); // panics; inner is now poisoned
        sender
    }

    /// Explicit `close()` on a `MuxSender` whose inner mutex was poisoned by
    /// a panic-during-send must NOT itself panic — it returns silently via
    /// the `if let Ok` branch, matching `Drop`'s graceful poisoned-lock
    /// catch.
    #[test]
    fn close_does_not_panic_on_poisoned_lock() {
        // Surviving the call IS the assertion.
        poison_sender().close();
    }

    /// Every `send_*` names its own site in the poisoned-lock message,
    /// exactly. `contains("send_video")` would also accept `send_video_to…`,
    /// so the message is compared whole.
    // std::sync::Mutex poisoning; the no_std spin ShellMutex cannot poison.
    #[cfg(feature = "std")]
    #[test]
    fn poisoned_lock_names_every_send_site_exactly() {
        use tst_core::codec::misp_time::MispTimestamp;
        let fresh = MuxSender::new(PanicOnSend, all_streams_config()).unwrap();
        let (v, k, a, s, d) = (
            fresh.video_handles()[0],
            fresh.klv_handles()[0],
            fresh.audio_handles()[0],
            fresh.subtitle_handles()[0],
            fresh.data_handles()[0],
        );
        drop(fresh);
        let sender = poison_sender();
        let nal = [0x00, 0x00, 0x00, 0x01, 0x67, 0xBB];
        let p = Pts90khz::new(0);
        let misp = MispTimestamp::micros(1, 0x1F);
        let calls: [(&str, Result<(), MuxSenderError>); 13] = [
            ("send_video", sender.send_video(&nal, p, true)),
            ("send_klv", sender.send_klv(&[0xAA], p, 0)),
            ("send_video_to", sender.send_video_to(v, &nal, p, true)),
            (
                "send_video_to_with_dts",
                sender.send_video_to_with_dts(v, &nal, p, p, true),
            ),
            (
                "send_video_misp_to",
                sender.send_video_misp_to(v, &nal, p, true, &misp),
            ),
            (
                "send_video_misp_to_with_dts",
                sender.send_video_misp_to_with_dts(v, &nal, p, p, true, &misp),
            ),
            ("send_klv_to", sender.send_klv_to(k, &[0xAA], p, 0)),
            ("send_audio", sender.send_audio(&[0xFF; 8], p)),
            ("send_audio_to", sender.send_audio_to(a, &[0xFF; 8], p)),
            ("send_subtitle", sender.send_subtitle(b"WEBVTT", p)),
            ("send_subtitle_to", sender.send_subtitle_to(s, b"WEBVTT", p)),
            ("send_data", sender.send_data(&[0x42; 8], p)),
            ("send_data_to", sender.send_data_to(d, &[0x42; 8], p)),
        ];
        for (site, r) in calls {
            let err = r.unwrap_err();
            let want = alloc::format!("mux_sender: inner lock poisoned during {site}");
            assert_eq!(err.kind, ShellErrorKind::TransportBroken, "{site}");
            assert!(
                matches!(&err.source, MuxSenderErrorSource::Transport(TransportError::Broken { msg, .. }) if *msg == want),
                "{site}: expected {want:?}, got {err:?}"
            );
            assert_eq!(
                err.input_consumed, None,
                "{site}: a poisoned lock is not an input-path error"
            );
        }
        // The program-handle lookups surface a poisoned lock as "no such
        // program" rather than panicking.
        let err = sender.audio_handles_for_program(1).unwrap_err();
        assert!(
            matches!(err, MuxError::ProgramNotFound { program_number: 1 }),
            "audio_handles_for_program: expected ProgramNotFound{{1}}, got: {err:?}"
        );
        let err = sender.subtitle_handles_for_program(1).unwrap_err();
        assert!(
            matches!(err, MuxError::ProgramNotFound { program_number: 1 }),
            "subtitle_handles_for_program: expected ProgramNotFound{{1}}, got: {err:?}"
        );
    }

    /// Records every byte handed to the transport.
    struct Rec(Arc<std::sync::Mutex<Vec<u8>>>);
    impl Transport for Rec {
        fn send_bytes(&mut self, b: &[u8]) -> Result<(), TransportError> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(())
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn close(&mut self) {}
        fn is_alive(&self) -> bool {
            true
        }
    }

    /// Each `send_*` wrapper must forward every argument, in order, to the
    /// matching `Muxer::push_*`. The reference bytes come from driving the
    /// drain cycle with a hand-written closure over the muxer call, using
    /// distinct PTS/DTS values so a swapped or dropped argument changes
    /// the output.
    #[test]
    fn every_send_wrapper_forwards_its_arguments_to_the_matching_push() {
        use tst_core::codec::misp_time::MispTimestamp;
        let mk = || {
            let out = Arc::new(std::sync::Mutex::new(Vec::new()));
            let s = MuxSender::new(Rec(out.clone()), all_streams_config()).unwrap();
            (s, out)
        };
        let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 0xBB, 0xCC, 0xDD];
        let klv = [0xAA, 0xBB, 0xCC, 0xDD];
        let aud = [0xFF; 24];
        let (pts, dts) = (Pts90khz::new(90_000), Pts90khz::new(45_000));
        let misp = MispTimestamp::micros(1_700_000_000_000_000, 0x1F);
        let h = mk().0;
        let (v, k, a, st, d) = (
            h.video_handles()[0],
            h.klv_handles()[0],
            h.audio_handles()[0],
            h.subtitle_handles()[0],
            h.data_handles()[0],
        );
        drop(h);

        let check = |name: &str,
                     wrapper: &dyn Fn(&MuxSender<Rec>) -> Result<(), MuxSenderError>,
                     reference: &dyn Fn(&mut Muxer) -> Result<(), MuxError>| {
            let (a_s, a_out) = mk();
            wrapper(&a_s).unwrap();
            let (b_s, b_out) = mk();
            b_s.inner
                .lock()
                .unwrap()
                .push_then_drain(|_| Ok(false), |m| reference(m))
                .unwrap();
            let (got, want) = (a_out.lock().unwrap(), b_out.lock().unwrap());
            assert!(!want.is_empty(), "{name}: reference produced no bytes");
            assert_eq!(
                *got, *want,
                "{name}: wrapper output differs from the muxer push"
            );
        };

        check("send_video", &|s| s.send_video(&nal, pts, true), &|m| {
            m.push_video(&nal, pts, true)
        });
        check("send_klv", &|s| s.send_klv(&klv, pts, 7), &|m| {
            m.push_klv(&klv, pts, 7)
        });
        check(
            "send_video_to",
            &|s| s.send_video_to(v, &nal, pts, true),
            &|m| m.push_video_to(v, &nal, pts, true),
        );
        check(
            "send_video_to_with_dts",
            &|s| s.send_video_to_with_dts(v, &nal, pts, dts, true),
            &|m| m.push_video_to_with_dts(v, &nal, pts, dts, true),
        );
        check(
            "send_video_misp_to",
            &|s| s.send_video_misp_to(v, &nal, pts, true, &misp),
            &|m| m.push_video_misp_to(v, &nal, pts, true, &misp),
        );
        check(
            "send_video_misp_to_with_dts",
            &|s| s.send_video_misp_to_with_dts(v, &nal, pts, dts, true, &misp),
            &|m| m.push_video_misp_to_with_dts(v, &nal, pts, dts, true, &misp),
        );
        check("send_klv_to", &|s| s.send_klv_to(k, &klv, pts, 7), &|m| {
            m.push_klv_to(k, &klv, pts, 7)
        });
        check("send_audio", &|s| s.send_audio(&aud, pts), &|m| {
            m.push_audio(&aud, pts)
        });
        check("send_audio_to", &|s| s.send_audio_to(a, &aud, pts), &|m| {
            m.push_audio_to(a, pts, &aud)
        });
        check(
            "send_subtitle",
            &|s| s.send_subtitle(b"WEBVTT", pts),
            &|m| m.push_subtitle(pts, b"WEBVTT"),
        );
        check(
            "send_subtitle_to",
            &|s| s.send_subtitle_to(st, b"WEBVTT", pts),
            &|m| m.push_subtitle_to(st, pts, b"WEBVTT"),
        );
        check("send_data", &|s| s.send_data(&[0x42; 8], pts), &|m| {
            m.push_data(&[0x42; 8], pts)
        });
        check(
            "send_data_to",
            &|s| s.send_data_to(d, &[0x42; 8], pts),
            &|m| m.push_data_to(d, &[0x42; 8], pts),
        );
    }

    /// Regression: every infallible-return method on a `MuxSender` with a
    /// poisoned inner mutex returns a safe default instead of panicking.
    /// Safe defaults match the "no live muxer state" answer.
    ///
    /// Uses the same `poison_sender()` helper as the recoverable-path test —
    /// same poison mechanism, same config layout.
    // std::sync::Mutex poisoning; the no_std spin ShellMutex cannot poison.
    #[cfg(feature = "std")]
    #[test]
    fn mux_sender_inner_lock_poisoned_returns_safe_default() {
        let sender = poison_sender();

        // *_handles → empty Vec
        assert!(
            sender.video_handles().is_empty(),
            "video_handles: expected empty vec on poisoned lock"
        );
        assert!(
            sender.klv_handles().is_empty(),
            "klv_handles: expected empty vec on poisoned lock"
        );
        assert!(
            sender.audio_handles().is_empty(),
            "audio_handles: expected empty vec on poisoned lock"
        );
        assert!(
            sender.subtitle_handles().is_empty(),
            "subtitle_handles: expected empty vec on poisoned lock"
        );
        assert!(
            sender.data_handles().is_empty(),
            "data_handles: expected empty vec on poisoned lock"
        );

        // stats → MuxSenderStats::default() (zeroed)
        let s = sender.stats();
        assert_eq!(
            s.bytes_sent, 0,
            "stats.bytes_sent should be 0 on poisoned lock"
        );
        assert_eq!(
            s.packets_sent, 0,
            "stats.packets_sent should be 0 on poisoned lock"
        );

        // socket_stats → None
        assert!(
            sender.socket_stats().is_none(),
            "socket_stats: expected None on poisoned lock"
        );

        // stream_codec_stats → None (any PID)
        assert!(
            sender.stream_codec_stats(0x100).is_none(),
            "stream_codec_stats: expected None on poisoned lock"
        );

        // is_alive → false
        assert!(
            !sender.is_alive(),
            "is_alive: expected false on poisoned lock"
        );

        // reset_stats → must not panic (call and proceed)
        sender.reset_stats();
    }

    fn video_only_config() -> MuxerConfig {
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x1011, VideoCodec::H264);
        prog.pcr_pid(0x1011);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        b.build().unwrap()
    }

    /// Explicit finish drains retained bytes before shutdown; prompt close
    /// cancels first. The transport models SRT/RIST semantics where cancel()
    /// kills in-flight and later sends, so a shutdown that cancels before
    /// draining `pending_bytes` forfeits the tail: `finish` and `into_inner`
    /// must drain without cancelling, while `close` cancels by contract.
    #[derive(Default)]
    struct TailLossState {
        sent: Vec<Vec<u8>>,
        attempts: usize,    // every `send_bytes` call, refused ones included
        reject_sends: bool, // one-shot Backpressure window to seed pending_bytes
        cancelled: bool,    // set by the cancel handle; sends fail afterwards
    }
    struct TailLossTransport(Arc<std::sync::Mutex<TailLossState>>);
    struct TailLossCancel(Arc<std::sync::Mutex<TailLossState>>);
    impl TransportCancel for TailLossCancel {
        fn cancel(&self) {
            self.0.lock().unwrap().cancelled = true;
        }
        fn is_cancelled(&self) -> bool {
            self.0.lock().unwrap().cancelled
        }
    }
    impl Transport for TailLossTransport {
        fn send_bytes(&mut self, msg: &[u8]) -> Result<(), TransportError> {
            let mut s = self.0.lock().unwrap();
            s.attempts += 1;
            if s.cancelled {
                return Err(TransportError::Broken {
                    msg: "cancelled".into(),
                    errno_code: None,
                    cause: BrokenCause::Unspecified,
                });
            }
            if s.reject_sends {
                return Err(TransportError::Backpressure {
                    msg: "full".into(),
                    errno_code: None,
                });
            }
            s.sent.push(msg.to_vec());
            Ok(())
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn is_alive(&self) -> bool {
            !self.0.lock().unwrap().cancelled
        }
        fn close(&mut self) {}
        fn socket_stats(&self) -> Option<tst_core::transport::SocketStats> {
            None
        }
        fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
            Some(Arc::new(TailLossCancel(self.0.clone())))
        }
    }

    #[test]
    fn explicit_finish_drains_pending_without_cancel() {
        // The lossless explicit shutdown is finish(), which drains WITHOUT
        // cancelling (a cancel forfeits the tail); close() is the prompt/lossy
        // primitive and cancels first by contract.
        let state = Arc::new(std::sync::Mutex::new(TailLossState {
            reject_sends: true,
            ..Default::default()
        }));
        let sender = MuxSender::new(TailLossTransport(state.clone()), video_only_config()).unwrap();
        // Seed pending_bytes: transport rejects with Backpressure.
        let nal = [0x00, 0x00, 0x00, 0x01, 0x67, 0xBB];
        let _ = sender.send_video(&nal, Pts90khz::new(0), true);
        state.lock().unwrap().reject_sends = false; // transport healthy again
        sender.finish().expect("drain on the healed transport");
        let s = state.lock().unwrap();
        let total: usize = s.sent.iter().map(|c| c.len()).sum();
        assert!(
            total > 0,
            "pending tail lost: finish() failed to drain before closing"
        );
        assert!(total.is_multiple_of(188));
        // finish() must not cancel — the drain needs the live transport.
        assert!(!s.cancelled);
    }

    // into_inner() is std-only (see its rustdoc); gate its tests to match
    // rather than relying on the module's other std-only code (e.g.
    // std::thread::spawn above) to carry them.
    #[cfg(feature = "std")]
    #[test]
    fn into_inner_returns_transport_with_all_bytes() {
        let state = Arc::new(std::sync::Mutex::new(TailLossState::default()));
        let sender = MuxSender::new(TailLossTransport(state.clone()), video_only_config()).unwrap();
        let nal = [0x00, 0x00, 0x00, 0x01, 0x67, 0xBB];
        sender.send_video(&nal, Pts90khz::new(0), true).unwrap();
        let _t: TailLossTransport = sender.into_inner();
        let s = state.lock().unwrap();
        let total: usize = s.sent.iter().map(|c| c.len()).sum();
        assert!(total > 0 && total.is_multiple_of(188));
        assert!(
            !s.cancelled,
            "into_inner must not cancel/close the transport"
        );
    }

    #[cfg(feature = "std")]
    #[test]
    fn into_inner_drains_pending_bytes() {
        let state = Arc::new(std::sync::Mutex::new(TailLossState {
            reject_sends: true,
            ..Default::default()
        }));
        let sender = MuxSender::new(TailLossTransport(state.clone()), video_only_config()).unwrap();
        let nal = [0x00, 0x00, 0x00, 0x01, 0x67, 0xBB];
        let _ = sender.send_video(&nal, Pts90khz::new(0), true); // pending seeded
        state.lock().unwrap().reject_sends = false;
        let _t = sender.into_inner();
        assert!(
            state
                .lock()
                .unwrap()
                .sent
                .iter()
                .map(|c| c.len())
                .sum::<usize>()
                > 0
        );
    }

    /// A sender that has ended (`finish`, also a failed one, or `close`)
    /// made its last attempt there: `into_inner` hands the transport back
    /// without offering the chunks the end left to it again.
    #[cfg(feature = "std")]
    #[test]
    fn into_inner_after_an_end_offers_nothing_again() {
        for by_finish in [true, false] {
            let state = Arc::new(std::sync::Mutex::new(TailLossState {
                reject_sends: true,
                ..Default::default()
            }));
            let sender =
                MuxSender::new(TailLossTransport(state.clone()), video_only_config()).unwrap();
            let nal = [0x00, 0x00, 0x00, 0x01, 0x67, 0xBB];
            let _ = sender.send_video(&nal, Pts90khz::new(0), true); // pending seeded
            if by_finish {
                sender.finish().expect_err("the end's send is refused");
            } else {
                sender.close();
            }
            let at_the_end = state.lock().unwrap().attempts;
            assert!(at_the_end >= 2, "the send and the end each made an attempt");
            let _t = sender.into_inner();
            assert_eq!(
                state.lock().unwrap().attempts,
                at_the_end,
                "by_finish {by_finish}"
            );
        }
    }
}

#[cfg(test)]
mod ceiling_tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use tst_core::mpegts::mux::{MuxerProgramConfigBuilder, VideoCodec};

    /// Ceiling and refusals under test control; records accepted messages.
    ///
    /// `refuse_next` refuses that many sends outright; `refuse_at` refuses
    /// the one send made when exactly that many messages have been accepted
    /// (`usize::MAX` = never). Both refusals are `Backpressure`.
    /// `max_on_au`, unless `usize::MAX`, becomes the ceiling when a video
    /// access unit is announced, after the sender's pre-push check.
    #[derive(Clone)]
    struct Dial {
        max: Arc<AtomicUsize>,
        max_on_au: Arc<AtomicUsize>,
        refuse_next: Arc<AtomicUsize>,
        refuse_at: Arc<AtomicUsize>,
        msgs: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl Dial {
        fn new(max: usize) -> (Self, Self) {
            let d = Self {
                max: Arc::new(AtomicUsize::new(max)),
                max_on_au: Arc::new(AtomicUsize::new(usize::MAX)),
                refuse_next: Arc::new(AtomicUsize::new(0)),
                refuse_at: Arc::new(AtomicUsize::new(usize::MAX)),
                msgs: Arc::new(Mutex::new(Vec::new())),
            };
            (d.clone(), d)
        }

        fn msgs(&self) -> Vec<Vec<u8>> {
            self.msgs.lock().unwrap().clone()
        }
    }

    impl Transport for Dial {
        fn send_bytes(&mut self, b: &[u8]) -> Result<(), TransportError> {
            let mut msgs = self.msgs.lock().unwrap();
            let refused = if self.refuse_next.load(SeqCst) > 0 {
                self.refuse_next.fetch_sub(1, SeqCst);
                true
            } else if self.refuse_at.load(SeqCst) == msgs.len() {
                self.refuse_at.store(usize::MAX, SeqCst);
                true
            } else {
                false
            };
            if refused {
                return Err(TransportError::Backpressure {
                    msg: "dial refusal".into(),
                    errno_code: None,
                });
            }
            let max = self.max.load(SeqCst);
            if b.len() > max {
                return Err(TransportError::TooLarge { len: b.len(), max });
            }
            msgs.push(b.to_vec());
            Ok(())
        }
        fn max_payload(&self) -> usize {
            self.max.load(SeqCst)
        }
        fn on_video_au(
            &mut self,
            _pts: Pts90khz,
            _key_frame: bool,
        ) -> Result<bool, TransportError> {
            let m = self.max_on_au.swap(usize::MAX, SeqCst);
            if m != usize::MAX {
                self.max.store(m, SeqCst);
            }
            Ok(false)
        }
        fn close(&mut self) {}
        fn is_alive(&self) -> bool {
            true
        }
    }

    fn one_video_config() -> MuxerConfig {
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x100, VideoCodec::H264);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        b.build().unwrap()
    }

    /// A 2 000-byte H.264 keyframe access unit, so its PES spans several
    /// TS packets and several 1316-byte messages.
    fn h264_au() -> Vec<u8> {
        let mut au = vec![0, 0, 0, 1, 0x09, 0xF0]; // AUD
        au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x28]); // SPS
        au.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x38]); // PPS
        au.extend_from_slice(&[0, 0, 0, 1, 0x65]); // IDR header
        // Body bytes are never zero, so no start code can appear inside it.
        let mut i = 0usize;
        while au.len() < 2000 {
            au.push((i % 251) as u8 | 1);
            i += 1;
        }
        au
    }

    /// The messages an error-free 1316-byte sink receives for `pushes`.
    fn messages_error_free(pushes: &[(i64, bool)]) -> Vec<Vec<u8>> {
        let (t, h) = Dial::new(1316);
        let s = MuxSender::new(t, one_video_config()).unwrap();
        for &(pts, key) in pushes {
            s.send_video(&h264_au(), Pts90khz::new(pts), key).unwrap();
        }
        s.finish().unwrap();
        h.msgs()
    }

    fn mux_bytes_error_free(pushes: &[(i64, bool)]) -> Vec<u8> {
        messages_error_free(pushes).concat()
    }

    #[test]
    fn a_ceiling_below_one_packet_is_refused_before_the_push() {
        for max in [0usize, 100, 187] {
            let (t, h) = Dial::new(max);
            let s = MuxSender::new(t, one_video_config()).unwrap();
            let e = s
                .send_video(&h264_au(), Pts90khz::new(0), true)
                .unwrap_err();
            assert_eq!(e.input_consumed, Some(false), "max {max}");
            assert!(
                matches!(
                    e.source,
                    MuxSenderErrorSource::Transport(TransportError::TooLarge { len: 188, .. })
                ),
                "max {max}: {e:?}"
            );
            assert_eq!(s.stats().bytes_sent, 0, "max {max}");
            assert_eq!(s.stats().per_stream[&0x100].items, 0, "max {max}");
            assert!(h.msgs().is_empty(), "max {max}");
        }
    }

    #[test]
    fn retained_chunks_are_resplit_after_the_ceiling_shrinks() {
        let reference = mux_bytes_error_free(&[(0, true), (3000, false)]);
        let (t, h) = Dial::new(1316);
        h.refuse_next.store(1, SeqCst);
        let s = MuxSender::new(t, one_video_config()).unwrap();
        assert_eq!(
            s.send_video(&h264_au(), Pts90khz::new(0), true)
                .unwrap_err()
                .input_consumed,
            Some(true)
        );
        h.max.store(188, SeqCst);
        s.send_video(&h264_au(), Pts90khz::new(3000), false)
            .unwrap();
        let msgs = h.msgs();
        assert!(msgs.iter().all(|m| m.len() == 188));
        assert_eq!(msgs.concat(), reference);
    }

    #[test]
    fn a_refusal_midway_through_a_resplit_chunk_does_not_resend_its_prefix() {
        let reference = mux_bytes_error_free(&[(0, true), (3000, false)]);
        let (t, h) = Dial::new(1316);
        h.refuse_next.store(1, SeqCst);
        let s = MuxSender::new(t, one_video_config()).unwrap();
        assert_eq!(
            s.send_video(&h264_au(), Pts90khz::new(0), true)
                .unwrap_err()
                .input_consumed,
            Some(true)
        );
        let retained = s.stats().pending_bytes_queued;
        let chunks = s.stats().pending_chunks_queued;
        assert!(retained > 376, "AU1 must be retained across several slices");

        // Accept one 376-byte slice of the first retained chunk, refuse the
        // next one.
        h.max.store(376, SeqCst);
        h.refuse_at.store(h.msgs().len() + 1, SeqCst);
        let e = s
            .send_video(&h264_au(), Pts90khz::new(3000), false)
            .unwrap_err();
        assert_eq!(e.input_consumed, Some(false), "AU2 was not pushed");
        assert!(matches!(
            e.source,
            MuxSenderErrorSource::Transport(TransportError::Backpressure { .. })
        ));
        assert_eq!(h.msgs().len(), 1);
        let st = s.stats();
        assert_eq!(st.pending_bytes_queued, retained - 376);
        assert_eq!(st.pending_chunks_queued, chunks);
        assert_eq!(st.bytes_sent, 376);
        assert_eq!(st.packets_sent, 1);

        s.send_video(&h264_au(), Pts90khz::new(3000), false)
            .unwrap();
        s.finish().unwrap();
        let msgs = h.msgs();
        assert!(msgs.iter().all(|m| m.len() <= 376), "{:?}", lens(&msgs));
        assert_eq!(msgs.concat(), reference, "no slice twice, none missing");
        let st = s.stats();
        assert_eq!(st.bytes_sent, reference.len() as u64);
        assert_eq!(st.packets_sent, msgs.len() as u64);
        assert_eq!(st.pending_bytes_queued, 0);
    }

    #[test]
    fn a_ceiling_that_drops_below_one_packet_after_the_push_retains_the_output() {
        let reference = mux_bytes_error_free(&[(0, true), (3000, false)]);
        let (t, h) = Dial::new(1316);
        h.max_on_au.store(100, SeqCst);
        let s = MuxSender::new(t, one_video_config()).unwrap();
        let e = s
            .send_video(&h264_au(), Pts90khz::new(0), true)
            .unwrap_err();
        assert_eq!(e.input_consumed, Some(true));
        assert!(matches!(
            e.source,
            MuxSenderErrorSource::Transport(TransportError::TooLarge { len: 188, max: 100 })
        ));
        assert!(h.msgs().is_empty());
        let st = s.stats();
        assert!(
            st.pending_bytes_queued > 2000,
            "the muxer output is retained"
        );
        assert_eq!(st.pending_bytes_queued, 188 * st.pending_chunks_queued);

        h.max.store(1316, SeqCst);
        s.send_video(&h264_au(), Pts90khz::new(3000), false)
            .unwrap();
        s.finish().unwrap();
        assert_eq!(h.msgs().concat(), reference);
    }

    #[test]
    fn default_ceiling_messages_are_unchanged() {
        let pushes = [(0, true), (3000, false)];
        let reference = messages_error_free(&pushes);
        // At the default ceiling the muxer output goes out in 1316-byte
        // messages (seven packets) with one shorter tail per push.
        let total: usize = reference.iter().map(Vec::len).sum();
        assert!(total > 2 * 1316);
        assert!(
            reference
                .iter()
                .all(|m| m.len() <= 1316 && m.len() % 188 == 0)
        );
        assert!(reference.iter().filter(|m| m.len() < 1316).count() <= pushes.len());

        // Bytes retained by a refusal go out as the same messages.
        let (t, h) = Dial::new(1316);
        h.refuse_next.store(1, SeqCst);
        let s = MuxSender::new(t, one_video_config()).unwrap();
        assert!(s.send_video(&h264_au(), Pts90khz::new(0), true).is_err());
        s.send_video(&h264_au(), Pts90khz::new(3000), false)
            .unwrap();
        s.finish().unwrap();
        assert_eq!(lens(&h.msgs()), lens(&reference));
        assert_eq!(h.msgs(), reference);
    }

    fn lens(msgs: &[Vec<u8>]) -> Vec<usize> {
        msgs.iter().map(Vec::len).collect()
    }
}

#[cfg(test)]
mod ending_tests {
    use super::*;
    use crate::ending::testing::{EndLog, Ends, Gate, seen, wait_for};
    use core::sync::atomic::{AtomicBool, Ordering};
    use tst_core::mpegts::mux::{MuxerProgramConfigBuilder, VideoCodec};
    use tst_core::transport::TransportCancel;

    fn sender(cancelled: bool) -> (MuxSender<EndLog>, Ends) {
        let (t, ends) = EndLog::new();
        let m = MuxSender::new(t, config()).expect("mux sender");
        if cancelled {
            m.cancel_handle().expect("a cancel handle").cancel();
        }
        (m, ends)
    }

    /// `close` fires the cancel itself: without the caller's cancel before
    /// it, the transport is still closed.
    #[test]
    fn close_and_drop_abandon_exactly_after_the_callers_cancel() {
        for cancelled in [false, true] {
            let want = if cancelled { "abandon" } else { "close" };
            let (m, ends) = sender(cancelled);
            m.close();
            assert_eq!(seen(&ends), [want], "close, cancelled {cancelled}");
            let (m, ends) = sender(cancelled);
            drop(m);
            assert_eq!(seen(&ends), [want], "drop, cancelled {cancelled}");
        }
    }

    #[test]
    fn finish_always_closes() {
        for cancelled in [false, true] {
            let (m, ends) = sender(cancelled);
            let _ = m.finish();
            assert_eq!(seen(&ends), ["close"], "cancelled {cancelled}");
        }
    }

    /// `finish` returns what the transport's close could not deliver; a
    /// close and a drop close without asking.
    #[test]
    fn finish_reports_what_the_close_could_not_deliver_and_close_does_not_ask() {
        use crate::ending::testing::Reporting;
        let (t, ends) = Reporting::new();
        let m = MuxSender::new(t, MuxerConfig::default()).expect("mux sender");
        match m.finish() {
            Err(MuxSenderError {
                source: MuxSenderErrorSource::Transport(e),
                ..
            }) => assert_eq!(e, Reporting::report()),
            other => panic!("finish returned {other:?}"),
        }
        assert_eq!(seen(&ends), ["finish"]);
        let (t, ends) = Reporting::new();
        MuxSender::new(t, MuxerConfig::default())
            .expect("mux sender")
            .close();
        assert_eq!(seen(&ends), ["close"]);
        let (t, ends) = Reporting::new();
        drop(MuxSender::new(t, MuxerConfig::default()).expect("mux sender"));
        assert_eq!(seen(&ends), ["close"]);
    }

    /// A transport whose next send, once `park` is set, waits until its
    /// latch is set and then fails as a cancelled send does; its cancel
    /// handle is a [`Gate`].
    struct Parking {
        gate: Arc<Gate>,
        ends: Ends,
        park: Arc<AtomicBool>,
        parked: Arc<AtomicBool>,
    }

    impl Transport for Parking {
        fn send_bytes(&mut self, _: &[u8]) -> Result<(), TransportError> {
            if self.park.swap(false, Ordering::SeqCst) {
                self.parked.store(true, Ordering::SeqCst);
                wait_for("the latch", || self.gate.is_cancelled());
            }
            if self.gate.is_cancelled() {
                Err(TransportError::ExplicitClose)
            } else {
                Ok(())
            }
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn close(&mut self) {
            self.ends.lock().unwrap().push("close");
        }
        fn abandon(&mut self) {
            self.ends.lock().unwrap().push("abandon");
        }
        fn is_alive(&self) -> bool {
            !self.gate.is_cancelled()
        }
        fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
            Some(Arc::clone(&self.gate) as Arc<dyn TransportCancel + Send + Sync>)
        }
    }

    /// A sender over a [`Parking`] transport whose first cancel is held when
    /// `hold`; its gate, ends, `park` and `parked`.
    #[allow(clippy::type_complexity)]
    fn parking(
        hold: bool,
    ) -> (
        Arc<MuxSender<Parking>>,
        Arc<Gate>,
        Ends,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
    ) {
        let (log, ends) = EndLog::new();
        let gate = Gate::new(log.latch, hold);
        let park = Arc::new(AtomicBool::new(false));
        let parked = Arc::new(AtomicBool::new(false));
        let t = Parking {
            gate: Arc::clone(&gate),
            ends: Arc::clone(&ends),
            park: Arc::clone(&park),
            parked: Arc::clone(&parked),
        };
        let m = MuxSender::new(t, config()).expect("mux sender");
        (Arc::new(m), gate, ends, park, parked)
    }

    fn config() -> MuxerConfig {
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x1011, VideoCodec::H264);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        b.build().expect("config")
    }

    /// A watchdog's `close` wakes a send parked on the sending thread, and
    /// that thread then closes too, on the error it got back. Neither close
    /// follows the caller's cancel, so the transport is closed, whichever
    /// close takes the lock first: even rounds hold the watchdog's close
    /// inside its own cancel until the sending thread's close has ended the
    /// transport.
    #[test]
    fn a_close_after_another_closes_cancel_closes_the_transport() {
        let au = [0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00];
        for round in 0..20 {
            let hold = round % 2 == 0;
            let (m, gate, ends, park, parked) = parking(hold);
            park.store(true, Ordering::SeqCst);
            let sending = {
                let (m, gate) = (Arc::clone(&m), Arc::clone(&gate));
                std::thread::spawn(move || {
                    let r = m.send_video(&au, Pts90khz::new(0), true);
                    m.close();
                    gate.open();
                    r.is_err()
                })
            };
            wait_for("the send parked", || parked.load(Ordering::SeqCst));
            m.close();
            assert!(sending.join().expect("the sending thread"), "round {round}");
            assert_eq!(
                seen(&ends),
                ["close", "close"],
                "round {round}, hold {hold}"
            );
        }
    }

    /// The first `close` decides: a caller's cancel fired after it began,
    /// and a `close` after that cancel, close the transport.
    #[test]
    fn a_callers_cancel_after_the_first_close_began_abandons_nothing() {
        let (m, gate, ends, _, _) = parking(true);
        let first = {
            let m = Arc::clone(&m);
            std::thread::spawn(move || m.close())
        };
        wait_for("the first close fired its cancel", || gate.is_cancelled());
        m.cancel_handle().expect("a cancel handle").cancel();
        m.close();
        gate.open();
        first.join().expect("the first close");
        assert_eq!(seen(&ends), ["close", "close"]);
    }

    /// After the caller's cancel, a `close` that takes the lock before the
    /// first `close` (held inside its own cancel) still abandons.
    #[test]
    fn a_close_that_overtakes_the_first_keeps_its_abandon() {
        let (m, gate, ends, _, _) = parking(true);
        gate.latch.cancel();
        let first = {
            let m = Arc::clone(&m);
            std::thread::spawn(move || m.close())
        };
        wait_for("the first close is held", || gate.is_holding());
        m.close();
        gate.open();
        first.join().expect("the first close");
        assert_eq!(seen(&ends), ["abandon", "close"]);
    }

    /// A `close` after `finish` closes the transport again, as before; the
    /// caller's cancel between them abandons nothing.
    #[test]
    fn after_finish_the_callers_cancel_abandons_nothing() {
        for (by_close, want) in [(true, &["close", "close"][..]), (false, &["close"][..])] {
            let (m, ends) = sender(false);
            m.finish().expect("finish");
            m.cancel_handle().expect("a cancel handle").cancel();
            if by_close {
                m.close();
            }
            drop(m);
            assert_eq!(seen(&ends), want, "by close {by_close}");
        }
    }

    /// A cancel handle that sets its latch and then panics, once.
    struct LatchThenPanic {
        latch: tst_core::cancel::FlagCancel,
        armed: AtomicBool,
    }

    impl TransportCancel for LatchThenPanic {
        fn cancel(&self) {
            self.latch.cancel();
            if self.armed.swap(false, Ordering::SeqCst) {
                panic!("the cancel handle panics after setting its latch");
            }
        }
        fn is_cancelled(&self) -> bool {
            self.latch.is_cancelled()
        }
    }

    /// An [`EndLog`] whose cancel handle is a [`LatchThenPanic`].
    struct PanickingCancel {
        log: EndLog,
        cancel: Arc<LatchThenPanic>,
    }

    impl Transport for PanickingCancel {
        fn send_bytes(&mut self, b: &[u8]) -> Result<(), TransportError> {
            self.log.send_bytes(b)
        }
        fn max_payload(&self) -> usize {
            self.log.max_payload()
        }
        fn close(&mut self) {
            self.log.close();
        }
        fn abandon(&mut self) {
            self.log.abandon();
        }
        fn is_alive(&self) -> bool {
            self.log.is_alive()
        }
        fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
            Some(Arc::clone(&self.cancel) as Arc<dyn TransportCancel + Send + Sync>)
        }
    }

    /// A `close` whose own cancel unwinds before it takes the lock leaves the
    /// drop to end the transport, and the drop keeps that close's decision:
    /// the latch its cancel set is the library's, not the caller's.
    #[test]
    fn a_close_whose_own_cancel_panics_leaves_the_drop_closing() {
        let (log, ends) = EndLog::new();
        let cancel = Arc::new(LatchThenPanic {
            latch: log.latch.clone(),
            armed: AtomicBool::new(true),
        });
        let m = MuxSender::new(PanickingCancel { log, cancel }, config()).expect("mux sender");
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| m.close()));
        assert!(r.is_err(), "the close's cancel panicked");
        assert!(seen(&ends).is_empty(), "the close ended nothing");
        drop(m);
        assert_eq!(seen(&ends), ["close"]);
    }
}
