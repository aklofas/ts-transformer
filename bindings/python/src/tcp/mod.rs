//! Python bindings for tst-tcp (`tstrans.tcp`). Gated on `feature = "tcp"`.
//!
//! Mirrors the udp/ module
//! structure but wraps a single dual-trait `TcpTransport` that implements
//! both `Transport` (sender) and `RecvTransport` (receiver).
//!
//! Key differences from udp/:
//! - ONE `Transport` PyClass covers both send and recv. The Rust
//!   `TcpTransport` is a bytestream handle — the caller decides whether to
//!   use it as a sender, a receiver, or both. Both directions share one
//!   slot, so `send`, `recv` and `stats` run one at a time.
//! - `Listener` wraps `tst_tcp::TcpListener`; `accept_blocking()` returns
//!   a `Transport`, which `into_*` turns into a shell.
//! - TLS (`tcps://`) is compiled in when the tst-py `tls` feature is on
//!   (default; published wheels ship it). Callers verify against native
//!   trust roots or a custom CA via the `?ca=<pem path>` URL param;
//!   listeners serve TLS via `ListenerBuilder.tls(cert, key)`. A source
//!   build without `tls` raises `TcpError(kind=TLS_DISABLED)` at build()
//!   time. `TlsConfig` and `ClientCert` are deprecated (nothing accepts
//!   them; mTLS client certs have no tst-tcp backend): their constructors
//!   warn, and they go in 0.12.0.
//!
//! GIL boundaries:
//! - `send`, `recv`, `build()` (both builders), `accept_blocking` ->
//!   `py.detach(...)` so concurrent Python threads remain live.
//! - `close`, `stats` -> also release the GIL during mutex acquisition;
//!   `close` fires the cancel handle first so a parked `recv` unblocks
//!   within ≤100 ms, making the lock promptly available.
//! - `peer_addr`, `repr` -> read the connect-time snapshot; they take no
//!   lock and never wait behind a parked `recv`.
//! - `Listener.close` / `local_port` / `repr` -> likewise release the GIL
//!   around the lock, and `Listener.close` fires the listener's own cancel
//!   handle first so a parked `accept_blocking` returns within ≤100 ms.
//!
//! Bytes-like extraction in `Transport.send(payload)` follows the
//! two-path pattern from udp/mod.rs: fast zero-copy `&[u8]` for `bytes`,
//! fallback through Python `bytes()` builtin for `bytearray`/`memoryview`.
//!
//! Error mapping: every failure is a `tst_pipeline::binding::BindingError`
//! raised on `TcpError` through `crate::raise` — the kind's `name()` is
//! resolved on `tstrans.exceptions.TcpErrorKind` and checked at
//! `import tstrans`.

#![allow(
    unsafe_op_in_unsafe_fn,
    clippy::useless_conversion,
    // The `into_*` conversions take `&self`: the slot's `take()` consumes the
    // connection, not the Python object.
    clippy::wrong_self_convention
)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use tst_pipeline::binding::view::BlockingReason;

use pyo3::exceptions::PyValueError;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::PyMemoryView;

use tst_core::transport::{RecvTransport, Transport, TransportCancel};
use tst_core::url::redact_url;
use tst_pipeline::binding::opened::{cancel_of, recv_cancel_of};
use tst_pipeline::binding::{
    BindingError, BindingErrorKind, Domain, HandleState, Opened, Owned, SendHalf,
};
use tst_tcp::error::TcpError;
use tst_tcp::{TcpCancelHandle, TcpListener, TcpTransport};

use crate::generated::stats_tcp::SocketStats;
use crate::raise::{TCP, pyok, pyres, raise};
use crate::shells::demux_receiver::PyDemuxReceiver as PyShellDemuxReceiver;
use crate::shells::mux_sender::PyMuxSender as PyShellMuxSender;
use crate::shells::receiver::PyReceiver as PyShellReceiver;
use crate::shells::sender::PySender as PyShellSender;
use crate::util::{CancelSource, PyAddr, addr_tuple, close_owned, drop_owned};

// ---------------------------------------------------------------------------
// PyTcpTransport -- wraps tst_tcp::TcpTransport (dual-trait send+recv)
// ---------------------------------------------------------------------------

/// TCP transport -- wraps `tst_tcp::TcpTransport`.
///
/// Implements BOTH the sender and receiver roles on a single handle.
/// The connection is established by the builder (`Transport.builder()`) or
/// returned by `Listener.accept_blocking()`. Which role the caller uses
/// (send vs recv vs both) is the caller's choice. `send`, `recv` and
/// `stats` run one at a time: each waits for one in progress on another
/// thread, a parked `recv` included.
///
/// Construct via:
/// ```python
/// transport = tcp.Transport.builder().url("tcp://host:port").build()
/// ```
///
/// GIL is released during `send`, `recv`, `stats` and `close` so other
/// Python threads remain live during I/O and mutex acquisition; `peer_addr`
/// and `repr` take no lock.
/// `close()` fires the cancel handle BEFORE acquiring the
/// inner mutex, so a thread parked in `recv()` unblocks promptly (within
/// ≤100 ms) and the lock becomes available without holding the GIL.
#[pyclass(name = "Transport", module = "tstrans.tcp")]
pub(crate) struct PyTcpTransport {
    /// The binding layer's handle state machine. The shell's
    /// `Arc<dyn TransportCancel>` is a `CancelSource` over the real
    /// `TcpCancelHandle`, so `close()` fires the handle before taking the
    /// slot and a parked `recv()` ends within about one poll boundary.
    /// Snapshot = the peer address, fixed at connect / accept, so
    /// `peer_addr()` and `repr()` never wait behind a parked `recv()`.
    owned: Owned<SendHalf<TcpTransport>, SocketAddr>,
    /// Shared cancel state beside the slot so `cancel_handle()` never waits
    /// behind an in-flight call — the udp shape.
    cancel: Arc<CancelSource>,
    /// What `cancel` reaches the connection through; a conversion turns it
    /// off.
    conn_cancel: Arc<ConnCancel>,
    /// `send()` / `recv()` calls in progress, which a conversion refuses to
    /// wait for.
    io_in_flight: AtomicUsize,
    /// [`OPEN`], [`CONVERTING`] or [`CONVERTED`].
    conversion: AtomicU8,
}

