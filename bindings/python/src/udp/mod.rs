//! Python bindings for tst-udp (`tstrans.udp`). Gated on `feature = "udp"`.
//!
//! Mirrors the rtp/ module
//! structure: concrete transport wrappers + builder PyClasses + SocketStats
//! + error mapping.
//!
//! GIL boundaries:
//! - `send`, `recv`, builder `build`, `close`, `stats` → the slot lock is
//!   taken inside `py.detach(...)`, so concurrent Python threads
//!   keep running while UDP I/O blocks on the kernel and while a getter
//!   waits for a parked call.
//!
//! Cross-thread cancel/close: both `tst_udp` transports expose a real
//! cancel handle and the shell's `CancelSource` forwards into
//! it, so `close()` cancels first and `Transport.cancel_handle()` /
//! `RecvTransport.cancel_handle()` hand the same shared state to Python as
//! `udp.CancelHandle`. `RecvTransport.recv()` still polls the socket in
//! <=100 ms slices (that is how `timeout_ms` is honoured) and checks the
//! latch between slices, so a parked `recv()` ends with
//! `UdpError(CLOSED)` ("cancelled from another thread") within about one
//! slice. Every wrapper holds a `tst_pipeline::binding::Owned`, which
//! takes the slot only inside `with_mut` / `with_ref_blocking` and makes `close()`
//! cancel-first. A cancel is NOT a close: the object stays open until
//! `close()`, which is quiet afterwards.
//!
//! Bytes-like extraction in `Transport.send(payload)` follows the
//! two-path pattern from rtp/transport.rs: fast zero-copy `&[u8]` extract
//! for `bytes`, fallback through Python `bytes()` builtin for
//! `bytearray`/`memoryview`.
//!
//! Error mapping: every failure is a `tst_pipeline::binding::BindingError`
//! raised on `UdpError` through `crate::raise` — `UdpError::{Url, Io,
//! InvalidConfig}` at build time; `CLOSED` / `BROKEN` / `BACKPRESSURE` /
//! `TOO_LARGE` from the transport.

#![allow(unsafe_op_in_unsafe_fn, clippy::useless_conversion)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tst_pipeline::binding::view::BlockingReason;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyBytes;

use tst_core::transport::{RecvTransport, SourceHandle, SourcePin, Transport, TransportError};
use tst_core::url::{UrlError, query::lookup, redact_url};
use tst_pipeline::binding::{BindingError, BindingErrorKind, HandleState, Owned, SendHalf};
use tst_udp::config::UdpConfig;
use tst_udp::{UdpError, UdpRecvTransport, UdpTransport};

use crate::generated::stats_udp::SocketStats;
use crate::raise::{UDP, pyok, pyres, raise};
use crate::util::{CancelSource, close_owned, drop_owned};

// ---------------------------------------------------------------------------
// PyUdpTransport — wraps tst_udp::UdpTransport
// ---------------------------------------------------------------------------

/// Raw UDP sender — wraps `tst_udp::UdpTransport`.
///
/// Construct via `Transport.builder().url("udp://host:port").build()`.
/// A single transport sends to a fixed peer; to change the destination
/// close this one and build a new transport.
///
/// GIL is released during `send` so other Python threads remain live while
/// the kernel `sendto` blocks.
#[pyclass(name = "Transport", module = "tstrans.udp")]
pub(crate) struct PyUdpTransport {
    /// The binding layer's handle state machine: a `send` in
    /// flight on another thread holds the slot with the GIL released and
    /// `close()` cancels-then-takes, so the next `send` raises
    /// `UdpError(CLOSED)` rather than `RuntimeError: Already borrowed`.
    owned: Owned<SendHalf<UdpTransport>>,
    /// Shared cancel state, wrapping the transport's real `UdpCancelHandle`
    /// Held beside the slot so `cancel_handle()` never waits
    /// behind an in-flight `send`.
    cancel: Arc<CancelSource>,
}

impl Drop for PyUdpTransport {
    fn drop(&mut self) {
        drop_owned(&UDP, &self.owned);
    }
}

#[pymethods]
impl PyUdpTransport {
    /// Return a builder for configuring and constructing a `Transport`.
    #[staticmethod]
    fn builder() -> PyUdpTransportBuilder {
        PyUdpTransportBuilder::default()
    }

