//! `RtspServer`, `MountHandle`, `RtspServerConfig` for RTP/RTSP.
//!
//! Bindings for `tst_rtp::rtsp::server::RtspServer` + `MountHandle`.
//! Construction goes through the pure-Python `RtspServerConfig`
//! dataclass (defined in `tstrans/rtp.py`): `RtspServer.start(cfg)`
//! reads the dataclass attributes here, fluent-builds the Rust
//! `RtspServerBuilder`, and returns a PyRtspServer.
//!
//! GIL release boundaries:
//! - `start`, `stop`, `__exit__`, `add_unicast_mount`, `add_multicast_mount`,
//!   `add_publish_mount`, `next_publisher`, `remove_mount`, every
//!   `MountHandle.push_*`, `flush`, `reset_stats` and both `stats` — wrap
//!   Rust work in `py.detach`.
//! - Handle getters — no release and no lock: they answer from the stream
//!   handles read when the mount was added, never from the mount's muxer.
//! - `peer_count`, `local_addr`, the `__repr__`s — no release: each waits
//!   for a lock whose holders do short in-memory work (listed in
//!   `scripts/check/c/snapshot-getters.sh`).
//! - Dataclass construction, `__enter__`, `cancel_handle`, `mount_rules` —
//!   no lock.

#![allow(unsafe_op_in_unsafe_fn, clippy::useless_conversion)]

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pyo3::intern;
use pyo3::prelude::*;
use secrecy::SecretString;

use tst_rtp::RtspServerBuilder;
use tst_rtp::RtspServerCancelHandle;
use tst_rtp::rtsp::server::RtspServer as RustRtspServer;
use tst_rtp::rtsp::server::mount::{MountHandle as RustMountHandle, MountKind as RustMountKind};

use crate::generated::stats_rtp::{MountStats, ServerStats};
use crate::mux::{
    PyAudioStreamHandle, PyDataStreamHandle, PyKlvStreamHandle, PyMuxerProgramConfig,
    PySubtitleStreamHandle, PyVideoStreamHandle, py_pts90khz,
};
use crate::raise::{RTSP, raise};
use crate::rtp::mount_rules::{PyMountRule, PyMountRules};
use crate::rtp::publish::PyPublishMount;
use tst_core::url::redact_url;
use tst_pipeline::binding::{BindingError, BindingErrorKind};

// ---------------------------------------------------------------------------
// Module registration.
// ---------------------------------------------------------------------------

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyRtspServer>()?;
    m.add_class::<PyMountHandle>()?;
    m.add_class::<PyRtspServerCancelHandle>()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// PyRtspServerCancelHandle — cross-thread hard-cancel.
// ---------------------------------------------------------------------------

/// Cross-thread hard-cancel handle for an [`RtspServer`][PyRtspServer].
///
/// Returned by [`RtspServer.cancel_handle()`][PyRtspServer::cancel_handle].
/// Cloning is cheap (`Arc`); multiple holders can race the cancel call
/// (idempotent). `.cancel()` sets a flag and returns. From then on mount
/// pushes, mount registration and removal, rule edits and a new
/// `next_publisher` raise `RtspError(CLOSED)` at once; a parked
/// `next_publisher` raises it within 100 ms; and within 100 ms the server
/// notices the cancel and ends its sessions, its listener, its multicast
/// senders and every publish mount's receiver (end of stream, as after
/// `stop()`). No Notice 5402 is sent. A `stop()` after it ends what is left
/// without the graceful path. A `cancel()` while a `stop()` (or the `with`
/// exit) runs shortens that call only by ending, within 100 ms, the
/// connections the server still reads after their last message: cancel before it
/// for an end without the Notice.
///
/// This is the server's own cancel handle; the `CancelHandle` of
/// `Sender` / `Receiver` is a distinct type.
#[pyclass(name = "RtspServerCancelHandle", module = "tstrans.rtp", frozen)]
#[derive(Clone)]
pub struct PyRtspServerCancelHandle {
    inner: RtspServerCancelHandle,
}

#[pymethods]
impl PyRtspServerCancelHandle {
    /// Fire the cancel signal. Idempotent — repeated calls are no-ops.
    pub fn cancel(&self) {
        self.inner.cancel();
    }

    /// True once `.cancel()` has been observed.
    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    fn __repr__(&self) -> String {
        format!(
            "RtspServerCancelHandle(cancelled={})",
            self.inner.is_cancelled()
        )
    }
}

// ---------------------------------------------------------------------------
// PyMountHandle.
// ---------------------------------------------------------------------------

/// Public mount surface returned by [`RtspServer.add_unicast_mount`] /
/// [`RtspServer.add_multicast_mount`]. Cloning is cheap (clones the
/// internal `Arc`); multiple holders can push from different threads.
///
/// All `push_*` methods release the GIL via `py.detach()` so
/// concurrent Python threads can run while the muxer/fanout work
/// proceeds. A push raises `RtspError(MOUNT)` when the muxer refuses the
/// frame, and `RtspError(CLOSED)` once the server has ended (`stop()`, from
/// the moment it begins; a `cancel()` on its `cancel_handle()`; or the
/// server being collected) or the mount was removed (`remove_mount`), and
/// so does `flush()`. The getters, `stats()` and `reset_stats()` keep
/// answering after either.
#[pyclass(name = "MountHandle", module = "tstrans.rtp", frozen)]
#[derive(Clone)]
pub struct PyMountHandle {
    inner: RustMountHandle,
    /// Read once when the mount is added. A mount's muxer is never
    /// reconfigured, so its handles cannot change, and the getters never
    /// wait for a push holding the muxer with the GIL held.
    streams: MountStreams,
}

#[derive(Clone)]
struct MountStreams {
    video: Vec<tst_core::mpegts::mux::VideoStreamHandle>,
    klv: Vec<tst_core::mpegts::mux::KlvStreamHandle>,
    audio: Vec<tst_core::mpegts::mux::AudioStreamHandle>,
    subtitle: Vec<tst_core::mpegts::mux::SubtitleStreamHandle>,
    data: Vec<tst_core::mpegts::mux::DataStreamHandle>,
}

