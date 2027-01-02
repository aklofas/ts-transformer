//! `MuxPublisher` shell (concrete `HlsPublisher`).
//!
//! `tstrans.hls.MuxPublisher` wraps
//! `tst_pipeline::MuxPublisher<tst_hls::HlsPublisher>`: it owns a
//! `Muxer` + an `HlsPublisher`, accepts elementary streams
//! (video / klv / audio / subtitle), muxes them into MPEG-TS, and pushes
//! the resulting bytes into the HLS sink (which segments + serves them).
//!
//! Design note: the class monomorphizes over the concrete `HlsPublisher`
//! (the only publisher impl that exists) instead of adapting *any* Python
//! `Publisher` subclass back to the Rust `Publisher` trait via per-call GIL
//! acquisition. This matches tst-c (handles are concrete per-transport,
//! never `Box<dyn ...>`); the `shells/mux_sender.rs::PyMuxSender` shell
//! erases its transport instead (`MuxSender<Box<dyn Transport>>`).
//!
//! `with_config_hls(publisher, program_config)` *consumes* the
//! `HlsPublisher` (moves its inner out of the `Option`); the source
//! handle becomes closed. `finish_into_publisher()` consumes the
//! `MuxPublisher` and returns a fresh `HlsPublisher` wrapping the inner
//! publisher so the caller can still `finish()` / `render_playlist()` /
//! `local_addr()` it.
//!
//! GIL: every method that needs the shell takes the mutex inside
//! `py.detach` (`with_inner`), never while holding the GIL — a
//! `push_*` on another thread holds that mutex with the GIL released and
//! needs the GIL back to let go of it. `__repr__`, `stats()` and
//! `server_stats()` take no lock: they read the shell's statistics handle
//! and the HTTP server's, kept beside the mutex.

#![allow(unsafe_op_in_unsafe_fn, clippy::useless_conversion)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

use tst_hls::{HlsPublisher, HlsServerStatsHandle};
use tst_pipeline::{MuxPublisher as RustMuxPublisher, MuxPublisherError, MuxPublisherStatsHandle};

use crate::generated::stats_hls::{HlsServerStats, MuxPublisherStats};
use crate::hls::publisher::PyHlsPublisher;
use crate::hls::publisher_abc::PyPublisherStats;
use crate::hls::{Locked, map_mux_publisher_error};
use crate::mux::{PyMuxerProgramConfig, py_pts90khz};
use crate::raise::{HLS, raise};
use tst_pipeline::binding::{BindingError, BindingErrorKind};

// ---------------------------------------------------------------------------
// PyMuxPublisher — wraps MuxPublisher<HlsPublisher>
// ---------------------------------------------------------------------------

/// Owns a `Muxer` + an `HlsPublisher`; push elementary streams, the
/// shell muxes to MPEG-TS and feeds the HLS sink.
///
/// Construct via `MuxPublisher.with_config_hls(publisher, program_config)`
/// — which *consumes* the `HlsPublisher`. Recover the publisher (e.g. to
/// `finish()` it cleanly) via `finish_into_publisher()`.
///
/// Example:
/// ```python
/// from tstrans.hls import HlsPublisher, MuxPublisher, HlsMode
/// from tstrans.mpegts import MuxerProgramConfigBuilder, VideoCodec, Pts90khz
///
/// pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir("/tmp/hls").build()
/// program = MuxerProgramConfigBuilder(1, 0x100).add_video(0x101, VideoCodec.H264).build()
/// mp = MuxPublisher.with_config_hls(pub, program)
/// mp.push_video(b"\x00\x00\x00\x01\x65...", pts=Pts90khz.from_raw(0), key_frame=True)
/// pub = mp.finish_into_publisher()
/// pub.finish()
/// ```
#[pyclass(name = "MuxPublisher", module = "tstrans.hls")]
pub(crate) struct PyMuxPublisher {
    /// `Option` so `finish_into_publisher()` can move the shell out while
    /// keeping the PyClass addressable for repeated no-op closes.
    /// `Mutex` because the push methods all take `&self` (the inner Rust
    /// `MuxPublisher` already holds its own `Mutex<Inner>` — the outer
    /// `Mutex<Option<...>>` only guards the take-on-finish).
    ///
    /// Only ever locked with the GIL released (`with_inner`): a push holds
    /// it across its native call and needs the GIL back before the guard
    /// drops, so a thread waiting for it with the GIL held would freeze
    /// the interpreter.
    inner: Mutex<Option<RustMuxPublisher<HlsPublisher>>>,
    /// Latched when `inner` is moved out, so `__repr__` and `stats()`
    /// never take it.
    finished: AtomicBool,
    /// The shell's counters, taken before it moved into `inner`: read
    /// without the mutex, so `stats()` never waits for a push.
    stats: MuxPublisherStatsHandle,
    /// The publisher's HTTP server counters (`None` without a server),
    /// taken before the publisher moved into the shell: `server_stats()`
    /// reads them without the mutex.
    server_stats: Option<HlsServerStatsHandle>,
}