    /// Obtain a cross-thread cancel handle. Lock-free: never waits behind
    /// an in-flight `send()` (the handle lives outside the slot).
    fn cancel_handle(&self, py: Python<'_>) -> PyResult<Py<crate::shells::cancel::PyCancelHandle>> {
        Py::new(
            py,
            crate::shells::cancel::PyCancelHandle::from_source(&self.cancel),
        )
    }

    /// Send one datagram payload. Accepts any bytes-like object:
    /// `bytes`, `bytearray`, `memoryview`, or any buffer-protocol object.
    ///
    /// Raises `UdpError(kind=TOO_LARGE)` if `len(payload)` exceeds
    /// the configured `pkt_size` (default 1316 bytes / 7 TS packets).
    ///
    /// Releases the GIL during the kernel send call.
    fn send(&self, py: Python<'_>, payload: &Bound<'_, PyAny>) -> PyResult<()> {
        // Zero-copy for `bytes`; one C copy through `bytes()` otherwise
        // (see `util::coerce_bytes_like`).
        let coerced = crate::util::coerce_bytes_like(py, payload)?;
        let slice: &[u8] = coerced.as_bytes();
        pyres(
            py,
            &UDP,
            crate::util::allow_threads_parking(py, || {
                self.owned.with_mut(|t| t.0.send_bytes(slice))
            }),
        )
    }

    /// Close the sender. Idempotent and safe from any thread — further
    /// `.send()` calls raise `UdpError(kind=CLOSED)`.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        close_owned(py, &UDP, &self.owned)
    }

    /// Snapshot of wire-level statistics. `datagrams_sent` / `bytes_sent`
    /// tick on each successful `.send()`.
    fn stats(&self, py: Python<'_>) -> PyResult<Py<SocketStats>> {
        let s = pyok(
            py,
            &UDP,
            // counters live inside the shell and have no value to report while a parked call holds it
            crate::util::allow_threads_parking(py, || {
                self.owned
                    .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |t| t.0.stats())
            }),
        )?;
        Py::new(py, SocketStats::from(&s))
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
            "Transport(closed)".to_string()
        } else {
            "Transport(open)".to_string()
        }
    }
}

// ---------------------------------------------------------------------------
// PyUdpTransportBuilder — builder for PyUdpTransport
// ---------------------------------------------------------------------------

/// Builder for `Transport`. Chain setter calls, then call `.build()`.
///
/// Example:
/// ```python
/// tx = udp.Transport.builder() \
///     .url("udp://127.0.0.1:5004") \
///     .pkt_size(1316) \
///     .build()
/// ```
#[pyclass(name = "TransportBuilder", module = "tstrans.udp")]
#[derive(Default)]
pub(crate) struct PyUdpTransportBuilder {
    url: Option<String>,
    pkt_size: Option<usize>,
    tos: Option<u8>,
    sndbuf: Option<usize>,
    ttl: Option<u8>,
}

