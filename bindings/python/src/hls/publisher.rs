//! `HlsPublisher` + `HlsPublisherBuilder`.
//!
//! `tstrans.hls.HlsPublisher` wraps `tst_hls::HlsPublisher`: an
//! outbound-only, segment-aware MPEG-TS sink that writes `.ts` segments +
//! a `playlist.m3u8` to disk and serves them over a built-in HTTP(S)
//! server. It is a concrete `impl Publisher` (NOT bridged through
//! Python) and is registered (in `tstrans/hls.py`) as a virtual subclass
//! of the pure-Python `Publisher` ABC so `isinstance(pub, Publisher)`
//! holds.
//!
//! Lifecycle:
//! - `finish()` consumes the inner publisher (writes the terminal
//!   playlist, tears down the HTTP server). Stored as `Option<...>` +
//!   `take()` on finish; subsequent ops raise `HlsError(FINISHED)`.
//! - `MuxPublisher.with_config_hls(pub, ...)` *also* consumes the inner
//!   via `take()` (moving it into the shell). Either path leaves the
//!   handle closed.
//!
//! GIL: every `HlsPublisher` method that needs the inner publisher takes
//! the mutex inside `py.detach`, never while holding the GIL — a
//! `push_ts` on another thread holds that mutex with the GIL released and
//! needs the GIL back to let go of it. `local_addr` / `local_port` /
//! `__repr__` read construction-time state and take no lock, and so does
//! `server_stats`: it reads the server's statistics handle, taken at
//! construction.

#![allow(unsafe_op_in_unsafe_fn, clippy::useless_conversion)]

use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;

use tst_core::publisher::Publisher;
use tst_core::url::redact_url;
use tst_hls::{
    HlsError, HlsMode, HlsPublisher, HlsPublisherBuilder, HlsServerHandle, HlsServerStatsHandle,
    HttpLimits,
};

use crate::generated::stats_hls::{HlsServerStats, HlsStats};
use crate::hls::Locked;
use crate::hls::config::PyHlsMode;
use crate::hls::publisher_abc::PyPublisherStats;
use crate::raise::{HLS, raise};
use tst_pipeline::binding::{BindingError, BindingErrorKind};

// ---------------------------------------------------------------------------
// PyHlsPublisher — wraps tst_hls::HlsPublisher
// ---------------------------------------------------------------------------

/// HLS publisher (`tstrans.hls.HlsPublisher`). Segments MPEG-TS to disk +
/// serves a built-in HTTP playlist. Build via `HlsPublisher.builder()`.
///
/// Registered (in `tstrans/hls.py`) as a *virtual* subclass of the
/// pure-Python `Publisher` ABC via `Publisher.register(HlsPublisher)`, so
/// `isinstance(pub, Publisher)` is True without native inheritance. We do
/// NOT make this a native subclass of the ABC: a native base would force
/// every constructor (`build`, `with_config_hls`, `finish_into_publisher`)
/// to return a `PyClassInitializer` and would fight the builder pattern.
/// Virtual registration gives the `isinstance` contract cleanly.
///
/// Either `finish()` or handing it to `MuxPublisher.with_config_hls`
/// consumes the inner publisher; subsequent operations raise
/// `HlsError(FINISHED)`.
#[pyclass(name = "HlsPublisher", module = "tstrans.hls")]
pub(crate) struct PyHlsPublisher {
    /// `Option` so `finish()` / `MuxPublisher.with_config_hls` can move
    /// the inner publisher out while leaving the PyClass addressable.
    /// `Mutex` to allow `&self` methods (push_ts / cut_segment) plus a
    /// `take()` on finish.
    ///
    /// Only ever locked with the GIL released (`with_inner` / `take`): a
    /// `push_ts` holds it across its native call and needs the GIL back
    /// before the guard drops, so a thread waiting for it with the GIL
    /// held would freeze the interpreter.
    inner: Mutex<Option<HlsPublisher>>,
    /// The HTTP server's bound address, read once at construction — it
    /// cannot change while the publisher is open, so `local_addr` /
    /// `local_port` never take `inner`.
    local_addr: Option<SocketAddr>,
    /// Latched when `inner` is moved out, so `__repr__` and the address
    /// getters know the handle is finished without taking `inner`.
    finished: AtomicBool,
    /// The HTTP server's counters, read once at construction (`None`
    /// without a server): `server_stats` reads them without `inner`, so it
    /// never waits for a push.
    server_stats: Option<HlsServerStatsHandle>,
}