/// Whether a call on another thread holds the slot. Test-only.
#[cfg(feature = "py-test-hooks")]
impl PyTcpTransport {
    pub(crate) fn slot_held(&self) -> bool {
        self.owned.is_held()
    }
}

/// A pause inside a conversion, so a test can run a `close()` or a cancel on
/// another thread at a chosen point of it. Test-only.
#[cfg(feature = "py-test-hooks")]
mod conversion_pause {
    use std::sync::atomic::{AtomicU8, Ordering};

    /// After the conversion's checks, before it decides.
    pub(super) const BEFORE_DECISION: u8 = 1;
    /// Between the two steps of its decision.
    pub(super) const IN_DECISION: u8 = 2;
    const PARKED: u8 = 3;

    static STATE: AtomicU8 = AtomicU8::new(0);

    pub(super) fn arm(point: u8) {
        STATE.store(point, Ordering::SeqCst);
    }

    pub(super) fn parked() -> bool {
        STATE.load(Ordering::SeqCst) == PARKED
    }

    pub(super) fn release() {
        STATE.store(0, Ordering::SeqCst);
    }

    /// Park the calling conversion while the pause is armed for `point`,
    /// until it is released.
    pub(super) fn at(point: u8) {
        if STATE
            .compare_exchange(point, PARKED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            while parked() {
                std::thread::park_timeout(std::time::Duration::from_millis(1));
            }
        }
    }
}

/// `_conversion_pause_for_test(in_decision)`: the next `into_*` conversion
/// of a `Transport` parks before it decides, or between the two steps of
/// its decision, until `_conversion_release_for_test()`.
#[cfg(feature = "py-test-hooks")]
#[pyfunction]
#[pyo3(name = "_conversion_pause_for_test")]
fn conversion_pause_for_test(in_decision: bool) {
    conversion_pause::arm(if in_decision {
        conversion_pause::IN_DECISION
    } else {
        conversion_pause::BEFORE_DECISION
    });
}

/// `_conversion_parked_for_test()`: whether a conversion is parked at the
/// pause.
#[cfg(feature = "py-test-hooks")]
#[pyfunction]
#[pyo3(name = "_conversion_parked_for_test")]
fn conversion_parked_for_test() -> bool {
    conversion_pause::parked()
}

/// `_conversion_release_for_test()`: end the pause.
#[cfg(feature = "py-test-hooks")]
#[pyfunction]
#[pyo3(name = "_conversion_release_for_test")]
fn conversion_release_for_test() {
    conversion_pause::release();
}

/// No conversion has run, or the last one was refused.
const OPEN: u8 = 0;
/// A conversion is deciding; a `send()` / `recv()` that starts now waits.
const CONVERTING: u8 = 1;
/// The connection moved into a shell or the conversion found it closed.
const CONVERTED: u8 = 2;

/// The connection's cancel handle behind a switch. Once a conversion moved
/// the connection into a shell, the shell owns it: this object's `close()`,
/// its drop and a `cancel_handle()` taken earlier must not reach it.
///
/// `fired` and `detached` are a store-then-load pair on each side (SeqCst),
/// so a cancel racing a conversion is seen by at least one of them: either
/// the cancel reaches the connection and the conversion sees `fired` and
/// refuses, or the cancel sees `detached` and the shell keeps a live
/// connection.
struct ConnCancel {
    handle: TcpCancelHandle,
    fired: AtomicBool,
    detached: AtomicBool,
}

impl ConnCancel {
    /// Turn the switch off; `false` when a cancel came first.
    fn detach(&self) -> bool {
        self.detached.store(true, Ordering::SeqCst);
        !self.fired.load(Ordering::SeqCst)
    }
}

impl TransportCancel for ConnCancel {
    fn cancel(&self) {
        self.fired.store(true, Ordering::SeqCst);
        if !self.detached.load(Ordering::SeqCst) {
            self.handle.cancel();
        }
    }

    fn wake(&self) {
        self.fired.store(true, Ordering::SeqCst);
        if !self.detached.load(Ordering::SeqCst) {
            TransportCancel::wake(&self.handle);
        }
    }

    fn is_cancelled(&self) -> bool {
        self.fired.load(Ordering::SeqCst)
    }
}

/// Lowers [`PyTcpTransport::io_in_flight`] when a `send()` / `recv()` ends.
struct IoInFlight<'a>(&'a AtomicUsize);

impl Drop for IoInFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for PyTcpTransport {
    fn drop(&mut self) {
        drop_owned(&TCP, &self.owned);
    }
}

#[pymethods]
impl PyTcpTransport {
    /// Return a builder for configuring and constructing a `Transport`.
    #[staticmethod]
    fn builder() -> PyTcpTransportBuilder {
        PyTcpTransportBuilder::default()
    }

    /// Obtain a cross-thread cancel handle. Lock-free: never waits behind a
    /// parked `recv()` or `send()` (the handle lives outside the slot). Its
    /// `cancel()` is the caller's: a `close()` after it resets a connection
    /// whose written bytes have not left the machine.
    fn cancel_handle(&self, py: Python<'_>) -> PyResult<Py<crate::shells::cancel::PyCancelHandle>> {
        Py::new(
            py,
            crate::shells::cancel::PyCancelHandle::for_shell(&self.cancel, self.owned.cancel_arc()),
        )
    }

    /// Send a payload over the TCP connection. Accepts any bytes-like object:
    /// `bytes`, `bytearray`, `memoryview`, or any buffer-protocol object.
    ///
    /// Raises `TcpError(kind=TOO_LARGE)` if `len(payload)` exceeds
    /// the configured `pkt_size` (default 64 KiB), and
    /// `TcpError(kind=BROKEN)` when the connection fails under the send.
    ///
    /// Releases the GIL during the kernel send.
    fn send(&self, py: Python<'_>, payload: &Bound<'_, PyAny>) -> PyResult<()> {
        // Coerce to owned bytes before crossing the detach boundary.
        // `Python<'_>` is `!Send` so nothing involving it can enter the closure.
        let owned: Vec<u8> = if let Ok(slice) = payload.extract::<&[u8]>() {
            slice.to_vec()
        } else {
            // Fallback: bytearray / memoryview / etc. (one copy); an integer
            // raises `TypeError` (see `util::coerce_bytes_like`).
            crate::util::coerce_bytes_like(py, payload)?
                .as_bytes()
                .to_vec()
        };
        pyres(
            py,
            &TCP,
            crate::util::allow_threads_parking(py, || {
                let _io = self.enter_io()?;
                self.owned.with_mut(|t| t.0.send_bytes(&owned))
            }),
        )
    }