#[pymethods]
impl PyUdpTransportBuilder {
    /// Set the destination URL. Required. Must be `udp://host:port`.
    fn url<'py>(mut slf: PyRefMut<'py, Self>, s: &str) -> PyRefMut<'py, Self> {
        slf.url = Some(s.to_string());
        slf
    }

    /// Override UDP datagram payload size (default 1316 = 7 × 188 TS bytes).
    fn pkt_size(mut slf: PyRefMut<'_, Self>, v: usize) -> PyRefMut<'_, Self> {
        slf.pkt_size = Some(v);
        slf
    }

    /// IP TOS / DSCP byte (e.g. `0xb8` for Expedited Forwarding).
    fn tos(mut slf: PyRefMut<'_, Self>, v: u8) -> PyRefMut<'_, Self> {
        slf.tos = Some(v);
        slf
    }

    /// `SO_SNDBUF` size in bytes.
    fn sndbuf(mut slf: PyRefMut<'_, Self>, v: usize) -> PyRefMut<'_, Self> {
        slf.sndbuf = Some(v);
        slf
    }

    /// Multicast TTL / IPv6 hop limit, 0 to 255. Not called: the
    /// URL's `ttl=`, else 8. An IPv6 group can be sent to on Unix only:
    /// elsewhere `build()` fails.
    fn ttl(mut slf: PyRefMut<'_, Self>, v: u8) -> PyRefMut<'_, Self> {
        slf.ttl = Some(v);
        slf
    }

    /// Build the `Transport`. Raises `UdpError(kind=URL)` for a bad URL,
    /// `UdpError(kind=IO)` for socket bind/connect failures.
    fn build(&self, py: Python<'_>) -> PyResult<PyUdpTransport> {
        let url_str = self
            .url
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("url(...) is required before build()"))?
            .clone();
        let (pkt_size, tos, sndbuf, ttl) = (self.pkt_size, self.tos, self.sndbuf, self.ttl);

        // Hostname resolution and the bind/connect can block, so they run
        // without the GIL; errors are raised once it is back.
        let built = crate::util::allow_threads_parking(py, || {
            let mut b =
                tst_udp::UdpTransportBuilder::from_url(&url_str).map_err(tst_udp::UdpError::Url)?;
            if let Some(v) = pkt_size {
                b.pkt_size(v);
            }
            if let Some(v) = tos {
                b.tos(v);
            }
            if let Some(v) = sndbuf {
                b.sndbuf(v);
            }
            if let Some(v) = ttl {
                b.ttl(v);
            }
            b.build()
        });
        let t = built.map_err(|e| raise(py, &UDP, BindingError::from(e)))?;
        // Obtain-before-move: the transport's real cancel handle, captured
        // before `SendHalf` takes ownership. `CancelSource` latches its own
        // flag and forwards into it, so `close()` and `cancel_handle()`
        // drive the same state.
        let cancel = CancelSource::new(Arc::new(t.cancel_handle()));
        Ok(PyUdpTransport {
            owned: Owned::new(SendHalf(t), cancel.as_dyn(), ()),
            cancel,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "TransportBuilder(url={:?})",
            self.url.as_deref().map(redact_url)
        )
    }
}

// ---------------------------------------------------------------------------
// PyUdpRecvTransport — wraps tst_udp::UdpRecvTransport
// ---------------------------------------------------------------------------

/// Transport + reusable scratch buffer under one lock (a `&self` `recv`
/// cannot borrow a `scratch` field mutably).
struct UdpRecvInner {
    transport: UdpRecvTransport,
    scratch: Vec<u8>,
}

impl tst_pipeline::binding::Close for UdpRecvInner {
    type Error = core::convert::Infallible;

    fn close(&mut self) -> Result<(), Self::Error> {
        RecvTransport::close(&mut self.transport);
        Ok(())
    }
}

/// Longest single kernel wait inside `recv()`: the binding's own
/// cancel-poll interval (the same 100 ms cadence `tst_udp` uses
/// internally), so a `close()` from another thread is observed within one
/// slice.
const RECV_POLL_SLICE: Duration = Duration::from_millis(100);

/// Outcome of the polled receive loop, mapped to a `PyErr` once the GIL
/// is back (nothing Python-typed may cross `detach`).
enum UdpRecvOutcome {
    /// The payload and its sender.
    Data(Vec<u8>, SocketAddr),
    Closed,
    TimedOut,
    Failed(UdpError),
}

/// What a `RecvTransport` answers without the slot.
struct UdpRecvSnapshot {
    local_addr: std::net::SocketAddr,
    source: Option<SourceHandle>,
}

/// Raw UDP receiver — wraps `tst_udp::UdpRecvTransport`.
///
/// Construct via `RecvTransport.builder().bind_url("udp://0.0.0.0:0").build()`.
/// Binding to port 0 lets the kernel pick a free port; read it back via
/// `.local_port()`.
///
/// GIL is released during `recv` so other Python threads remain live while
/// waiting for a datagram.
#[pyclass(name = "RecvTransport", module = "tstrans.udp")]
pub(crate) struct PyUdpRecvTransport {
    /// The binding layer's handle state machine. Snapshot = the
    /// bound port read at `build()` and the transport's source record, so
    /// `local_addr()` and `peer_addr()` never wait behind a parked
    /// `recv`.
    owned: Owned<UdpRecvInner, UdpRecvSnapshot>,
    /// Shared cancel state, wrapping the transport's real `UdpCancelHandle`
    /// `close()` and `cancel_handle().cancel()` both latch it
    /// and the poll loop checks it between slices, so a parked `recv()`
    /// ends within about one slice.
    cancel: Arc<CancelSource>,
}

/// Whether a call on another thread holds the slot. Test-only.
#[cfg(feature = "py-test-hooks")]
impl PyUdpRecvTransport {
    pub(crate) fn slot_held(&self) -> bool {
        self.owned.is_held()
    }
}

impl PyUdpRecvTransport {
    /// The bound address, or `UdpError(CLOSED)` once closed.
    fn bound(&self, py: Python<'_>) -> PyResult<std::net::SocketAddr> {
        if self.owned.is_closed() {
            Err(raise(py, &UDP, BindingError::from(HandleState::Closed)))
        } else {
            Ok(self.owned.snapshot().local_addr)
        }
    }
}

impl Drop for PyUdpRecvTransport {
    fn drop(&mut self) {
        drop_owned(&UDP, &self.owned);
    }
}

#[pymethods]
impl PyUdpRecvTransport {
    /// Return a builder for configuring and constructing a `RecvTransport`.
    #[staticmethod]
    fn builder() -> PyUdpRecvTransportBuilder {
        PyUdpRecvTransportBuilder::default()
    }

    /// Obtain a cross-thread cancel handle. Lock-free: never waits behind
    /// a parked `recv()` (the handle lives outside the slot).
    fn cancel_handle(&self, py: Python<'_>) -> PyResult<Py<crate::shells::cancel::PyCancelHandle>> {
        Py::new(
            py,
            crate::shells::cancel::PyCancelHandle::from_source(&self.cancel),
        )
    }

    /// Receive one datagram. Returns `(payload, (host, port))` for every
    /// datagram, an empty one included; the address is a 2-tuple for IPv6
    /// too, the shape `srt.Socket.peer_addr()` returns.
    ///
    /// `timeout_ms`: milliseconds to wait. `None` (default) blocks until a
    /// datagram arrives. On timeout, raises
    /// `UdpError(kind=BACKPRESSURE)` with the message "recv timed out" —
    /// retryable, the receiver stays open (it was `IO` before 0.7.0).
    ///
    /// Cross-thread `close()` is supported: the kernel wait is sliced into
    /// ≤100 ms polls and a `close()` from another thread ends a parked
    /// `recv()` with `UdpError(kind=CLOSED)` within about one slice.
    ///
    /// Releases the GIL while waiting on the kernel.
    #[pyo3(signature = (timeout_ms = None))]
    fn recv(
        &self,
        py: Python<'_>,
        timeout_ms: Option<u64>,
    ) -> PyResult<(Py<PyBytes>, crate::util::PyAddr)> {
        let cancel = Arc::clone(&self.cancel);
        let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let outcome = crate::util::allow_threads_parking(py, || {
            self.owned.with_mut(move |s| {
                loop {
                    if cancel.is_cancelled() {
                        return UdpRecvOutcome::Closed;
                    }
                    let slice = match deadline {
                        None => RECV_POLL_SLICE,
                        Some(dl) => {
                            let now = Instant::now();
                            if now >= dl {
                                return UdpRecvOutcome::TimedOut;
                            }
                            // A sub-millisecond SO_RCVTIMEO rounds to 0 on
                            // Linux, which means "block forever" — floor it.
                            RECV_POLL_SLICE.min(dl - now).max(Duration::from_millis(1))
                        }
                    };
                    match s.transport.recv_from_timeout(&mut s.scratch, slice) {
                        Ok(Some((n, from))) => {
                            return UdpRecvOutcome::Data(s.scratch[..n].to_vec(), from);
                        }
                        Ok(None) => continue, // slice elapsed: re-check stop / deadline
                        Err(e) => return UdpRecvOutcome::Failed(e),
                    }
                }
            })
        });
        let (bytes, from) = match pyok(py, &UDP, outcome)? {
            UdpRecvOutcome::Data(b, from) => (b, from),
            UdpRecvOutcome::Closed => {
                return Err(raise(
                    py,
                    &UDP,
                    BindingError::from(TransportError::ExplicitClose),
                ));
            }
            // A deadline expiry is transient refusal, not an I/O failure:
            // the handle stays open and the caller may retry.
            UdpRecvOutcome::TimedOut => {
                return Err(raise(
                    py,
                    &UDP,
                    BindingError::new(BindingErrorKind::Backpressure, "recv timed out"),
                ));
            }
            UdpRecvOutcome::Failed(e) => return Err(raise(py, &UDP, BindingError::from(e))),
        };
        Ok((
            PyBytes::new(py, &bytes).unbind(),
            crate::util::addr_tuple(from),
        ))
    }

    /// `(host, port)` the transport bound: the kernel's port when the
    /// bind URL named port 0. Answered from the `build()`-time snapshot,
    /// so it never waits behind a `recv()` parked on another thread;
    /// raises `UdpError(CLOSED)` once the transport is closed.
    fn local_addr(&self, py: Python<'_>) -> PyResult<crate::util::PyAddr> {
        Ok(crate::util::addr_tuple(self.bound(py)?))
    }

    /// The port of `local_addr()`; same rules.
    fn local_port(&self, py: Python<'_>) -> PyResult<u16> {
        Ok(self.bound(py)?.port())
    }

    /// Deprecated: `local_port()`. Warns, then answers what `local_port()`
    /// answers.
    fn local_addr_port(&self, py: Python<'_>) -> PyResult<u16> {
        PyErr::warn(
            py,
            &py.get_type::<pyo3::exceptions::PyDeprecationWarning>(),
            c"udp.RecvTransport.local_addr_port() is deprecated: use local_port(); removed in 0.12.0",
            1,
        )?;
        self.local_port(py)
    }

    /// `(host, port)` of the sender of the datagram delivered last, or
    /// `None` before the first one with a payload. The host is the IP as text; an IPv4
    /// sender on a dual-stack bind reads as IPv4. The address is the
    /// datagram's source address, which nothing verifies. Answered from
    /// the transport's shared source record, so it never waits behind a
    /// `recv()` parked on another thread; raises `UdpError(CLOSED)` once
    /// the transport is closed.
    fn peer_addr(&self, py: Python<'_>) -> PyResult<Option<crate::util::PyAddr>> {
        if self.owned.is_closed() {
            Err(raise(py, &UDP, BindingError::from(HandleState::Closed)))
        } else {
            Ok(crate::util::peer_addr_tuple(
                self.owned.snapshot().source.as_ref(),
            ))
        }
    }

    /// Datagrams the `source` pin turned away, the count
    /// `stats().source_rejected` also reports; 0 without a pin. Read from
    /// the shared source record, so unlike `stats()` it never waits behind
    /// a `recv()` parked on another thread; raises `UdpError(CLOSED)` once
    /// the transport is closed.
    fn source_rejected(&self, py: Python<'_>) -> PyResult<u64> {
        if self.owned.is_closed() {
            Err(raise(py, &UDP, BindingError::from(HandleState::Closed)))
        } else {
            Ok(self
                .owned
                .snapshot()
                .source
                .as_ref()
                .map_or(0, SourceHandle::rejected))
        }
    }

    /// Close the receiver. Cancel-first (`Owned::close` latches the shared
    /// cancel before taking the slot), so a `recv()` parked on another
    /// thread ends with `UdpError(kind=CLOSED)` within ~100 ms; further
    /// `.recv()` calls raise the same. Idempotent.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        close_owned(py, &UDP, &self.owned)
    }

    /// Snapshot of wire-level statistics. `datagrams_received` /
    /// `bytes_received` tick on each successful `.recv()`.
    fn stats(&self, py: Python<'_>) -> PyResult<Py<SocketStats>> {
        let s = pyok(
            py,
            &UDP,
            // counters live inside the shell and have no value to report while a parked call holds it
            crate::util::allow_threads_parking(py, || {
                self.owned
                    .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |s| s.transport.stats())
            }),
        )?;
        Py::new(py, SocketStats::from(&s))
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
            "RecvTransport(closed)".to_string()
        } else {
            "RecvTransport(open)".to_string()
        }
    }
}

