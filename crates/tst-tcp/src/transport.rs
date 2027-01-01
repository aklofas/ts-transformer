//! [`TcpTransport`] — TCP transport implementing both Transport + RecvTransport.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tst_core::cancel::FlagCancel;
use tst_core::net::{RecvAction, SendClass, classify_recv_error, classify_send_error};
use tst_core::transport::{
    BrokenCause, EndReason, EndReasonHandle, RecvTransport, SocketStats, Transport,
    TransportCancel, TransportError,
};

use crate::config::TcpConfig;
use crate::error::TcpError;
use crate::poll_stream::PollStream;
use crate::recv_knobs::apply_knobs;
use crate::stats::TcpStats;
use crate::url::TcpUrl;

/// Inner stream — Plain for `tcp://`, Tls for `tcps://`.
///
/// The TLS variant is boxed because `rustls::ClientConnection` /
/// `ServerConnection` carry several KB of session state; without the Box,
/// every `TcpTransport` would pay the TLS-sized footprint regardless of which
/// variant is active (clippy `large_enum_variant`).
pub(crate) enum InnerStream {
    Plain(PollStream),
    #[cfg(feature = "tls")]
    Tls(Box<crate::tls::TlsStream>),
    /// The socket is gone: [`Transport::abandon`] reset it. Liveness is
    /// down before the stream is replaced and every entry checks it, so no
    /// read or write reaches this.
    Closed,
}

impl InnerStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            #[cfg(feature = "tls")]
            Self::Tls(s) => s.read(buf),
            Self::Closed => Err(std::io::ErrorKind::NotConnected.into()),
        }
    }
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            #[cfg(feature = "tls")]
            Self::Tls(s) => s.write(buf),
            Self::Closed => Err(std::io::ErrorKind::NotConnected.into()),
        }
    }
    fn shutdown(&mut self) {
        match self {
            Self::Plain(s) => {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
            #[cfg(feature = "tls")]
            Self::Tls(s) => {
                // Send close_notify and shut the socket here rather than
                // leaving it to Drop: a caller that closes but retains the
                // transport would otherwise keep the peer parked on a read.
                s.shutdown();
            }
            Self::Closed => {}
        }
    }
    fn socket(&self) -> Option<&TcpStream> {
        match self {
            Self::Plain(s) => Some(s.get_ref()),
            #[cfg(feature = "tls")]
            Self::Tls(s) => Some(s.socket()),
            Self::Closed => None,
        }
    }
}

/// Cheap cloneable handle that unblocks a parked [`TcpTransport::recv_bytes`]
/// (or a [`crate::listener::TcpListener::accept_blocking`]) from another thread.
///
/// Obtained via [`TcpTransport::cancel_handle`] or
/// [`crate::listener::TcpListener::cancel_handle`]. Cancelling does **not**
/// shut down the underlying socket — [`tst_core::transport::Transport::close`]
/// still does (a listener's socket stays bound until the `TcpListener` is
/// dropped). Cancellation is cooperative:
///
/// - a parked `recv_bytes` observes the flag at its next poll boundary
///   (~100 ms) and returns
///   [`tst_core::transport::TransportError::ExplicitClose`];
/// - calls started after `cancel()` return `ExplicitClose` on their entry
///   check;
/// - a read or write that FAILS while the cancel is latched (peer EOF, a
///   reset, a zero-length write) returns `ExplicitClose` instead of
///   `Broken`, and is not counted as an error;
/// - a call already past its entry check may still complete its current I/O
///   first (a recv that receives data in that window returns it; a send that
///   has not yet committed any byte finishes its write attempt, ≤~100 ms over
///   `tcp://`) — the *next* call then returns `ExplicitClose`;
/// - a send that has already committed a partial prefix keeps writing the
///   remainder and observes the flag after each write that leaves some of
///   it, so within about one ~100 ms write-timeout tick over `tcp://`. Over
///   `tcps://` TLS first tries to write the records it holds: with a peer that
///   does nothing that takes about two ticks (the write, then a read; one on
///   Windows), and longer while the peer takes a little in every tick. The
///   send returns `ExplicitClose` (the prefix stays on the wire; the transport
///   is dead);
/// - an accepted `tcps://` transport's first send drives the lazy TLS server
///   handshake one socket step at a time and re-reads the flag between
///   steps, so a cancel during a peer's slow handshake returns
///   `ExplicitClose` within ~100 ms; a tick with no bytes from the peer is a
///   zero-progress `Backpressure`;
/// - a parked `accept_blocking` observes the flag at its next ~5 ms poll
///   (`ACCEPT_POLL_INTERVAL`, shorter than the ~100 ms above — see that
///   constant's doc for why) and returns [`crate::error::TcpError::Closed`]
///   (a listener is not a `Transport` — the `TcpError` layer carries no
///   cancel variant); later accepts return it at their entry check.
///
/// The transport's own [`tst_core::transport::Transport::close`] drops
/// `alive` WITHOUT latching the cancel, so a post-close operation reports
/// `Closed` and a post-cancel one `ExplicitClose`.
///
/// A cancel never touches the socket. A pipeline shell (`Sender`,
/// `RawSender`, `MuxSender`) whose caller fired its cancel before the
/// shell's first end ends with [`tst_core::transport::Transport::abandon`]
/// instead of `close`: the connection is reset when bytes written to it
/// have not left the machine, and closed in order otherwise (see
/// `TcpTransport`'s `abandon`). A cancel the library fires itself to wake a
/// parked call, as `MuxSender::close` does, is a
/// [`TransportCancel::wake`]: the shell ends with the ordinary close, and so
/// does every later end of that shell, on any thread: its first end
/// decides.
///
/// The caller's cancel ([`Self::cancel`], or [`TransportCancel::cancel`])
/// also ends an ordinary close's wait for its peer, whenever it fired, and
/// makes [`Transport::finish`] report a loss as the cancel. A
/// [`TransportCancel::wake`] latches and interrupts as the cancel does, but
/// does neither.
///
/// `TcpCancelHandle` is `Clone + Send + Sync`; multiple holders can race
/// `cancel()` safely (the flag is an `Arc<AtomicBool>`, idempotent).
#[derive(Clone, Debug)]
pub struct TcpCancelHandle {
    alive: Arc<AtomicBool>,
    /// The cancel latch proper, SEPARATE from `alive`.
    ///
    /// `alive` is a liveness flag: the transport drops it on a clean peer
    /// EOF and on a broken read as well as on a cancel, so `!alive` cannot
    /// answer "did the caller cancel?". The bindings relabel a
    /// caller-initiated end from exactly that answer (`Owned::is_cancelled`
    /// ORs the transport's latch in), so reading `!alive` would turn every
    /// clean TCP peer EOF into `TST_E_CLOSED` instead of
    /// `TST_E_END_OF_STREAM`. Shared through the same `Arc` chain as
    /// `alive` so a handle minted after the cancel still reads `true`.
    cancel: FlagCancel,
    /// How many times the caller's cancel has fired (`cancel`, not
    /// `wake`). An ordinary close waits for its peer until it is non-zero;
    /// the latch cannot tell, because `MuxSender::close` and every
    /// binding's close wake the transport just before they close it, to
    /// end a parked send.
    fires: Arc<AtomicUsize>,
}

impl TcpCancelHandle {
    /// Build a handle over the shared liveness + cancel flags and fire
    /// count — used by [`TcpTransport::cancel_handle`] and
    /// [`crate::listener::TcpListener::cancel_handle`].
    pub(crate) fn from_flags(
        alive: Arc<AtomicBool>,
        cancel: FlagCancel,
        fires: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            alive,
            cancel,
            fires,
        }
    }
}

impl TcpCancelHandle {
    /// Signal any parked `recv_bytes` (or subsequent `send_bytes`/`recv_bytes`)
    /// to return [`tst_core::transport::TransportError::ExplicitClose`] at its
    /// next ~100 ms poll boundary; a parked `accept_blocking` returns
    /// [`crate::error::TcpError::Closed`]. Idempotent — repeated calls are a
    /// no-op.
    pub fn cancel(&self) {
        // Latch the cancel BEFORE dropping liveness: the woken thread's next
        // act is to ask `is_cancelled()` whether the failure it just saw was
        // caller-initiated, and it must not read `false` there.
        self.cancel.cancel();
        self.fires.fetch_add(1, Ordering::AcqRel);
        self.alive.store(false, Ordering::Release);
    }

