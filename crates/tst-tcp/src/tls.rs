//! TLS support via rustls 0.23 (feature `tls`).

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Instant;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection, StreamOwned};

use crate::close::{CLOSE_DISCARD_CAP, CloseDeadline};
use crate::config::TcpConfig;
use crate::error::TcpError;
use crate::poll_stream::PollStream;
use crate::recv_knobs::apply_knobs;
use crate::transport::TcpTransport;
use crate::url::TcpUrl;

/// TLS stream — wraps a rustls ClientConnection or ServerConnection + the underlying socket.
pub(crate) enum TlsStream {
    Client(StreamOwned<ClientConnection, PollStream>),
    Server(StreamOwned<ServerConnection, PollStream>),
}

impl TlsStream {
    /// Read plaintext with at most one socket read per call.
    ///
    /// `StreamOwned::read` loops until a whole record arrives, so a peer
    /// dripping a record one byte at a time keeps it inside that loop past
    /// any cancel. Returning `WouldBlock` after each socket read hands the
    /// caller's receive loop a chance to observe a cancel in between.
    pub(crate) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Client(s) => read_stepwise(&mut s.conn, &mut s.sock, buf),
            Self::Server(s) => read_stepwise(&mut s.conn, &mut s.sock, buf),
        }
    }
    /// Write plaintext. rustls takes none while its queue of unwritten
    /// records is at its limit, and answers 0 when the flush before the
    /// write returned without an error (it wrote a little, or it found no
    /// room and a read then brought bytes or the peer's end of file). That
    /// is a full send path, never the peer's end, so it is reported as
    /// `WouldBlock`: nothing of `buf` was taken.
    pub(crate) fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let taken = match self {
            Self::Client(s) => s.write(buf),
            Self::Server(s) => s.write(buf),
        }?;
        if taken == 0 && !buf.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(taken)
    }

    /// Whether rustls holds TLS records not yet written to the socket.
    pub(crate) fn holds_unwritten(&self) -> bool {
        match self {
            Self::Client(s) => s.conn.wants_write(),
            Self::Server(s) => s.conn.wants_write(),
        }
    }

    /// The TCP socket under the TLS session.
    pub(crate) fn socket(&self) -> &TcpStream {
        match self {
            Self::Client(s) => s.sock.get_ref(),
            Self::Server(s) => s.sock.get_ref(),
        }
    }

    /// Flush what rustls wants written, then make at most ONE `read_tls`
    /// and process it. Errors: the poll tick (`WouldBlock`/`TimedOut`) when
    /// nothing arrived; `UnexpectedEof` on `read_tls` == 0; `InvalidData`
    /// wrapping the rustls error when processing fails (the queued alert is
    /// flushed best-effort first); `Interrupted` is retried inside.
    pub(crate) fn handshake_step(&mut self) -> io::Result<HandshakeStep> {
        match self {
            Self::Client(s) => handshake_step(&mut s.conn, &mut s.sock),
            Self::Server(s) => handshake_step(&mut s.conn, &mut s.sock),
        }
    }

    /// Best-effort TLS shutdown: consume whatever the peer already sent,
    /// queue a `close_notify` alert, make one attempt to flush it, then shut
    /// the TCP socket down in both directions.
    ///
    /// Every step is deliberately best-effort and non-blocking on the peer:
    /// the drain reads only what is already in the socket buffer,
    /// `write_tls` is called exactly once (never looped) and we never wait for
    /// the peer's own `close_notify`, so a wedged or already-gone peer cannot
    /// stall `Transport::close`. If that single write cannot flush the alert,
    /// the socket shutdown that follows still gives the peer an EOF.
    ///
    /// The drain is what makes the alert reliably *arrive*. A TLS 1.3 server
    /// sends `NewSessionTicket` records right after the handshake (rustls:
    /// two by default); a write-only caller never reads them, so they sit
    /// unread in the receive buffer. The kernel answers a shutdown or close
    /// of a socket with unread receive data with RST instead of FIN (Windows
    /// at `shutdown`, Linux at `close`), and a RST can overtake and purge the
    /// `close_notify` just written, so the peer sees a reset
    /// (`BrokenCause::Unspecified`) rather than a clean EOF.
    pub(crate) fn shutdown(&mut self) {
        match self {
            Self::Client(s) => {
                drain_unread(&mut s.conn, &mut s.sock);
                s.conn.send_close_notify();
                let _ = s.conn.write_tls(&mut s.sock);
                let _ = s.sock.shutdown(std::net::Shutdown::Both);
            }
            Self::Server(s) => {
                drain_unread(&mut s.conn, &mut s.sock);
                s.conn.send_close_notify();
                let _ = s.conn.write_tls(&mut s.sock);
                let _ = s.sock.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    /// The first half of an ordinary close: read what the peer has already
    /// sent, queue the `close_notify` behind the records rustls holds, then
    /// write them while the send buffer takes bytes, until all are written,
    /// `deadline` (which every write the kernel takes bytes of moves on),
    /// `stop()` or a socket error; at the deadline or the stop,
    /// what the send buffer takes without a wait is still written. While
    /// there is no room it waits for room or for bytes from the peer, and
    /// reads and discards those as they arrive, so a peer blocked on its own
    /// write gets on and reads again. Bytes read do not move `deadline`.
    /// After the peer's end it waits for room alone; past
    /// [`CLOSE_DISCARD_CAP`] (or 4 096 passes, see [`DISCARD_PASS`]) too,
    /// reading once after each wait, so a peer that floods does not keep
    /// this thread busy.
    ///
    /// Returns the TLS bytes left unwritten, which are dropped (the receiver
    /// reads a truncated stream), and the error that stopped the writes.
    pub(crate) fn write_out(
        &mut self,
        deadline: &mut CloseDeadline,
        stop: &dyn Fn() -> bool,
    ) -> (usize, Option<io::Error>) {
        match self {
            Self::Client(s) => write_out(&mut s.conn, &mut s.sock, deadline, stop),
            Self::Server(s) => write_out(&mut s.conn, &mut s.sock, deadline, stop),
        }
    }

    /// The TCP socket under the TLS session, for the close's reading.
    pub(crate) fn sock_mut(&mut self) -> &mut PollStream {
        match self {
            Self::Client(s) => &mut s.sock,
            Self::Server(s) => &mut s.sock,
        }
    }
}

/// The longest one wait of a write-out: how soon it sees `stop()`, and
/// room too small for the system to call the socket writable.
const WRITE_OUT_STEP: std::time::Duration = std::time::Duration::from_millis(10);

/// The least one pass of the write-out's reading counts against
/// [`CLOSE_DISCARD_CAP`]: a pass costs a write, a wait and a read however
/// little it found, so 4 096 passes reach the limit.
///
/// The limit slows the reading to one pass a step, and a receiver still
/// blocked in its own writes at the bound loses the end of the stream,
/// which the close reports. One that writes 1 MiB in pieces of 188 bytes
/// before it reads got the whole stream in 27 of 60 closes, in 49 of 60
/// with 1 KiB a pass, and in 2 of 60 when every pass waited a step. It
/// stays at 4 KiB for the CPU: a flood of single bytes cost a close of
/// 250 ms 84 to 94 ms of it at 1 KiB a pass and 26 to 62 ms at 4 KiB.
const DISCARD_PASS: usize = 4096;

#[cfg(not(test))]
fn write_out_step() -> std::time::Duration {
    WRITE_OUT_STEP
}

#[cfg(test)]
thread_local! {
    static STEP: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(WRITE_OUT_STEP) };
    static WAITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static WROTE_OUT: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// The step of this thread's write-outs ([`step_for_test`]); each call is
/// one wait, and is counted ([`waits_for_test`]).
#[cfg(test)]
fn write_out_step() -> std::time::Duration {
    WAITS.set(WAITS.get() + 1);
    STEP.get()
}

#[cfg(test)]
fn step_for_test(step: std::time::Duration) {
    STEP.set(step);
}

#[cfg(test)]
fn waits_for_test() -> usize {
    WAITS.get()
}

/// When this thread's last write-out ended.
#[cfg(test)]
fn wrote_out_at_for_test() -> Option<Instant> {
    WROTE_OUT.get()
}

/// Write what the send buffer takes without a wait: whether it took any
/// bytes, and the error, if a write failed for another reason than a full
/// buffer.
fn write_what_fits<C, D>(conn: &mut C, sock: &mut PollStream) -> (bool, Option<io::Error>)
where
    C: std::ops::DerefMut<Target = rustls::ConnectionCommon<D>>,
{
    let raw = match sock.begin_no_wait() {
        Ok(raw) => raw,
        Err(e) => return (false, Some(e)),
    };
    let (mut took, mut err) = (false, None);
    while conn.wants_write() {
        match conn.write_tls(raw) {
            Ok(0) => break,
            Ok(_) => took = true,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                if e.kind() != io::ErrorKind::WouldBlock {
                    err = Some(e);
                }
                break;
            }
        }
    }
    sock.end_no_wait();
    (took, err)
}

/// See [`TlsStream::write_out`].
fn write_out<C, D>(
    conn: &mut C,
    sock: &mut PollStream,
    deadline: &mut CloseDeadline,
    stop: &dyn Fn() -> bool,
) -> (usize, Option<io::Error>)
where
    C: std::ops::DerefMut<Target = rustls::ConnectionCommon<D>>,
{
    drain_unread(conn, sock);
    conn.send_close_notify();
    let mut err = None;
    // Something to read was reported and not yet read; more can come.
    let (mut arrived, mut open) = (false, true);
    let mut discarded = 0usize;
    while conn.wants_write() {
        // A write after every wait, whatever it reported: the kernel takes
        // bytes before it calls the socket writable (Linux: a third of the
        // send buffer free).
        let (took, e) = write_what_fits(conn, sock);
        if took {
            deadline.progressed();
        }
        if e.is_some() {
            err = e;
            break;
        }
        let left = deadline.at().saturating_duration_since(Instant::now());
        if !conn.wants_write() || left.is_zero() || stop() {
            break;
        }
        // Read only after the write, which reports a reset; the read would
        // take the error from it.
        if arrived {
            match sock.discard_arrived() {
                // A pass costs its system calls however little it read.
                Ok(Some(n)) => discarded += n.max(DISCARD_PASS),
                Ok(None) | Err(_) => open = false,
            }
        }
        let wake = open && discarded < CLOSE_DISCARD_CAP;
        match sock.wait_for_room(left.min(write_out_step()), wake) {
            // Without the wake nothing says whether bytes came: read.
            Ok(a) => arrived = if wake { a } else { open },
            Err(e) => {
                err = Some(e);
                break;
            }
        }
    }
    #[cfg(test)]
    WROTE_OUT.set(Some(Instant::now()));
    // What is left is lost: count it, then drop it.
    let mut rest = Vec::new();
    while conn.wants_write() {
        if conn.write_tls(&mut rest).is_err() {
            break;
        }
    }
    (rest.len(), err)
}

/// One step of the lazy server handshake, driven by the first send.
pub(crate) enum HandshakeStep {
    /// `is_handshaking()` is false: application writes may proceed.
    Done,
    /// Bytes were flushed or read and processed; still handshaking. The
    /// caller re-checks its cancel and liveness flags, then steps again.
    Progress,
}

/// One socket step of a handshake: one `write_tls` while output is pending
/// (a partial write ends the step), then at most one `read_tls`.
/// `StreamOwned`'s lazy `complete_io` loops until the handshake ends, so a
/// peer delivering a byte inside every socket tick would keep it there; one
/// step per call lets the caller observe a cancel in between.
fn handshake_step<C, D>(conn: &mut C, sock: &mut PollStream) -> io::Result<HandshakeStep>
where
    C: std::ops::DerefMut<Target = rustls::ConnectionCommon<D>>,
{
    if !conn.is_handshaking() {
        return Ok(HandshakeStep::Done);
    }
    let mut flushed = false;
    while conn.wants_write() {
        match conn.write_tls(sock) {
            // A partial write took up to a socket tick: end the step so the
            // caller reads its flags before the next one. A peer draining a
            // large flight a little per tick would otherwise hold the loop
            // until the whole flight is out.
            Ok(_) if conn.wants_write() => return Ok(HandshakeStep::Progress),
            Ok(_) => flushed = true,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // Nothing written yet in this step (any write ends the loop), so
            // a poll timeout here is a zero-progress tick for the caller.
            Err(e) => return Err(e),
        }
    }
    if !conn.wants_read() {
        // Unreachable on the accepted server path: the send buffer is empty
        // after the flush above, rustls ignores a close_notify before
        // application data, and early data is off, so a handshaking server
        // always wants to read. Fail instead of returning `Progress`, which
        // would spin the caller's loop with no I/O.
        return Err(io::Error::other(
            "TLS handshake stalled: rustls wants neither to read nor to write",
        ));
    }
    let n = loop {
        match conn.read_tls(sock) {
            Ok(n) => break n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if is_poll_timeout(&e) && flushed => return Ok(HandshakeStep::Progress),
            Err(e) => return Err(e),
        }
    };
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "peer closed the connection during the TLS handshake",
        ));
    }
    if let Err(e) = conn.process_new_packets() {
        // Best effort: let the peer see the alert rustls queued.
        let _ = conn.write_tls(sock);
        return Err(io::Error::new(io::ErrorKind::InvalidData, e));
    }
    Ok(HandshakeStep::Progress)
}

