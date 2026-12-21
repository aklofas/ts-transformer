//! `tstrans.webrtc.WhepServer` — bindings for `tst_webrtc::WhepServer`.
//!
//! The server is an `Arc` plus a closed latch (see the module doc in
//! `mod.rs`). `close()` sets the latch and stops the server; a call already
//! in flight keeps its clone of the `Arc` and finishes on the stopped server.
//! The native server is freed, and stopped if it was not, when the Python
//! object is collected (`PyWhepServer`'s `Drop` calls `stop`, which waits
//! for the threads; the Rust server's own `Drop` would not), as
//! `tstrans.rtp.RtspServer` is; a `MountHandle` does not keep it alive.
//!
//! GIL release: `bind`, `add_mount`, `remove_mount`, `set_max_viewers`,
//! `end_sessions`, `stats` and `stop` run with the GIL released through
//! `allow_threads_parking` (`end_sessions` waits up to 2 s for the media
//! thread, `stop` up to 2 s per thread; `stats` never waits). The address
//! getters read fields fixed at bind and keep it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::PyString;
use tst_pipeline::binding::{BindingError, BindingErrorKind};
use tst_webrtc::{AudioPolicy, KlvCarriage, MountConfig, MountKind, WhepServer, WhepServerError};

use crate::generated::stats_webrtc::ServerStats;
use crate::mux::py_video_codec;

use super::mount::PyMountHandle;
use super::{closed, int_in_range, webrtc_err};

/// A WHEP server: browsers POST an SDP offer to a mount's path and play it
/// over WebRTC. Construct with `WhepServer.bind(url)`.
///
/// `close()` stops the server and closes this object. The native server is
/// freed when the last reference goes, and dropping the last reference
/// also stops it (bounded, the GIL released), so use `with` or call `close()`.
/// A `MountHandle` does not keep its server alive.
#[pyclass(name = "WhepServer", module = "tstrans.webrtc", frozen)]
pub struct PyWhepServer {
    inner: Arc<WhepServer>,
    closed: AtomicBool,
}

/// A server collected without `close()` stops with the GIL released; the
/// field's `Arc` drop then finds the threads already joined.
impl Drop for PyWhepServer {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let server = Arc::clone(&self.inner);
            crate::util::drop_blocking(move || server.stop());
        }
    }
}

impl PyWhepServer {
    /// The server, or `WebrtcError(CLOSED)` after `close()`.
    fn server(&self, py: Python<'_>) -> PyResult<Arc<WhepServer>> {
        if self.closed.load(Ordering::Acquire) {
            return Err(closed(py));
        }
        Ok(Arc::clone(&self.inner))
    }
}

#[pymethods]
impl PyWhepServer {
    /// Binds the signalling (HTTP) and media (UDP) sockets of a
    /// `whep://` / `wheps://` URL and starts the server.
    ///
    /// Raises `WebrtcError(URL)` for an unparsable URL (the host must be a
    /// literal IP), `WebrtcError(TLS)` for an unreadable certificate or key,
    /// and `WebrtcError(IO)` for a port that cannot be bound.
    #[staticmethod]
    pub fn bind(py: Python<'_>, url: &str) -> PyResult<Self> {
        let server = crate::util::allow_threads_parking(py, || WhepServer::bind(url))
            .map_err(|e| webrtc_err(py, e))?;
        Ok(Self {
            inner: Arc::new(server),
            closed: AtomicBool::new(false),
        })
    }