    /// `true` if [`Self::cancel`] has been called on any clone of this handle
    /// (or on any handle minted from the same transport/listener).
    ///
    /// A peer EOF or a wire failure does NOT set this — those drop the
    /// transport's liveness flag only, which [`crate::TcpTransport`]'s
    /// `is_alive()` reports. Neither does the transport's own `close()`:
    /// a post-close operation reads `Closed`, a post-cancel one
    /// `ExplicitClose`.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

impl TransportCancel for TcpCancelHandle {
    fn cancel(&self) {
        TcpCancelHandle::cancel(self)
    }
    fn is_cancelled(&self) -> bool {
        TcpCancelHandle::is_cancelled(self)
    }
    /// The library's wake: latches and drops liveness as
    /// [`TcpCancelHandle::cancel`] does, so a parked call returns
    /// `ExplicitClose` at its next poll, but it is not counted as the
    /// caller's cancel: an ordinary close still waits for its peer, and
    /// [`Transport::finish`] still reports a loss as `Broken`.
    fn wake(&self) {
        self.cancel.cancel();
        self.alive.store(false, Ordering::Release);
    }
}

/// TCP transport. Implements both Transport (sender) and RecvTransport (receiver).
///
/// Build via [`TcpTransport::connect`] (caller) or via
/// [`crate::listener::TcpListener::accept_blocking`] (server-side).
pub struct TcpTransport {
    pub(crate) inner: InnerStream,
    pub(crate) pkt_size: usize,
    pub(crate) peer: SocketAddr,
    pub(crate) stats: TcpStats,
    pub(crate) alive: Arc<AtomicBool>,
    /// Set only by [`TcpCancelHandle::cancel`] — see that field's doc for
    /// why it is not `!alive`.
    pub(crate) cancel: FlagCancel,
    /// How many times the caller's [`TcpCancelHandle::cancel`] has fired
    /// (see that field's doc).
    fires: Arc<AtomicUsize>,
    /// Why the receive side ended, shared with every handle from
    /// [`RecvTransport::end_reason_handle`]; written first-writer-wins
    /// through [`record_tcp_end`]. A send-only user never reads it.
    end_reason: EndReasonHandle,
    /// Whether the last send that reached the socket met a full send buffer
    /// (a write timed out or took a short count). [`Transport::abandon`]
    /// reads it where the kernel gives no count of unsent bytes, and so
    /// does the ordinary close, beside the TLS records it still holds.
    stalled: bool,
    /// An end ran (`close` from either trait, `finish`, or `abandon`): the
    /// first end wins, so an end after it does nothing.
    ended: bool,
    /// A send handed bytes to the connection (to the kernel, or over
    /// `tcps://` to rustls): only then does an ordinary close wait for the
    /// peer.
    wrote: bool,
}

/// The reasons a TCP receive stream can end with: a cancel or close, the
/// peer's orderly close (EOF), or a hard read failure. Every recording
/// site goes through [`record_tcp_end`].
fn tcp_receiver_can_end_with(r: &EndReason) -> bool {
    matches!(
        r,
        EndReason::Cancelled | EndReason::CleanTeardown | EndReason::TransportFailed { .. }
    )
}

/// Record why a TCP receive stream ended (first writer wins).
fn record_tcp_end(h: &EndReasonHandle, r: EndReason) {
    debug_assert!(
        tcp_receiver_can_end_with(&r),
        "a TCP receiver cannot end with {r:?}"
    );
    h.record(r);
}

/// Connect to the `given` addresses, else to those `host:port` (IP literal
/// or DNS name) resolves to, with `timeout` applied per address, returning
/// the stream + the address that accepted. Hostnames resolve here, never at
/// URL-parse time.
pub(crate) fn connect_stream(
    host: &str,
    port: u16,
    given: Option<Vec<SocketAddr>>,
    timeout: std::time::Duration,
) -> std::io::Result<(TcpStream, SocketAddr)> {
    use std::net::ToSocketAddrs;
    let addrs = match given {
        Some(addrs) => addrs,
        None => (host, port).to_socket_addrs()?.collect(),
    };
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => return Ok((s, addr)),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("no addresses resolved for {host}:{port}"),
        )
    }))
}

/// The one connect-error mapping for `tcp://` and `tcps://`: a connect
/// that ran out `connect_timeout` is `ConnectTimeout`
/// (`TCP_CONNECT_TIMEOUT`, -32); anything else from the socket is `Io`.
pub(crate) fn map_connect_err(e: std::io::Error, cfg: &TcpConfig) -> TcpError {
    if e.kind() == std::io::ErrorKind::TimedOut {
        TcpError::ConnectTimeout {
            seconds: cfg.connect_timeout_or_default().as_secs(),
        }
    } else {
        TcpError::Io(e)
    }
}

impl TcpTransport {
    /// Build a caller-side `TcpTransport` from a URL (TLS automatically
    /// applied for `tcps://`).
    pub fn connect(url: &str) -> Result<Self, TcpError> {
        crate::url::check_tls_built(url)?;
        let url = TcpUrl::parse(url)?;
        if url.listen {
            return Err(TcpError::InvalidConfig(
                "URL has ?listen=1 — use TcpListener::bind".into(),
            ));
        }
        Self::connect_with_config(&url, &url.config)
    }

    /// Build a caller-side `TcpTransport` from an already-parsed URL + config.
    pub fn connect_with_config(url: &TcpUrl, cfg: &TcpConfig) -> Result<Self, TcpError> {
        cfg.check_values()?;
        if url.tls {
            #[cfg(feature = "tls")]
            {
                return crate::tls::connect_tls(url, cfg);
            }
            #[cfg(not(feature = "tls"))]
            {
                return Err(TcpError::TlsDisabled);
            }
        }

        let given = cfg.given_addrs(url.port)?;
        let (socket, peer) =
            connect_stream(&url.host, url.port, given, cfg.connect_timeout_or_default())
                .map_err(|e| map_connect_err(e, cfg))?;
        apply_knobs(&socket, cfg).map_err(TcpError::Io)?;

        Ok(Self {
            inner: InnerStream::Plain(PollStream::new(socket).map_err(TcpError::Io)?),
            pkt_size: cfg.pkt_size_or_default(),
            peer,
            stats: TcpStats::default(),
            alive: Arc::new(AtomicBool::new(true)),
            cancel: FlagCancel::new(),
            fires: Arc::default(),
            end_reason: EndReasonHandle::default(),
            stalled: false,
            ended: false,
            wrote: false,
        })
    }

    /// Build from an accepted plain socket (called by TcpListener::accept_blocking).
    pub(crate) fn from_accepted_plain(
        socket: TcpStream,
        peer: SocketAddr,
        cfg: &TcpConfig,
    ) -> Result<Self, TcpError> {
        apply_knobs(&socket, cfg).map_err(TcpError::Io)?;
        Ok(Self {
            inner: InnerStream::Plain(PollStream::new(socket).map_err(TcpError::Io)?),
            pkt_size: cfg.pkt_size_or_default(),
            peer,
            stats: TcpStats::default(),
            alive: Arc::new(AtomicBool::new(true)),
            cancel: FlagCancel::new(),
            fires: Arc::default(),
            end_reason: EndReasonHandle::default(),
            stalled: false,
            ended: false,
            wrote: false,
        })
    }

    /// Build from a TLS-wrapped stream (called by tls::connect_tls / tls::accept_tls).
    #[cfg(feature = "tls")]
    pub(crate) fn from_tls(tls: crate::tls::TlsStream, peer: SocketAddr, cfg: &TcpConfig) -> Self {
        Self {
            inner: InnerStream::Tls(Box::new(tls)),
            pkt_size: cfg.pkt_size_or_default(),
            peer,
            stats: TcpStats::default(),
            alive: Arc::new(AtomicBool::new(true)),
            cancel: FlagCancel::new(),
            fires: Arc::default(),
            end_reason: EndReasonHandle::default(),
            stalled: false,
            ended: false,
            wrote: false,
        }
    }

    /// Peer address.
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// Snapshot stats.
    pub fn stats(&self) -> TcpStats {
        self.stats
    }

    /// Return a cloneable handle that can cancel a `recv_bytes` parked in
    /// another thread. See [`TcpCancelHandle`] for the full contract.
    pub fn cancel_handle(&self) -> TcpCancelHandle {
        TcpCancelHandle::from_flags(
            self.alive.clone(),
            self.cancel.clone(),
            Arc::clone(&self.fires),
        )
    }

    /// What a dead transport reports: the cancel if one fired, else the
    /// plain close (own `close()`, or latched dead by a terminal error —
    /// those callers return `Broken` directly and never reach this).
    fn dead_error(&self) -> TransportError {
        dead_kind(&self.cancel)
    }
}