/// A delay inside the next shell construction of `with_config_hls`, standing
/// in for its wait for a lock the HTTP server holds. Test-only.
#[cfg(feature = "py-test-hooks")]
static CONSTRUCTION_DELAY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `_hls_slow_mux_construction_for_test(delay_ms)`: the next
/// `MuxPublisher.with_config_hls` takes `delay_ms` longer to build its
/// shell.
#[cfg(feature = "py-test-hooks")]
#[pyfunction]
#[pyo3(name = "_hls_slow_mux_construction_for_test")]
pub(crate) fn slow_mux_construction_for_test(delay_ms: u64) {
    CONSTRUCTION_DELAY_MS.store(delay_ms, Ordering::SeqCst);
}

#[cfg(feature = "py-test-hooks")]
fn construction_delay() {
    let ms = CONSTRUCTION_DELAY_MS.swap(0, Ordering::SeqCst);
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

/// A `MuxPublisher` collected without `finish_into_publisher()` is
/// abortive: bytes a failed push retained are discarded and no closing cut
/// is written. The publisher's own teardown runs with the GIL released.
impl Drop for PyMuxPublisher {
    fn drop(&mut self) {
        // `&mut self`: no other holder, so no lock to wait for.
        let taken = self
            .inner
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mp) = taken {
            crate::util::drop_blocking(move || drop(mp.abort()));
        }
    }
}

impl PyMuxPublisher {
    /// Hold `inner` for `hold`, with the GIL released, as a push holds it.
    #[cfg(feature = "py-test-hooks")]
    pub(crate) fn hold_slot(&self, py: Python<'_>, hold: std::time::Duration) {
        crate::util::allow_threads_parking(py, || {
            let _guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            std::thread::sleep(hold);
        });
    }

    /// Whether a call on another thread holds `inner`. Never waits; the
    /// lock is tried with the GIL released, as every lock of `inner` is.
    #[cfg(feature = "py-test-hooks")]
    pub(crate) fn slot_held(&self, py: Python<'_>) -> bool {
        crate::util::allow_threads_parking(py, || {
            matches!(
                self.inner.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            )
        })
    }

    /// Run `f` on the shell. The mutex is taken, used and released with
    /// the GIL released; the exception is built afterwards.
    fn with_inner<F, R>(&self, py: Python<'_>, f: F) -> PyResult<R>
    where
        F: FnOnce(
                &RustMuxPublisher<HlsPublisher>,
            ) -> Result<R, MuxPublisherError<tst_hls::HlsError>>
            + Send,
        R: Send,
    {
        crate::util::allow_threads_parking(py, || {
            let guard = self.inner.lock().map_err(|_| Locked::Poisoned)?;
            let inner = guard.as_ref().ok_or(Locked::Gone)?;
            f(inner).map_err(Locked::Inner)
        })
        .map_err(|e| Self::raise_locked(py, e))
    }

    fn raise_locked(py: Python<'_>, e: Locked<MuxPublisherError<tst_hls::HlsError>>) -> PyErr {
        match e {
            Locked::Poisoned => PyRuntimeError::new_err("MuxPublisher mutex poisoned"),
            Locked::Gone => raise(
                py,
                &HLS,
                BindingError::new(BindingErrorKind::Closed, "MuxPublisher already finished"),
            ),
            Locked::Inner(e) => map_mux_publisher_error(py, e),
        }
    }
}

#[pymethods]
impl PyMuxPublisher {
    /// Build a `MuxPublisher` from a single-program config + an
    /// `HlsPublisher`. **Consumes** `publisher` — the passed
    /// `HlsPublisher` handle becomes closed.
    ///
    /// Raises `HlsError(INVALID_CONFIG)` if the muxer rejects the program
    /// config, or `HlsError(FINISHED)` if `publisher` was already
    /// consumed / finished. A rejected config raises and leaves the source
    /// unconsumed.
    #[staticmethod]
    fn with_config_hls(
        py: Python<'_>,
        publisher: &Bound<'_, PyHlsPublisher>,
        program_config: PyRef<'_, PyMuxerProgramConfig>,
    ) -> PyResult<Self> {
        // 1. Wrap the single MuxerProgramConfig in a MuxerConfig before the
        //    take, so a refused config leaves the publisher usable.
        let mut cfg_builder = tst_core::mpegts::mux::MuxerConfig::builder();
        cfg_builder.add_program(program_config.inner.clone());
        let muxer_cfg = cfg_builder.build().map_err(|e| {
            raise(
                py,
                &HLS,
                BindingError::new(BindingErrorKind::HlsInvalidConfig, e.to_string()),
            )
        })?;

        // 2. Take ownership of the inner HlsPublisher (consumes the handle).
        //    Through the publisher's own mutex with the GIL released — a
        //    PyO3 `borrow_mut()` here would panic ("Already borrowed") while
        //    another thread is inside `push_ts`.
        let hls = {
            let pub_ref = publisher.borrow();
            pub_ref.take(py)?.ok_or_else(|| {
                raise(
                    py,
                    &HLS,
                    BindingError::new(
                        BindingErrorKind::HlsFinished,
                        "HlsPublisher already consumed or finished",
                    ),
                )
            })?
        };

        // 3. Hand publisher + config to the pipeline shell, keeping the
        //    server's counters, which the shell does not reach. With the
        //    GIL released: the shell reads the publisher under the lock an
        //    HTTP request holds while it renders a playlist.
        let (server_stats, built) = crate::util::allow_threads_parking(py, move || {
            #[cfg(feature = "py-test-hooks")]
            construction_delay();
            let server_stats = hls.server_stats_handle();
            (server_stats, RustMuxPublisher::with_config(hls, muxer_cfg))
        });
        let mp = built.map_err(|e| map_mux_publisher_error(py, e))?;
        let stats = mp.stats_handle();
        Ok(Self {
            inner: Mutex::new(Some(mp)),
            finished: AtomicBool::new(false),
            stats,
            server_stats,
        })
    }