/// One step of a TLS read: buffered plaintext first; otherwise flush any
/// pending handshake output, make one `read_tls`, process it, write what
/// that queued as far as the send buffer takes it, and look for plaintext
/// once more. `WouldBlock` means "no plaintext yet, call again".
fn read_stepwise<C, D>(conn: &mut C, sock: &mut PollStream, buf: &mut [u8]) -> io::Result<usize>
where
    C: std::ops::DerefMut<Target = rustls::ConnectionCommon<D>>,
{
    if let Some(r) = buffered_plaintext(conn, buf) {
        return r;
    }
    if conn.wants_write() {
        // Handshake replies and key updates. A full send buffer must not
        // stop us reading: the next call retries the write.
        match conn.write_tls(sock) {
            Ok(_) => {}
            Err(e) if is_poll_timeout(&e) => {}
            Err(e) => return Err(e),
        }
    }
    if conn.read_tls(sock)? == 0 {
        // TCP EOF without a preceding close_notify: a truncated stream.
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    if let Err(e) = conn.process_new_packets() {
        // Best effort: let the peer see the alert rustls queued.
        let _ = conn.write_tls(sock);
        return Err(io::Error::new(io::ErrorKind::InvalidData, e));
    }
    if conn.wants_write() {
        // A server's session tickets, queued by the client's `Finished`,
        // when data came in the same read. Left for the next call they could
        // reach a client that has closed, whose reset can cost this side what
        // it has not yet read. Without a wait, and without its error: the
        // plaintext below goes first, and the next call writes again.
        let _ = write_what_fits(conn, sock);
    }
    buffered_plaintext(conn, buf).unwrap_or_else(|| Err(io::ErrorKind::WouldBlock.into()))
}

/// `Some` when the connection already holds an answer for the caller:
/// plaintext, `Ok(0)` after the peer's close_notify, or a reader error.
/// `None` when no plaintext is buffered yet.
fn buffered_plaintext<C, D>(conn: &mut C, buf: &mut [u8]) -> Option<io::Result<usize>>
where
    C: std::ops::DerefMut<Target = rustls::ConnectionCommon<D>>,
{
    match conn.reader().read(buf) {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
        other => Some(other),
    }
}

/// The socket's poll interval elapsing (Linux spells it `WouldBlock`,
/// Windows `TimedOut`).
pub(crate) fn is_poll_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Read and discard the TLS records the peer has already delivered, without
/// ever waiting for more: the socket is non-blocking for the duration, every
/// outcome other than "a record was read" ends the loop, and the loop is
/// capped so a peer still streaming cannot hold `close()` either.
/// Application data consumed here is discarded — the caller is closing.
fn drain_unread<C, D>(conn: &mut C, sock: &mut PollStream)
where
    C: std::ops::DerefMut<Target = rustls::ConnectionCommon<D>>,
{
    const MAX_READS: usize = 32;
    let Ok(raw) = sock.begin_no_wait() else {
        return;
    };
    for _ in 0..MAX_READS {
        match conn.read_tls(raw) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if conn.process_new_packets().is_err() {
                    break;
                }
            }
        }
    }
    sock.end_no_wait();
}