/// What `is_alive()` reports, and what a call checks before it starts: live,
/// and no cancel latched.
///
/// A canceller latches the cancel before it drops liveness, and a call that
/// fails while the latch is set already reports `ExplicitClose`. The latch on
/// its own therefore reads as dead, or a caller that asks right after that
/// call would be told the transport still lives; and a call that starts
/// while it is set is refused, so a transport that reads dead takes no more
/// I/O. Liveness is read first, as in `write_loop`.
fn reports_alive(alive: &AtomicBool, cancel: &FlagCancel) -> bool {
    alive.load(Ordering::Acquire) && !cancel.is_cancelled()
}

/// Drive a manual write loop so partial progress is observable.
///
/// `Write::write_all` hides how many bytes it consumed before failing, so it
/// cannot distinguish a zero-progress `WouldBlock` (the slice is intact — safe
/// to retry per the [`Transport`] contract) from a partial-prefix-then-
/// `WouldBlock` (the prefix is already on the wire, so the *caller* must not
/// retry the slice — but the stream itself is intact: the kernel accepted the
/// prefix in order, and the `WouldBlock` (`TimedOut` on Windows —
/// [`classify_send_error`]) is only the 100 ms send deadline ticking over:
/// `apply_knobs`' `SO_SNDTIMEO`, or on Windows the `WSAPoll` wait of
/// `PollStream`, so that a Windows write that runs it out has taken nothing
/// too). In that second case the loop keeps writing
/// `&msg[written..]`, re-checking `alive` at every tick so a cancel or close
/// from another thread bounds the wait — the same poll shape `recv_bytes`
/// uses. Tearing the connection down here instead would desync the peer's
/// 188-byte TS framing: the managed reconnect starts a fresh connection
/// mid-message.
///
/// Returns `Ok(())` on a full write. On error the `bool` is `true` when the
/// transport must be marked dead (`Ok(0)` or a hard error, with the transport
/// still live and no cancel latched) and `false` for a clean zero-progress
/// `Backpressure` the caller may retry, or an `ExplicitClose` (cancel) /
/// `Closed` (close) after a mid-message wake (the canceller already dropped
/// the flag).
fn write_loop<W: FnMut(&[u8]) -> std::io::Result<usize>>(
    msg: &[u8],
    alive: &AtomicBool,
    cancel: &FlagCancel,
    mut write: W,
) -> Result<(), (TransportError, bool)> {
    let mut written = 0usize;
    while written < msg.len() {
        match write(&msg[written..]) {
            // The cancel preference below covers this arm too: a peer that
            // closes as the cancel lands reports the cancel, not `Broken`.
            Ok(0) if !alive.load(Ordering::Acquire) || cancel.is_cancelled() => {
                return Err((dead_kind(cancel), false));
            }
            Ok(0) => {
                // Peer closed mid-message: stream is now desynced — undefined state.
                return Err((
                    TransportError::Broken {
                        msg: "write returned 0 (peer closed mid-message)".to_string(),
                        errno_code: None,
                        cause: BrokenCause::Unspecified,
                    },
                    true,
                ));
            }
            Ok(n) => {
                written += n;
                // A short write may have waited a tick: a cancel or close
                // that landed meanwhile ends the send before the remainder,
                // read as in the error arm below. A whole write succeeds.
                if written < msg.len() && (!alive.load(Ordering::Acquire) || cancel.is_cancelled())
                {
                    return Err((dead_kind(cancel), false));
                }
            }
            // A cancel or close that landed while the write was parked wins
            // over whatever the interrupted syscall reported, at any progress.
            // Liveness is read BEFORE the latch because the canceller stores
            // them in the opposite order (latch, then liveness): a dead flag
            // seen here guarantees a cancel's latch is visible, while reading
            // the latch first lets a cancel land between the two loads and
            // pass for a plain close. The latch is also consulted on its own
            // so a cancel caught between its two stores (latched, still
            // live) wins too.
            Err(_) if !alive.load(Ordering::Acquire) || cancel.is_cancelled() => {
                return Err((dead_kind(cancel), false));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => { /* EINTR: retry */ }
            Err(e) if classify_send_error(&e) == SendClass::Transient => {
                if written == 0 {
                    // Nothing was consumed — the slice is intact and safe to
                    // retry per the Transport contract.
                    return Err((
                        TransportError::Backpressure {
                            msg: format!("write deadline expired: {e}"),
                            errno_code: e.raw_os_error(),
                        },
                        false,
                    ));
                }
                // A partial prefix is on the wire in order; the deadline
                // ticked over. Keep writing the remainder (the write timeout
                // is the poll cadence for the cancel/close checks above).
            }
            Err(e) => {
                return Err((
                    TransportError::Broken {
                        msg: format!("write error: {e}"),
                        errno_code: e.raw_os_error(),
                        cause: BrokenCause::Unspecified,
                    },
                    true,
                ));
            }
        }
    }
    Ok(())
}

/// Wrap the writer [`write_loop`] drives so `stalled` records whether one of
/// its writes met a full send buffer: the send deadline ticked over
/// (`WouldBlock`, or `TimedOut` on Windows) or the kernel took a short
/// count. It sees every write, whichever arm of the loop then ends the send.
fn noting_stalls<'a>(
    stalled: &'a mut bool,
    mut write: impl FnMut(&[u8]) -> std::io::Result<usize> + 'a,
) -> impl FnMut(&[u8]) -> std::io::Result<usize> + 'a {
    move |b| {
        let r = write(b);
        match &r {
            Ok(n) if *n < b.len() => *stalled = true,
            Err(e)
                if e.kind() != std::io::ErrorKind::Interrupted
                    && classify_send_error(e) == SendClass::Transient =>
            {
                *stalled = true;
            }
            _ => {}
        }
        r
    }
}

/// What a transport that is no longer live reports: the cancel if one
/// latched, else the plain close.
fn dead_kind(cancel: &FlagCancel) -> TransportError {
    if cancel.is_cancelled() {
        TransportError::ExplicitClose
    } else {
        TransportError::Closed
    }
}

/// The read loop behind `recv_bytes`, shaped like [`write_loop`]. On error
/// the `bool` is `true` when the transport must be marked dead (peer EOF or
/// a hard read error) and `false` for a cancel or close.
///
/// A read that fails while the cancel is latched reports the cancel, with the
/// same read order as `write_loop` (liveness, then the latch), and so does a
/// read that has not started yet. A read that succeeds returns its data
/// without consulting the latch.
fn read_loop<R: FnMut(&mut [u8]) -> std::io::Result<usize>>(
    buf: &mut [u8],
    alive: &AtomicBool,
    cancel: &FlagCancel,
    mut read: R,
) -> Result<usize, (TransportError, bool)> {
    loop {
        if !reports_alive(alive, cancel) {
            return Err((dead_kind(cancel), false));
        }
        match read(buf) {
            Ok(0) | Err(_) if !alive.load(Ordering::Acquire) || cancel.is_cancelled() => {
                return Err((dead_kind(cancel), false));
            }
            Ok(0) => {
                // Peer EOF is terminal: nothing more will ever arrive on
                // this stream.
                return Err((
                    TransportError::Broken {
                        msg: "peer closed connection".into(),
                        errno_code: None,
                        cause: BrokenCause::CleanEof,
                    },
                    true,
                ));
            }
            Ok(n) => return Ok(n),
            Err(e) if classify_recv_error(e.kind()) == RecvAction::Retry => continue,
            Err(e) => {
                // Fatal read (anything `classify_recv_error` does not send
                // back through the retry arm above).
                return Err((
                    TransportError::Broken {
                        msg: format!("read error: {e}"),
                        errno_code: e.raw_os_error(),
                        cause: BrokenCause::Unspecified,
                    },
                    true,
                ));
            }
        }
    }
}

/// Record why a receive ended from the result of `recv_bytes`.
fn record_recv_end(h: &EndReasonHandle, r: &Result<usize, TransportError>) {
    match r {
        Err(TransportError::ExplicitClose) => record_tcp_end(h, EndReason::Cancelled),
        Err(TransportError::Broken {
            cause: BrokenCause::CleanEof,
            ..
        }) => record_tcp_end(h, EndReason::CleanTeardown),
        Err(TransportError::Broken { msg, .. }) => {
            record_tcp_end(h, EndReason::TransportFailed { msg: msg.clone() });
        }
        _ => {}
    }
}