impl MountStreams {
    fn of(mount: &RustMountHandle) -> Self {
        Self {
            video: mount.video_handles(),
            klv: mount.klv_handles(),
            audio: mount.audio_handles(),
            subtitle: mount.subtitle_handles(),
            data: mount.data_handles(),
        }
    }
}

impl PyMountHandle {
    /// Call with the GIL released: the snapshot takes the mount's muxer lock.
    fn new(inner: RustMountHandle) -> Self {
        let streams = MountStreams::of(&inner);
        Self { inner, streams }
    }
}

#[pymethods]
impl PyMountHandle {
    // ── Identity / introspection ────────────────────────────────────────────

    /// The mount path registered via `add_unicast_mount("/path", ...)`.
    pub fn mount_path(&self) -> String {
        self.inner.mount_path().to_string()
    }

    /// Live subscriber count on the broadcast channel.
    pub fn peer_count(&self) -> usize {
        self.inner.peer_count()
    }

    /// Discriminant string — `"unicast"` or `"multicast"`. Matches the
    /// kind passed to the originating `add_*_mount` call.
    pub fn mount_kind(&self) -> &'static str {
        match self.inner.mount_kind() {
            RustMountKind::Unicast => "unicast",
            RustMountKind::Multicast { .. } => "multicast",
            _ => "unknown",
        }
    }

    /// Snapshot of cumulative + live mount stats.
    #[expect(
        clippy::disallowed_methods,
        reason = "copies counters under short in-memory mutexes"
    )]
    pub fn stats(&self, py: Python<'_>) -> MountStats {
        MountStats::from(&py.detach(|| self.inner.stats()))
    }

    // ── Push surface — single stream variants ──────────────────────────────
    //
    // `pts` is keyword-only on every push method. Each method wraps the Rust call in
    // `py.detach(|| ...)` so other Python threads can run while
    // the muxer + broadcast fanout proceed.

    /// Push one video access unit onto the lone configured video stream.
    /// Accepts any bytes-like input (bytes / bytearray / memoryview /
    /// NumPy uint8). Raises `RtspError(MOUNT)` on muxer rejection or
    /// backpressure, and `RtspError(CLOSED)` once the server has ended
    /// (`stop()`, from the moment it begins; a `cancel()` on its
    /// `cancel_handle()`; or the server being collected).
    #[pyo3(signature = (nal, *, pts, key_frame = false))]
    pub fn push_video(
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
            self.inner.push_video(slice, rust_pts, key_frame)
        });
        res.map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    /// [`Self::push_video`] with an explicit decode timestamp, for a mount
    /// whose config has exactly one video stream. `dts <= pts` is the
    /// caller's invariant and is not enforced. Raises `RtspError(MOUNT)` on
    /// muxer rejection, including a config with several video streams, and
    /// `RtspError(CLOSED)` once the server has ended, as `push_video` does.
    #[pyo3(signature = (nal, *, pts, dts, key_frame = false))]
    pub fn push_video_with_dts(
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
        let res = crate::util::allow_threads_parking(py, || {
            self.inner
                .push_video_with_dts(slice, rust_pts, rust_dts, key_frame)
        });
        res.map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    /// Push one KLV blob onto the lone configured KLV stream.
    /// `metadata_service_id` defaults to 0 (single-service case).
    /// Accepts any bytes-like input.
    #[pyo3(signature = (klv, *, pts, metadata_service_id = 0))]
    pub fn push_klv(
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
            self.inner.push_klv(slice, rust_pts, metadata_service_id)
        });
        res.map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    /// Push one audio frame onto the lone configured audio stream.
    /// Accepts any bytes-like input.
    #[pyo3(signature = (frames, *, pts))]
    pub fn push_audio(
        &self,
        py: Python<'_>,
        frames: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, frames)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || self.inner.push_audio(slice, rust_pts));
        res.map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    /// Push one subtitle payload onto the lone configured subtitle stream.
    /// Accepts any bytes-like input.
    #[pyo3(signature = (payload, *, pts))]
    pub fn push_subtitle(
        &self,
        py: Python<'_>,
        payload: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, payload)?;
        let slice = coerced.as_bytes();
        let res =
            crate::util::allow_threads_parking(py, || self.inner.push_subtitle(slice, rust_pts));
        res.map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    /// Push one data payload onto the lone configured data stream.
    /// Pass-through: lands verbatim as one PES packet on stream_id 0xBD.
    #[pyo3(signature = (data, *, pts))]
    pub fn push_data(
        &self,
        py: Python<'_>,
        data: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let coerced = crate::util::coerce_bytes_like(py, data)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || self.inner.push_data(slice, rust_pts));
        res.map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    // ── Push surface — multi-stream variants ───────────────────────────────
    //
    // The `_to` variants take an explicit stream handle (obtained from
    // the matching `*_handle()`/`*_handles()` accessor). Use these when
    // the mount's MuxerConfig declares more than one stream of a given
    // kind — the single-stream methods above return `MOUNT` errors in
    // that case.

    /// Push to a specific video stream handle. Accepts bytes-like input.
    #[pyo3(signature = (handle, nal, *, pts, key_frame = false))]
    pub fn push_video_to(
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
            self.inner
                .push_video_to(handle_inner, slice, rust_pts, key_frame)
        });
        res.map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    /// Push to a specific KLV stream handle. Accepts bytes-like input.
    #[pyo3(signature = (handle, klv, *, pts, metadata_service_id = 0))]
    pub fn push_klv_to(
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
            self.inner
                .push_klv_to(handle_inner, slice, rust_pts, metadata_service_id)
        });
        res.map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    /// Push to a specific audio stream handle. Accepts bytes-like input.
    #[pyo3(signature = (handle, frames, *, pts))]
    pub fn push_audio_to(
        &self,
        py: Python<'_>,
        handle: PyRef<'_, PyAudioStreamHandle>,
        frames: &Bound<'_, PyAny>,
        pts: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let rust_pts = py_pts90khz(pts)?;
        let handle_inner = handle.0;
        let coerced = crate::util::coerce_bytes_like(py, frames)?;
        let slice = coerced.as_bytes();
        let res = crate::util::allow_threads_parking(py, || {
            self.inner.push_audio_to(handle_inner, slice, rust_pts)
        });
        res.map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    /// Push to a specific subtitle stream handle. Accepts bytes-like input.
    #[pyo3(signature = (handle, payload, *, pts))]
    pub fn push_subtitle_to(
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
            self.inner.push_subtitle_to(handle_inner, slice, rust_pts)
        });
        res.map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    #[pyo3(signature = (handle, data, *, pts))]
    pub fn push_data_to(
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
            self.inner.push_data_to(handle_inner, slice, rust_pts)
        });
        res.map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    // ── Stream-handle accessors ────────────────────────────────────────────
    //
    // Return the first configured handle of each kind (single-stream
    // convenience). For multi-stream layouts, callers should use the
    // multi-handle Rust API; this is the Python equivalent of
    // `Muxer.video_stream_handle(0)`.

    /// Get the first configured video stream handle, or `None` if none
    /// declared.
    pub fn video_handle(&self) -> Option<PyVideoStreamHandle> {
        self.streams.video.first().copied().map(PyVideoStreamHandle)
    }

    /// Get the first configured KLV stream handle, or `None` if none
    /// declared.
    pub fn klv_handle(&self) -> Option<PyKlvStreamHandle> {
        self.streams.klv.first().copied().map(PyKlvStreamHandle)
    }

    /// Get the first configured audio stream handle, or `None` if none
    /// declared.
    pub fn audio_handle(&self) -> Option<PyAudioStreamHandle> {
        self.streams.audio.first().copied().map(PyAudioStreamHandle)
    }

    /// Get the first configured subtitle stream handle, or `None` if
    /// none declared.
    pub fn subtitle_handle(&self) -> Option<PySubtitleStreamHandle> {
        self.streams
            .subtitle
            .first()
            .copied()
            .map(PySubtitleStreamHandle)
    }

    /// Get the first configured data stream handle, or `None` if none
    /// declared.
    pub fn data_handle(&self) -> Option<PyDataStreamHandle> {
        self.streams.data.first().copied().map(PyDataStreamHandle)
    }

    /// All configured video stream handles.
    pub fn video_handles(&self) -> Vec<PyVideoStreamHandle> {
        self.streams
            .video
            .iter()
            .copied()
            .map(PyVideoStreamHandle)
            .collect()
    }

    /// All configured KLV stream handles.
    pub fn klv_handles(&self) -> Vec<PyKlvStreamHandle> {
        self.streams
            .klv
            .iter()
            .copied()
            .map(PyKlvStreamHandle)
            .collect()
    }

    /// All configured audio stream handles.
    pub fn audio_handles(&self) -> Vec<PyAudioStreamHandle> {
        self.streams
            .audio
            .iter()
            .copied()
            .map(PyAudioStreamHandle)
            .collect()
    }

    /// All configured subtitle stream handles.
    pub fn subtitle_handles(&self) -> Vec<PySubtitleStreamHandle> {
        self.streams
            .subtitle
            .iter()
            .copied()
            .map(PySubtitleStreamHandle)
            .collect()
    }

    /// All configured data stream handles.
    pub fn data_handles(&self) -> Vec<PyDataStreamHandle> {
        self.streams
            .data
            .iter()
            .copied()
            .map(PyDataStreamHandle)
            .collect()
    }

    // ── Lifecycle helpers ──────────────────────────────────────────────────

    /// Drain any TS packets queued in the inner muxer and broadcast them
    /// through the mount's fanout channel. Every push drains the muxer
    /// before it returns, so on a live mount this has nothing to send.
    /// Raises `RtspError(CLOSED)`, like the pushes, once the server has
    /// ended or the mount was removed.
    pub fn flush(&self, py: Python<'_>) -> PyResult<()> {
        crate::util::allow_threads_parking(py, || self.inner.flush())
            .map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    /// Reset all flow counters on the mount to zero.
    #[expect(
        clippy::disallowed_methods,
        reason = "zeroes counters under short in-memory mutexes"
    )]
    pub fn reset_stats(&self, py: Python<'_>) {
        py.detach(|| self.inner.reset_stats());
    }

    fn __repr__(&self) -> String {
        format!(
            "MountHandle(path={:?}, kind={:?}, peer_count={})",
            self.inner.mount_path(),
            self.mount_kind(),
            self.inner.peer_count(),
        )
    }
}

