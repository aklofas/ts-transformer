//! Python mirror of the RFC 6184 H.264 receive surface.
//!
//! Exports:
//! - `ParameterSetInjection` — IntEnum-shaped pyclass (NONE / BEFORE_IDR)
//! - `H264DepayConfig`       — frozen pyclass with kwargs ctor
//! - `H264AccessUnit`        — frozen pyclass, get_all fields
//! - `H264DepayStats`        — frozen pyclass, get_all 9 counters
//! - `RtpStats`              — frozen pyclass, get_all (malformed_packets, source_rejected,
//!   ssrc_rejected)
//! - `H264Receiver`          — blocking receiver; GIL released in recv_au
//!   (`end_reason()` / `end_detail()` — see `crate::shells::end_reason`)
//!
//! # GIL release discipline
//!
//! `recv_au` releases the GIL via `py.detach(|| ...)`: the blocking
//! Rust call parks the calling thread on a kernel
//! read timeout and must not hold the GIL, or all other Python threads
//! freeze.  All other methods are fast (stat reads, flag flips) and do
//! not release the GIL.
//!
//! # Handle lifetime
//!
//! `H264Receiver` holds `tst_rtp::H264Receiver` in a
//! `tst_pipeline::binding::Owned`, which takes the slot only inside
//! `with_mut` / `with_ref_blocking` under `py.detach`, so a parked
//! `recv_au` on one thread never blocks a `close()` or a getter on
//! another (a `&mut self` receive made PyO3 raise `RuntimeError: Already
//! borrowed` there). Methods raise `RtpError(CLOSED)` once the slot is
//! empty. `close()` is cancel-first, so any parked `recv_au` unparks
//! promptly: it returns one held access unit if there is one (a queued
//! one, or the one the cancel flushes) and otherwise raises
//! `RtpError(CLOSED)`; `close()` then empties the slot, so any further
//! queued unit is discarded. The end reason is snapshotted by
//! `H264Held::close`, the one moment it can be read before the receiver
//! drops.
//!
//! # Error mapping
//!
//! Every failure is a `tst_pipeline::binding::BindingError` raised on
//! `RtpError` through `crate::raise`:
//!
//! - `TransportError::ExplicitClose`, and any call on a closed handle
//!   → `CLOSED`
//! - `TransportError::Backpressure` → `BACKPRESSURE` (a
//!   `recv_au(timeout_ms=...)` deadline expired — retryable, the
//!   receiver/session is still alive)
//! - `TransportError::Broken` → `BROKEN`
//! - `RtpConnectError` (URL / bind) → one member per variant: `URL` / `IO` /
//!   `HOST_NOT_LITERAL` / `IFACE_UNSUPPORTED` / `PAYLOAD_TYPE_PARAM` /
//!   `MISSING_PAYLOAD_TYPE_PARAM`

#![allow(unsafe_op_in_unsafe_fn, clippy::useless_conversion)]

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tst_pipeline::binding::view::BlockingReason;

use pyo3::prelude::*;
use pyo3::types::PyBytes;

use tst_core::transport::EndReason;
use tst_pipeline::binding::{BindingError, HandleState, Owned};
use tst_rtp::{H264Au, H264DepayConfig, H264Receiver, ParameterSetInjection};

use crate::generated::stats_rtp::{H264DepayStats, RtpStats};
use crate::generated::stats_shells::SocketStats;
use crate::raise::{RTP, pyok, pyres, raise};
use crate::shells::cancel::PyCancelHandle;
use crate::shells::demux_receiver::KeepAlive;
use crate::util::{CancelSource, close_owned, drop_owned};

// ---------------------------------------------------------------------------
// ParameterSetInjection — IntEnum-shaped PyClass
// ---------------------------------------------------------------------------