    /// Receive bytes from the TCP connection into a pre-allocated `bytearray`.
    ///
    /// Returns the number of bytes written into `buf`. The caller is
    /// responsible for sizing `buf` to at least the expected chunk size
    /// (`Transport.builder().pkt_size(N)` controls the sender cap, which
    /// defaults to 64 KiB).
    ///
    /// `buf` is exported for the duration of the call: a resize of the
    /// same bytearray from another thread while this call is blocked
    /// raises `BufferError` in that thread, and the bytes land in the
    /// unchanged buffer. An empty `buf` raises `ValueError` before any
    /// socket read (a zero-length read would otherwise be indistinguishable
    /// from peer EOF).
    ///
    /// Raises `TcpError(kind=CLOSED)` if the transport has been closed.
    /// Raises `TcpError(kind=BROKEN)` when the peer closed the connection
    /// (cleanly or not).
    ///
    /// Releases the GIL while blocking on kernel recv.
    fn recv(&self, py: Python<'_>, buf: &Bound<'_, pyo3::types::PyByteArray>) -> PyResult<usize> {
        let buf_len = buf.len();
        if buf_len == 0 {
            return Err(PyValueError::new_err(
                "recv(): destination bytearray is empty; pass a buffer of at least 1 byte",
            ));
        }
        // Pin the destination's length across the GIL release: a memoryview
        // over the bytearray holds a buffer export, and CPython refuses to
        // resize an exported bytearray (`BufferError: Existing exports of
        // data: object cannot be re-sized`). `pyo3::buffer::PyBuffer` would
        // be the direct export (stable ABI from the 3.11 floor,
        // `any(not(Py_LIMITED_API), Py_3_11)`); this predates that floor and
        // `PyMemoryView_FromObject` is in the stable ABI too.
        let export = PyMemoryView::from(buf.as_any())?;
        // We need an owned buffer to cross the detach boundary --
        // `PyByteArray` is a Python object and is !Send.
        let mut owned = vec![0u8; buf_len];
        let res = crate::util::allow_threads_parking(py, || {
            let _io = self.enter_io()?;
            self.owned
                .with_mut(|t| t.0.recv_bytes(owned.as_mut_slice()))
        });
        let copied: PyResult<usize> = pyres(py, &TCP, res).and_then(|n| {
            // Unreachable while the export is live; a real check, not a
            // debug assert, because the copy below is `unsafe`.
            if buf.len() != buf_len {
                return Err(raise(
                    py,
                    &TCP,
                    BindingError::new(
                        BindingErrorKind::TcpIo,
                        "recv(): destination bytearray changed length during the call",
                    ),
                ));
            }
            // Safety: we hold the GIL; the only other reference to this
            // bytearray's storage is our own memoryview export, which no
            // Python code can reach.
            let dest = unsafe { buf.as_bytes_mut() };
            dest[..n].copy_from_slice(&owned[..n]);
            Ok(n)
        });
        // Release the export explicitly (dropping the Bound would too, but
        // this makes "resizable again once recv() returns" deterministic).
        export.call_method0(intern!(py, "release"))?;
        copied
    }

    /// Peer address as `(host, port)`. Raises `TcpError(kind=CLOSED)` once
    /// the transport is closed or consumed by an `into_*` conversion.
    ///
    /// Answered from the connect-time snapshot, never the slot, so it does
    /// not wait behind a `recv()` parked on another thread.
    fn peer_addr(&self, py: Python<'_>) -> PyResult<PyAddr> {
        match self.owned.open_snapshot() {
            Some(peer) => Ok(addr_tuple(*peer)),
            None => Err(raise(py, &TCP, BindingError::from(HandleState::Closed))),
        }
    }

    /// Consume the connection into a `shells.Receiver` (TS bytes in).
    /// Later calls on this transport raise `TcpError(kind=CLOSED)`, and its
    /// `close()`, drop and earlier `cancel_handle()`s no longer reach the
    /// connection. Raises `RuntimeError`, consuming nothing, while a
    /// `send()` / `recv()` runs on another thread (every `into_*` alike).
    fn into_receiver(&self, py: Python<'_>) -> PyResult<PyShellReceiver> {
        let t = self.take_transport(py)?;
        let cancel = recv_cancel_of(&t);
        PyShellReceiver::from_opened(py, Opened::new(Box::new(t), cancel, Domain::Tcp))
    }

    /// Consume the connection into a `shells.DemuxReceiver`. A
    /// `demux_config` that fails to convert raises before the transport is
    /// taken, so a corrected retry converts the same connection.
    #[pyo3(signature = (demux_config = None))]
    fn into_demux_receiver(
        &self,
        py: Python<'_>,
        demux_config: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<PyShellDemuxReceiver> {
        let opts = match demux_config {
            None => None,
            Some(cfg) => Some(crate::mpegts::build_demuxer_config(py, cfg)?),
        };
        let t = self.take_transport(py)?;
        let cancel = recv_cancel_of(&t);
        PyShellDemuxReceiver::from_opened(py, Opened::new(Box::new(t), cancel, Domain::Tcp), opts)
    }

    /// Consume the connection into a `shells.Sender` (TS bytes out).
    fn into_sender(&self, py: Python<'_>) -> PyResult<PyShellSender> {
        let t = self.take_transport(py)?;
        let cancel = cancel_of(&t);
        PyShellSender::from_opened(py, Opened::new(Box::new(t), cancel, Domain::Tcp))
    }

    /// Consume the connection into a `shells.MuxSender` for the
    /// single-program `program_config`. A config the muxer refuses raises
    /// `MuxError(CONFIG_INVALID)` before the transport is taken.
    fn into_mux_sender(
        &self,
        py: Python<'_>,
        program_config: PyRef<'_, crate::mux::PyMuxerProgramConfig>,
    ) -> PyResult<PyShellMuxSender> {
        let muxer_cfg = PyShellMuxSender::muxer_config_for(py, &program_config)?;
        let t = self.take_transport(py)?;
        let cancel = cancel_of(&t);
        PyShellMuxSender::from_opened_with_config(
            py,
            Opened::new(Box::new(t), cancel, Domain::Tcp),
            muxer_cfg,
        )
    }

    /// Close the transport. Idempotent -- further `.send()` / `.recv()` calls
    /// raise `TcpError(kind=CLOSED)`.
    ///
    /// Fires the cancel handle BEFORE acquiring the inner mutex so any thread
    /// parked in `recv()` unblocks within ≤100 ms, making the lock available
    /// without holding the GIL.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        close_owned(py, &TCP, &self.owned)
    }