/// Build a TLS-wrapped TcpTransport (caller side).
///
/// The TLS server name is the host as written in the URL — a DNS hostname or
/// an IP literal. The server certificate must carry a matching SAN:
/// - hostname → `dnsName` SAN
/// - IP literal → `iPAddress` SAN
///
/// Resolution to a socket address happens at connect time.
pub fn connect_tls(url: &TcpUrl, cfg: &TcpConfig) -> Result<TcpTransport, TcpError> {
    cfg.check_values()?;
    // Before the `ca` file is read, as before any socket.
    let given = cfg.given_addrs(url.port)?;
    let roots = if let Some(ca_path) = &cfg.ca {
        let pem = std::fs::read(ca_path).map_err(TcpError::Io)?;
        tst_core::net::tls::load_root_store(&pem).map_err(tls_load_error)?
    } else {
        native_roots(rustls_native_certs::load_native_certs())?.0
    };

    let client_config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();

    // Without the host's text: in a URL mistyped with userinfo it can hold
    // part of the credential.
    let server_name = ServerName::try_from(url.host.clone())
        .map_err(|e| TcpError::Tls(format!("invalid server name: {e}")))?;

    let conn = ClientConnection::new(Arc::new(client_config), server_name)
        .map_err(|e| TcpError::Tls(format!("ClientConnection::new: {e}")))?;

    let (socket, peer) = crate::transport::connect_stream(
        &url.host,
        url.port,
        given,
        cfg.connect_timeout_or_default(),
    )
    .map_err(|e| crate::transport::map_connect_err(e, cfg))?;
    apply_knobs(&socket, cfg).map_err(TcpError::Io)?;
    let socket = PollStream::new(socket).map_err(TcpError::Io)?;

    let mut stream = StreamOwned::new(conn, socket);
    complete_client_handshake(&mut stream.conn, &mut stream.sock, cfg)?;
    let tls = TlsStream::Client(stream);
    Ok(TcpTransport::from_tls(tls, peer, cfg))
}