/// Controls whether cached SPS/PPS are injected before IDR frames.
///
/// Mirrors `tst_rtp::ParameterSetInjection`.
///
/// `NONE`       — pass NALUs through as-is.
/// `BEFORE_IDR` — give every IDR access unit each cached SPS and PPS (one
///                per id) it does not carry itself, after an access unit
///                delimiter it starts with and after its own sets of an
///                earlier kind (the default).
#[pyclass(
    from_py_object,
    eq,
    eq_int,
    name = "ParameterSetInjection",
    module = "tstrans.rtp"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::upper_case_acronyms, non_camel_case_types)]
pub enum PyParameterSetInjection {
    /// No injection — pass NALUs through exactly as received.
    NONE = 0,
    /// Give every IDR access unit each cached SPS and PPS (one per id) it
    /// does not carry itself, after a leading access unit delimiter.
    BEFORE_IDR = 1,
}

impl PyParameterSetInjection {
    fn to_rust(self) -> ParameterSetInjection {
        match self {
            PyParameterSetInjection::NONE => ParameterSetInjection::None,
            PyParameterSetInjection::BEFORE_IDR => ParameterSetInjection::BeforeIdr,
        }
    }
    fn from_rust(r: ParameterSetInjection) -> Self {
        match r {
            ParameterSetInjection::BeforeIdr => PyParameterSetInjection::BEFORE_IDR,
            _ => PyParameterSetInjection::NONE,
        }
    }
}

// ---------------------------------------------------------------------------
// H264DepayConfig — frozen pyclass with kwargs ctor
// ---------------------------------------------------------------------------

/// Depacketizer configuration. Frozen — construct once and pass to
/// `H264Receiver.listen(url, config=...)` or `RtspClient.connect_h264`.
///
/// All defaults are derived from `tst_rtp::H264DepayConfig::default()`,
/// not re-stated as literals in Python, so they stay in sync with the
/// Rust implementation automatically.
///
/// `initial_parameter_sets` accepts a list of raw NALU bytes (type 7 for
/// SPS, type 8 for PPS). Each set is kept under its id, so several of a
/// kind can be given (the last body given for an id is kept when it fits;
/// a set whose id cannot be read is not kept); the receiver returns to
/// these sets when the sender's SSRC changes. Seeding does NOT tick
/// `parameter_set_updates`.
#[pyclass(name = "H264DepayConfig", module = "tstrans.rtp", frozen)]
#[derive(Debug, Clone)]
pub struct PyH264DepayConfig {
    inner: H264DepayConfig,
}

#[pymethods]
impl PyH264DepayConfig {
    /// Construct with optional keyword arguments. Defaults mirror
    /// `tst_rtp::H264DepayConfig::default()` (payload_type=96,
    /// parameter_set_injection=BEFORE_IDR, initial_parameter_sets=[],
    /// max_au_bytes=8388608).
    #[new]
    #[pyo3(signature = (
        *,
        payload_type = None,
        parameter_set_injection = None,
        initial_parameter_sets = None,
        max_au_bytes = None,
    ))]
    fn new(
        payload_type: Option<u8>,
        parameter_set_injection: Option<PyParameterSetInjection>,
        initial_parameter_sets: Option<Vec<Vec<u8>>>,
        max_au_bytes: Option<usize>,
    ) -> PyResult<Self> {
        // Start from Rust defaults so we never re-state literal values here.
        let mut inner = H264DepayConfig::default();
        if let Some(pt) = payload_type {
            inner.payload_type = pt;
        }
        if let Some(psi) = parameter_set_injection {
            inner.parameter_set_injection = psi.to_rust();
        }
        if let Some(ps) = initial_parameter_sets {
            inner.initial_parameter_sets = ps;
        }
        if let Some(m) = max_au_bytes {
            // Reject a zero cap (matches the JVM builder): a zero-byte AU cap
            // drops every AU and is never useful for real depacketization.
            if m == 0 {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "max_au_bytes must be positive",
                ));
            }
            inner.max_au_bytes = m;
        }
        Ok(Self { inner })
    }

    #[getter]
    fn payload_type(&self) -> u8 {
        self.inner.payload_type
    }

    #[getter]
    fn parameter_set_injection(&self) -> PyParameterSetInjection {
        PyParameterSetInjection::from_rust(self.inner.parameter_set_injection)
    }

    #[getter]
    fn initial_parameter_sets<'py>(&self, py: Python<'py>) -> Vec<Bound<'py, PyBytes>> {
        self.inner
            .initial_parameter_sets
            .iter()
            .map(|b| PyBytes::new(py, b))
            .collect()
    }

    #[getter]
    fn max_au_bytes(&self) -> usize {
        self.inner.max_au_bytes
    }

    fn __repr__(&self) -> String {
        format!(
            "H264DepayConfig(payload_type={}, parameter_set_injection={:?}, \
             initial_parameter_sets=[{} item(s)], max_au_bytes={})",
            self.inner.payload_type,
            self.inner.parameter_set_injection,
            self.inner.initial_parameter_sets.len(),
            self.inner.max_au_bytes,
        )
    }
}