impl Transport for TcpTransport {
    fn send_bytes(&mut self, msg: &[u8]) -> Result<(), TransportError> {
        if !reports_alive(&self.alive, &self.cancel) {
            return Err(self.dead_error());
        }
        if msg.len() > self.pkt_size {
            self.stats.send_errors = self.stats.send_errors.saturating_add(1);
            return Err(TransportError::TooLarge {
                len: msg.len(),
                max: self.pkt_size,
            });
        }
        #[cfg(feature = "tls")]
        self.drive_tls_handshake()?;
        let mut stalled = false;
        let mut wrote = false;
        let inner = &mut self.inner;
        let r = write_loop(
            msg,
            &self.alive,
            &self.cancel,
            noting_stalls(&mut stalled, |b| {
                let r = inner.write(b);
                wrote |= matches!(r, Ok(n) if n > 0);
                r
            }),
        );
        // An empty message makes no write, and says nothing of the buffer.
        if !msg.is_empty() {
            self.stalled = stalled;
        }
        self.wrote |= wrote;
        match r {
            Ok(()) => {
                self.stats.send_calls = self.stats.send_calls.saturating_add(1);
                self.stats.bytes_sent = self.stats.bytes_sent.saturating_add(msg.len() as u64);
                Ok(())
            }
            Err((err, mark_dead)) => {
                if mark_dead {
                    self.alive.store(false, Ordering::Release);
                    self.stats.send_errors = self.stats.send_errors.saturating_add(1);
                }
                Err(err)
            }
        }
    }

    fn max_payload(&self) -> usize {
        self.pkt_size
    }

    fn is_alive(&self) -> bool {
        reports_alive(&self.alive, &self.cancel)
    }

    /// An ordinary close: over `tcps://` it writes the TLS records rustls
    /// still holds and the `close_notify` while the send buffer takes them,
    /// until the kernel has taken none of them for its bound (twice the
    /// connection's smoothed round trip, at least 250 ms and at most 5 s;
    /// always 250 ms on Android and wherever else the system gives no
    /// round trip, so a sender on a long path gives up sooner there)
    /// or 5 s after the close began, discarding what the peer sends
    /// meanwhile as it arrives (past 16 MiB, counted as described below, once
    /// every 10 ms). It then shuts down the write side and reads on,
    /// discarding what the peer sends, until the peer's end of file, at most
    /// 16 MiB, counted as described below, the caller's cancel
    /// (fired before the close or during it, seen within about one tick), or
    /// the bound (counted over `tcps://` from the last bytes the kernel took,
    /// never past those 5 s). A healthy receiver ends it at once on a local
    /// network and after about one round trip on a remote one. A receiver that still
    /// reads holds a `tcps://` close while its kernel takes the records, up
    /// to 5 s; a stalled or silent receiver holds it for the bound, and the
    /// kernel then keeps sending what it still holds. After the caller's
    /// cancel the close reads what has already arrived and does not wait;
    /// over `tcps://` it writes only what the send buffer takes at once. At
    /// the bound too it reads what has already arrived (at most 1 MiB,
    /// without a wait) before it ends.
    ///
    /// What is lost: TLS records the send buffer still had no room for when
    /// the close gave up (a receiver that took none of them for the bound,
    /// or had not taken them all 5 s in), and everything the kernel had not
    /// sent when the receiver sends data after the close (it is answered
    /// with a reset). [`Transport::finish`] reports the first, and a reset
    /// seen during the close; this close logs them as a warning. A close
    /// that finds the caller's cancel already fired is
    /// [`Transport::abandon`]'s case (the shells call it).
    ///
    /// A connection no send has written to closes at once: over `tcps://`
    /// it reads what has already arrived (at most 32 socket reads), writes
    /// the `close_notify` once, and shuts the socket down in both
    /// directions.
    ///
    /// The 16 MiB of either stage are a weighted count: a read of the
    /// read-on counts as at least 1 KiB and a reading pass of the write-out
    /// as at least 4 KiB, which is where the 16 384 reads and the 4 096
    /// passes come from. A peer that sends small pieces reaches the limit
    /// with far fewer bytes.
    fn close(&mut self) {
        if let Some(lost) = self.end_in_order() {
            tracing::warn!(peer = %self.peer, "{lost}");
        }
    }

    /// The ordinary close ([`Transport::close`]), reporting what it could not
    /// deliver: `Broken` (cause `Unspecified`) naming the TLS bytes it
    /// dropped at its bound, or the bytes the sender's kernel had not yet
    /// sent when the peer reset the connection or kept sending past the
    /// close's limit (16 MiB, where a read counts as at least 1 KiB).
    /// `Ok(())` otherwise, and after
    /// any earlier end. It never resets the connection itself.
    ///
    /// A receiver that writes megabytes in pieces of a few hundred bytes
    /// before it reads can lose the end of the stream, which is reported:
    /// over `tcp://` past 16 384 reads (single TS packets: 3 MB), over
    /// `tcps://` from about 1 MiB, because past 4 096 reading passes the
    /// close reads only once every 10 ms and the receiver's writes can
    /// outlast the bound.
    ///
    /// `Ok(())` can leave bytes unsent in the kernel when the read-on ran
    /// out its bound: the kernel goes on sending them, and a receiver that
    /// sends data after the close loses them to a reset nobody reports.
    ///
    /// For TLS records the number is the bytes of those records. For the
    /// rest, on Linux and Android, it is the kernel's count of bytes it had
    /// not sent. Bytes the receiver had acknowledged but not read are lost
    /// to its reset too; they are not counted, and a reset that loses only
    /// those is not reported. macOS and Windows give no count: there a reset
    /// during the close, or a peer that kept sending past that limit, is
    /// reported, without a number, whenever the last send met a full send
    /// buffer or, over `tcps://`, the close began with TLS records still to
    /// write, also when the receiver had read everything.
    ///
    /// When the caller's cancel has fired ([`TcpCancelHandle::cancel`], not
    /// only a [`TransportCancel::wake`]), the close does not wait for its
    /// peer and the report of a loss is `ExplicitClose`, as for every call
    /// that fails after a cancel. It then reports only what it already
    /// knows, a reset it meets as it reads what has arrived included: its
    /// `Ok(())` does not say the receiver took everything.
    fn finish(&mut self) -> Result<(), TransportError> {
        let Some(lost) = self.end_in_order() else {
            return Ok(());
        };
        if self.cancelled_by_caller() {
            tracing::warn!(peer = %self.peer, "{lost}");
            return Err(TransportError::ExplicitClose);
        }
        Err(TransportError::Broken {
            msg: lost.to_string(),
            errno_code: lost.errno_code,
            cause: BrokenCause::Unspecified,
        })
    }

    /// Reset the connection when bytes written to it have not left the
    /// machine; otherwise shut it down in order, without the write-out and
    /// the read-on of [`Transport::close`]. It never waits for the peer. The
    /// one wait it can meet is for room for the `close_notify` of a `tcps://`
    /// connection it ends in order: one tick, about 100 ms.
    ///
    /// Bytes are left when the kernel holds bytes it has not sent (Linux and
    /// Android, where that count alone decides); on macOS and Windows, which
    /// give no such count, when the last send met a full send buffer; and on
    /// every system when a `tcps://` connection holds TLS records not yet
    /// written to the socket. A reset sends no TLS `close_notify` and discards
    /// what the kernel holds, so the peer reads an error, not an end of stream.
    ///
    /// The pipeline shells call this at their end after the caller's cancel.
    /// Even a healthy connection holds unsent bytes for about one round trip
    /// after its last send, so a caller who cancels a sender on a slow path
    /// will usually lose what the kernel had not yet sent.
    ///
    /// After any end (`close` from either trait, or an earlier `abandon`)
    /// this does nothing. Like `close`, it latches no cancel: a later send
    /// reports `Closed`.
    fn abandon(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        self.alive.store(false, Ordering::Release);
        if !self.holds_unsent() {
            self.inner.shutdown();
            return;
        }
        let Some(socket) = self.inner.socket() else {
            return;
        };
        if let Err(e) = socket2::SockRef::from(socket).set_linger(Some(std::time::Duration::ZERO)) {
            tracing::debug!(error = %e, "abandon: a zero linger was refused; closing in order");
            self.inner.shutdown();
            return;
        }
        // Dropping the stream with a zero linger resets the connection.
        drop(std::mem::replace(&mut self.inner, InnerStream::Closed));
    }

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        Some(Arc::new(self.cancel_handle()))
    }

    fn socket_stats(&self) -> Option<SocketStats> {
        Some(self.stats.to_socket_stats())
    }
}