    /// Snapshot of wire-level statistics. Counters are cumulative and never
    /// wrap (saturating add).
    ///
    /// Releases the GIL during mutex acquisition so a concurrent `recv()`
    /// parked in another thread cannot freeze the interpreter.
    fn stats(&self, py: Python<'_>) -> PyResult<Py<SocketStats>> {
        let s = pyok(
            py,
            &TCP,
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
        match self.owned.open_snapshot() {
            Some(peer) => format!("Transport(peer={peer})"),
            None => "Transport(closed)".to_string(),
        }
    }
}

impl PyTcpTransport {
    /// Count a `send()` / `recv()` in, called with the GIL released. While a
    /// conversion decides, wait for it in 1 ms rounds; once the connection
    /// moved, `Closed`.
    fn enter_io(&self) -> Result<IoInFlight<'_>, HandleState> {
        loop {
            self.io_in_flight.fetch_add(1, Ordering::SeqCst);
            let guard = IoInFlight(&self.io_in_flight);
            match self.conversion.load(Ordering::SeqCst) {
                OPEN => return Ok(guard),
                CONVERTED => return Err(HandleState::Closed),
                _ => {
                    drop(guard);
                    std::thread::park_timeout(std::time::Duration::from_millis(1));
                }
            }
        }
    }

    /// Take the connection out for a consuming conversion. Never waits for a
    /// `send()` / `recv()` on another thread: while one is in progress it
    /// raises `RuntimeError` and consumes nothing. Waits only for a query
    /// (`stats()`) or a `close()` holding the slot. `CLOSED` once the
    /// transport was closed, cancelled or converted; a connection whose
    /// conversion lost to a cancel or a `close()` is closed as a `close()`
    /// closes it, never handed to a shell.
    fn take_transport(&self, py: Python<'_>) -> PyResult<TcpTransport> {
        enum Refused {
            Closed,
            Busy,
        }
        let taken = crate::util::allow_threads_parking(py, || {
            match self.conversion.compare_exchange(
                OPEN,
                CONVERTING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {}
                Err(CONVERTED) => return Err(Refused::Closed),
                Err(_) => return Err(Refused::Busy),
            }
            // A close that began (or a cancel) is reported as such, also
            // while the close still waits for a recv to leave the slot. A
            // cancel found here overtook nothing: the object still owns the
            // connection, and its close or collection ends it.
            if self.cancel.is_cancelled() {
                self.conversion.store(OPEN, Ordering::SeqCst);
                return Err(Refused::Closed);
            }
            if self.io_in_flight.load(Ordering::SeqCst) > 0 {
                self.conversion.store(OPEN, Ordering::SeqCst);
                return Err(Refused::Busy);
            }
            #[cfg(feature = "py-test-hooks")]
            conversion_pause::at(conversion_pause::BEFORE_DECISION);
            // Detach, then take: a `close()` that lands between the two
            // still finds the connection in the slot and ends it.
            let taken = if self.conn_cancel.detach() {
                #[cfg(feature = "py-test-hooks")]
                conversion_pause::at(conversion_pause::IN_DECISION);
                self.owned.take()
            } else {
                None
            };
            self.conversion.store(CONVERTED, Ordering::SeqCst);
            match taken {
                Some(half) => {
                    // This object holds no connection any more: the exit
                    // hook skips its source. Not a cancel: a handle taken
                    // from this object keeps reading "not cancelled".
                    self.cancel.mark_handed_over();
                    Ok(half.0)
                }
                None => {
                    // A close or a cancel came first. A connection still in
                    // the slot ends here as a `close()` ends it: in order,
                    // or abandoned after the caller's cancel.
                    let _ = self.owned.close();
                    Err(Refused::Closed)
                }
            }
        });
        match taken {
            Ok(t) => Ok(t),
            Err(Refused::Closed) => Err(raise(py, &TCP, BindingError::from(HandleState::Closed))),
            Err(Refused::Busy) => Err(pyo3::exceptions::PyRuntimeError::new_err(
                "tcp.Transport: a send() or recv() on another thread holds the connection; \
                 nothing was converted",
            )),
        }
    }
}

/// Construct a `PyTcpTransport` from an already-connected `TcpTransport`.
/// Used internally by `PyTcpListenerBuilder::build()` / `accept_blocking`.
fn make_py_tcp_transport(t: TcpTransport) -> PyTcpTransport {
    // tcp HAS a real cancel handle, and its `is_cancelled()` is a
    // cancel latch rather than `!alive`, so a clean peer EOF does not read
    // as a caller cancel through it. `CancelSource` keeps its own latch
    // (Python `close()` goes through it); `Owned` is where the transport's
    // latch is ORed in.
    let conn_cancel = Arc::new(ConnCancel {
        handle: t.cancel_handle(),
        fired: AtomicBool::new(false),
        detached: AtomicBool::new(false),
    });
    let cancel = CancelSource::new(conn_cancel.clone());
    let peer = t.peer();
    PyTcpTransport {
        owned: Owned::new(SendHalf(t), cancel.as_dyn(), peer),
        cancel,
        conn_cancel,
        io_in_flight: AtomicUsize::new(0),
        conversion: AtomicU8::new(OPEN),
    }
}

// ---------------------------------------------------------------------------
// PyTcpTransportBuilder -- builder for PyTcpTransport
// ---------------------------------------------------------------------------