// ---------------------------------------------------------------------------
// H264AccessUnit — frozen, get_all
// ---------------------------------------------------------------------------

/// A fully reassembled H.264 Access Unit. Frozen.
///
/// `annexb`       — Annex B–framed NALU bytes (start codes prepended).
/// `pts`          — 90 kHz decode-order timestamp (i64 ticks from Pts90khz).
/// `key_frame`    — `True` if the AU contains an IDR slice (NALU type 5).
/// `rtp_timestamp`— raw 32-bit RTP timestamp from the packet header.
#[pyclass(name = "H264AccessUnit", module = "tstrans.rtp", frozen)]
pub struct PyH264AccessUnit {
    /// Annex B framed bytes (heap copy — new `bytes` object for Python).
    pub annexb: Py<PyBytes>,
    /// Byte length of `annexb`, captured at construction so `__repr__`
    /// can render it without needing a Python handle.
    annexb_len: usize,
    /// Decode-order 90 kHz timestamp, as i64 ticks.
    pub pts: i64,
    /// True when the AU contains at least one IDR slice (NALU type 5).
    pub key_frame: bool,
    /// Raw 32-bit RTP timestamp from the packet header.
    pub rtp_timestamp: u32,
}

#[pymethods]
impl PyH264AccessUnit {
    #[getter]
    fn annexb(&self, py: Python<'_>) -> Py<PyBytes> {
        self.annexb.clone_ref(py)
    }

    #[getter]
    fn pts(&self) -> i64 {
        self.pts
    }

    #[getter]
    fn key_frame(&self) -> bool {
        self.key_frame
    }

    #[getter]
    fn rtp_timestamp(&self) -> u32 {
        self.rtp_timestamp
    }

    fn __repr__(&self) -> String {
        format!(
            "H264AccessUnit(pts={}, key_frame={}, rtp_timestamp={}, \
             annexb=<{} bytes>)",
            self.pts, self.key_frame, self.rtp_timestamp, self.annexb_len,
        )
    }
}

impl PyH264AccessUnit {
    /// Construct from a Rust `H264Au`, copying the annexb bytes into a
    /// new Python `bytes` object.
    pub(crate) fn from_rust(py: Python<'_>, au: H264Au) -> PyResult<Self> {
        Ok(Self {
            annexb: PyBytes::new(py, &au.annexb).unbind(),
            annexb_len: au.annexb.len(),
            pts: au.pts.as_ticks(),
            key_frame: au.key_frame,
            rtp_timestamp: au.rtp_timestamp,
        })
    }
}

// ---------------------------------------------------------------------------
// H264Receiver — blocking recv shell
// ---------------------------------------------------------------------------