    /// Adds a mount at `path` and returns its push handle. `config` is a
    /// `tstrans.webrtc.MountConfig`; `None` uses the defaults.
    ///
    /// Raises `WebrtcError(MOUNT)` for an invalid or duplicate path or a
    /// configuration `MountConfig` validation refuses, and
    /// `WebrtcError(CLOSED)` once the server is stopped or its media thread
    /// has died.
    #[pyo3(signature = (path, config = None))]
    pub fn add_mount(
        &self,
        py: Python<'_>,
        path: &str,
        config: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<PyMountHandle> {
        let server = self.server(py)?;
        let cfg = match config {
            Some(c) => mount_config(c)?,
            None => MountConfig::default(),
        };
        let mount = crate::util::allow_threads_parking(py, || server.add_mount(path, cfg))
            .map_err(|e| webrtc_err(py, e))?;
        Ok(PyMountHandle::new(mount))
    }

    /// Removes the mount at `path`: its viewers' sessions end and its
    /// handles' pushes raise `WebrtcError(CLOSED)`. It does not wait for the
    /// media thread: `stats()` stops counting the mount's sessions once that
    /// thread has removed them. On a stopped server, or one whose media
    /// thread has died, it still removes the mount. Raises
    /// `WebrtcError(MOUNT)` when nothing is mounted there.
    pub fn remove_mount(&self, py: Python<'_>, path: &str) -> PyResult<()> {
        let server = self.server(py)?;
        crate::util::allow_threads_parking(py, || server.remove_mount(path))
            .map_err(|e| webrtc_err(py, e))
    }

    /// Changes how many viewers may be connected at once while the server
    /// runs, 0 to 64: 0 refuses every new viewer and keeps the connected
    /// ones, a lower number ends no session.
    ///
    /// Raises `WebrtcError(SERVER)` above 64 ("invalid server config:
    /// max_viewers must be 0 to 64; got 65") and `WebrtcError(CLOSED)` once
    /// the server is stopped or its media thread has died, for any number
    /// from 0 up; a negative number is a `ValueError`, also after a stop.
    pub fn set_max_viewers(&self, py: Python<'_>, n: &Bound<'_, PyAny>) -> PyResult<()> {
        let server = self.server(py)?;
        // An int too large for `usize` is above 64 all the same: the
        // server refuses it with the documented error, which then names the
        // caller's number instead of the one it was given.
        let (given, too_large) = match int_in_range(n, |v| v.extract::<usize>())? {
            Some(given) => (given, false),
            None if n.lt(0)? => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "max_viewers must be 0 to 64; got {n}"
                )));
            }
            None => (usize::MAX, true),
        };
        crate::util::allow_threads_parking(py, || server.set_max_viewers(given)).map_err(|e| {
            let e = match e {
                WhepServerError::InvalidServerConfig { .. } if too_large => {
                    WhepServerError::InvalidServerConfig {
                        detail: format!("max_viewers must be 0 to 64; got {n}"),
                    }
                }
                e => e,
            };
            webrtc_err(py, e)
        })
    }

    /// Closes every viewer session of the mount at `path` and returns how
    /// many were open. The mount stays and admits new viewers. Waits up to
    /// 2 s for the media thread (the GIL released).
    ///
    /// Raises `WebrtcError(MOUNT)` when nothing is mounted there,
    /// `WebrtcError(SERVER)` when the media thread does not answer in time
    /// (the sessions may still be closed once it does) and
    /// `WebrtcError(CLOSED)` once the server is stopped or its media thread
    /// has died, whatever the path.
    pub fn end_sessions(&self, py: Python<'_>, path: &str) -> PyResult<usize> {
        let server = self.server(py)?;
        crate::util::allow_threads_parking(py, || server.end_sessions(path))
            .map_err(|e| webrtc_err(py, e))
    }

    /// The server's counters; never waits. Once the media thread has ended
    /// (`stop()` waits up to 2 s for it), `active_sessions` is 0.
    pub fn stats(&self, py: Python<'_>) -> PyResult<ServerStats> {
        let server = self.server(py)?;
        let s = crate::util::allow_threads_parking(py, || server.stats());
        Ok(ServerStats::from(&s))
    }

    /// The signalling (HTTP) address as `(host, port)`, with the kernel's
    /// port when the URL asked for port 0.
    pub fn local_addr(&self, py: Python<'_>) -> PyResult<crate::util::PyAddr> {
        Ok(crate::util::addr_tuple(self.server(py)?.local_addr()))
    }

    /// The media (UDP) address as `(host, port)`, shared by every viewer.
    pub fn media_addr(&self, py: Python<'_>) -> PyResult<crate::util::PyAddr> {
        Ok(crate::util::addr_tuple(self.server(py)?.media_addr()))
    }

    /// Stops the server: every mount's pushes then raise
    /// `WebrtcError(CLOSED)` and the sessions end. Idempotent and bounded
    /// (at most 2 s per server thread).
    pub fn stop(&self, py: Python<'_>) -> PyResult<()> {
        let server = self.server(py)?;
        crate::util::allow_threads_parking(py, || server.stop());
        Ok(())
    }

    /// Stops the server and closes this object: every later call raises
    /// `WebrtcError(CLOSED)`. The native server is freed when the last
    /// reference to this object goes. Idempotent.
    pub fn close(&self, py: Python<'_>) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let server = Arc::clone(&self.inner);
        crate::util::allow_threads_parking(py, || server.stop());
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// `close()`; never suppresses the block's exception.
    #[pyo3(signature = (exc_type=None, exc_value=None, traceback=None))]
    fn __exit__(
        &self,
        py: Python<'_>,
        exc_type: Option<&Bound<'_, PyAny>>,
        exc_value: Option<&Bound<'_, PyAny>>,
        traceback: Option<&Bound<'_, PyAny>>,
    ) -> bool {
        let _ = (exc_type, exc_value, traceback);
        self.close(py);
        false
    }

    fn __repr__(&self) -> String {
        if self.closed.load(Ordering::Acquire) {
            return "WhepServer(closed)".to_string();
        }
        format!(
            "WhepServer(local_addr={:?}, media_addr={:?})",
            self.inner.local_addr().to_string(),
            self.inner.media_addr().to_string(),
        )
    }
}