/// Builder for `Transport`. Chain setter calls, then call `.build()`.
///
/// Example:
/// ```python
/// transport = tcp.Transport.builder() \
///     .url("tcp://192.168.1.100:5001") \
///     .nodelay(True) \
///     .connect_timeout_ms(5000) \
///     .build()
/// ```
#[pyclass(name = "TransportBuilder", module = "tstrans.tcp")]
#[derive(Default)]
pub(crate) struct PyTcpTransportBuilder {
    url: Option<String>,
    nodelay: Option<bool>,
    keepalive_ms: Option<u64>,
    rcvbuf: Option<usize>,
    sndbuf: Option<usize>,
    pkt_size: Option<usize>,
    connect_timeout_ms: Option<u64>,
    connect_to: Option<Vec<std::net::IpAddr>>,
    end_timeout_ms: Option<u64>,
}

#[pymethods]
impl PyTcpTransportBuilder {
    /// Set the destination URL. Required. Must be `tcp://host:port` or
    /// `tcps://host:port` (TLS; verify against a custom CA with
    /// `?ca=<pem path>`. Raises `TcpError(kind=TLS_DISABLED)` at build
    /// time only in source builds without the `tls` feature).
    fn url<'py>(mut slf: PyRefMut<'py, Self>, s: &str) -> PyRefMut<'py, Self> {
        slf.url = Some(s.to_string());
        slf
    }

    /// Enable or disable TCP_NODELAY (Nagle's algorithm).
    ///
    /// `True` is typically preferred for low-latency streaming.
    fn nodelay(mut slf: PyRefMut<'_, Self>, v: bool) -> PyRefMut<'_, Self> {
        slf.nodelay = Some(v);
        slf
    }

    /// Set SO_KEEPALIVE idle timeout in milliseconds.
    fn keepalive_ms(mut slf: PyRefMut<'_, Self>, v: u64) -> PyRefMut<'_, Self> {
        slf.keepalive_ms = Some(v);
        slf
    }

    /// `SO_RCVBUF` size in bytes.
    fn rcvbuf(mut slf: PyRefMut<'_, Self>, v: usize) -> PyRefMut<'_, Self> {
        slf.rcvbuf = Some(v);
        slf
    }

    /// `SO_SNDBUF` size in bytes.
    fn sndbuf(mut slf: PyRefMut<'_, Self>, v: usize) -> PyRefMut<'_, Self> {
        slf.sndbuf = Some(v);
        slf
    }

    /// Maximum payload chunk size per `send()` call (default 64 KiB);
    /// zero raises `TcpError(kind=INVALID_CONFIG)` at `build()`.
    fn pkt_size(mut slf: PyRefMut<'_, Self>, v: usize) -> PyRefMut<'_, Self> {
        slf.pkt_size = Some(v);
        slf
    }

    /// Connection timeout in milliseconds (default 10 000 ms), for each
    /// address dialled.
    fn connect_timeout_ms(mut slf: PyRefMut<'_, Self>, v: u64) -> PyRefMut<'_, Self> {
        slf.connect_timeout_ms = Some(v);
        slf
    }

    /// Dial these addresses (`ipaddress` objects), and only these, in this
    /// order at the URL's port, in place of resolving the URL's host. For
    /// `tcps://` the host stays the TLS server name and the name the
    /// certificate is checked against.
    ///
    /// Raises `TypeError` for an element that is no `ipaddress` address;
    /// `ValueError` for an empty sequence, for an unspecified, multicast or
    /// broadcast address, and for an IPv6 address with a scope.
    fn connect_to<'py>(
        mut slf: PyRefMut<'py, Self>,
        addrs: &Bound<'py, PyAny>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        slf.connect_to = Some(crate::util::dial_addrs(
            addrs,
            "TransportBuilder: connect_to",
        )?);
        Ok(slf)
    }

    /// The most a sender's `finish()` may take in all, in milliseconds
    /// (default 5 000); below 1 000 or above 60 000 raises
    /// `TcpError(kind=INVALID_CONFIG)` at `build()`. Checked and kept, not
    /// applied yet.
    fn end_timeout_ms(mut slf: PyRefMut<'_, Self>, v: u64) -> PyRefMut<'_, Self> {
        slf.end_timeout_ms = Some(v);
        slf
    }

    /// Build the `Transport` by establishing a TCP connection.
    ///
    /// Raises `TcpError(kind=URL)` for a malformed URL.
    /// Raises `TcpError(kind=CONNECT_TIMEOUT)` or `TcpError(kind=IO)` on
    /// connection failures.
    /// Raises `TcpError(kind=TLS)` on TLS handshake / certificate errors,
    /// or `TcpError(kind=TLS_DISABLED)` if `tcps://` was used in a source
    /// build without the `tls` feature.
    fn build(&self, py: Python<'_>) -> PyResult<PyTcpTransport> {
        let url_str = self
            .url
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("url(...) is required before build()"))?
            .clone();

        let nodelay = self.nodelay;
        let keepalive_ms = self.keepalive_ms;
        let rcvbuf = self.rcvbuf;
        let sndbuf = self.sndbuf;
        let pkt_size = self.pkt_size;
        let connect_timeout_ms = self.connect_timeout_ms;
        let connect_to = self.connect_to.as_deref();
        let end_timeout_ms = self.end_timeout_ms;

        let t = crate::util::allow_threads_parking(py, || -> Result<TcpTransport, TcpError> {
            tst_tcp::url::check_tls_built(&url_str)?;
            let mut b = tst_tcp::TcpTransportBuilder::from_url(&url_str).map_err(TcpError::Url)?;
            if let Some(v) = nodelay {
                b.nodelay(v);
            }
            if let Some(ms) = keepalive_ms {
                b.keepalive(std::time::Duration::from_millis(ms));
            }
            if let Some(v) = rcvbuf {
                b.rcvbuf(v);
            }
            if let Some(v) = sndbuf {
                b.sndbuf(v);
            }
            if let Some(v) = pkt_size {
                b.pkt_size(v);
            }
            if let Some(ms) = connect_timeout_ms {
                b.connect_timeout(std::time::Duration::from_millis(ms));
            }
            if let Some(addrs) = connect_to {
                b.connect_to(addrs);
            }
            if let Some(ms) = end_timeout_ms {
                b.end_timeout(std::time::Duration::from_millis(ms));
            }
            b.build()
        });

        match t {
            Ok(transport) => Ok(make_py_tcp_transport(transport)),
            Err(e) => Err(raise(py, &TCP, BindingError::from(e))),
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "TransportBuilder(url={:?}, connect_to={})",
            self.url.as_deref().map(redact_url),
            crate::util::dial_addrs_repr(self.connect_to.as_deref())
        )
    }
}

// ---------------------------------------------------------------------------
// PyTcpListener -- wraps tst_tcp::TcpListener
// ---------------------------------------------------------------------------

/// `tst_tcp::TcpListener` behind the binding layer's `Close`.
pub(crate) struct TcpListenerHeld(pub TcpListener);

impl tst_pipeline::binding::Close for TcpListenerHeld {
    type Error = core::convert::Infallible;

    fn close(&mut self) -> Result<(), Self::Error> {
        self.0.close();
        Ok(())
    }
}

/// TCP listener -- wraps `tst_tcp::TcpListener`.
///
/// Construct via `Listener.builder().bind("host:port").build()` or
/// `Listener.open(url)`, then call `accept_blocking()` to receive a
/// `Transport` per inbound connection.
///
/// Binding to port 0 lets the kernel pick a free ephemeral port; read it
/// back via `local_port()` before accepting.
///
/// GIL is released during `accept_blocking` so other Python threads
/// remain live while waiting for a connection.
#[pyclass(name = "Listener", module = "tstrans.tcp")]
pub(crate) struct PyTcpListener {
    /// The binding layer's handle state machine. Snapshot = the
    /// bound port read at `build()`, so `local_port()` never waits behind a
    /// parked `accept_blocking()`.
    owned: Owned<TcpListenerHeld, Option<u16>>,
    /// Shared cancel state beside the slot so `cancel_handle()` never waits
    /// behind a parked `accept_blocking()` — the udp shape.
    cancel: Arc<CancelSource>,
}

impl Drop for PyTcpListener {
    fn drop(&mut self) {
        drop_owned(&TCP, &self.owned);
    }
}

#[pymethods]
impl PyTcpListener {
    /// Return a builder for configuring and constructing a `Listener`.
    #[staticmethod]
    fn builder() -> PyTcpListenerBuilder {
        PyTcpListenerBuilder::default()
    }

    /// Bind a listener from a URL (`tcp://ip:port?listen=1`, or
    /// `tcps://ip:port?listen=1&cert=<pem>&key=<pem>`), at once; accept with
    /// `accept_blocking()`. Raises `TcpError(kind=URL)` for a URL without
    /// `?listen=1` or whose host is not an IP literal, and the builder's
    /// kinds for the bind and the TLS files.
    #[staticmethod]
    fn open(py: Python<'_>, url: &str) -> PyResult<PyTcpListener> {
        let built = crate::util::allow_threads_parking(py, || {
            tst_tcp::url::check_tls_built(url)?;
            tst_tcp::TcpListenerBuilder::from_url(url)
                .map_err(TcpError::Url)
                .and_then(|b| b.build())
        });
        match built {
            Ok(l) => Ok(make_py_tcp_listener(l)),
            Err(e) => Err(raise(py, &TCP, BindingError::from(e))),
        }
    }

    /// Obtain a cross-thread cancel handle. Lock-free: never waits behind a
    /// parked `accept_blocking()` (the handle lives outside the slot).
    fn cancel_handle(&self, py: Python<'_>) -> PyResult<Py<crate::shells::cancel::PyCancelHandle>> {
        Py::new(
            py,
            crate::shells::cancel::PyCancelHandle::from_source(&self.cancel),
        )
    }

    /// Block until a new inbound connection arrives. Returns a `Transport`
    /// wrapping the accepted connection.
    ///
    /// Raises `TcpError(kind=IO)` on accept failure.
    /// Raises `TcpError(kind=CLOSED)` if the listener has been closed —
    /// including a `close()` from another thread while this call is parked.
    ///
    /// Releases the GIL while waiting.
    fn accept_blocking(&self, py: Python<'_>) -> PyResult<PyTcpTransport> {
        // Two-step: accept inside detach (returns Result<TcpTransport, TcpError>
        // where TcpError is Send), then map to PyErr after re-acquiring the GIL.
        let res = crate::util::allow_threads_parking(py, || {
            // the accept itself; Listener methods take &self so it holds the slot through with_ref_blocking
            self.owned
                .with_ref_blocking(BlockingReason::IsItselfBlocking, |l| l.0.accept_blocking())
        });
        Ok(make_py_tcp_transport(pyres(py, &TCP, res)?))
    }

    /// Local bound port. Non-zero after successful `build()`.
    ///
    /// Use this to discover the ephemeral port when `.bind("127.0.0.1:0")`
    /// was used. Answered ONLY from the `build()`-time snapshot, so it
    /// NEVER waits behind an `accept_blocking()` parked on another thread.
    /// Raises `TcpError(kind=CLOSED)` once the listener is closed, and
    /// `TcpError(kind=IO)` in the one case where the snapshot is absent:
    /// the bound listener's `local_addr()` errored at `build()`, which the
    /// kernel does not otherwise do, so there is no port to report.
    fn local_port(&self, py: Python<'_>) -> PyResult<u16> {
        match self.owned.snapshot() {
            Some(port) if !self.owned.is_closed() => Ok(*port),
            Some(_) => Err(raise(py, &TCP, BindingError::from(HandleState::Closed))),
            None => Err(raise(
                py,
                &TCP,
                BindingError::new(
                    BindingErrorKind::TcpIo,
                    "local port unavailable: getsockname failed when the listener \
                     was built",
                ),
            )),
        }
    }

    /// Close the listener. Fires the cancel handle BEFORE taking the lock,
    /// so an `accept_blocking()` parked on another thread ends with
    /// `TcpError(kind=CLOSED)` within ≤100 ms; then frees the listener.
    /// Idempotent -- further `accept_blocking()` calls raise
    /// `TcpError(kind=CLOSED)`.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        close_owned(py, &TCP, &self.owned)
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
            "Listener(closed)".to_string()
        } else {
            "Listener(open)".to_string()
        }
    }
}