impl TcpTransport {
    /// The body of the ordinary close: what it knows it could not deliver.
    /// The caller's cancel ends its wait whenever it fired (the fire
    /// count); a [`TransportCancel::wake`] does not.
    fn end_in_order(&mut self) -> Option<crate::close::Undelivered> {
        if self.ended {
            return None;
        }
        self.ended = true;
        self.alive.store(false, Ordering::Release);
        if !self.wrote {
            self.inner.shutdown();
            return None;
        }
        let fires = Arc::clone(&self.fires);
        let stop = move || fires.load(Ordering::Acquire) > 0;
        let bound =
            crate::close::close_bound(self.inner.socket().and_then(crate::close::smoothed_rtt));
        // TLS records still held are a last send that met a full send
        // buffer: rustls took it whole, so no write came back short. Read
        // before the write-out, which writes them.
        #[cfg(feature = "tls")]
        let stalled =
            self.stalled || matches!(&self.inner, InnerStream::Tls(tls) if tls.holds_unwritten());
        #[cfg(not(feature = "tls"))]
        let stalled = self.stalled;
        crate::close::close_in_order(&mut self.inner, bound, &stop, stalled)
    }

    /// Whether the caller's cancel has fired (not only a
    /// [`TransportCancel::wake`]).
    fn cancelled_by_caller(&self) -> bool {
        self.fires.load(Ordering::Acquire) > 0
    }

    /// Whether bytes written to this connection have not left the machine,
    /// as [`Transport::abandon`] reads it.
    fn holds_unsent(&self) -> bool {
        #[cfg(feature = "tls")]
        if let InnerStream::Tls(tls) = &self.inner
            && tls.holds_unwritten()
        {
            return true;
        }
        let Some(socket) = self.inner.socket() else {
            return false;
        };
        #[cfg(unix)]
        let count = tst_core::net::unsent_bytes(std::os::fd::AsFd::as_fd(socket));
        #[cfg(windows)]
        let count = tst_core::net::unsent_bytes(std::os::windows::io::AsSocket::as_socket(socket));
        match count {
            Some(n) => n > 0,
            None => self.stalled,
        }
    }
}

impl TcpTransport {
    /// Finish a pending TLS handshake before the first application write,
    /// one socket step at a time with the cancel and liveness flags read
    /// between steps. `Ok` at once when the handshake is done (every
    /// connected caller, and an accepted stream after its first I/O).
    #[cfg(feature = "tls")]
    fn drive_tls_handshake(&mut self) -> Result<(), TransportError> {
        use crate::tls::{HandshakeStep, is_poll_timeout};
        loop {
            let InnerStream::Tls(tls) = &mut self.inner else {
                return Ok(());
            };
            if !self.alive.load(Ordering::Acquire) || self.cancel.is_cancelled() {
                return Err(self.dead_error());
            }
            match tls.handshake_step() {
                Ok(HandshakeStep::Done) => return Ok(()),
                Ok(HandshakeStep::Progress) => continue,
                // A cancel or close that landed while the step was parked
                // wins over whatever the interrupted syscall reported, as in
                // `write_loop`: liveness first, then the latch on its own.
                Err(_) if !self.alive.load(Ordering::Acquire) || self.cancel.is_cancelled() => {
                    return Err(self.dead_error());
                }
                Err(e) if is_poll_timeout(&e) => {
                    // Zero progress, nothing wrong with the socket: the same
                    // Backpressure a silent peer produced inside the lazy
                    // handshake of the first write.
                    return Err(TransportError::Backpressure {
                        msg: format!("TLS handshake waiting on the peer: {e}"),
                        errno_code: e.raw_os_error(),
                    });
                }
                Err(e) => {
                    self.alive.store(false, Ordering::Release);
                    self.stats.send_errors = self.stats.send_errors.saturating_add(1);
                    return Err(TransportError::Broken {
                        msg: format!("TLS handshake failed: {e}"),
                        errno_code: e.raw_os_error(),
                        cause: BrokenCause::Unspecified,
                    });
                }
            }
        }
    }

    /// The receive loop behind `recv_bytes`; the caller records the end.
    fn recv_once(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let inner = &mut self.inner;
        match read_loop(buf, &self.alive, &self.cancel, |b| inner.read(b)) {
            Ok(n) => {
                self.stats.recv_calls = self.stats.recv_calls.saturating_add(1);
                self.stats.bytes_received = self.stats.bytes_received.saturating_add(n as u64);
                Ok(n)
            }
            Err((err, mark_dead)) => {
                if mark_dead {
                    // Both terminal arms stop reporting alive (the send path
                    // already marks dead on its terminal arms).
                    self.alive.store(false, Ordering::Release);
                    if !matches!(
                        err,
                        TransportError::Broken {
                            cause: BrokenCause::CleanEof,
                            ..
                        }
                    ) {
                        self.stats.recv_errors = self.stats.recv_errors.saturating_add(1);
                    }
                }
                Err(err)
            }
        }
    }
}

impl RecvTransport for TcpTransport {
    /// Receive into `buf`. An **empty** `buf` is a documented no-op: it
    /// returns `Ok(0)` without touching the socket or the liveness flag.
    /// `TcpStream::read(&mut [])` returns `Ok(0)` on an open peer, and the
    /// `Ok(0)` arm below is the peer-EOF discriminator — letting an empty
    /// read reach it would report a clean EOF (`Broken { cause: CleanEof }`)
    /// and latch the transport dead while the peer is still connected.
    /// The guard sits above `InnerStream`, so `tcps://` follows
    /// the same rule.
    ///
    /// A dead transport reports WHICH death at the loop's entry check (the
    /// private `dead_error` helper): a cancel → `ExplicitClose`, the
    /// transport's own `close()` → `Closed`. A parked receive observes either
    /// at its next ~100 ms poll boundary. A read that fails (peer EOF or a
    /// hard error) while the cancel is latched reports `ExplicitClose` too,
    /// and the end reason is then `Cancelled`.
    fn recv_bytes(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        let r = self.recv_once(buf);
        record_recv_end(&self.end_reason, &r);
        r
    }

    fn max_payload(&self) -> usize {
        self.pkt_size
    }

    fn is_alive(&self) -> bool {
        reports_alive(&self.alive, &self.cancel)
    }

    /// Ends the transport at once, without the wait of the sending side's
    /// close. After any earlier end (`close`, `finish` or `abandon` of the
    /// sending side) it does nothing.
    ///
    /// The owner of a transport used in both directions ends its sending
    /// side first, with [`Transport::finish`] or [`Transport::close`]: this
    /// close is the transport's first end otherwise, and a `finish` after it
    /// neither waits for the receiver nor reports what was not delivered.
    fn close(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        self.alive.store(false, Ordering::Release);
        record_tcp_end(&self.end_reason, EndReason::Cancelled);
        self.inner.shutdown();
    }

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        Some(Arc::new(self.cancel_handle()))
    }

    fn socket_stats(&self) -> Option<SocketStats> {
        Some(self.stats.to_socket_stats())
    }

    fn end_reason_handle(&self) -> Option<EndReasonHandle> {
        Some(self.end_reason.clone())
    }
}

#[cfg(test)]
mod write_loop_tests {
    use super::{reports_alive, write_loop};
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tst_core::cancel::FlagCancel;
    use tst_core::transport::TransportError;

    /// An `alive` flag that never drops — the default for scripted writers.
    fn live() -> AtomicBool {
        AtomicBool::new(true)
    }

    /// A `cancelled` flag that never fires — the default for scripted
    /// writers (only the cancel/close rows below flip it).
    fn uncancelled() -> FlagCancel {
        FlagCancel::new()
    }

    /// Scripted writer: pops one outcome per call from a queue.
    fn scripted(steps: Vec<io::Result<usize>>) -> impl FnMut(&[u8]) -> io::Result<usize> {
        let mut it = steps.into_iter();
        move |_buf| it.next().expect("write called more times than scripted")
    }

    #[test]
    fn full_write_in_one_call_is_ok() {
        let msg = vec![0u8; 188];
        let r = write_loop(&msg, &live(), &uncancelled(), scripted(vec![Ok(188)]));
        assert!(r.is_ok());
    }

    #[test]
    fn full_write_across_multiple_calls_is_ok() {
        let msg = vec![0u8; 188];
        let r = write_loop(
            &msg,
            &live(),
            &uncancelled(),
            scripted(vec![Ok(100), Ok(88)]),
        );
        assert!(r.is_ok());
    }