    // ── Push family ─────────────────────────────────────────────────────────

    /// Push one video access unit (Annex-B framing). A `key_frame` begins a
    /// new segment once the open one has reached the segment duration; without
    /// one in time another frame does, before the open segment is 499 ms
    /// longer than that.
    #[pyo3(signature = (nal, *, pts, key_frame = false))]
    fn push_video(
        &self,
        py: Python<'_>,
        nal: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
        key_frame: bool,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, nal)?;
        let slice = coerced.as_bytes();
        self.with_inner(py, |mp| mp.push_video(slice, rust_pts, key_frame))
    }

    /// [`Self::push_video`] with an explicit decode timestamp. Requires
    /// exactly one configured video stream. Segment cuts and pacing follow
    /// `pts`; `dts <= pts` is the caller's invariant and is not enforced.
    #[pyo3(signature = (nal, *, pts, dts, key_frame = false))]
    fn push_video_with_dts(
        &self,
        py: Python<'_>,
        nal: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
        dts: &Bound<'_, PyAny>,
        key_frame: bool,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let rust_dts = py_pts90khz(dts)?;
        let coerced = crate::util::coerce_bytes_like(py, nal)?;
        let slice = coerced.as_bytes();
        self.with_inner(py, |mp| {
            mp.push_video_with_dts(slice, rust_pts, rust_dts, key_frame)
        })
    }