impl PyHlsPublisher {
    /// Wrap an owned Rust `HlsPublisher` (used by
    /// `MuxPublisher.finish_into_publisher`).
    pub(crate) fn from_inner(inner: HlsPublisher) -> Self {
        Self {
            local_addr: inner.local_addr(),
            finished: AtomicBool::new(false),
            server_stats: inner.server_stats_handle(),
            inner: Mutex::new(Some(inner)),
        }
    }

    /// Hold `inner` for `hold`, with the GIL released, as a push holds it.
    #[cfg(feature = "py-test-hooks")]
    pub(crate) fn hold_slot(&self, py: Python<'_>, hold: Duration) {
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

    fn finished_error(py: Python<'_>, detail: &'static str) -> PyErr {
        raise(
            py,
            &HLS,
            BindingError::new(BindingErrorKind::HlsFinished, detail),
        )
    }

    /// Run `f` on the inner publisher. The mutex is taken, used and
    /// released with the GIL released; the exception is built afterwards.
    fn with_inner<R, F>(&self, py: Python<'_>, f: F) -> PyResult<R>
    where
        F: FnOnce(&mut HlsPublisher) -> Result<R, HlsError> + Send,
        R: Send,
    {
        crate::util::allow_threads_parking(py, || {
            let mut guard = self.inner.lock().map_err(|_| Locked::Poisoned)?;
            let inner = guard.as_mut().ok_or(Locked::Gone)?;
            f(inner).map_err(Locked::Inner)
        })
        .map_err(|e| match e {
            Locked::Poisoned => PyRuntimeError::new_err("HlsPublisher mutex poisoned"),
            Locked::Gone => Self::finished_error(py, "HlsPublisher finished"),
            Locked::Inner(e) => raise(py, &HLS, BindingError::from(e)),
        })
    }

    /// Move the inner publisher out for a consuming call; `None` if it is
    /// already gone. Same locking rule as `with_inner`. Used by
    /// `MuxPublisher.with_config_hls` through a shared `borrow()` — a
    /// `borrow_mut()` there would panic ("Already borrowed") while another
    /// thread's `push_ts(&self, ...)` call is in flight.
    pub(crate) fn take(&self, py: Python<'_>) -> PyResult<Option<HlsPublisher>> {
        crate::util::allow_threads_parking(py, || {
            let mut guard = self.inner.lock().map_err(|_| ())?;
            let taken = guard.take();
            if taken.is_some() {
                self.finished.store(true, Ordering::Release);
            }
            Ok(taken)
        })
        .map_err(|()| PyRuntimeError::new_err("HlsPublisher mutex poisoned"))
    }
}

#[pymethods]
impl PyHlsPublisher {
    /// Return a fresh `HlsPublisherBuilder`.
    #[staticmethod]
    fn builder() -> PyHlsPublisherBuilder {
        PyHlsPublisherBuilder::default()
    }

    /// Push pre-muxed MPEG-TS bytes (must be a whole multiple of 188).
    /// Raises `HlsError(UNALIGNED_PUSH_TS)` otherwise.
    fn push_ts(&self, py: Python<'_>, ts_bytes: &Bound<'_, PyAny>) -> PyResult<()> {
        let coerced = crate::util::coerce_bytes_like(py, ts_bytes)?;
        // Bind the &[u8] before the closure: the `Bound<PyBytes>` stays on
        // the stack pinning the bytes; the borrowed slice is `Ungil` even
        // though the `Bound` itself is not.
        let slice: &[u8] = coerced.as_bytes();
        self.with_inner(py, |inner| Publisher::push_ts(inner, slice))
    }

    /// Hint that the next `push_ts` should start a new segment. The one cut
    /// is listed with the time it was open; when that would round above the
    /// target duration, the target is listed and `HlsStats.held_durations`
    /// counts it.
    fn cut_segment(&self, py: Python<'_>) -> PyResult<()> {
        self.with_inner(py, Publisher::cut_segment)
    }

    /// Hint a new segment, supplying its media-presentation duration in
    /// microseconds. Records this as `#EXTINF` instead of wall-clock time; a
    /// duration that would round above the target duration is listed as the
    /// target and counted in `HlsStats.held_durations`.
    fn cut_segment_with_duration(&self, py: Python<'_>, media_duration_us: u64) -> PyResult<()> {
        let dur = std::time::Duration::from_micros(media_duration_us);
        self.with_inner(py, |inner| Publisher::cut_segment_with_duration(inner, dur))
    }

    /// Finalize: flush the open segment, write the terminal playlist,
    /// tear down the HTTP server. **Consumes** the inner publisher;
    /// subsequent calls raise `HlsError(FINISHED)`.
    fn finish(&self, py: Python<'_>) -> PyResult<()> {
        let inner = self
            .take(py)?
            .ok_or_else(|| Self::finished_error(py, "HlsPublisher already finished"))?;
        crate::util::allow_threads_parking(py, || Publisher::finish(inner))
            .map_err(|e| raise(py, &HLS, BindingError::from(e)))
    }

    /// Like `finish()`, but keep the built-in HTTP server serving the
    /// completed (terminal) playlist + segments until the returned
    /// `HlsServerHandle` is shut down / dropped. This is how a VOD or EVENT
    /// stream stays observable after the stream ends. **Consumes** the inner
    /// publisher; subsequent ops raise `HlsError(FINISHED)`. Built with
    /// `no_server()`, it still writes the terminal playlist and consumes the
    /// publisher, then raises `HlsError(INVALID_CONFIG)`.
    fn finish_serving(&self, py: Python<'_>) -> PyResult<PyHlsServerHandle> {
        // Take the inner BEFORE the fallible consume (mirrors `finish()`):
        // `finish_serving` moves `self` by value on the Rust side, so we must
        // zero the Option first — a failure leaves the handle finished (the
        // Rust side already flipped its `finished` flag) rather than leaking a
        // half-consumed publisher.
        let inner = self
            .take(py)?
            .ok_or_else(|| Self::finished_error(py, "HlsPublisher already finished"))?;
        let handle = crate::util::allow_threads_parking(py, || inner.finish_serving())
            .map_err(|e| raise(py, &HLS, BindingError::from(e)))?;
        Ok(PyHlsServerHandle::from_inner(handle))
    }

    /// Universal cross-publisher stats (`PublisherStats`).
    fn stats(&self, py: Python<'_>) -> PyResult<PyPublisherStats> {
        let stats = self.with_inner(py, |inner| Ok(Publisher::stats(inner)))?;
        Ok(PyPublisherStats::from_core(stats))
    }

    /// Richer HLS-specific stats (`HlsStats`).
    fn hls_stats(&self, py: Python<'_>) -> PyResult<HlsStats> {
        let stats = self.with_inner(py, |inner| Ok(inner.hls_stats()))?;
        Ok(HlsStats::from(&stats))
    }

    /// What the built-in HTTP server has done since it started
    /// (`HlsServerStats`); `None` if the publisher was built without a
    /// server. Raises `HlsError(FINISHED)` if consumed. Never waits for a
    /// push on another thread: it reads the server's counters, not the
    /// publisher.
    fn server_stats(&self, py: Python<'_>) -> PyResult<Option<HlsServerStats>> {
        if self.finished.load(Ordering::Acquire) {
            return Err(Self::finished_error(py, "HlsPublisher finished"));
        }
        Ok(self
            .server_stats
            .as_ref()
            .map(|h| HlsServerStats::from(&h.stats())))
    }

    /// Local socket address the HTTP server bound to, as `(host, port)`
    /// (`None` if the publisher was built without a server). Raises
    /// `HlsError(FINISHED)` if consumed. A construction constant: answers
    /// without waiting while another thread is inside a push.
    fn local_addr(&self, py: Python<'_>) -> PyResult<Option<crate::util::PyAddr>> {
        if self.finished.load(Ordering::Acquire) {
            return Err(Self::finished_error(py, "HlsPublisher finished"));
        }
        Ok(self.local_addr.map(crate::util::addr_tuple))
    }

    /// Convenience: the bound TCP port (`None` if no server). Raises
    /// `HlsError(FINISHED)` if consumed.
    fn local_port(&self, py: Python<'_>) -> PyResult<Option<u16>> {
        if self.finished.load(Ordering::Acquire) {
            return Err(Self::finished_error(py, "HlsPublisher finished"));
        }
        Ok(self.local_addr.map(|a| a.port()))
    }

    /// Render the current playlist text. `is_event` selects the terminal
    /// (final) form when true (writes `#EXT-X-ENDLIST`).
    #[pyo3(signature = (is_event = false))]
    fn render_playlist(&self, py: Python<'_>, is_event: bool) -> PyResult<String> {
        self.with_inner(py, |inner| Ok(inner.render_playlist(is_event)))
    }

    /// Close = `finish()` semantics but never raises if already finished
    /// (idempotent).
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        if let Some(inner) = self.take(py)? {
            crate::util::allow_threads_parking(py, || Publisher::finish(inner))
                .map_err(|e| raise(py, &HLS, BindingError::from(e)))?;
        }
        Ok(())
    }

    fn __repr__(&self) -> String {
        if self.finished.load(Ordering::Acquire) {
            "HlsPublisher(finished)".to_string()
        } else {
            "HlsPublisher(open)".to_string()
        }
    }
}

// ---------------------------------------------------------------------------
// PyHlsPublisherBuilder — builder for PyHlsPublisher
// ---------------------------------------------------------------------------

/// Builder for `HlsPublisher`. Chain setters then call `.build()`.
///
/// The setters mirror `tst_hls::HlsPublisherBuilder`. Each setter
/// returns `self` for chaining.
#[pyclass(name = "HlsPublisherBuilder", module = "tstrans.hls")]
#[derive(Default)]
pub(crate) struct PyHlsPublisherBuilder {
    /// The setters mutate the builder in place; `build` reads it, so it
    /// keeps its settings for another `build`.
    inner: HlsPublisherBuilder,
}

impl PyHlsPublisherBuilder {
    /// Apply a setter to the inner Rust builder in place.
    fn apply<F>(&mut self, f: F) -> PyResult<()>
    where
        F: FnOnce(&mut HlsPublisherBuilder),
    {
        f(&mut self.inner);
        Ok(())
    }
}

#[pymethods]
impl PyHlsPublisherBuilder {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    /// HTTP server bind address (e.g. `"127.0.0.1:0"` for an OS-assigned
    /// port). Raises `ValueError` on a malformed socket address.
    fn bind<'py>(mut slf: PyRefMut<'py, Self>, addr: &str) -> PyResult<PyRefMut<'py, Self>> {
        let parsed: SocketAddr = addr.parse().map_err(|e| {
            PyValueError::new_err(format!("invalid bind address {:?}: {e}", redact_url(addr)))
        })?;
        slf.apply(|b| {
            b.bind(parsed);
        })?;
        Ok(slf)
    }

    /// Files-only mode: write segments and the playlist, start no HTTP
    /// server. `bind`, `basic_auth`, `cors_origin` and TLS are then ignored,
    /// `local_addr()` is `None` and `finish_serving()` raises
    /// `HlsError(INVALID_CONFIG)`.
    fn no_server<'py>(mut slf: PyRefMut<'py, Self>) -> PyResult<PyRefMut<'py, Self>> {
        slf.apply(|b| {
            b.no_server();
        })?;
        Ok(slf)
    }

    /// Filesystem directory for `.ts` segments + `playlist.m3u8`. Give each
    /// publisher its own: `build()` deletes every `segment_*.ts` and the
    /// `playlist.m3u8` already in it.
    fn output_dir<'py>(mut slf: PyRefMut<'py, Self>, path: &str) -> PyResult<PyRefMut<'py, Self>> {
        let p = path.to_string();
        slf.apply(|b| {
            b.output_dir(p);
        })?;
        Ok(slf)
    }

    /// The target length of a segment, in milliseconds; the playlist
    /// advertises `ceil` of it as `#EXT-X-TARGETDURATION`. A `MuxPublisher`
    /// cuts on the first keyframe at or after it, or without one before the
    /// segment is 499 ms longer. `build()` refuses less than 500 ms.
    fn segment_duration_ms(mut slf: PyRefMut<'_, Self>, ms: u64) -> PyResult<PyRefMut<'_, Self>> {
        let d = Duration::from_millis(ms);
        slf.apply(|b| {
            b.segment_duration(d);
        })?;
        Ok(slf)
    }

    /// The wall-clock age (ms) at which a segment of a raw relay whose caller
    /// cuts by itself is cut without it, counted in `HlsStats.forced_cuts`.
    /// Not used by a mux publisher, where a value other than the default logs
    /// one warning at the first video access unit (none on a stream without
    /// video), nor before the relay's first explicit cut. Defaults to
    /// `2 × segment_duration`; must be `≥ segment_duration` at `build()`.
    ///
    /// `ms == 0` leaves the library default in place (matching the C ABI): a
    /// fresh builder is already seeded with the default, and `tst-hls`
    /// exposes no reset-to-default setter, so a `0` after a prior non-zero
    /// call does **not** clear the earlier value. Callers wanting the default
    /// simply never call this setter.
    fn max_segment_duration_ms(
        mut slf: PyRefMut<'_, Self>,
        ms: u64,
    ) -> PyResult<PyRefMut<'_, Self>> {
        if ms != 0 {
            let d = Duration::from_millis(ms);
            slf.apply(|b| {
                b.max_segment_duration(d);
            })?;
        }
        Ok(slf)
    }

    /// Rolling-window size (number of segments visible in a LIVE playlist).
    fn playlist_window(mut slf: PyRefMut<'_, Self>, n: usize) -> PyResult<PyRefMut<'_, Self>> {
        slf.apply(|b| {
            b.playlist_window(n);
        })?;
        Ok(slf)
    }

    /// Playlist mode (LIVE / EVENT / VOD).
    fn mode(mut slf: PyRefMut<'_, Self>, mode: PyHlsMode) -> PyResult<PyRefMut<'_, Self>> {
        let rust_mode: HlsMode = mode.into();
        slf.apply(|b| {
            b.mode(rust_mode);
        })?;
        Ok(slf)
    }

    /// Enable HTTP Basic auth with `(user, password)`.
    fn basic_auth<'py>(
        mut slf: PyRefMut<'py, Self>,
        user: &str,
        password: &str,
    ) -> PyResult<PyRefMut<'py, Self>> {
        let (u, p) = (user.to_string(), password.to_string());
        slf.apply(|b| {
            b.basic_auth(u, p);
        })?;
        Ok(slf)
    }

    /// Let pages of another web origin read the playlist and the segments
    /// (CORS): `*`, or one origin such as `https://ui.example` with no path
    /// and no trailing slash, written as the browser sends it. Not called,
    /// the server sends no CORS header. A browser's preflight is answered
    /// before auth; every other request still needs the credentials. Text
    /// that is no origin raises `HlsError(INVALID_CONFIG)` at `build()`,
    /// unless `no_server()` was called: it is ignored then.
    fn cors_origin<'py>(
        mut slf: PyRefMut<'py, Self>,
        origin: &str,
    ) -> PyResult<PyRefMut<'py, Self>> {
        let o = origin.to_string();
        slf.apply(|b| {
            b.cors_origin(o);
        })?;
        Ok(slf)
    }

    /// The bounds the built-in HTTP server holds every client to. A
    /// keyword left out keeps its value: what `from_url` or an earlier call
    /// set, else its default (`http_limits_in_effect()` reads them); a later
    /// `from_url` replaces them all. Times are in milliseconds. A value the server cannot run with (a zero cap
    /// or timeout, a head limit or send buffer over its most) raises
    /// `HlsError(INVALID_CONFIG)` at `build()`; a negative value, or one of
    /// `2**64` or more, raises `OverflowError` at this call. The server takes
    /// a `send_buffer` from 1 to 4095 bytes as 4096. A `write_timeout_ms` of
    /// a second or two can reset a client that is reading: one that reads
    /// slowly can take nothing for a second or more at a time, since its
    /// kernel may announce new room only in large steps. The default
    /// (30 000) is far above that. `min_send_rate` is the slowest a client
    /// may take a response, in bytes a second (default 32 768; 0 turns the
    /// rule off). A client that takes less over a write timeout is reset,
    /// while a response is sent (at the defaults on Linux one of less than about
    /// 0.9 MB is not judged then) and, where the server can count what the
    /// kernel holds, after the server has ended the connection.
    ///
    /// At `max_connections` a newcomer takes the place of an idle
    /// connection: of the client sources (an IPv4 address or an IPv6 /64)
    /// with one, the one that holds the most places gives its oldest.
    /// Failing that it takes the place of a connection whose client has
    /// taken nothing for 3 s (or half of the write timeout, when
    /// shorter): of the sources other than the newcomer's with
    /// one, the one that holds the most gives the one stalled longest.
    /// Behind one NAT or proxy every client is one source (the HLS guide,
    /// "The cap and eviction").
    #[pyo3(signature = (
        *,
        max_connections = None,
        request_timeout_ms = None,
        write_timeout_ms = None,
        min_send_rate = None,
        send_buffer = None,
        max_header_bytes = None,
        max_headers = None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn http_limits(
        mut slf: PyRefMut<'_, Self>,
        max_connections: Option<u64>,
        request_timeout_ms: Option<u64>,
        write_timeout_ms: Option<u64>,
        min_send_rate: Option<u64>,
        send_buffer: Option<u64>,
        max_header_bytes: Option<u64>,
        max_headers: Option<u64>,
    ) -> PyResult<PyRefMut<'_, Self>> {
        slf.apply(|b| {
            let mut limits = b.config().http_limits;
            if let Some(v) = max_connections {
                limits = limits.with_max_connections(v);
            }
            if let Some(v) = request_timeout_ms {
                limits = limits.with_request_timeout(Duration::from_millis(v));
            }
            if let Some(v) = write_timeout_ms {
                limits = limits.with_write_timeout(Duration::from_millis(v));
            }
            if let Some(v) = min_send_rate {
                limits = limits.with_min_send_rate(v);
            }
            if let Some(v) = send_buffer {
                limits = limits.with_send_buffer(v);
            }
            if let Some(v) = max_header_bytes {
                limits = limits.with_max_header_bytes(v);
            }
            if let Some(v) = max_headers {
                limits = limits.with_max_headers(v);
            }
            b.http_limits(limits);
        })?;
        Ok(slf)
    }

    /// The HTTP limits the builder holds now (`HttpLimits`): the defaults,
    /// with what `from_url` and `http_limits` set.
    fn http_limits_in_effect(&self) -> PyHttpLimits {
        PyHttpLimits::from(&self.inner.config().http_limits)
    }

    /// Enable HTTPS by supplying PEM cert + key file paths. Compiled in
    /// by default (tst-py `tls` feature; wheels ship it); a source build
    /// without `tls` raises `HlsError(TLS_DISABLED)` at `build()`, unless
    /// `no_server()` was called: a files-only publisher ignores the paths.
    fn enable_tls<'py>(
        mut slf: PyRefMut<'py, Self>,
        cert: &str,
        key: &str,
    ) -> PyResult<PyRefMut<'py, Self>> {
        let (c, k) = (cert.to_string(), key.to_string());
        slf.apply(|b| {
            b.enable_tls(c, k);
        })?;
        Ok(slf)
    }

    /// Seed the builder from an `hls://` / `hlss://` URL. Replaces the
    /// builder's accumulated config with the URL-derived one (subsequent
    /// setters overlay on top). Raises `HlsError(URL)` on a bad URL.
    fn from_url<'py>(mut slf: PyRefMut<'py, Self>, url: &str) -> PyResult<PyRefMut<'py, Self>> {
        let py = slf.py();
        let b = HlsPublisherBuilder::from_url(url).map_err(|e| {
            raise(
                py,
                &HLS,
                BindingError::new(BindingErrorKind::HlsUrl, redact_url(&e.to_string())),
            )
        })?;
        slf.inner = b;
        Ok(slf)
    }

    /// Build the `HlsPublisher` (binds the HTTP server immediately, unless
    /// `no_server()` was called).
    /// Raises `HlsError(BIND_FAILED)` / `HlsError(INVALID_CONFIG)` /
    /// `HlsError(TLS_DISABLED)` per the failure. The builder keeps its
    /// settings, also after a refused build: another `build()` builds
    /// another publisher with them. `build()` deletes every `segment_*.ts`
    /// and the `playlist.m3u8` in the output directory once the server has
    /// started, or at once without one, so a refused `build()` deletes
    /// nothing, but a second one that succeeds with the same directory
    /// deletes a running publisher's files.
    fn build(&mut self, py: Python<'_>) -> PyResult<PyHlsPublisher> {
        let b = &self.inner;
        let pub_ = crate::util::allow_threads_parking(py, || b.build())
            .map_err(|e| raise(py, &HLS, BindingError::from(e)))?;
        Ok(PyHlsPublisher::from_inner(pub_))
    }

    fn __repr__(&self) -> &'static str {
        "HlsPublisherBuilder(...)"
    }
}

