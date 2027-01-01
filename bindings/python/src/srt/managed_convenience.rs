//! `ManagedMuxSender` + `ManagedDemuxReceiver` for SRT.
//!
//! Auto-reconnect convenience wrappers paralleling
//! [`crate::shells::mux_sender::PyMuxSender`] +
//! [`crate::shells::demux_receiver::PyDemuxReceiver`] one-for-one, but with
//! a [`tst_pipeline::reconnect::ManagedTransport`] (sender) or a
//! [`tst_pipeline::ManagedRecvTransport`] (receiver) underneath. URL +
//! socket config are captured at construction and replayed by the
//! reconnect factory on each `Broken`/`Closed` event from the inner SRT
//! socket.
//!
//! ## Why a new file rather than extending `mux_sender` / `demux_receiver`
//!
//! The inner type of the wrapped pipeline shell changes
//! (`SrtTransport` → `ManagedTransport<SrtTransport>` /
//! `ManagedRecvTransport<SrtTransport>`), which cascades into the field
//! type, every accessor, and the cancel-handle wiring. Sharing that code
//! via generics would force the PyClass methods to be generic too —
//! pyo3 doesn't support generic `#[pymethods]`. Copy + adjust is the
//! ergonomic shape.
//!
//! ## Reconnect-attempt counter
//!
//! Both wrappers expose `reconnect_attempts() -> int` from
//! `ManagedHandles.attempts` — the core's factory-invocation counter,
//! owned by `ManagedTransport` / `ManagedRecvTransport`, so it cannot
//! drift from `ManagedTransportStats.reconnect_attempts`.

#![allow(unsafe_op_in_unsafe_fn, clippy::useless_conversion)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tst_pipeline::binding::view::{BlockingReason, StreamHandles, StreamHandlesCell};

use pyo3::Py;
use pyo3::prelude::*;

use tst_pipeline::binding::{BindingError, BindingErrorKind, HandleState, Owned};
use tst_pipeline::{
    ManagedDemuxReceiver as RustManagedDemuxReceiver, ManagedTransport, MuxSender as RustMuxSender,
    TsBytesDemuxedHandle,
};
use tst_srt::{SrtTransport, SrtUrl, url::Mode};

use crate::errors::mux_error_to_pyerr;
use crate::generated::stats_mpegts::MuxerStats;
use crate::generated::stats_shells::{DemuxReceiverStats, SocketStats};
use crate::generated::stats_srt::ManagedTransportStats;
use crate::mux::{
    PyAudioStreamHandle, PyDataStreamHandle, PyKlvStreamHandle, PyMuxerProgramConfig,
    PySubtitleStreamHandle, PyVideoStreamHandle, py_pts90khz,
};
use crate::raise::{SRT, pyok, raise};
use crate::shells::cancel::PyCancelHandle;
use crate::shells::demux_receiver::demux_recv_err;
use crate::shells::mux_sender::{PyMuxSender, mux_sender_err, reconfigure_and_refresh};
use crate::shells::open_cancel::{
    PyOpenCancel, begin, closed, finish, object_of, refuse, refuse_config,
};
use crate::srt::policy::PyReconnectPolicy;
use crate::util::{CancelSource, close_owned, drop_owned};

// ---------------------------------------------------------------------------
// PyManagedMuxSender — wraps MuxSender<ManagedTransport<SrtTransport>>.
// ---------------------------------------------------------------------------

/// Single-call convenience wrapper that owns a `Muxer` plus a managed
/// SRT transport (auto-reconnect on `Broken`/`Closed`).
///
/// Construct via `ManagedMuxSender.from_url(url, program_config,
/// policy=ReconnectPolicy(...))`. URL must specify `?mode=caller` (the
/// default). When the underlying SRT socket drops, the wrapper rebuilds
/// it using the captured (URL, SocketConfig) — bytes accumulated during
/// the outage land in the gap buffer (sized by `ReconnectPolicy`).
///
/// All push methods accept any bytes-like input and release the GIL
/// while the muxer + transport work proceeds.
///
/// Use as a context manager for guaranteed cleanup:
/// ```python
/// from tstrans.srt import ManagedMuxSender, ReconnectPolicy
/// from tstrans.mpegts import MuxerProgramConfigBuilder, VideoCodec, Pts90khz
///
/// program = (
///     MuxerProgramConfigBuilder(1, 0x100)
///     .add_video(0x101, VideoCodec.H264)
///     .build()
/// )
/// with ManagedMuxSender.from_url(
///     "srt://127.0.0.1:7000?mode=caller", program, policy=ReconnectPolicy()
/// ) as s:
///     s.push_video(b"\x00\x00\x00\x01\x09\xf0", pts=Pts90khz.from_raw(0))
/// ```
#[pyclass(name = "ManagedMuxSender", module = "tstrans.srt")]
pub(crate) struct PyManagedMuxSender {
    /// Shared slot: every push holds it with the GIL
    /// released — including while the managed transport sits in its
    /// reconnect loop — and `close()` fires `cancel` BEFORE taking it, so
    /// a push parked in a backoff ends with `SrtError(CLOSED)` instead of
    /// the close raising `RuntimeError: Already borrowed`. `Option` so
    /// `close()` / `__exit__` can drop the inner shell while keeping the
    /// PyClass addressable for idempotent closes.
    owned: Owned<RustMuxSender<ManagedTransport<SrtTransport>>, StreamHandlesCell>,
    /// Shared cancel state: the same `Arc` every
    /// `CancelHandle` this shell hands out holds, so `close()` here and
    /// `cancel()` through any handle flip one observable flag.
    cancel: Arc<CancelSource>,
    /// `ManagedHandles.attempts` — the CORE's own reconnect-attempt
    /// counter, read by `reconnect_attempts()`. Every
    /// `ManagedTransport::reconnect_and_drain` retry tick bumps it inside
    /// the core, so the binding does not wrap the factory to count.
    attempts: Arc<AtomicU64>,
    /// Reconnect/gap telemetry observer, snapshotted from the
    /// `ManagedTransport` BEFORE it moves into `RustMuxSender::new`
    /// (same precedent as `cancel_handle()` on the basic-bytes shells).
    stats_handle: tst_pipeline::ManagedStatsHandle,
}