// ---------------------------------------------------------------------------
// PyRtspServer.
// ---------------------------------------------------------------------------

/// Sync RTSP server. Construct via [`RtspServer.start(config)`][PyRtspServer::start].
///
/// The underlying `tst_rtp::RtspServer` owns a tokio Runtime that lives
/// for the server's lifetime; `__exit__` (or explicit `.stop()`) sends
/// a `Notice: 5402` `ANNOUNCE` ("Server-Initiated TEARDOWN"; a convention of
/// deployed servers, in no RFC) to each active session before closing.
///
/// Use as a context manager for guaranteed cleanup:
/// ```python
/// with RtspServer.start(cfg) as server:
///     mount = server.add_unicast_mount("/live", program)
///     ...
/// ```
#[pyclass(name = "RtspServer", module = "tstrans.rtp")]
pub struct PyRtspServer {
    /// `Arc` so `cancel_handle()` + `add_mount()` + `__exit__` can all
    /// hold references; the underlying Rust `RtspServer` is the unique
    /// owner of its tokio Runtime (dropped on the last Arc drop).
    /// `ManuallyDrop` so `Drop` can move the `Arc` into a GIL-released
    /// closure. Take references through `server()`: `.clone()` on the
    /// field would clone the `ManuallyDrop` and leak the reference.
    inner: ManuallyDrop<Arc<RustRtspServer>>,
    /// The server's hard cancel, registered with the interpreter-exit hook
    /// like every other shell's source, so a thread parked in
    /// `next_publisher` ends at exit. Held only to keep the registration
    /// alive (the registry is weak).
    #[allow(dead_code)]
    exit_cancel: Arc<crate::util::CancelSource>,
}