/// Build the root store from the OS trust store's load result, returning it
/// with the number of load errors. Errors beside at least one loaded
/// certificate are logged and counted; errors with no certificate at all fail
/// the connect, as a failed load did before rustls-native-certs 0.8 reported
/// partial results.
fn native_roots(
    native: rustls_native_certs::CertificateResult,
) -> Result<(rustls::RootCertStore, usize), TcpError> {
    if native.certs.is_empty() && !native.errors.is_empty() {
        return Err(TcpError::Tls(format!(
            "load native certs: {:?}",
            native.errors
        )));
    }
    let mut roots = rustls::RootCertStore::empty();
    for cert in native.certs {
        roots
            .add(cert)
            .map_err(|e| TcpError::Tls(format!("add native cert: {e}")))?;
    }
    let errors = native.errors.len();
    if let Some(first) = native.errors.first() {
        tracing::warn!(errors, first = %first, "some native certificates failed to load");
    }
    Ok((roots, errors))
}

/// Drive the client half of the TLS handshake to completion inside
/// `connect_tls`, under its own `connect_timeout` budget that starts after
/// the TCP connect.
///
/// rustls otherwise completes the handshake lazily, inside the first
/// `read`/`write` on the stream. Under the 100 ms cancel-poll tick (the
/// socket timeouts `apply_knobs` sets, on Windows the wrapper's `WSAPoll`
/// wait), that first I/O returned a zero-progress
/// `Backpressure` whenever the server's reply took longer than one tick —
/// and did so forever against a peer that accepted TCP but never spoke TLS,
/// so a managed sender believed it was connected and never reconnected,
/// while a certificate rejection surfaced as a send/recv error on a
/// "connected" transport. Running the handshake here gives every caller the
/// connect-time outcome the builder documents: a handshake that does not
/// finish in time is [`TcpError::ConnectTimeout`] (the same outcome an
/// unanswered SYN gets), a TLS-level failure (certificate, protocol) is
/// [`TcpError::Tls`], and a peer that closes or resets mid-handshake is
/// [`TcpError::Io`].
///
/// The loop is one socket operation per iteration — flush what rustls
/// wants written, then ONE `read_tls` — with the deadline checked every
/// time round. `ClientConnection::complete_io` is deliberately not used:
/// it loops internally until the handshake completes, so a deadline
/// checked only between its calls never runs against a peer that keeps
/// every read succeeding by dripping a byte inside each 100 ms socket
/// timeout (a slow-loris handshake). Here a read that returns data and a
/// read that times out (`WouldBlock` on Unix, `TimedOut` on Windows — the
/// same pair `classify_send_error` treats as transient) both come back to
/// the deadline check, so the budget is a wall-clock bound to within one
/// socket-timeout tick. `EINTR` is retried. The server half stays lazy
/// (`accept_tls`): an accept has no connect budget. Its first send steps the
/// handshake one socket operation at a time under the transport's cancel
/// and liveness flags, and its first receive steps it inside
/// `read_stepwise`.
fn complete_client_handshake(
    conn: &mut ClientConnection,
    sock: &mut PollStream,
    cfg: &TcpConfig,
) -> Result<(), TcpError> {
    let budget = cfg.connect_timeout_or_default();
    // `None` = no deadline: a budget too large to add to `now` (the URL
    // accepts any u64 seconds) means "wait as long as it takes".
    let deadline = Instant::now().checked_add(budget);
    let timed_out = || TcpError::ConnectTimeout {
        seconds: budget.as_secs(),
    };
    let is_tick = |e: &io::Error| {
        matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )
    };
    while conn.is_handshaking() {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(timed_out());
        }
        // Flush everything rustls has queued (ClientHello, Finished, …).
        // A write that times out just comes back round to the deadline.
        let mut flushed = true;
        while conn.wants_write() {
            match conn.write_tls(sock) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if is_tick(&e) => {
                    flushed = false;
                    break;
                }
                Err(e) => return Err(TcpError::Io(e)),
            }
        }
        if !flushed || !conn.wants_read() {
            continue;
        }
        // One read, bounded by the 100 ms tick (the socket's receive
        // timeout, on Windows the wrapper's wait).
        match conn.read_tls(sock) {
            Ok(0) => {
                return Err(TcpError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "peer closed the connection during the TLS handshake",
                )));
            }
            Ok(_) => {
                if let Err(e) = conn.process_new_packets() {
                    // Let the alert rustls queued for the peer go out
                    // (best effort), then report the TLS-level failure —
                    // certificate verification, protocol violation, or an
                    // alert from the peer.
                    let _ = conn.write_tls(sock);
                    return Err(TcpError::Tls(format!("TLS handshake failed: {e}")));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if is_tick(&e) => {}
            Err(e) => return Err(TcpError::Io(e)),
        }
    }
    Ok(())
}