// ---------------------------------------------------------------------------
// PyHttpLimits — the limits a builder holds, read-only
// ---------------------------------------------------------------------------

/// The bounds the built-in HTTP server holds every client to, as a builder
/// holds them (`tstrans.hls.HttpLimits`, from
/// `HlsPublisherBuilder.http_limits_in_effect()`). Read-only; the attribute
/// names are `HlsPublisherBuilder.http_limits`'s keywords, times in
/// milliseconds, sizes in bytes.
#[pyclass(name = "HttpLimits", module = "tstrans.hls", frozen)]
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PyHttpLimits {
    /// Connections served at once.
    #[pyo3(get)]
    max_connections: u64,
    /// The TLS handshake's, each request head's and the idle time's bound.
    #[pyo3(get)]
    request_timeout_ms: u64,
    /// How long a write may make no progress.
    #[pyo3(get)]
    write_timeout_ms: u64,
    /// The slowest a client may take a response, in bytes a second.
    #[pyo3(get)]
    min_send_rate: u64,
    /// Each connection's send buffer in the kernel (0: the kernel's own;
    /// the server takes 1 to 4095 as 4096).
    #[pyo3(get)]
    send_buffer: u64,
    /// The largest request head.
    #[pyo3(get)]
    max_header_bytes: u64,
    /// The most header lines in one request.
    #[pyo3(get)]
    max_headers: u64,
}