impl Drop for PyManagedMuxSender {
    fn drop(&mut self) {
        drop_owned(&SRT, &self.owned);
    }
}

#[pymethods]
impl PyManagedMuxSender {
    /// Build a `ManagedMuxSender` targeting `url` for the single-program
    /// configuration `program_config`. URL must specify `?mode=caller`.
    ///
    /// `policy` defaults to `ReconnectPolicy()` (matches Rust default —
    /// 10 attempts, exponential backoff 100ms..=10_000ms, gap buffer
    /// of 256 messages, drop-oldest overflow).
    ///
    /// Releases the GIL during the libsrt handshake. Raises
    /// `SrtError(CONFIG_INVALID)` on URL parse / bad-mode failure;
    /// `SrtError(CONNECT_FAILED)` / `SrtError(TIMEOUT)` on handshake
    /// failure; `MuxError(CONFIG_INVALID)` if the muxer construction
    /// rejects the program config (checked before the URL).
    ///
    /// `cancel`: an `OpenCancel` already cancelled refuses the open with
    /// `SrtError(CLOSED)` before the program config and the URL are looked
    /// at; one cancelled while the
    /// connect runs ends it (once its address is resolved) and the open
    /// raises `SrtError(CLOSED)`; a connection made just before the cancel
    /// is closed again.
    #[staticmethod]
    #[pyo3(signature = (url, program_config, *, policy = None, cancel = None))]
    fn from_url(
        py: Python<'_>,
        url: &str,
        program_config: PyRef<'_, PyMuxerProgramConfig>,
        policy: Option<PyReconnectPolicy>,
        cancel: Option<&Bound<'_, PyOpenCancel>>,
    ) -> PyResult<Self> {
        let oc = object_of(cancel);
        let slot = begin(&oc).ok_or_else(|| raise(py, &SRT, closed()))?;
        let mut cfg_builder = tst_core::mpegts::mux::MuxerConfig::builder();
        cfg_builder.add_program(program_config.inner.clone());
        let muxer_cfg = match cfg_builder.build() {
            Ok(cfg) => cfg,
            Err(e) => return Err(refuse_config(py, &SRT, slot, mux_error_to_pyerr(py, e))),
        };
        let parsed = match SrtUrl::parse(url) {
            Ok(parsed) => parsed,
            Err(e) => return Err(raise(py, &SRT, refuse(slot, BindingError::from(e)))),
        };
        if parsed.mode != Mode::Caller {
            return Err(raise(
                py,
                &SRT,
                refuse(
                    slot,
                    BindingError::new(
                        BindingErrorKind::ConfigInvalid,
                        format!(
                            "ManagedMuxSender.from_url requires ?mode=caller (default); got mode={:?}",
                            parsed.mode
                        ),
                    ),
                ),
            ));
        }
        let policy_inner = policy.map(|p| p.inner).unwrap_or_default();
        // `tst_srt::shells` owns the open, the reconnect factory (including
        // the attempt counter, which lives on `ManagedTransport` itself) and the
        // handle snapshots. The managed family dials with `connect()` —
        // the sender preset — matching the C ABI. The slot is the open's, so
        // `cancel` ends the first dial; it stays the re-dials' after the
        // object lets it go.
        let (sender, handles, stats_handle) = crate::util::allow_threads_parking(py, || {
            let r = tst_srt::shells::managed_mux_sender_from_url_with_cancel(
                &parsed,
                policy_inner,
                muxer_cfg,
                Arc::clone(&slot),
            )
            .map_err(BindingError::from);
            finish(slot, r)
        })
        .map_err(|e| raise(py, &SRT, e))?;
        let cancel = CancelSource::new(handles.cancel);
        // Read before the sender moves into the slot: the handle getters
        // answer from this cell, never from the slot a parked send holds.
        let streams = StreamHandlesCell::new(StreamHandles::of(&sender));
        Ok(Self {
            owned: Owned::new(sender, cancel.as_dyn(), streams),
            cancel,
            attempts: handles.attempts,
            stats_handle,
        })
    }

    // ── Send family — single-stream variants ──────────────────────────────