/// A server collected without `stop()` is stopped, and its runtime shut
/// down, with the GIL released. The exit-hook registration in
/// `exit_cancel` drops after this body, so a server collected first is
/// no longer fired at exit.
impl Drop for PyRtspServer {
    fn drop(&mut self) {
        // SAFETY: `drop` runs once and `self.inner` is never read after
        // this take.
        let server = unsafe { ManuallyDrop::take(&mut self.inner) };
        crate::util::drop_blocking(move || {
            // `Ok` after a prior `stop()` or the exit hook's hard cancel
            // (which leaves only the non-blocking publish shutdown).
            let _ = server.stop();
            drop(server);
        });
    }
}

impl PyRtspServer {
    /// A new reference to the server. Always go through this rather than
    /// `self.inner.clone()`, which compiles but leaks the `Arc`.
    fn server(&self) -> Arc<RustRtspServer> {
        Arc::clone(&self.inner)
    }
}

#[pymethods]
impl PyRtspServer {
    /// Build, bind, and start an RTSP server in one shot.
    ///
    /// `config` is a `tstrans.rtp.RtspServerConfig` dataclass instance.
    /// The Rust builder is fluent-constructed from the dataclass fields,
    /// then `build()` + `start()` are called. Errors during any of those
    /// surface as `RtspError(IO)` (bind or listener start failures),
    /// `RtspError(TLS)` (cert/key parse failures), `RtspError(PROTOCOL)`
    /// (URL parse), or `RtspError(CONFIG_INVALID)` (an invalid default mount rule,
    /// an invalid auth realm, an empty auth user name, a `BasicAuth` user
    /// name that contains `:`, or a `bind_addr` that carries a user name or
    /// a password: the server's credential is `auth`, never the bind
    /// address; the error text names neither; or a `bind_addr` that carries
    /// a path other than `/` or a query: mounts are added with the
    /// `add_*_mount` calls and UDP media is chosen with `allow_udp_media`).
    ///
    /// The GIL is released while the server is built and started. Returns
    /// once the listener reports its bind (i.e. `local_addr()` is
    /// populated); a report that has not come within 5 s raises
    /// `RtspError(IO)`.
    #[staticmethod]
    pub fn start(py: Python<'_>, config: &Bound<'_, PyAny>) -> PyResult<Self> {
        let cfg = ServerConfigExtract::from_pyobj(config)?;
        // TLS guard for feature-less builds: raise a clear error up front
        // rather than letting the builder fail on an `rtsps://` bind (or
        // silently ignoring the cert paths).
        #[cfg(not(feature = "tls"))]
        if cfg.tls_cert.is_some() || cfg.tls_key.is_some() {
            return Err(raise(
                py,
                &RTSP,
                BindingError::new(
                    BindingErrorKind::RtspTls,
                    "TLS (rtsps://) is not enabled in this build of tstrans; \
                     rebuild with the tst-py `tls` feature",
                ),
            ));
        }
        // Belt-and-suspenders path validation. tst-rtp's start()
        // loads + validates the cert/key SYNCHRONOUSLY and fails typed,
        // so this guard is not load-bearing — it's kept for the friendlier
        // Python-side error messages (names the exact path, catches
        // directories/permissions distinctly).
        #[cfg(feature = "tls")]
        for path in [cfg.tls_cert.as_ref(), cfg.tls_key.as_ref()]
            .into_iter()
            .flatten()
        {
            match std::fs::File::open(path).and_then(|f| f.metadata()) {
                Ok(m) if m.is_file() => {}
                Ok(_) => {
                    return Err(raise(
                        py,
                        &RTSP,
                        BindingError::new(
                            BindingErrorKind::RtspTls,
                            format!("TLS path '{path}' is not a regular file"),
                        ),
                    ));
                }
                Err(e) => {
                    return Err(raise(
                        py,
                        &RTSP,
                        BindingError::new(
                            BindingErrorKind::RtspTls,
                            format!("cannot read TLS file '{path}': {e}"),
                        ),
                    ));
                }
            }
        }
        // Construction is fast but does real work (tokio Runtime build +
        // socket bind); release the GIL so other Python threads can run.
        let server = crate::util::allow_threads_parking(
            py,
            || -> Result<RustRtspServer, tst_rtp::error::RtspServerError> {
                let mut builder = RtspServerBuilder::new(&cfg.bind_url)?;
                builder
                    .max_sessions(cfg.max_sessions)
                    .session_timeout(Duration::from_secs(cfg.session_timeout_secs))
                    .fanout_capacity(cfg.fanout_capacity)
                    .graceful_shutdown_drain(Duration::from_millis(cfg.graceful_shutdown_drain_ms))
                    .accept_unregistered_publishers(cfg.accept_unregistered_publishers)
                    .end_publish_mount_on_publisher_exit(cfg.end_publish_mount_on_publisher_exit)
                    .accept_digest_without_qop(cfg.accept_digest_without_qop);
                if let Some(ms) = cfg.undelivered_timeout_ms {
                    builder.undelivered_timeout(Duration::from_millis(ms));
                }
                if let Some(ms) = cfg.write_timeout_ms {
                    builder.write_timeout(Duration::from_millis(ms));
                }
                if let Some(bytes) = cfg.publisher_recv_buffer {
                    builder.publisher_recv_buffer(bytes);
                }
                if let Some(bytes) = cfg.reader_send_buffer {
                    builder.reader_send_buffer(bytes);
                }
                // Unset leaves the default to the bind URL's scheme.
                if let Some(yes) = cfg.allow_udp_media {
                    builder.allow_udp_media(yes);
                }
                if let Some(n) = cfg.max_readers {
                    builder.max_readers(n);
                }
                if let Some(ms) = cfg.publish_idle_timeout_ms {
                    builder.publish_idle_timeout(Duration::from_millis(ms));
                }
                if let Some(rule) = cfg.default_mount_rule.as_ref() {
                    builder.default_mount_rule(rule.clone());
                }
                // Wire the cert + key paths through before build().
                // start() loads these synchronously and fails typed
                // on bad paths (the guard above just gives nicer
                // Python-side messages).
                #[cfg(feature = "tls")]
                if let (Some(cert), Some(key)) = (cfg.tls_cert.as_ref(), cfg.tls_key.as_ref()) {
                    builder.tls_cert(
                        std::path::PathBuf::from(cert),
                        std::path::PathBuf::from(key),
                    );
                }
                if let Some(auth) = cfg.auth.as_ref() {
                    match auth.scheme {
                        AuthScheme::Basic => {
                            builder.auth_basic(
                                &auth.realm,
                                &auth.username,
                                SecretString::new(auth.password.clone().into()),
                            );
                        }
                        AuthScheme::DigestMd5 => {
                            builder.auth_digest_md5(
                                &auth.realm,
                                &auth.username,
                                SecretString::new(auth.password.clone().into()),
                            );
                        }
                        AuthScheme::DigestSha256 => {
                            builder.auth_digest_sha256(
                                &auth.realm,
                                &auth.username,
                                SecretString::new(auth.password.clone().into()),
                            );
                        }
                    }
                }
                let server = builder.build()?;
                server.start()?;
                Ok(server)
            },
        )
        .map_err(|e| raise(py, &RTSP, BindingError::from(e)))?;

        // `stop()` does not latch this source, so a server already stopped
        // is still fired at exit: its flag flips on a server with no
        // listener left, which is a no-op.
        let exit_cancel = crate::util::CancelSource::new(Arc::new(server.cancel_handle()));
        Ok(Self {
            inner: ManuallyDrop::new(Arc::new(server)),
            exit_cancel,
        })
    }