/// Read and PEM-parse failures keep the `Io` kind they always had; the rest
/// are TLS configuration errors.
pub(crate) fn tls_load_error(e: tst_core::net::tls::TlsLoadError) -> TcpError {
    use tst_core::net::tls::TlsLoadError as E;
    match e {
        E::Read { source, .. } | E::Pem { source, .. } => TcpError::Io(source),
        other => TcpError::Tls(other.to_string()),
    }
}

/// Accept a TLS connection (called by TcpListener::accept_blocking when tls_config is set).
///
/// The handshake is not run here: the returned transport's first I/O drives
/// it, one socket step at a time, so a cancel can end it.
pub fn accept_tls(
    socket: TcpStream,
    peer: SocketAddr,
    cfg: &TcpConfig,
    server_config: Arc<ServerConfig>,
) -> Result<TcpTransport, TcpError> {
    cfg.check_values()?;
    apply_knobs(&socket, cfg).map_err(TcpError::Io)?;
    let conn = ServerConnection::new(server_config)
        .map_err(|e| TcpError::Tls(format!("ServerConnection::new: {e}")))?;
    let stream = StreamOwned::new(conn, PollStream::new(socket).map_err(TcpError::Io)?);
    let tls = TlsStream::Server(stream);
    Ok(TcpTransport::from_tls(tls, peer, cfg))
}