impl From<&HttpLimits> for PyHttpLimits {
    fn from(l: &HttpLimits) -> Self {
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        Self {
            max_connections: l.max_connections,
            request_timeout_ms: ms(l.request_timeout),
            write_timeout_ms: ms(l.write_timeout),
            min_send_rate: l.min_send_rate,
            send_buffer: l.send_buffer,
            max_header_bytes: l.max_header_bytes,
            max_headers: l.max_headers,
        }
    }
}

#[pymethods]
impl PyHttpLimits {
    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .cast::<PyHttpLimits>()
            .is_ok_and(|o| *o.get() == *self)
    }

    fn __repr__(&self) -> String {
        format!(
            "HttpLimits(max_connections={}, request_timeout_ms={}, write_timeout_ms={}, \
             min_send_rate={}, send_buffer={}, max_header_bytes={}, max_headers={})",
            self.max_connections,
            self.request_timeout_ms,
            self.write_timeout_ms,
            self.min_send_rate,
            self.send_buffer,
            self.max_header_bytes,
            self.max_headers
        )
    }
}

// ---------------------------------------------------------------------------
// PyHlsServerHandle — wraps tst_hls::HlsServerHandle
// ---------------------------------------------------------------------------

/// Live HTTP server serving a finished HLS playlist + its segments
/// (`tstrans.hls.HlsServerHandle`). Returned by
/// `HlsPublisher.finish_serving()`; keeps the built-in server up so clients
/// can fetch the terminal playlist and every segment file after the stream
/// has ended.
///
/// `shutdown()` (or the context-manager `__exit__`) stops serving and waits
/// up to 2 s for the `tst-hls` thread; drop cancels and detaches. `shutdown()` is idempotent — a second call (via
/// `close()`, `__exit__`, or drop after an explicit shutdown) is a no-op.
#[pyclass(name = "HlsServerHandle", module = "tstrans.hls")]
pub(crate) struct PyHlsServerHandle {
    /// `Option` so `shutdown()` can move the handle out (its Rust
    /// `shutdown(self)` consumes by value) while leaving the PyClass
    /// addressable; `Mutex` to allow the `&self` methods plus a `take()` on
    /// shutdown. Locked with the GIL held, which is sound because no
    /// method keeps the guard across `py.detach` (`shutdown` moves
    /// the handle out and drops the guard first). A refusal builds its
    /// exception only after the guard drops: the exception's `__init__` is
    /// Python and can hand the GIL to a thread waiting for this lock.
    inner: Mutex<Option<HlsServerHandle>>,
}