    /// Register a unicast mount under `path`. The returned `MountHandle`
    /// is the push surface for that mount; cloning the handle is cheap
    /// so multiple producer threads can each hold one.
    ///
    /// Errors:
    /// - `RtspError(MOUNT)` for invalid path (empty, missing leading
    ///   slash, URL-reserved characters) or duplicate path.
    /// - `ValueError` for a `program_config` the muxer refuses, before the
    ///   path is looked at.
    /// - `RtspError(CLOSED)` if the server has been stopped or
    ///   hard-cancelled.
    pub fn add_unicast_mount(
        &self,
        py: Python<'_>,
        path: &str,
        program_config: PyRef<'_, PyMuxerProgramConfig>,
    ) -> PyResult<PyMountHandle> {
        let muxer_cfg = build_single_program_muxer_config(&program_config)?;
        let server = self.server();
        let path_owned = path.to_string();
        crate::util::allow_threads_parking(py, move || {
            server
                .add_mount(&path_owned, muxer_cfg)
                .map(PyMountHandle::new)
        })
        .map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    /// Register a multicast mount. `group` is a literal multicast IP
    /// (`"239.0.0.1"` / `"ff02::1"`); `port` is the destination UDP port.
    /// `ttl` defaults to 1 (link-local); `iface` may be set to a local
    /// IPv4 literal (`"192.168.1.50"`, for an IPv4 group) or an interface
    /// name (for an IPv6 group) to pin outgoing traffic to a specific NIC.
    /// An IPv6 group works on Unix only, with or without `iface`. An
    /// empty `iface`, or one with a space in it, raises `RtspError(MOUNT)`.
    /// The mount's socket is built by a task the call starts and does not
    /// wait for: with an interface the system cannot use, or an IPv6 group off Unix, the call
    /// still returns a handle, one error-level log line names the reason,
    /// and the mount sends nothing.
    ///
    /// A multicast mount sends to its group without any session, so a
    /// server that does not allow UDP media (an `rtsps://` server unless
    /// `RtspServerConfig.allow_udp_media=True`, or any server with
    /// `allow_udp_media=False`) refuses it with `RtspError(MOUNT)`, before a
    /// socket exists.
    #[pyo3(signature = (path, group, port, *, ttl = 1, iface = None, program_config))]
    #[allow(clippy::too_many_arguments)] // 8 args is the Python signature.
    pub fn add_multicast_mount(
        &self,
        py: Python<'_>,
        path: &str,
        group: &str,
        port: u16,
        ttl: u8,
        iface: Option<&str>,
        program_config: PyRef<'_, PyMuxerProgramConfig>,
    ) -> PyResult<PyMountHandle> {
        let muxer_cfg = build_single_program_muxer_config(&program_config)?;
        // Build the `rtp://<group>:<port>?ttl=N&iface=...` URL the Rust
        // API expects.
        let mut url = format!("rtp://{group}:{port}?ttl={ttl}");
        if let Some(i) = iface {
            url.push_str("&iface=");
            url.push_str(i);
        }
        let server = self.server();
        let path_owned = path.to_string();
        crate::util::allow_threads_parking(py, move || {
            server
                .add_multicast_mount(&path_owned, muxer_cfg, &url)
                .map(PyMountHandle::new)
        })
        .map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    /// Register a publish mount under `path`: the server accepts
    /// ANNOUNCE / RECORD on it, and the returned `PublishMount` hands the
    /// received MPEG-TS to the application (`into_demux_receiver`) while
    /// PLAY readers on the same path are re-served from it.
    ///
    /// Errors:
    /// - `RtspError(MOUNT)` for an invalid or duplicate path.
    /// - `RtspError(CLOSED)` if the server has been stopped or
    ///   hard-cancelled.
    ///
    /// `end_on_publisher_exit` overrides the config's
    /// `end_publish_mount_on_publisher_exit` for this mount (`None`
    /// inherits): when true, the mount's receiver ends as soon as a
    /// publisher that reached RECORD leaves.
    #[pyo3(signature = (path, *, end_on_publisher_exit = None))]
    pub fn add_publish_mount(
        &self,
        py: Python<'_>,
        path: &str,
        end_on_publisher_exit: Option<bool>,
    ) -> PyResult<PyPublishMount> {
        let server = self.server();
        let path_owned = path.to_string();
        let mut options = tst_rtp::PublishMountConfig::new();
        if let Some(yes) = end_on_publisher_exit {
            options = options.end_on_publisher_exit(yes);
        }
        let handle = crate::util::allow_threads_parking(py, move || {
            server.add_publish_mount_with(&path_owned, options)
        })
        .map_err(|e| raise(py, &RTSP, BindingError::from(e)))?;
        Ok(PyPublishMount::new(handle))
    }

    /// Wait for the next publish mount an ANNOUNCE created on demand
    /// (`RtspServerConfig.accept_unregistered_publishers=True`). The
    /// announcing publisher already holds the returned mount.
    ///
    /// `timeout` is in seconds; `None` waits until a mount arrives or the
    /// server stops. Returns `None` when the timeout passes, and always
    /// does when the flag is off. The GIL is released while waiting, and
    /// the wait is sliced into 1 s steps between which pending signals are
    /// handled, so Ctrl-C interrupts a parked call. At interpreter exit the
    /// server is hard-cancelled, so a parked call raises `RtspError(CLOSED)`
    /// and a daemon worker inside it ends.
    ///
    /// Concurrent callers are served one at a time, each mount to exactly
    /// one of them, so a call made while another waits can return later
    /// than its own `timeout`. The returned mount can already have been
    /// removed by `remove_mount` while it waited in the queue: its
    /// `DemuxReceiver` then ends at once.
    ///
    /// Errors:
    /// - `RtspError(CLOSED)` once the server has stopped or been
    ///   hard-cancelled, including while this call waited (within 100 ms
    ///   of a hard cancel).
    /// - `ValueError` for a negative or NaN `timeout`.
    #[pyo3(signature = (timeout = None))]
    pub fn next_publisher(
        &self,
        py: Python<'_>,
        timeout: Option<f64>,
    ) -> PyResult<Option<PyPublishMount>> {
        const SLICE: Duration = Duration::from_secs(1);
        // `None` → no deadline. A finite timeout too large for an
        // `Instant` waits like `None`.
        let deadline = match timeout {
            None => None,
            Some(t) if t.is_nan() || t < 0.0 => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "next_publisher timeout must be None or >= 0 seconds; got {t}"
                )));
            }
            Some(t) => Duration::try_from_secs_f64(t)
                .ok()
                .and_then(|d| Instant::now().checked_add(d)),
        };
        loop {
            let wait = match deadline {
                None => SLICE,
                Some(d) => d.saturating_duration_since(Instant::now()).min(SLICE),
            };
            let server = self.server();
            let got = crate::util::allow_threads_parking(py, move || server.next_publisher(wait))
                .map_err(|e| raise(py, &RTSP, BindingError::from(e)))?;
            if let Some(handle) = got {
                return Ok(Some(PyPublishMount::new(handle)));
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(None);
            }
            py.check_signals()?;
        }
    }

    /// Remove the mount at `path`, of any kind, and free the path. A
    /// publish mount's publisher is sent the Notice 5402 teardown and its
    /// `DemuxReceiver` stops iterating (`StopIteration`); the `PublishMount`
    /// stays usable for `stats()`. A local mount is closed: its kept
    /// `MountHandle`'s pushes and `flush()` raise `RtspError(CLOSED)`, a
    /// multicast mount stops sending to its group, and the handle's getters
    /// and `stats()` still answer. A mount added later at the same path is a
    /// new mount; the old handle does not feed it. The mount's readers end
    /// with their sessions; a connection that has set up another mount by
    /// the time its turn comes, or whose session has ended, is left alone.
    /// A connection whose Notice was begun and could not be finished is ended
    /// even when it has left the mount meanwhile. Also how idle on-demand
    /// mounts are removed.
    ///
    /// Errors:
    /// - `RtspError(MOUNT)` when no mount is registered at `path`.
    /// - `RtspError(CLOSED)` if the server has been stopped or
    ///   hard-cancelled.
    pub fn remove_mount(&self, py: Python<'_>, path: &str) -> PyResult<()> {
        let server = self.server();
        let path_owned = path.to_string();
        crate::util::allow_threads_parking(py, move || server.remove_mount(&path_owned))
            .map_err(|e| raise(py, &RTSP, BindingError::from(e)))
    }

    /// Snapshot of aggregate server stats.
    #[expect(
        clippy::disallowed_methods,
        reason = "reads counters and the mount table's size under a short in-memory mutex"
    )]
    pub fn stats(&self, py: Python<'_>) -> ServerStats {
        let server: &RustRtspServer = &self.inner;
        ServerStats::from(&py.detach(|| server.stats()))
    }

    /// The server's live per-mount-path rules table. Every call returns a
    /// handle to the same table; an edit applies to the next request. From
    /// the moment `stop()` begins, and after a hard cancel, edits raise
    /// `RtspError(CLOSED)`; `len()` still answers.
    pub(crate) fn mount_rules(&self) -> PyMountRules {
        PyMountRules::new(self.inner.mount_rules())
    }

    /// Listener's bound address as `(host, port)`, populated after
    /// `start()`.
    pub fn local_addr(&self) -> Option<crate::util::PyAddr> {
        self.inner.local_addr().map(crate::util::addr_tuple)
    }

    /// Graceful shutdown: waits up to 500 ms for the listening socket to
    /// close, sends the Notice 5402 teardown to each active
    /// session, then waits for the sessions to end, up to
    /// `RtspServerConfig.graceful_shutdown_drain_ms` plus 500 ms; each
    /// session's Notice write (1 s) and closing shutdown (500 ms) have
    /// bounds of their own. `drain_ms` is ignored. After a hard cancel it
    /// sends no Notice and does not wait: it ends what the cancel ends and
    /// returns. A hard cancel fired while this call runs closes the publish
    /// side and ends each connection the server still reads after its
    /// last message, both within 100 ms, but does not otherwise shorten the call:
    /// the Notice writes, the drain wait and the write-half shutdown of each
    /// session's connection do not read it. For an end without the Notice,
    /// cancel before `stop()`. On an `rtsps://` server a connection still in
    /// its TLS handshake is not ended by this call: it lives until the
    /// handshake ends, at most 30 s after it began, or until the server
    /// object is collected.
    ///
    /// Idempotent: a second call is a no-op.
    ///
    /// `drain_ms` is deprecated and ignored (the drain window is the
    /// config's); passing it warns. Removed in 0.12.0.
    #[pyo3(signature = (*, drain_ms = None))]
    pub fn stop(&self, py: Python<'_>, drain_ms: Option<u64>) -> PyResult<()> {
        if drain_ms.is_some() {
            PyErr::warn(
                py,
                &py.get_type::<pyo3::exceptions::PyDeprecationWarning>(),
                c"RtspServer.stop(drain_ms=...) is deprecated: the argument is ignored; removed in 0.12.0",
                1,
            )?;
        }
        let server = self.server();
        crate::util::allow_threads_parking(py, move || server.stop())
            .map_err(|e| raise(py, &RTSP, BindingError::from(e)))?;
        Ok(())
    }

    /// Hard-cancel handle. Cloning is cheap; multiple holders can race
    /// the cancel call.
    pub fn cancel_handle(&self) -> PyRtspServerCancelHandle {
        PyRtspServerCancelHandle {
            inner: self.inner.cancel_handle(),
        }
    }

    // ── Context manager ────────────────────────────────────────────────────

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// `__exit__` calls `stop()` for graceful shutdown, so a hard cancel
    /// fired while it runs shortens it only as it shortens `stop()`.
    /// Suppresses no exceptions (returns `None` / falsy so any in-block
    /// exception re-raises after cleanup).
    #[pyo3(signature = (exc_type=None, exc_value=None, traceback=None))]
    fn __exit__(
        &self,
        py: Python<'_>,
        exc_type: Option<&Bound<'_, PyAny>>,
        exc_value: Option<&Bound<'_, PyAny>>,
        traceback: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        let _ = (exc_type, exc_value, traceback);
        // Best-effort stop: if the server wasn't started (extremely rare
        // in a `with` block) or already shut down, swallow NotStarted.
        let server = self.server();
        match crate::util::allow_threads_parking(py, move || server.stop()) {
            Ok(_) => Ok(false),
            Err(tst_rtp::error::RtspServerError::NotStarted) => Ok(false),
            Err(e) => Err(raise(py, &RTSP, BindingError::from(e))),
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "RtspServer(local_addr={:?}, mounts={})",
            self.inner.local_addr().map(|a| a.to_string()),
            self.inner.stats().mounts,
        )
    }
}