    #[test]
    fn zero_progress_wouldblock_is_backpressure_not_dead() {
        let msg = vec![0u8; 188];
        let err = io::Error::new(io::ErrorKind::WouldBlock, "ewouldblock");
        let r = write_loop(&msg, &live(), &uncancelled(), scripted(vec![Err(err)]));
        match r {
            Err((TransportError::Backpressure { .. }, mark_dead)) => {
                assert!(!mark_dead, "zero-progress backpressure must NOT mark dead");
            }
            other => panic!("expected Backpressure, got {other:?}"),
        }
    }

    /// The kernel accepted the first 100 bytes *in order*, so
    /// the stream is intact — a `WouldBlock` after that is the 100 ms send
    /// deadline ticking over, not a desync. `write_loop` must keep writing
    /// `&msg[written..]` and finish when the peer drains.
    #[test]
    fn partial_then_wouldblock_keeps_writing() {
        let msg = vec![0u8; 188];
        let err = io::Error::new(io::ErrorKind::WouldBlock, "ewouldblock");
        let r = write_loop(
            &msg,
            &live(),
            &uncancelled(),
            scripted(vec![Ok(100), Err(err), Ok(88)]),
        );
        assert!(
            r.is_ok(),
            "expected Ok after the remainder drains, got {r:?}"
        );
    }

    /// The remainder loop is bounded only by cancel/close: once `alive`
    /// drops mid-message the loop stops. With no cancel latched this is the
    /// transport's own `close()`, which reports `Closed` (the flag was
    /// already dropped by the closer).
    #[test]
    fn partial_then_close_returns_closed() {
        let msg = vec![0u8; 188];
        let alive = AtomicBool::new(true);
        let mut calls = 0;
        let r = write_loop(&msg, &alive, &uncancelled(), |_buf| {
            calls += 1;
            match calls {
                1 => Ok(100),
                _ => {
                    // The transport's own close() drops liveness (and only
                    // liveness) while the write is parked.
                    alive.store(false, Ordering::Release);
                    Err(io::Error::new(io::ErrorKind::WouldBlock, "ewouldblock"))
                }
            }
        });
        match r {
            Err((TransportError::Closed, mark_dead)) => {
                assert!(!mark_dead, "close already dropped the flag; no re-latch")
            }
            other => panic!("expected Closed after a mid-message close, got {other:?}"),
        }
    }

    /// A cross-thread cancel mid-message is reported as the cancel
    /// (`ExplicitClose`); the transport's own close() keeps reporting
    /// `Closed` (`partial_then_close_returns_closed` above).
    #[test]
    fn partial_then_cross_thread_cancel_returns_explicit_close() {
        let msg = vec![0u8; 188];
        let alive = AtomicBool::new(true);
        let cancelled = FlagCancel::new();
        let mut calls = 0;
        let r = write_loop(&msg, &alive, &cancelled, |_buf| {
            calls += 1;
            match calls {
                1 => Ok(100),
                _ => {
                    // A canceller latches the cancel BEFORE dropping alive,
                    // exactly as `TcpCancelHandle::cancel` does.
                    cancelled.cancel();
                    alive.store(false, Ordering::Release);
                    Err(io::Error::new(io::ErrorKind::WouldBlock, "ewouldblock"))
                }
            }
        });
        match r {
            Err((TransportError::ExplicitClose, mark_dead)) => assert!(!mark_dead),
            other => panic!("expected ExplicitClose after a mid-message cancel, got {other:?}"),
        }
    }

    /// A short write can take a whole tick, so a cancel or close that landed
    /// during it ends the send before the remainder is tried: a peer that
    /// takes a few bytes in every tick would otherwise hold a cancelled send
    /// until its message is out. The cancel reports `ExplicitClose` (also
    /// caught between its two stores), a dropped liveness flag `Closed`.
    #[test]
    fn a_cancel_or_close_during_a_short_write_ends_the_send_before_the_remainder() {
        for (latch, drop_alive) in [(true, true), (true, false), (false, true)] {
            let alive = AtomicBool::new(true);
            let cancel = FlagCancel::new();
            let mut calls = 0;
            let r = write_loop(&[0u8; 188], &alive, &cancel, |_| {
                calls += 1;
                assert_eq!(calls, 1, "the remainder was written after the wake");
                if latch {
                    cancel.cancel();
                }
                if drop_alive {
                    alive.store(false, Ordering::Release);
                }
                Ok(100)
            });
            match (latch, r) {
                (true, Err((TransportError::ExplicitClose, false)))
                | (false, Err((TransportError::Closed, false))) => {}
                (_, r) => panic!("latch {latch}, liveness dropped {drop_alive}: {r:?}"),
            }
        }
    }

    /// A write that takes the whole message under the same cancel succeeds:
    /// the flags are read only when a remainder is left.
    #[test]
    fn a_cancel_during_a_write_that_takes_the_whole_message_does_not_fail_it() {
        let alive = AtomicBool::new(true);
        let cancel = FlagCancel::new();
        let r = write_loop(&[0u8; 188], &alive, &cancel, |b| {
            cancel.cancel();
            alive.store(false, Ordering::Release);
            Ok(b.len())
        });
        assert!(r.is_ok(), "{r:?}");
        let alive = AtomicBool::new(true);
        let mut steps = [100, 88].into_iter();
        let r = write_loop(&[0u8; 188], &alive, &FlagCancel::new(), |_| {
            let n = steps.next().expect("two writes");
            if n == 88 {
                alive.store(false, Ordering::Release);
            }
            Ok(n)
        });
        assert!(r.is_ok(), "the last write of a message: {r:?}");
    }

    /// A cancel that fully landed (latch, then liveness, in
    /// `TcpCancelHandle::cancel`'s order) before the write woke reports
    /// `ExplicitClose`. With `zero_progress_timeout_after_close_is_closed`
    /// this pins the two outcomes the loop's liveness-then-latch read order
    /// must preserve.
    #[test]
    fn zero_progress_timeout_after_cancel_is_explicit_close() {
        let alive = AtomicBool::new(true);
        let cancel = FlagCancel::new();
        let r = write_loop(&[0u8; 188], &alive, &cancel, |_| {
            cancel.cancel();
            alive.store(false, Ordering::Release);
            Err(io::Error::from(io::ErrorKind::WouldBlock))
        });
        assert!(
            matches!(r, Err((TransportError::ExplicitClose, false))),
            "{r:?}"
        );
    }

    #[test]
    fn hard_error_racing_a_cancel_is_explicit_close() {
        let alive = AtomicBool::new(true);
        let cancel = FlagCancel::new();
        let r = write_loop(&[0u8; 188], &alive, &cancel, |_| {
            cancel.cancel();
            alive.store(false, Ordering::Release);
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        });
        assert!(
            matches!(r, Err((TransportError::ExplicitClose, false))),
            "{r:?}"
        );
    }

    /// A cancel caught between its two stores (latch set, liveness not yet
    /// dropped) still wins over a hard error: the send reports the cancel,
    /// not a `Broken` a managed wrapper would treat as a reconnect cause.
    #[test]
    fn hard_error_with_cancel_latched_but_still_live_is_explicit_close() {
        let alive = live();
        let cancel = FlagCancel::new();
        let r = write_loop(&[0u8; 188], &alive, &cancel, |_| {
            cancel.cancel();
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        });
        assert!(
            matches!(r, Err((TransportError::ExplicitClose, false))),
            "{r:?}"
        );
    }

    /// In that window `is_alive()` already reads dead, so a caller that asks
    /// right after a call reported the cancel is not told the transport lives.
    #[test]
    fn a_cancel_latched_but_still_live_reads_as_dead() {
        let alive = live();
        let cancel = FlagCancel::new();
        assert!(reports_alive(&alive, &cancel));
        cancel.cancel();
        assert!(!reports_alive(&alive, &cancel));
    }

    /// The transport's own `close()` and a terminal error drop liveness
    /// without a cancel: dead, and not cancelled.
    #[test]
    fn a_dropped_liveness_flag_reads_as_dead_without_a_cancel() {
        let alive = AtomicBool::new(false);
        assert!(!reports_alive(&alive, &uncancelled()));
    }

    /// The same window with a zero-progress deadline tick reports the
    /// cancel, not a retryable `Backpressure`.
    #[test]
    fn zero_progress_timeout_with_cancel_latched_but_still_live_is_explicit_close() {
        let alive = live();
        let cancel = FlagCancel::new();
        let r = write_loop(&[0u8; 188], &alive, &cancel, |_| {
            cancel.cancel();
            Err(io::Error::from(io::ErrorKind::WouldBlock))
        });
        assert!(
            matches!(r, Err((TransportError::ExplicitClose, false))),
            "{r:?}"
        );
    }