    /// Send one video access unit to the lone configured video stream.
    /// Annex-B framing for H.264/H.265/H.266; raw OBU stream for AV1.
    #[pyo3(signature = (nal, *, pts, key_frame = false))]
    fn send_video(
        &self,
        py: Python<'_>,
        nal: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
        key_frame: bool,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, nal)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || {
            self.owned
                .with_mut_unless_cancelled(|s| s.send_video(slice, rust_pts, key_frame))
        });
        match res {
            Ok(r) => r.map_err(|e| mux_sender_err(py, &SRT, e)),
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
        }
    }

    /// Send one KLV blob to the lone configured KLV stream.
    #[pyo3(signature = (klv, *, pts, metadata_service_id = 0))]
    fn send_klv(
        &self,
        py: Python<'_>,
        klv: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
        metadata_service_id: u8,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, klv)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || {
            self.owned
                .with_mut_unless_cancelled(|s| s.send_klv(slice, rust_pts, metadata_service_id))
        });
        match res {
            Ok(r) => r.map_err(|e| mux_sender_err(py, &SRT, e)),
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
        }
    }

    /// Send one encoded audio frame to the lone configured audio stream.
    #[pyo3(signature = (adts, *, pts))]
    fn send_audio(
        &self,
        py: Python<'_>,
        adts: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, adts)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || {
            self.owned
                .with_mut_unless_cancelled(|s| s.send_audio(slice, rust_pts))
        });
        match res {
            Ok(r) => r.map_err(|e| mux_sender_err(py, &SRT, e)),
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
        }
    }

    /// Send one subtitle payload to the lone configured subtitle stream.
    #[pyo3(signature = (payload, *, pts))]
    fn send_subtitle(
        &self,
        py: Python<'_>,
        payload: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, payload)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || {
            self.owned
                .with_mut_unless_cancelled(|s| s.send_subtitle(slice, rust_pts))
        });
        match res {
            Ok(r) => r.map_err(|e| mux_sender_err(py, &SRT, e)),
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
        }
    }

    /// Send one data payload to the lone configured data stream.
    /// Pass-through: lands verbatim as one PES packet on stream_id 0xBD.
    #[pyo3(signature = (data, *, pts))]
    fn send_data(
        &self,
        py: Python<'_>,
        data: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, data)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || {
            self.owned
                .with_mut_unless_cancelled(|s| s.send_data(slice, rust_pts))
        });
        match res {
            Ok(r) => r.map_err(|e| mux_sender_err(py, &SRT, e)),
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
        }
    }

    // ── Send family — handle-targeted variants ────────────────────────────

    #[pyo3(signature = (handle, nal, *, pts, key_frame = false))]
    fn send_video_to(
        &self,
        py: Python<'_>,
        handle: PyRef<'_, PyVideoStreamHandle>,
        nal: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
        key_frame: bool,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let handle_inner = handle.0;
        let coerced = crate::util::coerce_bytes_like(py, nal)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || {
            self.owned.with_mut_unless_cancelled(|s| {
                s.send_video_to(handle_inner, slice, rust_pts, key_frame)
            })
        });
        match res {
            Ok(r) => r.map_err(|e| mux_sender_err(py, &SRT, e)),
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
        }
    }

    #[pyo3(signature = (handle, klv, *, pts, metadata_service_id = 0))]
    fn send_klv_to(
        &self,
        py: Python<'_>,
        handle: PyRef<'_, PyKlvStreamHandle>,
        klv: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
        metadata_service_id: u8,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let handle_inner = handle.0;
        let coerced = crate::util::coerce_bytes_like(py, klv)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || {
            self.owned.with_mut_unless_cancelled(|s| {
                s.send_klv_to(handle_inner, slice, rust_pts, metadata_service_id)
            })
        });
        match res {
            Ok(r) => r.map_err(|e| mux_sender_err(py, &SRT, e)),
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
        }
    }

    #[pyo3(signature = (handle, adts, *, pts))]
    fn send_audio_to(
        &self,
        py: Python<'_>,
        handle: PyRef<'_, PyAudioStreamHandle>,
        adts: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let handle_inner = handle.0;
        let coerced = crate::util::coerce_bytes_like(py, adts)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || {
            self.owned
                .with_mut_unless_cancelled(|s| s.send_audio_to(handle_inner, slice, rust_pts))
        });
        match res {
            Ok(r) => r.map_err(|e| mux_sender_err(py, &SRT, e)),
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
        }
    }

    #[pyo3(signature = (handle, payload, *, pts))]
    fn send_subtitle_to(
        &self,
        py: Python<'_>,
        handle: PyRef<'_, PySubtitleStreamHandle>,
        payload: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let handle_inner = handle.0;
        let coerced = crate::util::coerce_bytes_like(py, payload)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || {
            self.owned
                .with_mut_unless_cancelled(|s| s.send_subtitle_to(handle_inner, slice, rust_pts))
        });
        match res {
            Ok(r) => r.map_err(|e| mux_sender_err(py, &SRT, e)),
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
        }
    }

    #[pyo3(signature = (handle, data, *, pts))]
    fn send_data_to(
        &self,
        py: Python<'_>,
        handle: PyRef<'_, PyDataStreamHandle>,
        data: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let handle_inner = handle.0;
        let coerced = crate::util::coerce_bytes_like(py, data)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || {
            self.owned
                .with_mut_unless_cancelled(|s| s.send_data_to(handle_inner, slice, rust_pts))
        });
        match res {
            Ok(r) => r.map_err(|e| mux_sender_err(py, &SRT, e)),
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
        }
    }

    // ── Reconfigure ───────────────────────────────────────────────────────

    /// Replace the running sender's program with `program_config`, as
    /// `tstrans.shells.MuxSender.reconfigure` does: surviving streams keep
    /// their handles and continuity counters, the next send carries the
    /// new PAT and PMT, and the `*_handle()` getters return the handles of
    /// the new configuration.
    ///
    /// Releases the GIL and holds the sender as a send does: it first
    /// writes output an earlier failed send left, so it can wait in the
    /// transport like a send, and a `close()` on another thread ends it
    /// with `SrtError(CLOSED)`. Raises
    /// `MuxError(CONFIG_INVALID)`, changing nothing, when the muxer
    /// refuses the change; `SrtError` when the earlier output cannot be
    /// written (the configuration is then unchanged); `SrtError(CLOSED)`
    /// after `close()` or a cancel.
    #[pyo3(signature = (program_config))]
    fn reconfigure(
        &self,
        py: Python<'_>,
        program_config: PyRef<'_, PyMuxerProgramConfig>,
    ) -> PyResult<()> {
        let cfg = PyMuxSender::muxer_config_for(py, &program_config)?;
        let handles = self.owned.snapshot();
        let res = crate::util::allow_threads_parking(py, || {
            self.owned
                .with_mut_unless_cancelled(|s| reconfigure_and_refresh(s, handles, cfg))
        });
        match res {
            Ok(r) => r.map_err(|e| mux_sender_err(py, &SRT, e)),
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
        }
    }

    // ── Handle getters ────────────────────────────────────────────────────
    //
    // Answered from the snapshot's cell, never the slot, so these do not
    // wait behind a `send_*` or a `reconfigure` parked on another thread;
    // `reconfigure` stores the new handles in the cell before it lets go
    // of the slot. A closed sender answers `None`.

    fn video_handle(&self) -> Option<PyVideoStreamHandle> {
        self.owned
            .open_snapshot()
            .and_then(|s| s.get().video)
            .map(PyVideoStreamHandle)
    }

    fn klv_handle(&self) -> Option<PyKlvStreamHandle> {
        self.owned
            .open_snapshot()
            .and_then(|s| s.get().klv)
            .map(PyKlvStreamHandle)
    }

    fn audio_handle(&self) -> Option<PyAudioStreamHandle> {
        self.owned
            .open_snapshot()
            .and_then(|s| s.get().audio)
            .map(PyAudioStreamHandle)
    }

    fn subtitle_handle(&self) -> Option<PySubtitleStreamHandle> {
        self.owned
            .open_snapshot()
            .and_then(|s| s.get().subtitle)
            .map(PySubtitleStreamHandle)
    }

    fn data_handle(&self) -> Option<PyDataStreamHandle> {
        self.owned
            .open_snapshot()
            .and_then(|s| s.get().data)
            .map(PyDataStreamHandle)
    }

    // ── Stats ──────────────────────────────────────────────────────────────

    /// `(SocketStats, MuxerStats)` snapshot. Same shape as
    /// `MuxSender.stats()`. `SocketStats` may report zeros while the
    /// transport is mid-reconnect (the inner socket is `None`).
    ///
    /// Waits (GIL released) for a push in flight on another thread: the
    /// slot lock is taken inside `detach`, so holding the GIL while
    /// waiting for it can never freeze the interpreter.
    fn stats(&self, py: Python<'_>) -> PyResult<(Py<SocketStats>, Py<MuxerStats>)> {
        let (sock, pipe) = pyok(
            py,
            &SRT,
            crate::util::allow_threads_parking(py, || {
                self.owned
                    // counters live inside the shell and have no value to report while a parked call holds it
                    .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |s| {
                        (s.socket_stats().unwrap_or_default(), s.stats())
                    })
            }),
        )?;
        let mut mux_stats = tst_core::mpegts::mux::MuxerStats::default();
        mux_stats.ts_packets_emitted = pipe.packets_sent;
        mux_stats.ts_bytes_emitted = pipe.bytes_sent;
        mux_stats.programs_configured = pipe.programs_configured;
        mux_stats.late_metadata_pushes = pipe.late_metadata_pushes;
        mux_stats.per_stream = pipe.per_stream;
        let sock_py = Py::new(py, SocketStats::from(&sock))?;
        let mux_py = Py::new(py, MuxerStats::from(&mux_stats))?;
        Ok((sock_py, mux_py))
    }

    /// Total number of times the reconnect factory has been invoked
    /// since construction. 0 means the initial connect is still live;
    /// rising values mean the inner SRT socket has been rebuilt (or a
    /// rebuild attempt failed and was retried).
    fn reconnect_attempts(&self) -> u64 {
        self.attempts.load(Ordering::Acquire)
    }

    /// Reconnect/gap telemetry: attempts, successes, current gap-buffer
    /// depth, and drop counters. Mirror of `ManagedSender.reconnect_stats`.
    ///
    /// Requires the sender not be closed (mirrors the CLOSED check
    /// every other managed getter runs); the counters themselves are
    /// readable independent of the inner transport's connect state.
    ///
    /// Raises `SrtError(IO)` if the internal gap-buffer lock is
    /// poisoned.
    fn reconnect_stats(&self, py: Python<'_>) -> PyResult<Py<ManagedTransportStats>> {
        if self.owned.is_closed() {
            return Err(raise(py, &SRT, BindingError::from(HandleState::Closed)));
        }
        let stats = crate::util::allow_threads_parking(py, || self.stats_handle.stats())
            .ok_or_else(|| {
                raise(
                    py,
                    &SRT,
                    BindingError::new(
                        BindingErrorKind::SrtIo,
                        "reconnect stats unavailable: gap lock poisoned",
                    ),
                )
            })?;
        Py::new(py, ManagedTransportStats::from(&stats))
    }

    // ── Lifecycle ──────────────────────────────────────────────────────────

    /// Shareable cancel handle. `.cancel()` from any thread latches the
    /// managed transport's close flag and wakes a push parked anywhere in
    /// the reconnect loop (backoff wait, factory connect) or in the live
    /// send; that push raises `SrtError(CLOSED)`. Mirrors
    /// `ManagedSender.cancel_handle()`.
    fn cancel_handle(&self, py: Python<'_>) -> PyResult<Py<PyCancelHandle>> {
        Py::new(
            py,
            PyCancelHandle::for_shell(&self.cancel, self.owned.cancel_arc()),
        )
    }

    /// Close the sender. Fires the managed cancel BEFORE taking the slot,
    /// so a push parked on another thread ends with `SrtError(CLOSED)`;
    /// then drops the managed transport (which closes the inner SRT
    /// socket). Idempotent.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        close_owned(py, &SRT, &self.owned)
    }

    /// Drain every byte the muxer still holds to the transport, raise the
    /// error that says why something was left, then close the transport. Unlike
    /// `close()` it sends what is still buffered and reports the loss it
    /// can see. The sender is closed either way, so call it
    /// once: after a `finish()` that raised every later one raises `CLOSED`.
    /// After one that succeeded a second is a no-op unless the sender has
    /// been cancelled (after a cancel every `finish()` raises `CLOSED`). A
    /// `finish()` after `close()` is a no-op too.
    ///
    /// Unlike `close()` this does NOT cancel first: a push parked on
    /// another thread — including one waiting out a reconnect backoff —
    /// keeps the slot and `finish()` waits behind it; `close()` instead
    /// if that is not wanted. After `cancel_handle().cancel()`, `finish()`
    /// raises `CLOSED`, buffered data included. It raises `BROKEN` when the
    /// connection was lost and not replaced, and can also do so when it was
    /// lost before the end with nothing left to send, even if the receiver has
    /// everything.
    fn finish(&self, py: Python<'_>) -> PyResult<()> {
        // lossless shutdown: drains the muxer through the transport, documented to wait behind a send in flight
        match crate::util::allow_threads_parking(py, || {
            self.owned
                .with_ref_blocking_unless_cancelled(BlockingReason::IsItselfBlocking, |s| {
                    s.finish()
                })
        }) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(mux_sender_err(py, &SRT, e)),
            // Already closed: the slot is empty, which is the same answer
            // a second `finish()` gets from the shell itself — stay quiet.
            Err(HandleState::Closed) => Ok(()),
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
        }
    }

    /// `True` while the sender holds a live transport (a push in flight on
    /// another thread counts as live).
    fn is_alive(&self) -> bool {
        self.owned.alive(|s| s.is_alive())
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: &Bound<'_, PyAny>,
        _exc_value: &Bound<'_, PyAny>,
        _traceback: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        self.close(py)?;
        Ok(false)
    }

    fn __repr__(&self) -> String {
        if !self.owned.is_closed() {
            format!(
                "ManagedMuxSender(open, reconnect_attempts={})",
                self.reconnect_attempts()
            )
        } else {
            "ManagedMuxSender(closed)".to_string()
        }
    }
}