impl PyHlsServerHandle {
    fn from_inner(inner: HlsServerHandle) -> Self {
        Self {
            inner: Mutex::new(Some(inner)),
        }
    }
}

#[pymethods]
impl PyHlsServerHandle {
    /// Local socket address the HTTP server is bound to, as `(host, port)`.
    /// Raises `HlsError(FINISHED)` if the server has already been shut down.
    fn local_addr(&self, py: Python<'_>) -> PyResult<crate::util::PyAddr> {
        let value = self
            .inner
            .lock()
            .map_err(|_| PyRuntimeError::new_err("HlsServerHandle mutex poisoned"))?
            .as_ref()
            .map(|handle| crate::util::addr_tuple(handle.local_addr()));
        value.ok_or_else(|| {
            raise(
                py,
                &HLS,
                BindingError::new(BindingErrorKind::HlsFinished, "HlsServerHandle shut down"),
            )
        })
    }

    /// Convenience: the bound TCP port. Raises `HlsError(FINISHED)` if the
    /// server has already been shut down.
    fn local_port(&self, py: Python<'_>) -> PyResult<u16> {
        let value = self
            .inner
            .lock()
            .map_err(|_| PyRuntimeError::new_err("HlsServerHandle mutex poisoned"))?
            .as_ref()
            .map(|handle| handle.local_addr().port());
        value.ok_or_else(|| {
            raise(
                py,
                &HLS,
                BindingError::new(BindingErrorKind::HlsFinished, "HlsServerHandle shut down"),
            )
        })
    }