/// Wrap a bound listener; its port is read once, here.
fn make_py_tcp_listener(l: TcpListener) -> PyTcpListener {
    let cancel = CancelSource::new(Arc::new(l.cancel_handle()));
    let local_port = l.local_addr().ok().map(|a| a.port());
    PyTcpListener {
        owned: Owned::new(TcpListenerHeld(l), cancel.as_dyn(), local_port),
        cancel,
    }
}

// ---------------------------------------------------------------------------
// PyTcpListenerBuilder -- builder for PyTcpListener
// ---------------------------------------------------------------------------

/// Builder for `Listener`. Chain setter calls, then call `.build()`.
///
/// Example:
/// ```python
/// listener = tcp.Listener.builder() \
///     .bind("127.0.0.1:0") \
///     .nodelay(True) \
///     .build()
/// port = listener.local_port()
/// ```
#[pyclass(name = "ListenerBuilder", module = "tstrans.tcp")]
#[derive(Default)]
pub(crate) struct PyTcpListenerBuilder {
    bind_addr: Option<String>,
    nodelay: Option<bool>,
    rcvbuf: Option<usize>,
    sndbuf: Option<usize>,
    pkt_size: Option<usize>,
    end_timeout_ms: Option<u64>,
    tls_cert_key: Option<(String, String)>,
}