// ---------------------------------------------------------------------------
// Internal — extract RtspServerConfig + auth + tls bytes from a Python
// dataclass.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum AuthScheme {
    Basic,
    DigestMd5,
    DigestSha256,
}

#[derive(Clone)]
struct AuthExtract {
    scheme: AuthScheme,
    realm: String,
    username: String,
    password: String,
}

#[derive(Clone)]
struct ServerConfigExtract {
    bind_url: String,
    max_sessions: usize,
    max_readers: Option<usize>,
    session_timeout_secs: u64,
    fanout_capacity: usize,
    graceful_shutdown_drain_ms: u64,
    auth: Option<AuthExtract>,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    accept_unregistered_publishers: bool,
    end_publish_mount_on_publisher_exit: bool,
    publish_idle_timeout_ms: Option<u64>,
    default_mount_rule: Option<tst_rtp::MountRule>,
    allow_udp_media: Option<bool>,
    accept_digest_without_qop: bool,
    undelivered_timeout_ms: Option<u64>,
    write_timeout_ms: Option<u64>,
    publisher_recv_buffer: Option<u64>,
    reader_send_buffer: Option<u64>,
}

// Hand-written so a `{:?}` never prints the password.
impl std::fmt::Debug for AuthExtract {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthExtract")
            .field("scheme", &self.scheme)
            .field("realm", &self.realm)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

// Hand-written so a `{:?}` never prints a URL secret or the TLS private key.
impl std::fmt::Debug for ServerConfigExtract {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfigExtract")
            .field("bind_url", &redact_url(&self.bind_url))
            .field("max_sessions", &self.max_sessions)
            .field("max_readers", &self.max_readers)
            .field("session_timeout_secs", &self.session_timeout_secs)
            .field("fanout_capacity", &self.fanout_capacity)
            .field(
                "graceful_shutdown_drain_ms",
                &self.graceful_shutdown_drain_ms,
            )
            .field("auth", &self.auth)
            .field("tls_cert", &self.tls_cert)
            .field("tls_key", &self.tls_key)
            .field(
                "accept_unregistered_publishers",
                &self.accept_unregistered_publishers,
            )
            .field(
                "end_publish_mount_on_publisher_exit",
                &self.end_publish_mount_on_publisher_exit,
            )
            .field("publish_idle_timeout_ms", &self.publish_idle_timeout_ms)
            .field("default_mount_rule", &self.default_mount_rule)
            .field("allow_udp_media", &self.allow_udp_media)
            .field("accept_digest_without_qop", &self.accept_digest_without_qop)
            .field("undelivered_timeout_ms", &self.undelivered_timeout_ms)
            .field("write_timeout_ms", &self.write_timeout_ms)
            .field("publisher_recv_buffer", &self.publisher_recv_buffer)
            .field("reader_send_buffer", &self.reader_send_buffer)
            .finish()
    }
}