/// Reads a `tstrans.webrtc.MountConfig` by attribute name. The enums are
/// `IntEnum`s whose values follow the Rust declaration order; a value
/// outside an enum, or a count outside `u32`, is refused as `MOUNT`, the
/// invalid-configuration kind.
fn mount_config(obj: &Bound<'_, PyAny>) -> PyResult<MountConfig> {
    let py = obj.py();
    let refuse = |what: &str, v: &Bound<'_, PyAny>| {
        webrtc_err(
            py,
            BindingError::new(
                BindingErrorKind::WebrtcMount,
                format!("{what} {v} is out of range"),
            ),
        )
    };
    // The attribute's value when it is an int in `i64`, else the refusal.
    let enum_value = |name: &Bound<'_, PyString>, what: &str| -> PyResult<i64> {
        let v = obj.getattr(name)?;
        int_in_range(&v, |v| v.extract::<i64>())?.ok_or_else(|| refuse(what, &v))
    };
    let count = |name: &Bound<'_, PyString>| -> PyResult<u32> {
        let v = obj.getattr(name)?;
        int_in_range(&v, |v| v.extract::<u32>())?.ok_or_else(|| refuse(&name.to_string(), &v))
    };
    let mut cfg = MountConfig::default();
    cfg.kind = match enum_value(intern!(py, "kind"), "MountKind")? {
        0 => MountKind::Elementary,
        1 => MountKind::Mp2t,
        v => return Err(refuse("MountKind", &v.into_pyobject(py)?.into_any())),
    };
    cfg.video = py_video_codec(&obj.getattr(intern!(py, "video"))?)?;
    cfg.audio = match enum_value(intern!(py, "audio"), "AudioPolicy")? {
        0 => AudioPolicy::Drop,
        1 => AudioPolicy::PassthroughOpus,
        v => return Err(refuse("AudioPolicy", &v.into_pyobject(py)?.into_any())),
    };
    cfg.klv = match enum_value(intern!(py, "klv"), "KlvCarriage")? {
        0 => KlvCarriage::SeiAndDataChannel,
        1 => KlvCarriage::SeiOnly,
        2 => KlvCarriage::DataChannelOnly,
        v => return Err(refuse("KlvCarriage", &v.into_pyobject(py)?.into_any())),
    };
    cfg.sei_budget_bytes = count(intern!(py, "sei_budget_bytes"))?;
    cfg.viewer_queue_packets = count(intern!(py, "viewer_queue_packets"))?;
    Ok(cfg)
}

// ---------------------------------------------------------------------------
// Test-only viewer probe (feature = "py-test-hooks"): the str0m test viewer
// of tst-test-helpers' `whep-viewer` feature, which tst-webrtc's own tests
// use too, plays a mount that Python feeds, so the pytest suite proves media
// reaches a real WebRTC peer. Never compiled into the wheels.
// ---------------------------------------------------------------------------

/// `_loopback_viewer_probe(server, mount, data_channel=False)` → the frames
/// one viewer received: it joins `mount`, with a data-channel section in its
/// offer when `data_channel`, waits up to 5 s to connect and up to 5 s for a
/// first frame and, with a data channel, a first message on it (which the
/// server sends only once its side of the channel is open), then returns. A
/// viewer that does not connect, or a refused join, raises `RuntimeError`
/// with the viewer's trace.
#[cfg(feature = "py-test-hooks")]
#[pyfunction]
#[pyo3(name = "_loopback_viewer_probe", signature = (server, mount, data_channel = false))]
pub(super) fn loopback_viewer_probe(
    py: Python<'_>,
    server: PyRef<'_, PyWhepServer>,
    mount: &str,
    data_channel: bool,
) -> PyResult<usize> {
    use std::time::Duration;
    use tst_test_helpers::whep_viewer;

    let addr = server.server(py)?.local_addr();
    let joined = crate::util::allow_threads_parking(py, || {
        tst_pipeline::binding::panic::catch(|| {
            let mut v = whep_viewer::TestViewer::new();
            whep_viewer::join(addr, mount, &mut v, data_channel);
            if !v.pump(|v| v.connected, Duration::from_secs(5)) {
                return Err(format!("the viewer did not connect: {}", v.trace()));
            }
            v.pump(
                |v| !v.frames.is_empty() && (!data_channel || !v.dc_msgs.is_empty()),
                Duration::from_secs(5),
            );
            Ok(v.frames.len())
        })
    });
    match joined {
        Ok(Ok(frames)) => Ok(frames),
        Ok(Err(msg)) => Err(pyo3::exceptions::PyRuntimeError::new_err(msg)),
        Err(panic) => Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
            "the viewer could not join: {panic}"
        ))),
    }
}