// ---------------------------------------------------------------------------
// PyManagedDemuxReceiver — wraps ManagedDemuxReceiver<SrtTransport>.
// ---------------------------------------------------------------------------

/// Single-call convenience wrapper that owns a `ManagedDemuxReceiver` +
/// SRT transport with auto-reconnect.
///
/// Construct via `ManagedDemuxReceiver.from_url(url,
/// demux_config=DemuxerConfig(...), policy=ReconnectPolicy(...))`. URL
/// may specify `?mode=listener` (default for the receiver side) or
/// `?mode=caller`; in caller mode the wrapper will dial the configured
/// peer on each reconnect, in listener mode it re-binds and re-accepts.
///
/// On reconnect, the inner [`tst_pipeline::ManagedDemuxReceiver`] emits
/// a [`tstrans.mpegts.DemuxEvent.ReconnectDiscontinuity`] event before
/// any post-reconnect events. Consumers should drop per-stream caches on
/// receipt and rebuild from the next `ProgramMap` event.
///
/// `policy.mode` is send-side only: `ReconnectMode.BACKGROUND` on a
/// policy handed to `ManagedDemuxReceiver` logs a warning on the Rust
/// side and the receiver reconnects on the caller's thread anyway
/// (i.e. it behaves as `ReconnectMode.BLOCKING`).
///
/// `end_reason()` reports why the receive session ended
/// (`tstrans.shells.EndReason`), or `None` while it is still live.
///
/// Use as a context manager for guaranteed cleanup:
/// ```python
/// from tstrans.srt import ManagedDemuxReceiver, ReconnectPolicy
///
/// with ManagedDemuxReceiver.from_url(
///     "srt://:7000?mode=listener", policy=ReconnectPolicy()
/// ) as rx:
///     for event in rx:
///         match event:
///             case DemuxEvent.ReconnectDiscontinuity():
///                 cache = {}  # rebuild on next ProgramMap
///             case DemuxEvent.Video(...): ...
///             case DemuxEvent.Metadata(...): ...
/// ```
#[pyclass(name = "ManagedDemuxReceiver", module = "tstrans.srt")]
pub(crate) struct PyManagedDemuxReceiver {
    /// Live receiver behind a mutex so a concurrent `__next__` /
    /// `close()` from different Python threads serialise cleanly.
    /// `Option` so `close()` can take + drop the inner shell.
    owned: Owned<RustManagedDemuxReceiver<SrtTransport>, TsBytesDemuxedHandle>,
    /// Cancel handle pulled from the receiver at construction. Held
    /// outside the mutex so `close()` can fire it BEFORE acquiring the
    /// lock — wakes any thread parked in `__next__`'s `recv_event`,
    /// which then drops the mutex guard and the close path can take
    /// ownership of `inner` cleanly.
    /// Shared cancel state: the same `Arc` every
    /// `CancelHandle` this shell hands out holds, so `close()` here and
    /// `cancel()` through any handle flip one observable flag.
    cancel: Arc<CancelSource>,
    /// `ManagedHandles.attempts` — the core's factory-invocation counter.
    /// Symmetric with `PyManagedMuxSender`.
    attempts: Arc<AtomicU64>,
}