impl ServerConfigExtract {
    fn from_pyobj(obj: &Bound<'_, PyAny>) -> PyResult<Self> {
        let py = obj.py();
        let bind_addr: String = obj.getattr(intern!(py, "bind_addr"))?.extract()?;
        // The Rust builder takes an `rtsp://` URL with explicit scheme +
        // host:port. The dataclass uses `host:port` (e.g. "0.0.0.0:8554")
        // for ergonomics — prepend `rtsp://` here.
        let bind_url = if bind_addr.starts_with("rtsp://") || bind_addr.starts_with("rtsps://") {
            bind_addr
        } else {
            format!("rtsp://{bind_addr}")
        };
        let max_sessions: usize = obj.getattr(intern!(py, "max_sessions"))?.extract()?;
        let max_readers: Option<usize> = obj.getattr(intern!(py, "max_readers"))?.extract()?;
        let session_timeout_secs: u64 = obj
            .getattr(intern!(py, "session_timeout_secs"))?
            .extract()?;
        let fanout_capacity: usize = obj.getattr(intern!(py, "fanout_capacity"))?.extract()?;
        let graceful_shutdown_drain_ms: u64 = obj
            .getattr(intern!(py, "graceful_shutdown_drain_ms"))?
            .extract()?;

        let auth_obj = obj.getattr(intern!(py, "auth"))?;
        let auth = if auth_obj.is_none() {
            None
        } else {
            Some(extract_auth(&auth_obj)?)
        };

        let tls_cert = extract_optional_string(obj, "tls_cert")?;
        let tls_key = extract_optional_string(obj, "tls_key")?;
        let accept_unregistered_publishers: bool = obj
            .getattr(intern!(py, "accept_unregistered_publishers"))?
            .extract()?;
        let end_publish_mount_on_publisher_exit: bool = obj
            .getattr(intern!(py, "end_publish_mount_on_publisher_exit"))?
            .extract()?;
        let publish_idle_timeout_ms: Option<u64> = obj
            .getattr(intern!(py, "publish_idle_timeout_ms"))?
            .extract()?;
        let rule_obj = obj.getattr(intern!(py, "default_mount_rule"))?;
        let default_mount_rule = if rule_obj.is_none() {
            None
        } else {
            Some(rule_obj.extract::<PyRef<'_, PyMountRule>>()?.rule.clone())
        };
        let allow_udp_media: Option<bool> =
            obj.getattr(intern!(py, "allow_udp_media"))?.extract()?;
        let accept_digest_without_qop: bool = obj
            .getattr(intern!(py, "accept_digest_without_qop"))?
            .extract()?;
        let undelivered_timeout_ms: Option<u64> = obj
            .getattr(intern!(py, "undelivered_timeout_ms"))?
            .extract()?;
        let write_timeout_ms: Option<u64> =
            obj.getattr(intern!(py, "write_timeout_ms"))?.extract()?;
        let publisher_recv_buffer: Option<u64> = obj
            .getattr(intern!(py, "publisher_recv_buffer"))?
            .extract()?;
        let reader_send_buffer: Option<u64> =
            obj.getattr(intern!(py, "reader_send_buffer"))?.extract()?;

        Ok(Self {
            bind_url,
            max_sessions,
            max_readers,
            session_timeout_secs,
            fanout_capacity,
            graceful_shutdown_drain_ms,
            auth,
            tls_cert,
            tls_key,
            accept_unregistered_publishers,
            end_publish_mount_on_publisher_exit,
            publish_idle_timeout_ms,
            default_mount_rule,
            allow_udp_media,
            accept_digest_without_qop,
            undelivered_timeout_ms,
            write_timeout_ms,
            publisher_recv_buffer,
            reader_send_buffer,
        })
    }
}

fn extract_optional_string(obj: &Bound<'_, PyAny>, attr: &str) -> PyResult<Option<String>> {
    let v = obj.getattr(attr)?;
    if v.is_none() {
        return Ok(None);
    }
    Ok(Some(v.extract()?))
}

fn extract_auth(obj: &Bound<'_, PyAny>) -> PyResult<AuthExtract> {
    use crate::rtp::client::{PyBasicAuth, PyDigestAlgorithm, PyDigestAuth};

    // Prefer Rust-side downcasting over Python-level getattr so we can
    // read the password without exposing it via a Python-visible getter.
    // The PyBasicAuth + PyDigestAuth pyclasses are `frozen`, so
    // `obj.cast::<...>()` + `.borrow()` is sound and cheap.
    if let Ok(basic) = obj.cast::<PyBasicAuth>() {
        let g = basic.borrow();
        let realm = g.realm.clone().ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err(
                "BasicAuth used for server-side config requires realm=<str>",
            )
        })?;
        return Ok(AuthExtract {
            scheme: AuthScheme::Basic,
            realm,
            username: g.user.clone(),
            password: g.password.clone(),
        });
    }
    if let Ok(digest) = obj.cast::<PyDigestAuth>() {
        let g = digest.borrow();
        let realm = g.realm.clone().ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err(
                "DigestAuth used for server-side config requires realm=<str>",
            )
        })?;
        let scheme = match g.algorithm {
            PyDigestAlgorithm::SHA256 => AuthScheme::DigestSha256,
            PyDigestAlgorithm::MD5 => AuthScheme::DigestMd5,
        };
        return Ok(AuthExtract {
            scheme,
            realm,
            username: g.user.clone(),
            password: g.password.clone(),
        });
    }
    let py = obj.py();
    let cls_name: String = obj.get_type().getattr(intern!(py, "__name__"))?.extract()?;
    Err(pyo3::exceptions::PyTypeError::new_err(format!(
        "RtspServerConfig.auth must be None, BasicAuth, or DigestAuth; got {cls_name}"
    )))
}

/// Wrap a `PyMuxerProgramConfig` in a single-program `MuxerConfig` and
/// return the inner Rust value. Mirrors what
/// `PyMuxerConfigBuilder.add_program(...).build()` does, condensed for
/// the common single-program server case.
fn build_single_program_muxer_config(
    program: &PyMuxerProgramConfig,
) -> PyResult<tst_core::mpegts::mux::MuxerConfig> {
    let mut builder = tst_core::mpegts::mux::MuxerConfig::builder();
    builder.add_program(program.inner.clone());
    builder
        .build()
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("invalid MuxerConfig: {e}")))
}