    /// The transport's own `close()` drops liveness only, so a write it
    /// wakes reports `Closed`, never the cancel's `ExplicitClose`.
    #[test]
    fn zero_progress_timeout_after_close_is_closed() {
        let alive = AtomicBool::new(true);
        let r = write_loop(&[0u8; 188], &alive, &uncancelled(), |_| {
            alive.store(false, Ordering::Release);
            Err(io::Error::from(io::ErrorKind::WouldBlock))
        });
        assert!(matches!(r, Err((TransportError::Closed, false))), "{r:?}");
    }

    #[test]
    fn zero_progress_timeout_without_cancel_stays_backpressure() {
        let r = write_loop(
            &[0u8; 188],
            &live(),
            &uncancelled(),
            scripted(vec![Err(io::Error::from(io::ErrorKind::WouldBlock))]),
        );
        assert!(
            matches!(r, Err((TransportError::Backpressure { .. }, false))),
            "{r:?}"
        );
    }

    /// `TimedOut` (`WSAETIMEDOUT`) is what a Windows write that runs out its
    /// tick reports (the wrapper's `tick_expired`, as the socket timeout did
    /// before); Linux/macOS report `WouldBlock` (`EAGAIN`) for the same
    /// event. Both are the deadline ticking over: zero progress is
    /// `Backpressure`, progress keeps writing — never `Broken`.
    #[test]
    fn timed_out_is_the_deadline_tick_like_wouldblock() {
        let msg = vec![0u8; 188];
        let zero = io::Error::new(io::ErrorKind::TimedOut, "wsaetimedout");
        match write_loop(&msg, &live(), &uncancelled(), scripted(vec![Err(zero)])) {
            Err((TransportError::Backpressure { .. }, mark_dead)) => assert!(!mark_dead),
            other => panic!("zero-progress TimedOut must be Backpressure, got {other:?}"),
        }
        let partial = io::Error::new(io::ErrorKind::TimedOut, "wsaetimedout");
        let r = write_loop(
            &msg,
            &live(),
            &uncancelled(),
            scripted(vec![Ok(100), Err(partial), Ok(88)]),
        );
        assert!(
            r.is_ok(),
            "TimedOut with progress must keep writing, got {r:?}"
        );
    }

    #[test]
    fn write_returns_zero_is_broken_and_dead() {
        let msg = vec![0u8; 188];
        let r = write_loop(&msg, &live(), &uncancelled(), scripted(vec![Ok(0)]));
        match r {
            Err((TransportError::Broken { msg, .. }, mark_dead)) => {
                assert!(mark_dead);
                assert!(msg.contains("peer closed mid-message"), "got: {msg}");
            }
            other => panic!("expected Broken, got {other:?}"),
        }
    }

    #[test]
    fn write_zero_racing_a_cancel_is_explicit_close() {
        let alive = AtomicBool::new(true);
        let cancel = FlagCancel::new();
        let r = write_loop(&[0u8; 188], &alive, &cancel, |_| {
            cancel.cancel();
            alive.store(false, Ordering::Release);
            Ok(0)
        });
        assert!(
            matches!(r, Err((TransportError::ExplicitClose, false))),
            "{r:?}"
        );
    }

    /// The cancel caught between its two stores (latched, still live).
    #[test]
    fn write_zero_with_cancel_latched_but_still_live_is_explicit_close() {
        let alive = live();
        let cancel = FlagCancel::new();
        let r = write_loop(&[0u8; 188], &alive, &cancel, |_| {
            cancel.cancel();
            Ok(0)
        });
        assert!(
            matches!(r, Err((TransportError::ExplicitClose, false))),
            "{r:?}"
        );
    }

    #[test]
    fn interrupted_is_retried() {
        let msg = vec![0u8; 188];
        let eintr = io::Error::new(io::ErrorKind::Interrupted, "eintr");
        // EINTR mid-flight must be transparently retried, not surfaced.
        let r = write_loop(
            &msg,
            &live(),
            &uncancelled(),
            scripted(vec![Ok(50), Err(eintr), Ok(138)]),
        );
        assert!(r.is_ok());
    }