/// Blocking H.264-over-RTP receiver. Wraps `tst_rtp::H264Receiver`.
///
/// # Constructing
///
/// `H264Receiver.listen(url, config=None)` — parse an `rtp://host:port?pt=N`
/// URL, bind a UDP socket, and return a ready receiver. The `?pt=` query
/// parameter is required (range 1..=127, value 33 rejected).
///
/// The crate-private `PyH264Receiver::from_h264_receiver` constructor is
/// used by `PyRtspSession::into_h264_receiver` to wrap an already-built
/// `H264Receiver` from the RTSP session bridge.
///
/// # Receiving
///
/// `recv_au(timeout_ms=None)` blocks until a complete Access Unit is
/// reassembled or EOS. Returns `H264AccessUnit` on success, `None` at EOS
/// (on a TCP-interleaved RTSP session: the server ended the session in
/// order, or accepted the TEARDOWN), or raises `RtpError(BROKEN)` once when
/// a TCP-interleaved session or the socket failed (after the access unit
/// that was open), then `RtpError(CLOSED)`. A receiver on a UDP session
/// reads its own socket and is not ended by a failed or closed control
/// connection; its `end_reason()` names that end. A cancel
/// hands out the AUs already buffered first, then raises
/// `RtpError(CLOSED)`. `timeout_ms=N` bounds a single call via the one-shot
/// `recv_au_timeout`; expiry raises `RtpError(BACKPRESSURE)` — the receiver
/// stays open, call again to keep waiting. `None` return stays EOS-only
/// and is never used to signal a timeout.
///
/// The GIL is released via `py.detach()` during the blocking recv so
/// other Python threads continue to run while this thread waits for packets.
///
/// # Iterator protocol
///
/// `H264Receiver` is its own iterator. `__next__` calls `recv_au()` and
/// raises `StopIteration` at EOS (when `recv_au()` returns `None`: the
/// server ended a TCP-interleaved session in order); a failed
/// TCP-interleaved session raises `RtpError(BROKEN)` once, and a cancelled
/// loop raises `RtpError(CLOSED)`, like `recv_au()`.
///
/// # Lifecycle
///
/// `close()` fires the cancel handle and drops the underlying source;
/// subsequent `recv_au()` calls raise `RtpError(CLOSED)`. Idempotent.
#[pyclass(name = "H264Receiver", module = "tstrans.rtp")]
pub struct PyH264Receiver {
    /// The binding layer's handle state machine. The snapshot is
    /// `H264Receiver::local_addr()` read once at construction (fixed for
    /// the receiver's lifetime), so `local_addr()` never waits behind a
    /// parked `recv_au` — the thread asking for the address is usually the
    /// one that has to send the packet that ends that park. `None` for a
    /// TCP-interleaved (RTSP) receiver with no UDP socket.
    owned: Owned<H264Held, Option<std::net::SocketAddr>>,
    /// Shared cancel state — see `crate::util::CancelSource`.
    cancel: Arc<CancelSource>,
    /// Snapshot of `H264Receiver::end_reason()` taken by `Close::close`.
    ///
    /// Unlike `RtpRecvTransport`, `H264Receiver` has no
    /// `end_reason_handle()` — only a `&self` `end_reason()` getter — so
    /// there is no cross-drop handle to hold onto. `Owned::close` runs
    /// `Close::close`, which is the only moment the reason can be read
    /// before the receiver drops. Shared with the held value.
    closed_end_reason: Arc<Mutex<Option<EndReason>>>,
}

impl Drop for PyH264Receiver {
    fn drop(&mut self) {
        drop_owned(&RTP, &self.owned);
    }
}

/// `H264Receiver` plus the end-reason snapshot its `close()` takes —
/// `Owned::close` runs `Close::close`, which is the only moment the reason
/// can be read before the receiver drops.
pub(crate) struct H264Held {
    rx: H264Receiver,
    closed_end_reason: Arc<Mutex<Option<EndReason>>>,
    /// The client of the RTSP session this receiver was taken from, so
    /// collecting the session does not end the stream; it drops after the
    /// receiver closes. `None` for a `listen()` receiver.
    _client: Option<KeepAlive>,
}