    /// What the HTTP server has done since it started
    /// (`HlsServerStats`). Raises `HlsError(FINISHED)` if the server has
    /// already been shut down.
    fn server_stats(&self, py: Python<'_>) -> PyResult<HlsServerStats> {
        let value = self
            .inner
            .lock()
            .map_err(|_| PyRuntimeError::new_err("HlsServerHandle mutex poisoned"))?
            .as_ref()
            .map(|handle| HlsServerStats::from(&handle.server_stats()));
        value.ok_or_else(|| {
            raise(
                py,
                &HLS,
                BindingError::new(BindingErrorKind::HlsFinished, "HlsServerHandle shut down"),
            )
        })
    }

    /// Stop serving and wait up to 2 s for the `tst-hls` thread. Idempotent:
    /// a second call is a no-op. A plain drop cancels and detaches instead.
    fn shutdown(&self, py: Python<'_>) -> PyResult<()> {
        let handle = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| PyRuntimeError::new_err("HlsServerHandle mutex poisoned"))?;
            guard.take()
        };
        if let Some(handle) = handle {
            crate::util::allow_threads_parking(py, || handle.shutdown());
        }
        Ok(())
    }

    /// Alias for `shutdown()` (idempotent). Useful in `with`-style cleanup.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        self.shutdown(py)
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_value=None, _traceback=None))]
    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: Option<Py<PyAny>>,
        _exc_value: Option<Py<PyAny>>,
        _traceback: Option<Py<PyAny>>,
    ) -> PyResult<bool> {
        self.shutdown(py)?;
        // Return false so any in-context exception propagates.
        Ok(false)
    }

    fn __repr__(&self) -> String {
        let live = self.inner.lock().map(|g| g.is_some()).unwrap_or(false);
        if live {
            "HlsServerHandle(serving)".to_string()
        } else {
            "HlsServerHandle(shutdown)".to_string()
        }
    }
}