impl Drop for PyManagedDemuxReceiver {
    fn drop(&mut self) {
        drop_owned(&SRT, &self.owned);
    }
}

impl PyManagedDemuxReceiver {
    /// When `pid` last carried an item, or `None`; `SrtError(CLOSED)` once
    /// closed. Waits behind a parked `__next__`, as `socket_stats()`.
    fn last_seen_instant(
        &self,
        py: Python<'_>,
        pid: u16,
    ) -> PyResult<Option<std::time::SystemTime>> {
        pyok(
            py,
            &SRT,
            crate::util::allow_threads_parking(py, || {
                self.owned
                    // per-PID timestamp lives in the demuxer stats inside the shell; blocking caveat documented with the watchdog recipe
                    .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |rx| {
                        rx.stats().per_stream.get(&pid).and_then(|s| s.last_seen)
                    })
            }),
        )
    }
}

#[pymethods]
impl PyManagedDemuxReceiver {
    /// Bind (or connect) a managed receiver to `url`.
    ///
    /// `demux_config` is an optional `tstrans.mpegts.DemuxerConfig`
    /// dataclass; defaults are used when `None`. `policy` defaults to
    /// `ReconnectPolicy()` (matches Rust default).
    ///
    /// Raises `SrtError(CONFIG_INVALID)` for a bad URL. In caller mode a
    /// failed handshake is `SrtError(CONNECT_FAILED | TIMEOUT)`. In
    /// listener mode any bind or accept fault is `SrtError(BROKEN)` — the
    /// message is prefixed `bind: ` or `accept: `. Before 0.7.0 the
    /// listener open had its own mapping (`CONNECT_FAILED` /
    /// `CONFIG_INVALID` for bind, `ACCEPT_FAILED` / `TIMEOUT` for accept);
    /// it now shares `SrtUrl::accept_one` with the C ABI, which classifies
    /// both as transport faults.
    ///
    /// `cancel`: no handle exists until this returns, so the first accept
    /// is cancelled through an `OpenCancel` made beforehand: its `cancel()`
    /// from another thread ends the accept with `SrtError(CLOSED)`, and an
    /// object already cancelled refuses the open before `demux_config` and
    /// the URL are looked at (a `demux_config` it cannot read is reported
    /// before a bad URL).
    /// A caller-mode connect ends too, once its address is resolved, and an
    /// open that ends after the cancel raises `SrtError(CLOSED)` and closes
    /// a connection it had made again. Interpreter exit wakes the first accept too, with
    /// or without it. After this returns, `cancel_handle()` is the
    /// receiver's cancel: the `OpenCancel` no longer reaches it or its
    /// reconnects.
    #[staticmethod]
    #[pyo3(signature = (url, *, demux_config = None, policy = None, cancel = None))]
    fn from_url(
        py: Python<'_>,
        url: &str,
        demux_config: Option<&Bound<'_, PyAny>>,
        policy: Option<PyReconnectPolicy>,
        cancel: Option<&Bound<'_, PyOpenCancel>>,
    ) -> PyResult<Self> {
        let oc = object_of(cancel);
        let slot = begin(&oc).ok_or_else(|| raise(py, &SRT, closed()))?;
        // Translate the DemuxerConfig dataclass with the GIL held.
        let demux_opts = match demux_config
            .map(|cfg_obj| crate::mpegts::build_demuxer_config(py, cfg_obj))
            .transpose()
        {
            Ok(opts) => opts,
            Err(e) => return Err(refuse_config(py, &SRT, slot, e)),
        };
        let parsed = match SrtUrl::parse(url) {
            Ok(parsed) => parsed,
            Err(e) => return Err(raise(py, &SRT, refuse(slot, BindingError::from(e)))),
        };
        let policy_inner = policy.map(|p| p.inner).unwrap_or_default();
        // `tst_srt::shells` dispatches on `url.mode` (both modes are legal
        // here) and snapshots the end-reason handle before the shell move.
        // The slot is the open's, so `cancel` reaches the first accept, and
        // it is registered with the exit hook before the accept parks: no
        // caller handle exists until this constructor returns, so without
        // the registration an exit joining this thread would hang.
        let (receiver, handles) = crate::util::allow_threads_parking(py, || {
            let r = {
                let _accept_guard = crate::util::register_accept_slot(&slot);
                tst_srt::shells::managed_demux_receiver_from_url_with_cancel(
                    &parsed,
                    policy_inner,
                    demux_opts.unwrap_or_default(),
                    Arc::clone(&slot),
                )
                .map_err(BindingError::from)
            };
            finish(slot, r)
        })
        .map_err(|e| raise(py, &SRT, e))?;
        let cancel = CancelSource::new(handles.cancel);
        let ts_bytes = receiver.ts_bytes_demuxed_handle();
        Ok(Self {
            owned: Owned::new(receiver, cancel.as_dyn(), ts_bytes)
                .with_end_reason(handles.end_reason),
            cancel,
            attempts: handles.attempts,
        })
    }

    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// Block until the next `DemuxEvent` is available. Emits
    /// `DemuxEvent.ReconnectDiscontinuity` once after each transport
    /// reconnect; consumers should drop per-stream caches on receipt
    /// and rebuild from the next `ProgramMap`.
    ///
    /// Raises `StopIteration` on a clean end of stream — which includes an
    /// exhausted reconnect budget: the decorator's give-up reaches the shell
    /// as `EndOfStream`, so iteration ends cleanly and `end_reason()` reports
    /// `EndReason.RECONNECT_EXHAUSTED`. Raises `SrtError` on a
    /// transport-side failure the decorator did not absorb (a cancel arrives
    /// as `SrtError(CLOSED)`); `DemuxError` on demuxer failure.
    fn __next__(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let res = crate::util::allow_threads_parking(py, || {
            self.owned.with_mut_unless_cancelled(|rx| rx.recv_event())
        });
        match res {
            Err(state) => Err(raise(py, &SRT, BindingError::from(state))),
            Ok(Ok(None)) => Err(pyo3::exceptions::PyStopIteration::new_err(())),
            Ok(Ok(Some(ev))) => crate::mpegts::convert_event(py, &ev),
            Ok(Err(e)) => Err(demux_recv_err(py, &SRT, e)),
        }
    }