impl tst_pipeline::binding::Close for H264Held {
    type Error = core::convert::Infallible;

    fn close(&mut self) -> Result<(), Self::Error> {
        self.rx.close();
        *self
            .closed_end_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = self.rx.end_reason();
        Ok(())
    }
}

impl PyH264Receiver {
    /// Crate-private constructor used by `PyRtspSession::into_h264_receiver`.
    /// `receiver` already carries its media's end-reason slot in its
    /// session's life (swapped in by `RtspSession::into_h264_receiver`
    /// before this constructor is ever called).
    pub(crate) fn from_h264_receiver(receiver: H264Receiver, client: Option<KeepAlive>) -> Self {
        let cancel = CancelSource::new(receiver.cancel_handle());
        let local_addr = receiver.local_addr();
        let closed_end_reason = Arc::new(Mutex::new(None));
        Self {
            owned: Owned::new(
                H264Held {
                    rx: receiver,
                    closed_end_reason: Arc::clone(&closed_end_reason),
                    _client: client,
                },
                cancel.as_dyn(),
                local_addr,
            ),
            cancel,
            closed_end_reason,
        }
    }

    /// Non-blocking read of the end reason: the live receiver's
    /// `end_reason()` when the slot can be inspected, the `close()`
    /// snapshot once closed, `None` while a `recv_au` is in flight on
    /// another thread (the reason is not final until that call returns —
    /// the one place this shell differs from `Receiver.end_reason()`,
    /// which reads a lock-free handle).
    fn current_end_reason(&self) -> Option<EndReason> {
        match self.owned.try_with_ref(|h| h.rx.end_reason()) {
            Some(Ok(r)) => r,
            Some(Err(_)) => self
                .closed_end_reason
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            None => None,
        }
    }
}

#[pymethods]
impl PyH264Receiver {
    /// Bind to `url` and return a ready `H264Receiver`.
    ///
    /// `url` must have the form `rtp://host:port?pt=N` where `N` is the
    /// dynamic payload type (range 1..=127; 33 is rejected — use
    /// `tstrans.shells.DemuxReceiver` for MPEG-TS streams).
    ///
    /// `config` overrides the depacketizer configuration. When `None`,
    /// `H264DepayConfig()` defaults are used (payload type is overridden
    /// from the URL's `?pt=` parameter regardless of `config.payload_type`).
    ///
    /// Raises `RtpError(URL)` on URL parse failure,
    /// `RtpError(MISSING_PAYLOAD_TYPE_PARAM)` when `?pt=` is absent
    /// (`RtpError(PAYLOAD_TYPE_PARAM)` when it is present but out of
    /// range), and `RtpError(IO)` on a socket bind error.
    #[staticmethod]
    #[pyo3(signature = (url, config = None))]
    fn listen(py: Python<'_>, url: &str, config: Option<&PyH264DepayConfig>) -> PyResult<Self> {
        let receiver = match config {
            None => {
                H264Receiver::listen(url).map_err(|e| raise(py, &RTP, BindingError::from(e)))?
            }
            Some(cfg) => {
                // listen_with parses the URL, picks the pt from the URL
                // (overriding config.inner.payload_type), and binds the socket.
                let parsed = tst_rtp::url::RtpUrl::parse(url).map_err(|e| {
                    raise(
                        py,
                        &RTP,
                        BindingError::from(tst_rtp::RtpConnectError::from(e)),
                    )
                })?;
                H264Receiver::listen_with(&parsed, cfg.inner.clone())
                    .map_err(|e| raise(py, &RTP, BindingError::from(e)))?
            }
        };
        Ok(Self::from_h264_receiver(receiver, None))
    }