#[pymethods]
impl PyTcpListenerBuilder {
    /// Set the bind address as `"host:port"` (e.g. `"127.0.0.1:0"` or
    /// `"0.0.0.0:5001"`). Required. Port 0 requests an ephemeral port.
    fn bind<'py>(mut slf: PyRefMut<'py, Self>, s: &str) -> PyRefMut<'py, Self> {
        slf.bind_addr = Some(s.to_string());
        slf
    }

    /// Enable or disable TCP_NODELAY for accepted connections.
    fn nodelay(mut slf: PyRefMut<'_, Self>, v: bool) -> PyRefMut<'_, Self> {
        slf.nodelay = Some(v);
        slf
    }

    /// `SO_RCVBUF` size in bytes for accepted connections.
    fn rcvbuf(mut slf: PyRefMut<'_, Self>, v: usize) -> PyRefMut<'_, Self> {
        slf.rcvbuf = Some(v);
        slf
    }

    /// `SO_SNDBUF` size in bytes for accepted connections.
    fn sndbuf(mut slf: PyRefMut<'_, Self>, v: usize) -> PyRefMut<'_, Self> {
        slf.sndbuf = Some(v);
        slf
    }

    /// Maximum payload chunk size for accepted connections (default 64 KiB);
    /// zero raises `TcpError(kind=INVALID_CONFIG)` at `build()`.
    fn pkt_size(mut slf: PyRefMut<'_, Self>, v: usize) -> PyRefMut<'_, Self> {
        slf.pkt_size = Some(v);
        slf
    }

    /// The most a sender's `finish()` may take in all, in milliseconds
    /// (default 5 000); below 1 000 or above 60 000 raises
    /// `TcpError(kind=INVALID_CONFIG)` at `build()`. Checked and kept, not
    /// applied yet.
    fn end_timeout_ms(mut slf: PyRefMut<'_, Self>, v: u64) -> PyRefMut<'_, Self> {
        slf.end_timeout_ms = Some(v);
        slf
    }

    /// Serve TLS (`tcps://`) on accepted connections. `cert` and `key` are
    /// PEM certificate-chain / private-key *file paths*, read at `build()`
    /// (a file that cannot be read or holds a PEM block that does not decode
    /// raises `TcpError(kind=IO)`, any other certificate or key refusal, a
    /// file without a certificate or a private key included,
    /// `TcpError(kind=TLS)`). A source
    /// build without the `tls` feature raises `TcpError(kind=TLS_DISABLED)`
    /// at `build()`. Paths ride the internal listener URL, so a path
    /// containing `&`, `#`, or `?` raises `TcpError(kind=INVALID_CONFIG)`
    /// at `build()`.
    fn tls<'py>(mut slf: PyRefMut<'py, Self>, cert: &str, key: &str) -> PyRefMut<'py, Self> {
        slf.tls_cert_key = Some((cert.to_string(), key.to_string()));
        slf
    }

    /// Bind the listener socket.
    ///
    /// Raises `ValueError` if `bind(...)` was not called.
    /// Raises `TcpError(kind=IO)` if the port is in use or permissions are
    /// insufficient.
    fn build(&self, py: Python<'_>) -> PyResult<PyTcpListener> {
        let addr_str = self
            .bind_addr
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("bind(...) is required before build()"))?
            .clone();

        let nodelay = self.nodelay;
        let rcvbuf = self.rcvbuf;
        let sndbuf = self.sndbuf;
        let pkt_size = self.pkt_size;
        let end_timeout_ms = self.end_timeout_ms;
        let tls_cert_key = self.tls_cert_key.clone();
        // The cert/key paths are interpolated into the internal listener
        // URL below — a `&`, `#`, or `?` would be parsed as URL structure
        // and silently change which files are read. Fail fast instead.
        if let Some((cert, key)) = &tls_cert_key {
            for (label, path) in [("cert", cert), ("key", key)] {
                if path.contains(['&', '#', '?']) {
                    return Err(raise(
                        py,
                        &TCP,
                        BindingError::new(
                            BindingErrorKind::TcpInvalidConfig,
                            format!(
                                "tls {label} path contains a URL-structural character \
                             ('&', '#', or '?') and cannot be used: {path}"
                            ),
                        ),
                    ));
                }
            }
        }

        let listener =
            crate::util::allow_threads_parking(py, || -> Result<TcpListener, TcpError> {
                // Build a listener URL: tcp://addr:port?listen=1, or the tcps://
                // variant carrying the cert + key paths when tls(...) was set.
                let listen_url = match &tls_cert_key {
                    Some((cert, key)) => {
                        format!("tcps://{addr_str}?listen=1&cert={cert}&key={key}")
                    }
                    None => format!("tcp://{}?listen=1", addr_str),
                };
                tst_tcp::url::check_tls_built(&listen_url)?;
                let mut b =
                    tst_tcp::TcpListenerBuilder::from_url(&listen_url).map_err(TcpError::Url)?;
                if let Some(v) = nodelay {
                    b.nodelay(v);
                }
                if let Some(v) = rcvbuf {
                    b.rcvbuf(v);
                }
                if let Some(v) = sndbuf {
                    b.sndbuf(v);
                }
                if let Some(v) = pkt_size {
                    b.pkt_size(v);
                }
                if let Some(ms) = end_timeout_ms {
                    b.end_timeout(std::time::Duration::from_millis(ms));
                }
                b.build()
            });

        match listener {
            Ok(l) => Ok(make_py_tcp_listener(l)),
            Err(e) => Err(raise(py, &TCP, BindingError::from(e))),
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "ListenerBuilder(bind={:?})",
            self.bind_addr.as_deref().map(redact_url)
        )
    }
}

// ---------------------------------------------------------------------------
// TlsConfig / ClientCert -- forward-compat dataclasses for tcps:// callers
// ---------------------------------------------------------------------------

/// TLS configuration dataclass for `tcps://` transports. Deprecated: its
/// constructor warns; removed in 0.12.0.
///
/// **Note:** no builder method accepts these dataclasses today. The
/// working knobs are:
/// callers verify against a custom CA with the `?ca=<pem path>` URL
/// param (native trust roots otherwise); listeners serve TLS via
/// `ListenerBuilder.tls(cert, key)`. mTLS client certificates
/// (`ClientCert`) have no tst-tcp backend yet.
#[pyclass(name = "TlsConfig", module = "tstrans.tcp", frozen)]
#[derive(Clone)]
pub(crate) struct PyTlsConfig {
    /// PEM-encoded CA certificate bundle. Used for server certificate
    /// verification when connecting to `tcps://` endpoints.
    pub ca_pem: Vec<u8>,
    /// If `True` (default), the server hostname is verified against the
    /// certificate CN / SAN fields.
    pub verify_hostname: bool,
    /// Optional client certificate for mutual TLS authentication.
    pub client_cert: Option<PyClientCert>,
}

#[pymethods]
impl PyTlsConfig {
    #[new]
    #[pyo3(signature = (ca_pem = None, *, verify_hostname = true, client_cert = None))]
    fn new(
        py: Python<'_>,
        ca_pem: Option<&[u8]>,
        verify_hostname: bool,
        client_cert: Option<PyClientCert>,
    ) -> PyResult<Self> {
        PyErr::warn(
            py,
            &py.get_type::<pyo3::exceptions::PyDeprecationWarning>(),
            c"tcp.TlsConfig is deprecated: no method accepts it; removed in 0.12.0",
            1,
        )?;
        Ok(Self {
            ca_pem: ca_pem.unwrap_or_default().to_vec(),
            verify_hostname,
            client_cert,
        })
    }

    // Explicit getters — `ca_pem` returns `bytes` (a `get_all` auto-getter
    // would expose the `Vec<u8>` as `list[int]`, mismatching the stub + tests).
    #[getter]
    fn ca_pem<'py>(&self, py: Python<'py>) -> pyo3::Bound<'py, pyo3::types::PyBytes> {
        pyo3::types::PyBytes::new(py, &self.ca_pem)
    }
    #[getter]
    fn verify_hostname(&self) -> bool {
        self.verify_hostname
    }
    #[getter]
    fn client_cert(&self) -> Option<PyClientCert> {
        self.client_cert.clone()
    }

    fn __repr__(&self) -> String {
        format!(
            "TlsConfig(ca_pem=<{} bytes>, verify_hostname={})",
            self.ca_pem.len(),
            self.verify_hostname
        )
    }
}