// ---------------------------------------------------------------------------
// PyUdpRecvTransportBuilder — builder for PyUdpRecvTransport
// ---------------------------------------------------------------------------

/// Builder for `RecvTransport`. Chain setter calls, then call `.build()`.
///
/// Example:
/// ```python
/// rx = udp.RecvTransport.builder() \
///     .bind_url("udp://0.0.0.0:5004") \
///     .rcvbuf(8 * 1024 * 1024) \
///     .build()
/// ```
#[pyclass(name = "RecvTransportBuilder", module = "tstrans.udp")]
#[derive(Default)]
pub(crate) struct PyUdpRecvTransportBuilder {
    url: Option<String>,
    rcvbuf: Option<usize>,
    iface: Option<String>,
    source: Option<SourcePin>,
}

/// Reads a `source` value through the URL key's own row, so a bad value
/// fails with the error `?source=` gives.
fn parse_source(value: &str) -> Result<Option<SourcePin>, UrlError> {
    let row =
        lookup(tst_udp::url::URL_KEYS, "source").ok_or_else(|| UrlError::UnknownQueryKey {
            key: "source".to_string(),
        })?;
    let mut cfg = UdpConfig::default();
    (row.apply)(&mut cfg, "source", value)?;
    Ok(cfg.source)
}