#[cfg(test)]
#[path = "tls_read_tests.rs"]
mod read_tests;

#[cfg(test)]
#[path = "tls_send_tests.rs"]
mod send_tests;

#[cfg(test)]
#[path = "tls_write_out_tests.rs"]
pub(crate) mod write_out_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn load_error() -> rustls_native_certs::Error {
        rustls_native_certs::Error {
            context: "test",
            kind: rustls_native_certs::ErrorKind::Io {
                inner: io::Error::other("unreadable"),
                path: "/nonexistent/cert.pem".into(),
            },
        }
    }

    #[test]
    fn accept_tls_refuses_pkt_size_zero() {
        let c = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let server_config = tst_core::net::tls::server_config_from_pem(
            c.cert.pem().as_bytes(),
            c.signing_key.serialize_pem().as_bytes(),
        )
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, peer) = listener.accept().unwrap();
        let cfg = TcpConfig {
            pkt_size: Some(0),
            ..TcpConfig::default()
        };
        match accept_tls(socket, peer, &cfg, Arc::new(server_config)) {
            Err(TcpError::InvalidConfig(m)) => assert!(m.contains("pkt_size"), "{m}"),
            Err(e) => panic!("expected InvalidConfig, got {e:?}"),
            Ok(_) => panic!("pkt_size 0 must be refused"),
        }
    }

    /// The host of a URL mistyped with userinfo can hold part of the
    /// credential: the refusal of a host that is no server name does not
    /// repeat it.
    #[test]
    fn a_host_that_is_no_server_name_is_refused_without_its_text() {
        let certs = super::write_out_tests::certs::Certs::new();
        // The trust file is read first; the port is never dialled.
        let url = certs
            .url(1)
            .replace("localhost:1", "u:PRIVATE:12345/tail@h:9000");
        let e = match TcpTransport::connect(&url) {
            Err(e) => e,
            Ok(_) => panic!("{url} connected"),
        };
        assert!(matches!(e, TcpError::Tls(_)), "{e:?}");
        for text in [e.to_string(), format!("{e:?}")] {
            assert!(text.contains("invalid server name"), "{text}");
            assert!(!text.contains("PRIVATE"), "{text}");
        }
    }

    #[test]
    fn connect_tls_refuses_pkt_size_zero() {
        // A port with nothing listening: a connect attempt would fail with
        // an I/O error, so `InvalidConfig` proves the check runs first.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = TcpUrl::parse(&format!("tcps://127.0.0.1:{port}")).unwrap();
        let cfg = TcpConfig {
            pkt_size: Some(0),
            ..TcpConfig::default()
        };
        match connect_tls(&url, &cfg) {
            Err(TcpError::InvalidConfig(m)) => assert!(m.contains("pkt_size"), "{m}"),
            Err(e) => panic!("expected InvalidConfig, got {e:?}"),
            Ok(_) => panic!("pkt_size 0 must be refused"),
        }
    }

    #[test]
    fn native_roots_partial_load_counts_errors() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let mut partial = rustls_native_certs::CertificateResult::default();
        partial.certs.push(cert.cert.der().clone());
        partial.errors.push(load_error());
        let (roots, errors) = native_roots(partial).expect("a partial load keeps its certs");
        assert_eq!(roots.len(), 1);
        assert_eq!(errors, 1);

        let mut failed = rustls_native_certs::CertificateResult::default();
        failed.errors.push(load_error());
        match native_roots(failed) {
            Err(TcpError::Tls(msg)) => assert!(msg.starts_with("load native certs: "), "{msg}"),
            other => panic!("expected TcpError::Tls, got {other:?}"),
        }
    }
}