    #[test]
    fn hard_error_is_broken_and_dead() {
        let msg = vec![0u8; 188];
        let err = io::Error::new(io::ErrorKind::ConnectionReset, "reset");
        let r = write_loop(&msg, &live(), &uncancelled(), scripted(vec![Err(err)]));
        match r {
            Err((TransportError::Broken { .. }, mark_dead)) => assert!(mark_dead),
            other => panic!("expected Broken, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod read_loop_tests {
    use super::{read_loop, record_recv_end};
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tst_core::cancel::FlagCancel;
    use tst_core::transport::{BrokenCause, EndReason, EndReasonHandle, TransportError};

    /// Run one read whose I/O call cancels the transport, then fails or
    /// reads EOF.
    fn cancelled_read(
        outcome: impl Fn() -> io::Result<usize>,
        drop_alive: bool,
    ) -> Result<usize, (TransportError, bool)> {
        let alive = AtomicBool::new(true);
        let cancel = FlagCancel::new();
        read_loop(&mut [0u8; 188], &alive, &cancel, |_| {
            cancel.cancel();
            if drop_alive {
                alive.store(false, Ordering::Release);
            }
            outcome()
        })
    }

    #[test]
    fn eof_racing_a_cancel_is_explicit_close() {
        for drop_alive in [true, false] {
            let r = cancelled_read(|| Ok(0), drop_alive);
            assert!(
                matches!(r, Err((TransportError::ExplicitClose, false))),
                "{r:?}"
            );
        }
    }

    #[test]
    fn hard_error_racing_a_cancel_is_explicit_close() {
        for drop_alive in [true, false] {
            let r = cancelled_read(|| Err(io::ErrorKind::ConnectionReset.into()), drop_alive);
            assert!(
                matches!(r, Err((TransportError::ExplicitClose, false))),
                "{r:?}"
            );
        }
    }

    /// A read that starts with the cancel already latched (liveness dropped
    /// or not yet) touches no socket and reports the cancel.
    #[test]
    fn a_read_that_starts_under_a_latched_cancel_reads_nothing() {
        for drop_alive in [true, false] {
            let alive = AtomicBool::new(!drop_alive);
            let cancel = FlagCancel::new();
            cancel.cancel();
            let r = read_loop(&mut [0u8; 188], &alive, &cancel, |_| {
                panic!("a cancelled transport must not read")
            });
            assert!(
                matches!(r, Err((TransportError::ExplicitClose, false))),
                "{r:?}"
            );
        }
    }

    #[test]
    fn data_racing_a_cancel_is_returned() {
        let r = cancelled_read(|| Ok(188), true);
        assert!(matches!(r, Ok(188)), "{r:?}");
    }

    #[test]
    fn eof_without_cancel_is_clean_eof_and_dead() {
        let alive = AtomicBool::new(true);
        let r = read_loop(&mut [0u8; 188], &alive, &FlagCancel::new(), |_| Ok(0));
        assert!(
            matches!(
                r,
                Err((
                    TransportError::Broken {
                        cause: BrokenCause::CleanEof,
                        ..
                    },
                    true
                ))
            ),
            "{r:?}"
        );
    }

    #[test]
    fn hard_error_without_cancel_is_broken_and_dead() {
        let alive = AtomicBool::new(true);
        let r = read_loop(&mut [0u8; 188], &alive, &FlagCancel::new(), |_| {
            Err(io::ErrorKind::ConnectionReset.into())
        });
        assert!(
            matches!(r, Err((TransportError::Broken { .. }, true))),
            "{r:?}"
        );
    }

    #[test]
    fn closed_transport_reports_closed_at_entry() {
        let alive = AtomicBool::new(false);
        let r = read_loop(&mut [0u8; 188], &alive, &FlagCancel::new(), |_| {
            panic!("a dead transport must not read")
        });
        assert!(matches!(r, Err((TransportError::Closed, false))), "{r:?}");
    }

    #[test]
    fn a_cancelled_read_ends_the_stream_as_cancelled() {
        let h = EndReasonHandle::default();
        let r = cancelled_read(|| Ok(0), true).map_err(|(e, _)| e);
        record_recv_end(&h, &r);
        assert_eq!(h.get(), Some(EndReason::Cancelled));
    }
}

#[cfg(test)]
mod cancel_window_tests {
    use super::TcpTransport;
    use tst_core::transport::{RecvTransport, Transport, TransportError};

    /// A canceller caught between its two stores (the latch set, liveness not
    /// yet dropped), on a real transport: both traits read dead, and a send
    /// that starts now reports the cancel and writes nothing. The cancel is
    /// judged before the message's size, as it is once liveness has dropped.
    #[test]
    fn a_latched_cancel_reads_as_dead_and_refuses_a_send_loopback() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let mut t = TcpTransport::connect(&format!("tcp://127.0.0.1:{port}")).unwrap();
        let _peer = l.accept().unwrap();
        assert!(Transport::is_alive(&t) && RecvTransport::is_alive(&t));
        t.cancel.cancel();
        assert!(!Transport::is_alive(&t));
        assert!(!RecvTransport::is_alive(&t));
        let r = t.send_bytes(&[0x47; 188]);
        assert!(matches!(r, Err(TransportError::ExplicitClose)), "{r:?}");
        let r = t.send_bytes(&vec![0x47; t.pkt_size + 1]);
        assert!(matches!(r, Err(TransportError::ExplicitClose)), "{r:?}");
        assert_eq!(t.stats().bytes_sent, 0);
        assert_eq!(t.stats().send_errors, 0);
    }
}

#[cfg(test)]
mod stall_tests {
    use super::{TcpTransport, noting_stalls, write_loop};
    use std::io;
    use std::sync::atomic::AtomicBool;
    use tst_core::cancel::FlagCancel;
    use tst_core::transport::{Transport, TransportError};

    /// Run `write_loop` over `writer` and return its result with the stall.
    fn run(
        cancel: &FlagCancel,
        writer: impl FnMut(&[u8]) -> io::Result<usize>,
    ) -> (Result<(), (TransportError, bool)>, bool) {
        let mut stalled = false;
        let alive = AtomicBool::new(true);
        let r = write_loop(
            &[0u8; 188],
            &alive,
            cancel,
            noting_stalls(&mut stalled, writer),
        );
        (r, stalled)
    }

    #[test]
    fn a_write_that_times_out_and_then_sees_the_cancel_stalled() {
        let cancel = FlagCancel::new();
        let (r, stalled) = run(&cancel.clone(), move |_| {
            cancel.cancel();
            Err(io::ErrorKind::WouldBlock.into())
        });
        assert!(
            matches!(r, Err((TransportError::ExplicitClose, false))),
            "{r:?}"
        );
        assert!(stalled);
    }

    #[test]
    fn a_short_count_stalled() {
        let mut steps = [Ok(100), Ok(88)].into_iter();
        let (r, stalled) = run(&FlagCancel::new(), move |_| steps.next().unwrap());
        assert!(r.is_ok(), "{r:?}");
        assert!(stalled);
    }

    #[test]
    fn a_whole_write_did_not_stall() {
        let (r, stalled) = run(&FlagCancel::new(), |b| Ok(b.len()));
        assert!(r.is_ok(), "{r:?}");
        assert!(!stalled);
    }

    /// An empty send writes nothing, so it leaves the last send's stall as
    /// it was: the stall stands in for the kernel's count of unsent bytes
    /// where the system gives none. It still succeeds and counts as a send.
    #[test]
    fn an_empty_send_leaves_the_stall_as_it_was_loopback() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let mut t = TcpTransport::connect(&format!("tcp://127.0.0.1:{port}")).unwrap();
        let _peer = l.accept().unwrap();
        for stalled in [true, false] {
            t.stalled = stalled;
            let calls = t.stats().send_calls;
            t.send_bytes(&[]).expect("an empty send");
            assert_eq!(t.stalled, stalled, "an empty send changed the stall");
            assert_eq!(t.stats().send_calls, calls + 1);
        }
        assert_eq!(t.stats().bytes_sent, 0);
    }

    /// A send refused at entry (a cancel, the size check) leaves the last
    /// send's stall as it was; a send that reaches the socket sets it.
    #[test]
    fn only_a_send_that_reaches_the_socket_sets_the_stall_loopback() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let mut t = TcpTransport::connect(&format!("tcp://127.0.0.1:{port}")).unwrap();
        let _peer = l.accept().unwrap();
        t.stalled = true;
        let r = t.send_bytes(&vec![0x47; t.pkt_size + 1]);
        assert!(matches!(r, Err(TransportError::TooLarge { .. })), "{r:?}");
        assert!(t.stalled);
        t.send_bytes(&[0x47; 188]).expect("send");
        assert!(!t.stalled);
        t.stalled = true;
        t.cancel.cancel();
        let r = t.send_bytes(&[0x47; 188]);
        assert!(matches!(r, Err(TransportError::ExplicitClose)), "{r:?}");
        assert!(t.stalled);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod cancelled_finish_tests {
    use super::TcpTransport;
    use std::os::fd::AsRawFd;
    use std::time::Duration;
    use tst_core::transport::{Transport, TransportError};
    use tst_test_helpers::timing::scaled;

    /// After the caller's cancel `finish` does not wait for its peer, but it
    /// reads what has arrived. A reset that read meets while the kernel
    /// still holds unsent bytes is a loss it knows of: it reports the
    /// cancel, not `Ok`. Linux only: elsewhere the system gives no count,
    /// and a plain send reports a full buffer only after it parked.
    #[test]
    fn finish_after_the_callers_cancel_reports_a_reset_its_read_met_loopback() {
        use socket2::{Domain, Socket, Type};
        // A 4 KiB window from the handshake on, so most of what is sent
        // stays in the sender's kernel.
        let l = Socket::new(Domain::IPV4, Type::STREAM, None).expect("socket");
        l.set_recv_buffer_size(4096).expect("SO_RCVBUF");
        let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        l.bind(&addr.into()).expect("bind");
        l.listen(1).expect("listen");
        let l: std::net::TcpListener = l.into();
        let port = l.local_addr().unwrap().port();
        let mut t =
            TcpTransport::connect(&format!("tcp://127.0.0.1:{port}?sndbuf=262144")).unwrap();
        let (peer, _) = l.accept().expect("accept");
        for _ in 0..48 {
            t.send_bytes(&[0x47; 1316]).expect("send");
        }
        socket2::SockRef::from(&peer)
            .set_linger(Some(Duration::ZERO))
            .expect("SO_LINGER 0");
        drop(peer);
        let sock = t.inner.socket().expect("a socket");
        let mut fd = libc::pollfd {
            fd: sock.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let wait = scaled(Duration::from_secs(10)).as_millis() as i32;
        // SAFETY: one valid pollfd, alive for the call.
        let seen = unsafe { libc::poll(&mut fd, 1, wait) };
        assert_eq!(seen, 1, "the peer's reset did not arrive");
        let unsent = tst_core::net::unsent_bytes(std::os::fd::AsFd::as_fd(sock));
        assert!(
            unsent.is_some_and(|n| n > 0),
            "the row's precondition is not met: the kernel holds {unsent:?} unsent bytes"
        );
        t.cancel_handle().cancel();
        let ended = t.finish();
        assert!(
            matches!(ended, Err(TransportError::ExplicitClose)),
            "finish returned {ended:?} over a reset that lost {unsent:?} bytes"
        );
    }
}

#[cfg(test)]
mod connect_stream_tests {
    use super::connect_stream;

    #[test]
    fn connect_stream_loopback_resolves_localhost() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        // "localhost" may resolve to ::1 first — the per-address loop must
        // fall through to 127.0.0.1.
        let (s, peer) =
            connect_stream("localhost", port, None, std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(peer.port(), port);
        drop((s, l));
    }

    #[test]
    fn map_connect_err_maps_timed_out_to_connect_timeout_and_the_rest_to_io() {
        let cfg = crate::config::TcpConfig {
            connect_timeout: Some(std::time::Duration::from_secs(3)),
            ..Default::default()
        };
        let e = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert!(matches!(
            super::map_connect_err(e, &cfg),
            crate::error::TcpError::ConnectTimeout { seconds: 3 }
        ));
        let e = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert!(matches!(
            super::map_connect_err(e, &cfg),
            crate::error::TcpError::Io(_)
        ));
    }

    #[test]
    fn connect_stream_resolution_failure_is_clean_io_error() {
        // An empty host fails getaddrinfo's argument preprocessing before any
        // resolver query is issued, so this stays hermetic even on a runner
        // with blocked or misconfigured DNS. (A real NXDOMAIN path is
        // resolver-dependent and deliberately not exercised in unit tests.)
        let err = connect_stream("", 7001, None, std::time::Duration::from_secs(5)).unwrap_err();
        let _ = err; // any io::Error is acceptable; must not panic
    }
}

#[cfg(all(test, feature = "tls"))]
#[path = "tls_finish_tests.rs"]
mod tls_finish_tests;