    fn cancel_handle(&self, py: Python<'_>) -> PyResult<Py<PyCancelHandle>> {
        Py::new(
            py,
            PyCancelHandle::for_shell(&self.cancel, self.owned.cancel_arc()),
        )
    }

    /// Wire-level transport stats (RTT, bytes received, etc.) sourced
    /// from the underlying `ManagedRecvTransport::socket_stats`. Returns
    /// `SrtError(CLOSED)` if the receiver has been closed, or all-zero
    /// stats if the wrapper is mid-reconnect.
    ///
    /// Releases the GIL while taking the `Owned` slot, so a concurrent
    /// `__next__` parked in `recv_event` (which holds that same slot
    /// inside `detach`) cannot freeze the interpreter.
    fn socket_stats(&self, py: Python<'_>) -> PyResult<Py<SocketStats>> {
        // Two-step: acquire the outer mutex inside detach so the GIL
        // is free while waiting. Without this, a parked __next__ holding the
        // mutex inside detach would freeze all Python threads.
        let core = pyok(
            py,
            &SRT,
            crate::util::allow_threads_parking(py, || {
                self.owned
                    // counters live inside the shell and have no value to report while a parked call holds it
                    .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |rx| {
                        rx.socket_stats().unwrap_or_default()
                    })
            }),
        )?;
        Py::new(py, SocketStats::from(&core))
    }

    /// The receive counters, the `tstrans.shells.DemuxReceiverStats`
    /// record (cumulative across reconnects; the packet a reconnect's
    /// splice drops is counted here and not in `ts_bytes_demuxed()`).
    /// Same access pattern as `socket_stats`; raises `SrtError(CLOSED)`
    /// after `close()`.
    fn stats(&self, py: Python<'_>) -> PyResult<Py<DemuxReceiverStats>> {
        let stats = pyok(
            py,
            &SRT,
            crate::util::allow_threads_parking(py, || {
                self.owned
                    // counters live inside the shell and have no value to report while a parked call holds it
                    .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |rx| rx.stats())
            }),
        )?;
        Py::new(py, DemuxReceiverStats::from(&stats))
    }

    /// SRT-specific stats. Same access pattern as `socket_stats` — peers
    /// the inner managed transport for its `SocketStats`, projects out
    /// the SRT-only fields. Today this returns the same `SocketStats`
    /// view as `socket_stats` because `ManagedRecvTransport` doesn't
    /// expose a separate SRT stats accessor — they're already in the
    /// `SocketStats` shape.
    fn srt_stats(&self, py: Python<'_>) -> PyResult<Py<SocketStats>> {
        // Same as socket_stats today; reserved for future projection.
        self.socket_stats(py)
    }

    /// Total number of times the reconnect factory has been invoked
    /// since construction. Mirror of `ManagedMuxSender.reconnect_attempts`.
    fn reconnect_attempts(&self) -> u64 {
        self.attempts.load(Ordering::Acquire)
    }

    /// Wall-clock time the stream identified by `pid` last carried an
    /// item through this receiver (last emitted event), as a UTC-aware
    /// `datetime.datetime`. `None` if `pid` was never seen, including an
    /// unrecognized PID (no range check beyond the native `u16`, mirror
    /// of `Muxer.stream_codec_stats`'s pid handling: unknown → `None`,
    /// no dedicated "bad pid" error).
    ///
    /// Same access pattern as `socket_stats`: releases the GIL before
    /// taking the `Owned` slot, so a concurrent `__next__` parked in
    /// `recv_event` (holding that same slot inside `detach`)
    /// can't freeze the interpreter. Raises
    /// `SrtError(CLOSED)` if the receiver has been closed.
    fn last_seen(&self, py: Python<'_>, pid: u16) -> PyResult<Option<Py<PyAny>>> {
        self.last_seen_instant(py, pid)?
            .map(|t| crate::util::utc_datetime(py, t))
            .transpose()
    }

    /// `last_seen(pid)` as a Unix-epoch microsecond count. Deprecated:
    /// warns first; removed in 0.12.0.
    fn last_seen_micros(&self, py: Python<'_>, pid: u16) -> PyResult<Option<u64>> {
        PyErr::warn(
            py,
            &py.get_type::<pyo3::exceptions::PyDeprecationWarning>(),
            c"ManagedDemuxReceiver.last_seen_micros() is deprecated: use last_seen(); removed in 0.12.0",
            1,
        )?;
        Ok(self
            .last_seen_instant(py, pid)?
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_micros() as u64))
    }

    /// Aligned TS bytes the demuxer has been fed, across reconnects.
    /// Returns the last value after `close()` and never waits for a
    /// parked `__next__`.
    fn ts_bytes_demuxed(&self) -> u64 {
        self.owned.snapshot().get()
    }

    /// Why this receive session ended — a `tstrans.shells.EndReason`
    /// member, or `None` while the stream is still live (or if it ended
    /// through a path this type doesn't instrument).
    ///
    /// Recorded first-writer-wins by the underlying
    /// `tst_pipeline::ManagedDemuxReceiver`, so it survives `close()`:
    /// the handle was captured at construction, independent of `inner`.
    /// Reads a lock-free `OnceLock` cell — it never touches the `inner`
    /// mutex, so it is safe to call from a watchdog thread while another
    /// thread is parked in `__next__` (no `detach` needed, and no
    /// GIL↔Mutex ordering to respect).
    ///
    /// Only two of the three variants are reachable on the managed-SRT
    /// path today: `RECONNECT_EXHAUSTED` (the reconnect budget ran out —
    /// a peer FIN arrives as a retryable break, so this is also what a
    /// peer close under a zero-retry policy reports) and `CANCELLED`
    /// (caller fired `cancel_handle()` or `close()`). `END_OF_STREAM` is
    /// reserved for a future transport that can signal a clean EOS
    /// distinct from budget exhaustion.
    fn end_reason(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        match self.owned.end_reason() {
            Some(r) => crate::shells::end_reason::end_reason_to_py(py, &r),
            None => Ok(None),
        }
    }

    /// Close the receiver. Fires the cancel handle BEFORE acquiring the
    /// mutex so a concurrent `__next__` parked in `recv_event` unparks
    /// promptly. Idempotent.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        close_owned(py, &SRT, &self.owned)
    }

    /// `True` while the receiver holds a live shell (a `__next__` parked on
    /// another thread counts as live; the probe never waits).
    fn is_alive(&self) -> bool {
        self.owned.alive(|r| r.is_alive())
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: &Bound<'_, PyAny>,
        _exc_value: &Bound<'_, PyAny>,
        _traceback: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        self.close(py)?;
        Ok(false)
    }

    fn __repr__(&self) -> String {
        if self.owned.is_closed() {
            "ManagedDemuxReceiver(closed)".to_string()
        } else {
            format!(
                "ManagedDemuxReceiver(open, reconnect_attempts={})",
                self.reconnect_attempts()
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Module registration.
// ---------------------------------------------------------------------------

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyManagedMuxSender>()?;
    m.add_class::<PyManagedDemuxReceiver>()?;
    Ok(())
}