/// Client certificate for mutual TLS authentication. Deprecated: its
/// constructor warns; removed in 0.12.0.
#[pyclass(from_py_object, name = "ClientCert", module = "tstrans.tcp", frozen)]
#[derive(Clone)]
pub(crate) struct PyClientCert {
    /// PEM-encoded client certificate.
    pub cert_pem: Vec<u8>,
    /// PEM-encoded private key. Treat as sensitive; avoid logging.
    pub key_pem: Vec<u8>,
}

#[pymethods]
impl PyClientCert {
    #[new]
    fn new(py: Python<'_>, cert_pem: &[u8], key_pem: &[u8]) -> PyResult<Self> {
        PyErr::warn(
            py,
            &py.get_type::<pyo3::exceptions::PyDeprecationWarning>(),
            c"tcp.ClientCert is deprecated: no method accepts it; removed in 0.12.0",
            1,
        )?;
        Ok(Self {
            cert_pem: cert_pem.to_vec(),
            key_pem: key_pem.to_vec(),
        })
    }

    // Explicit getters returning `bytes` (not the `list[int]` a `get_all`
    // auto-getter would expose for a `Vec<u8>` field).
    #[getter]
    fn cert_pem<'py>(&self, py: Python<'py>) -> pyo3::Bound<'py, pyo3::types::PyBytes> {
        pyo3::types::PyBytes::new(py, &self.cert_pem)
    }
    #[getter]
    fn key_pem<'py>(&self, py: Python<'py>) -> pyo3::Bound<'py, pyo3::types::PyBytes> {
        pyo3::types::PyBytes::new(py, &self.key_pem)
    }

    fn __repr__(&self) -> String {
        format!(
            "ClientCert(cert_pem=<{} bytes>, key_pem=<redacted {}>)",
            self.cert_pem.len(),
            self.key_pem.len()
        )
    }
}

// ---------------------------------------------------------------------------
// Module registration
// ---------------------------------------------------------------------------

pub(crate) fn register(parent: &Bound<'_, PyModule>) -> PyResult<()> {
    let m = PyModule::new(parent.py(), "tcp")?;
    crate::generated::stats_tcp::register(&m)?;
    m.add_class::<PyTcpTransport>()?;
    m.add_class::<PyTcpTransportBuilder>()?;
    m.add_class::<PyTcpListener>()?;
    m.add_class::<PyTcpListenerBuilder>()?;
    m.add_class::<PyTlsConfig>()?;
    m.add_class::<PyClientCert>()?;
    #[cfg(feature = "py-test-hooks")]
    m.add_function(wrap_pyfunction!(conversion_pause_for_test, &m)?)?;
    #[cfg(feature = "py-test-hooks")]
    m.add_function(wrap_pyfunction!(conversion_parked_for_test, &m)?)?;
    #[cfg(feature = "py-test-hooks")]
    m.add_function(wrap_pyfunction!(conversion_release_for_test, &m)?)?;
    parent.add_submodule(&m)?;
    Ok(())
}