    /// Push one KLV blob. `stream_index` is the metadata service id written
    /// into the Metadata AU cell for synchronous carriage; it is ignored for
    /// PrivateData and does not select a stream. On a synchronous stream
    /// whose descriptors do not declare that service id (the automatic
    /// descriptor declares 0) the push raises `MuxError(INVALID_USAGE)` and
    /// queues nothing.
    #[pyo3(signature = (klv, *, pts, stream_index = 0))]
    fn push_klv(
        &self,
        py: Python<'_>,
        klv: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
        stream_index: u8,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, klv)?;
        let slice = coerced.as_bytes();
        self.with_inner(py, |mp| mp.push_klv(slice, rust_pts, stream_index))
    }

    /// Push one or more pre-framed audio frames (ADTS for AAC,
    /// MPEG-2 audio frames for MP2).
    #[pyo3(signature = (frames, *, pts))]
    fn push_audio(
        &self,
        py: Python<'_>,
        frames: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, frames)?;
        let slice = coerced.as_bytes();
        self.with_inner(py, |mp| mp.push_audio(slice, rust_pts))
    }

    /// [`Self::push_video`] plus an ST 0604 MISP timestamp SEI spliced
    /// before the first VCL NAL unit. Requires exactly one configured video
    /// stream.
    #[pyo3(signature = (nal, *, pts, key_frame = false, misp))]
    fn push_video_misp(
        &self,
        py: Python<'_>,
        nal: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
        key_frame: bool,
        misp: PyRef<'_, crate::generated::codec::MispTimestamp>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, nal)?;
        let slice = coerced.as_bytes();
        // Converted while the GIL is held: `misp` is a GIL-bound PyRef.
        let rust_misp = tst_core::codec::misp_time::MispTimestamp::from(*misp);
        self.with_inner(py, |mp| {
            mp.push_video_misp(slice, rust_pts, key_frame, &rust_misp)
        })
    }

    /// Push one data payload on the program's single data stream: a PES
    /// pass-through, `pts` written only for a `carries_pts=True` stream.
    #[pyo3(signature = (data, *, pts))]
    fn push_data(
        &self,
        py: Python<'_>,
        data: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, data)?;
        let slice = coerced.as_bytes();
        self.with_inner(py, |mp| mp.push_data(slice, rust_pts))
    }

    /// Push one subtitle payload.
    #[pyo3(signature = (payload, *, pts))]
    fn push_subtitle(
        &self,
        py: Python<'_>,
        payload: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, payload)?;
        let slice = coerced.as_bytes();
        self.with_inner(py, |mp| mp.push_subtitle(slice, rust_pts))
    }

    /// Explicit segment-cut hint (IDR boundary). Cuts the current HLS
    /// segment so the next push starts a fresh decodable segment.
    fn cut_segment(&self, py: Python<'_>) -> PyResult<()> {
        self.with_inner(py, |mp| mp.cut_segment())
    }

    // ── Stats ────────────────────────────────────────────────────────────────

    /// Shell-level stats (`MuxPublisherStats`). Never waits for a push in
    /// progress on another thread: the counters are read one by one, so a
    /// read made during a push may show it in one counter and not yet in
    /// another; no counter ever decreases, and a read made after the push
    /// returned holds all of it. Raises `HlsError(CLOSED)` after
    /// `finish_into_publisher()`.
    fn stats(&self, py: Python<'_>) -> PyResult<MuxPublisherStats> {
        if self.finished.load(Ordering::Acquire) {
            return Err(Self::raise_locked(py, Locked::Gone));
        }
        Ok(MuxPublisherStats::from(&self.stats.stats()))
    }

    /// What the publisher's built-in HTTP server has done since it started
    /// (`HlsServerStats`), or `None` when it was built without a server.
    /// Never waits for a push in progress on another thread: the counters
    /// are the server's, read one by one; none ever decreases. Raises
    /// `HlsError(CLOSED)` after `finish_into_publisher()`, whose publisher
    /// answers from then on.
    fn server_stats(&self, py: Python<'_>) -> PyResult<Option<HlsServerStats>> {
        if self.finished.load(Ordering::Acquire) {
            return Err(Self::raise_locked(py, Locked::Gone));
        }
        Ok(self
            .server_stats
            .as_ref()
            .map(|h| HlsServerStats::from(&h.stats())))
    }

    /// Publisher-side universal stats (`PublisherStats`). Waits (GIL
    /// released) for a push in progress on another thread: the record is
    /// the publisher's own, kept behind the shell's lock.
    fn publisher_stats(&self, py: Python<'_>) -> PyResult<PyPublisherStats> {
        let stats = self.with_inner(py, |mp| Ok(mp.publisher_stats()))?;
        Ok(PyPublisherStats::from_core(stats))
    }

    // ── Lifecycle ──────────────────────────────────────────────────────────

    /// Consume the shell and return the owned `HlsPublisher`. The caller
    /// should then `finish()` it (writes the final playlist + tears down
    /// the HTTP server). Raises `HlsError(CLOSED)` if already consumed.
    fn finish_into_publisher(&self, py: Python<'_>) -> PyResult<PyHlsPublisher> {
        let hls = crate::util::allow_threads_parking(py, || {
            let mp = {
                let mut guard = self.inner.lock().map_err(|_| Locked::Poisoned)?;
                let mp = guard.take().ok_or(Locked::Gone)?;
                self.finished.store(true, Ordering::Release);
                mp
            };
            mp.finish().map_err(Locked::Inner)
        })
        .map_err(|e| Self::raise_locked(py, e))?;
        Ok(PyHlsPublisher::from_inner(hls))
    }

    fn __repr__(&self) -> String {
        if self.finished.load(Ordering::Acquire) {
            "MuxPublisher(finished)".to_string()
        } else {
            "MuxPublisher(open)".to_string()
        }
    }
}