#[pymethods]
impl PyUdpRecvTransportBuilder {
    /// Set the bind URL. Required. Must be `udp://bind_addr:port` or
    /// `udp://@group:port` for multicast recv.
    fn bind_url<'py>(mut slf: PyRefMut<'py, Self>, s: &str) -> PyRefMut<'py, Self> {
        slf.url = Some(s.to_string());
        slf
    }

    /// `SO_RCVBUF` size in bytes.
    fn rcvbuf(mut slf: PyRefMut<'_, Self>, v: usize) -> PyRefMut<'_, Self> {
        slf.rcvbuf = Some(v);
        slf
    }

    /// The interface a multicast receiver joins on: the IPv4 address of a
    /// local interface. `build()` refuses an interface name, and any value
    /// for an IPv6 group.
    fn iface<'py>(mut slf: PyRefMut<'py, Self>, s: &str) -> PyRefMut<'py, Self> {
        slf.iface = Some(s.to_string());
        slf
    }

    /// Take datagrams from one sender only, as the URL's `source` key
    /// does (this setting wins over it): an IP literal admits that IP on any port;
    /// `"first"` admits the IP of the first datagram with a payload, from
    /// anyone, until the receiver is closed. Datagrams from any other IP
    /// are dropped and counted in `stats().source_rejected`. The source
    /// address is unverified. Raises `UdpError(kind=URL)` for any other
    /// value, as the URL key does; an IPv6 pin on an IPv4 bind is refused
    /// by `build()`.
    fn source<'py>(
        mut slf: PyRefMut<'py, Self>,
        py: Python<'py>,
        value: &str,
    ) -> PyResult<PyRefMut<'py, Self>> {
        let pin = parse_source(value)
            .map_err(|e| raise(py, &UDP, BindingError::from(UdpError::Url(e))))?;
        slf.source = pin;
        Ok(slf)
    }

    /// Build the `RecvTransport`. Raises `UdpError(kind=URL)` for a bad
    /// bind URL, `UdpError(kind=IO)` for socket bind failures.
    fn build(&self, py: Python<'_>) -> PyResult<PyUdpRecvTransport> {
        let url_str = self
            .url
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("bind_url(...) is required before build()"))?
            .clone();
        let rcvbuf = self.rcvbuf;
        let iface = self.iface.clone();
        let source = self.source;

        // Hostname resolution and the bind can block, so they run without
        // the GIL; errors are raised once it is back.
        let built = crate::util::allow_threads_parking(py, || {
            let mut b = tst_udp::UdpRecvTransportBuilder::from_url(&url_str)
                .map_err(tst_udp::UdpError::Url)?;
            if let Some(v) = rcvbuf {
                b.rcvbuf(v);
            }
            if let Some(ref s) = iface {
                b.iface(s.as_str());
            }
            if let Some(pin) = source {
                b.source(pin);
            }
            b.build()
        });
        let t = built.map_err(|e| raise(py, &UDP, BindingError::from(e)))?;
        // Size the scratch buffer to hold the largest legal datagram.
        // Recv max_payload() is a flat 65535 deliverable ceiling; 65_536
        // keeps the historical scratch size.
        let scratch_len = t.max_payload().max(65_536);
        let local_addr = t.local_addr();
        let source = t.source_handle();
        // Obtain-before-move (see the sender twin).
        let cancel = CancelSource::new(Arc::new(t.cancel_handle()));
        Ok(PyUdpRecvTransport {
            owned: Owned::new(
                UdpRecvInner {
                    transport: t,
                    scratch: vec![0u8; scratch_len],
                },
                cancel.as_dyn(),
                UdpRecvSnapshot { local_addr, source },
            ),
            cancel,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "RecvTransportBuilder(url={:?})",
            self.url.as_deref().map(redact_url)
        )
    }
}

// ---------------------------------------------------------------------------
// Module registration
// ---------------------------------------------------------------------------

pub(crate) fn register(parent: &Bound<'_, PyModule>) -> PyResult<()> {
    let m = PyModule::new(parent.py(), "udp")?;
    crate::generated::stats_udp::register(&m)?;
    m.add_class::<PyUdpTransport>()?;
    m.add_class::<PyUdpTransportBuilder>()?;
    m.add_class::<PyUdpRecvTransport>()?;
    m.add_class::<PyUdpRecvTransportBuilder>()?;
    parent.add_submodule(&m)?;
    Ok(())
}