    /// Receive the next reassembled H.264 Access Unit.
    ///
    /// Blocks until a packet arrives (releasing the GIL) or EOS / error.
    ///
    /// `timeout_ms=None` (the default) blocks indefinitely. `timeout_ms=N`
    /// bounds this single call to `N` milliseconds via the one-shot
    /// `recv_au_timeout`; on expiry it raises `RtpError(BACKPRESSURE)` and the
    /// receiver stays open — call again to keep waiting.
    ///
    /// Returns:
    /// - `H264AccessUnit` when a complete AU is available.
    /// - `None` at EOS (the RTSP server ended a TCP-interleaved session in
    ///   order, or accepted the TEARDOWN); never returned to signal a
    ///   timeout, a cancel or a failure. A UDP session's receiver is not
    ///   ended by its control connection: `end_reason()` names that end.
    ///
    /// Raises:
    /// - `RtpError(BACKPRESSURE)` if `timeout_ms` was given and no AU
    ///   completed within it — retryable, the receiver stays open.
    /// - `RtpError(BROKEN)` once when a TCP-interleaved RTSP session failed
    ///   (after the access unit that was open; `end_reason()` names the
    ///   failure) or on a hard I/O error; later calls raise
    ///   `RtpError(CLOSED)`.
    /// - `RtpError(CLOSED)` once cancelled, after the AUs already
    ///   buffered; after a `close()` from another thread, once a parked
    ///   call has returned the one held AU (if any); or if the receiver is
    ///   already closed.
    #[pyo3(signature = (timeout_ms = None))]
    fn recv_au(
        &self,
        py: Python<'_>,
        timeout_ms: Option<u64>,
    ) -> PyResult<Option<Py<PyH264AccessUnit>>> {
        let res = crate::util::allow_threads_parking(py, || {
            self.owned.with_mut(|h| match timeout_ms {
                None => h.rx.recv_au(),
                Some(ms) => h.rx.recv_au_timeout(Duration::from_millis(ms)),
            })
        });
        match pyres(py, &RTP, res)? {
            None => Ok(None),
            Some(au) => {
                let py_au = PyH264AccessUnit::from_rust(py, au)?;
                Ok(Some(Py::new(py, py_au)?))
            }
        }
    }

    /// Iterator protocol: `iter(rx)` returns self.
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// Advance the iterator. Returns the next `H264AccessUnit`, raises
    /// `StopIteration` at EOS (the server ended a TCP-interleaved session in
    /// order), `RtpError(BROKEN)` once when such a session failed, and
    /// `RtpError(CLOSED)` once cancelled.
    fn __next__(&self, py: Python<'_>) -> PyResult<Py<PyH264AccessUnit>> {
        match self.recv_au(py, None)? {
            Some(au) => Ok(au),
            None => Err(pyo3::exceptions::PyStopIteration::new_err(())),
        }
    }

    /// RFC 6184 depacketizer counters (AU counts, seq gaps, etc.). Waits
    /// (GIL released) for a `recv_au` parked on another thread.
    fn depay_stats(&self, py: Python<'_>) -> PyResult<Py<H264DepayStats>> {
        let s = pyok(
            py,
            &RTP,
            // counters live inside the shell and have no value to report while a parked call holds it
            crate::util::allow_threads_parking(py, || {
                self.owned
                    .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |h| h.rx.depay_stats())
            }),
        )?;
        Py::new(py, H264DepayStats::from(&s))
    }

    /// RTP protocol–level counters (malformed packet counter).
    fn rtp_stats(&self, py: Python<'_>) -> PyResult<Py<RtpStats>> {
        let s = pyok(
            py,
            &RTP,
            // counters live inside the shell and have no value to report while a parked call holds it
            crate::util::allow_threads_parking(py, || {
                self.owned
                    .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |h| h.rx.rtp_stats())
            }),
        )?;
        Py::new(py, RtpStats::from(&s))
    }

    /// Throughput wire-level stats (bytes/packets received).
    fn socket_stats(&self, py: Python<'_>) -> PyResult<Py<SocketStats>> {
        let s = pyok(
            py,
            &RTP,
            // counters live inside the shell and have no value to report while a parked call holds it
            crate::util::allow_threads_parking(py, || {
                self.owned
                    .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |h| h.rx.socket_stats())
            }),
        )?;
        Py::new(py, SocketStats::from(&s))
    }

    /// Local address the UDP socket is bound to, as `(host, port)`.
    /// Returns `None` only for a live TCP-interleaved (RTSP) receiver
    /// where no UDP socket exists.
    ///
    /// Raises `RtpError(CLOSED)` on a closed
    /// handle — matching the module's closed-handle contract — so `None`
    /// is never ambiguous between "closed" and "no UDP socket". Answered
    /// from the construction-time snapshot, so it never waits behind a
    /// `recv_au` parked on another thread.
    fn local_addr(&self, py: Python<'_>) -> PyResult<Option<crate::util::PyAddr>> {
        if self.owned.is_closed() {
            Err(raise(py, &RTP, BindingError::from(HandleState::Closed)))
        } else {
            Ok(self.owned.snapshot().map(crate::util::addr_tuple))
        }
    }

    /// Return a shareable cancel handle. Calling `.cancel()` on the
    /// returned handle wakes any thread parked in `recv_au()` within
    /// ~100ms; after any AUs already buffered, it raises
    /// `RtpError(CLOSED)`.
    fn cancel_handle(&self, py: Python<'_>) -> PyResult<Py<PyCancelHandle>> {
        Py::new(py, PyCancelHandle::from_source(&self.cancel))
    }

    /// Why the receive session ended, or `None` if it hasn't ended yet
    /// (or ended through a path this type doesn't instrument, or a
    /// `recv_au` is in flight on another thread — see
    /// `current_end_reason`). Still readable after `close()`.
    fn end_reason(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        match self.current_end_reason() {
            Some(r) => crate::shells::end_reason::end_reason_to_py(py, &r),
            None => Ok(None),
        }
    }

    /// Free-text detail for `end_reason()` — the `msg` carried by
    /// `KEEPALIVE_FAILED` / `TRANSPORT_FAILED` / `PROTOCOL_ERROR`, the
    /// location of `REDIRECTED` (its secrets redacted); `None` for every
    /// other reason (including "hasn't ended yet").
    fn end_detail(&self) -> Option<String> {
        self.current_end_reason()
            .and_then(|r| crate::shells::end_reason::end_detail(&r))
    }

    /// Close the receiver. Idempotent. Fires the cancel handle BEFORE
    /// taking the slot so a thread parked in `recv_au` unparks at the
    /// next cancel-poll tick (~100 ms) and returns one held access unit if
    /// there is one (a queued one, or the one the cancel flushes), or else
    /// raises `RtpError(CLOSED)`; later calls raise `RtpError(CLOSED)` and
    /// any further queued unit is discarded. It then
    /// calls the inner `H264Receiver`'s own idempotent `close()` (records
    /// `EndReason::Cancelled` unless some earlier signal already claimed
    /// the slot), snapshots its `end_reason()` into `closed_end_reason`,
    /// and drops the source.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        // `H264Held::close` takes the end-reason snapshot before the
        // receiver drops; `Owned::close` runs it inside a panic boundary.
        close_owned(py, &RTP, &self.owned)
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
            "H264Receiver(closed)".to_string()
        } else {
            "H264Receiver(open)".to_string()
        }
    }
}

// ---------------------------------------------------------------------------
// Module registration
// ---------------------------------------------------------------------------

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyParameterSetInjection>()?;
    m.add_class::<PyH264DepayConfig>()?;
    m.add_class::<PyH264AccessUnit>()?;
    m.add_class::<PyH264Receiver>()?;
    Ok(())
}
