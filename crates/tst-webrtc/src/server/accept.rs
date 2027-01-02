//! The server's accept thread: one TCP listener (wrapped in rustls for
//! `wheps://`), one WHEP exchange per connection, handled inline.
//!
//! An exchange is small (a request head, an SDP offer of a few
//! kilobytes, the answer), so connections are served one after another on
//! this thread. Each read waits a short slice at a time so a stopping
//! server is noticed between slices; the whole request must arrive within
//! [`REQUEST_DEADLINE`], else it is answered with 408. Every exchange ends
//! with `Connection: close`.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use socket2::SockRef;
use str0m::change::SdpOffer;
use subtle::ConstantTimeEq;
use tracing::debug;

use crate::server::Shared;
use crate::server::http::{self, HeadParse, MAX_HEAD, Request, Response, Route, resp};
use crate::server::media::{ControlMsg, OfferRequest, RejectReason};
use crate::server::negotiate::payload_types_are_consistent;
use crate::stats::bump;

/// How long a client has to send its whole request.
pub(crate) const REQUEST_DEADLINE: Duration = Duration::from_secs(5);

/// How long writing the response may take.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// The longest single read, between checks of the shutdown flag.
const READ_SLICE: Duration = Duration::from_millis(100);

/// How long a refused request's connection is drained before it closes.
const LINGER: Duration = Duration::from_millis(500);

/// The most bytes drained from a refused request's connection.
const LINGER_BYTES: usize = 64 * 1024;

/// The `Retry-After` value sent with a 503 at the viewer cap, in seconds.
const RETRY_AFTER_CAP_SECS: &str = "5";

/// An accepted connection: plain TCP, or TCP under a rustls server session.
/// The TLS handshake runs inside the first read, under the same slice and
/// deadline as any other read.
enum Conn {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls(Box<rustls::StreamOwned<rustls::ServerConnection, BoundedSock>>),
}

/// The TCP socket under a rustls session, which enforces the read deadline
/// and the shutdown flag itself.
///
/// One `StreamOwned::read` can loop over many socket reads: through the
/// whole handshake, and after it until a full record decrypts. A client
/// that sends one byte at a time keeps that loop going, so the checks
/// between reads in [`read_some`] alone would never run. Here every socket
/// read waits at most [`READ_SLICE`], and fails with
/// [`ErrorKind::TimedOut`] once `deadline` has passed or the server is
/// stopping, which ends rustls's loop with an error.
#[cfg(feature = "tls")]
struct BoundedSock {
    tcp: TcpStream,
    /// When reading must stop: the request deadline, or the end of the
    /// linger. Set by the reader before each phase.
    deadline: Instant,
    shared: Arc<Shared>,
}

#[cfg(feature = "tls")]
impl Read for BoundedSock {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.shared.shutdown.load(Ordering::Acquire) {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "the server is stopping",
            ));
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "the read deadline passed",
            ));
        }
        self.tcp.set_read_timeout(Some(left.min(READ_SLICE)))?;
        self.tcp.read(buf)
    }
}

#[cfg(feature = "tls")]
impl Write for BoundedSock {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tcp.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

impl Conn {
    fn new(stream: TcpStream, shared: &Arc<Shared>) -> io::Result<Self> {
        #[cfg(feature = "tls")]
        if let Some(config) = &shared.tls {
            let conn = rustls::ServerConnection::new(Arc::clone(config))
                .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
            let sock = BoundedSock {
                tcp: stream,
                deadline: Instant::now() + REQUEST_DEADLINE,
                shared: Arc::clone(shared),
            };
            return Ok(Self::Tls(Box::new(rustls::StreamOwned::new(conn, sock))));
        }
        let _ = shared;
        Ok(Self::Plain(stream))
    }

    fn sock(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            #[cfg(feature = "tls")]
            Self::Tls(s) => &s.sock.tcp,
        }
    }

    /// Sets when reads must stop. A plain socket is bounded by
    /// [`read_some`]'s own checks; this bounds the reads rustls makes.
    fn set_deadline(&mut self, deadline: Instant) {
        #[cfg(feature = "tls")]
        if let Self::Tls(s) = self {
            s.sock.deadline = deadline;
        }
        let _ = deadline;
    }

    /// Tells a TLS peer the response is complete, so it does not take the
    /// close for a truncation.
    fn finish(&mut self) {
        #[cfg(feature = "tls")]
        if let Self::Tls(s) = self {
            s.conn.send_close_notify();
            let _ = s.flush();
        }
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            #[cfg(feature = "tls")]
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            #[cfg(feature = "tls")]
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            #[cfg(feature = "tls")]
            Self::Tls(s) => s.flush(),
        }
    }
}

/// The running accept thread.
pub(crate) struct AcceptThread {
    handle: JoinHandle<()>,
    /// Disconnects when the thread exits (or panics).
    done: Receiver<()>,
}

impl AcceptThread {
    /// Starts the thread on `listener`.
    pub(crate) fn spawn(listener: TcpListener, shared: Arc<Shared>) -> io::Result<Self> {
        let (done_tx, done) = mpsc::sync_channel::<()>(0);
        let handle = thread::Builder::new()
            .name("tst-webrtc-accept".into())
            .spawn(move || {
                let _done = done_tx;
                run(&listener, &shared);
            })?;
        Ok(Self { handle, done })
    }

    /// Waits up to `within` for the thread to exit; `true` when it did.
    /// The caller has set the shutdown flag and woken `accept()`.
    pub(crate) fn join(self, within: Duration) -> bool {
        match self.done.recv_timeout(within) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                let _ = self.handle.join();
                true
            }
            Err(RecvTimeoutError::Timeout) => false,
        }
    }
}

/// The first wait after a failed `accept()`.
const ACCEPT_BACKOFF_MIN: Duration = Duration::from_millis(50);

/// The longest wait after repeated `accept()` failures.
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(1);

/// The wait after an `accept()` failure, given the previous one: 50 ms
/// first, doubling to at most 1 s.
fn next_backoff(previous: Option<Duration>) -> Duration {
    previous.map_or(ACCEPT_BACKOFF_MIN, |d| {
        d.saturating_mul(2).min(ACCEPT_BACKOFF_MAX)
    })
}

/// Takes the next connection from the queue. `None`: it came without an
/// address, as macOS hands out one that was reset in an IPv6 listener's
/// queue, and is closed.
///
/// Through `socket2`, which zeroes the address before the call: std's
/// `accept` reads what nobody wrote there, and answers an error or panics by
/// what it finds.
fn accept(listener: &TcpListener) -> io::Result<Option<(TcpStream, SocketAddr)>> {
    let (socket, peer) = SockRef::from(listener).accept()?;
    Ok(peer.as_socket().map(|peer| (socket.into(), peer)))
}

/// Accepts connections until the shutdown flag is set.
///
/// A failed `accept()` (out of descriptors, an aborted connection) never
/// stops the server, and never makes the loop spin: each failure waits
/// [`next_backoff`] before the next attempt, checking the shutdown flag
/// every 50 ms, and a successful accept resets the wait. A connection
/// without an address left the queue, which is a successful accept too, and
/// an interrupted call failed for no lasting cause: after either the next
/// attempt follows at once.
fn run(listener: &TcpListener, shared: &Arc<Shared>) {
    let mut backoff = None;
    loop {
        let accepted = accept(listener);
        if shared.shutdown.load(Ordering::Acquire) {
            return;
        }
        match accepted {
            Ok(Some((stream, peer))) => {
                backoff = None;
                serve(stream, peer, shared);
            }
            Ok(None) => {
                backoff = None;
                debug!("WHEP accept: the connection was already gone");
            }
            // On Unix std's accept retries this itself, socket2's does not.
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => {
                let wait = next_backoff(backoff);
                backoff = Some(wait);
                debug!(error = %e, ?wait, "WHEP accept failed");
                let end = Instant::now() + wait;
                loop {
                    if shared.shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    thread::sleep(left.min(ACCEPT_BACKOFF_MIN));
                }
            }
        }
    }
}

/// Serves one connection: reads the request, answers it, closes.
fn serve(stream: TcpStream, peer: SocketAddr, shared: &Arc<Shared>) {
    if let Err(e) = stream.set_write_timeout(Some(WRITE_TIMEOUT)) {
        debug!(%peer, error = %e, "WHEP connection: set_write_timeout failed");
    }
    // An address of this host the viewer can reach: the one it reached.
    let reached = stream.local_addr().ok().map(|a| a.ip());
    let mut stream = match Conn::new(stream, shared) {
        Ok(c) => c,
        Err(e) => {
            debug!(%peer, error = %e, "WHEP connection: TLS session setup failed");
            return;
        }
    };
    let (response, unread) = match read_request(&mut stream, shared) {
        Ok((request, body)) => (answer(&request, &body, peer, reached, shared), false),
        Err(ReadFailure::Respond(r)) => (r, true),
        Err(ReadFailure::Closed) => return,
    };
    let bytes = http::render(&response, &shared.url.cors_origin);
    if let Err(e) = stream.write_all(&bytes).and_then(|()| stream.flush()) {
        debug!(%peer, error = %e, "WHEP response write failed");
        return;
    }
    stream.finish();
    if unread {
        linger(&mut stream);
    }
}

/// Ends the sending side and reads (and discards) what the client still
/// sends, briefly. Closing a socket with unread input resets the
/// connection, which can destroy the response before the client reads it.
fn linger(stream: &mut Conn) {
    let _ = stream.sock().shutdown(Shutdown::Write);
    let end = Instant::now() + LINGER;
    stream.set_deadline(end);
    let mut sink = [0u8; 4096];
    let mut left = LINGER_BYTES;
    while left > 0 {
        let wait = end.saturating_duration_since(Instant::now());
        if wait.is_zero() || stream.sock().set_read_timeout(Some(wait)).is_err() {
            return;
        }
        match stream.read(&mut sink) {
            Ok(0) => return,
            Ok(n) => left = left.saturating_sub(n),
            // A TLS read gives up after one slice; the loop waits out the
            // rest of the linger.
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return,
        }
    }
}

/// Why no request was read.
enum ReadFailure {
    /// Answer with this response.
    Respond(Response),
    /// The client went away; nothing to answer.
    Closed,
}

/// Reads a request head and its body within [`REQUEST_DEADLINE`].
fn read_request(stream: &mut Conn, shared: &Shared) -> Result<(Request, Vec<u8>), ReadFailure> {
    let deadline = Instant::now() + REQUEST_DEADLINE;
    stream.set_deadline(deadline);
    let mut buf = Vec::with_capacity(4096);
    let (request, head_len) = loop {
        match http::parse_head(&buf) {
            HeadParse::Done { request, head_len } => break (request, head_len),
            HeadParse::TooLarge => return Err(ReadFailure::Respond(resp(431, ""))),
            HeadParse::Malformed => return Err(ReadFailure::Respond(resp(400, ""))),
            HeadParse::Incomplete => read_some(stream, &mut buf, MAX_HEAD + 1, deadline, shared)?,
        }
    };
    let total = head_len + request.content_length;
    while buf.len() < total {
        read_some(stream, &mut buf, total, deadline, shared)?;
    }
    let body = buf[head_len..total].to_vec();
    Ok((request, body))
}

/// Appends what one read returns to `buf`, never growing it past `cap`.
/// Waits in [`READ_SLICE`] steps, checking the shutdown flag between
/// them.
fn read_some(
    stream: &mut Conn,
    buf: &mut Vec<u8>,
    cap: usize,
    deadline: Instant,
    shared: &Shared,
) -> Result<(), ReadFailure> {
    let mut chunk = [0u8; 4096];
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return Err(ReadFailure::Respond(resp(503, "")));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ReadFailure::Respond(resp(408, "")));
        }
        if let Err(e) = stream.sock().set_read_timeout(Some(left.min(READ_SLICE))) {
            debug!(error = %e, "WHEP connection: set_read_timeout failed");
            return Err(ReadFailure::Closed);
        }
        let room = cap.saturating_sub(buf.len()).min(chunk.len());
        match stream.read(&mut chunk[..room]) {
            Ok(0) => return Err(ReadFailure::Closed),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                return Ok(());
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => {
                debug!(error = %e, "WHEP connection read failed");
                return Err(ReadFailure::Closed);
            }
        }
    }
}

/// The response to a complete request.
fn answer(
    request: &Request,
    body: &[u8],
    peer: SocketAddr,
    reached: Option<IpAddr>,
    shared: &Shared,
) -> Response {
    match http::route(request) {
        Route::Preflight => resp(204, ""),
        Route::MethodNotAllowed { allow } => with_header(resp(405, ""), "Allow", allow),
        Route::NotFound => resp(404, ""),
        Route::CreateSession { mount } => {
            if let Some(refused) = check_bearer(request, shared) {
                return refused;
            }
            create_session(&mount, body, peer, reached, shared)
        }
        Route::DeleteSession { mount, id } => {
            if let Some(refused) = check_bearer(request, shared) {
                return refused;
            }
            let Some(mount) = shared.mount_by_path(&mount) else {
                return resp(404, "");
            };
            let mount = mount.id;
            match shared
                .control
                .request(|reply| ControlMsg::Delete { mount, id, reply })
                .ok()
            {
                Some(true) => resp(200, ""),
                Some(false) => resp(404, ""),
                None => resp(503, ""),
            }
        }
    }
}

/// `Some(401)` when the server takes a bearer token and the request does
/// not carry it. The challenge carries a `realm`, the auth-param RFC 6750 §3
/// requires.
fn check_bearer(request: &Request, shared: &Shared) -> Option<Response> {
    let want = shared.url.token.as_deref()?;
    // Constant-time, so the response time does not tell how much of a
    // guessed token matched (a length difference still returns early).
    let matches = request
        .bearer
        .as_deref()
        .is_some_and(|got| bool::from(got.as_bytes().ct_eq(want.as_bytes())));
    if matches {
        return None;
    }
    bump(&shared.rejected_auth);
    Some(with_header(
        resp(401, ""),
        "WWW-Authenticate",
        r#"Bearer realm="whep""#,
    ))
}

fn create_session(
    mount: &str,
    body: &[u8],
    peer: SocketAddr,
    reached: Option<IpAddr>,
    shared: &Shared,
) -> Response {
    let Some(state) = shared.mount_by_path(mount) else {
        return resp(404, "");
    };
    let Some(offer) = std::str::from_utf8(body)
        .ok()
        .and_then(|sdp| SdpOffer::from_sdp_string(sdp).ok())
    else {
        return resp(400, "the body is not an SDP offer");
    };
    // str0m panics on such an offer instead of refusing it.
    if !payload_types_are_consistent(&offer.to_sdp_string()) {
        return resp(400, "the offer maps a payload type to two formats");
    }
    let outcome = shared.control.request(|reply| {
        ControlMsg::Offer(OfferRequest {
            mount: state.id,
            offer,
            remote_hint: Some(peer),
            reached,
            reply,
        })
    });
    match outcome.ok() {
        Some(Ok(created)) => {
            let mut r = resp(201, created.answer.into_bytes());
            r.headers
                .push(("Content-Type", "application/sdp".to_string()));
            r.headers
                .push(("Location", format!("{mount}/sessions/{}", created.id)));
            r
        }
        Some(Err(RejectReason::Cap)) => {
            with_header(resp(503, ""), "Retry-After", RETRY_AFTER_CAP_SECS)
        }
        Some(Err(RejectReason::Codec)) => resp(406, "no offered video payload matches the mount"),
        Some(Err(RejectReason::Shutdown)) | None => resp(503, ""),
        Some(Err(RejectReason::Internal)) => resp(500, ""),
    }
}

fn with_header(mut r: Response, name: &'static str, value: &str) -> Response {
    r.headers.push((name, value.to_string()));
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_failures_back_off_from_50_ms_to_at_most_1_s() {
        let mut waits = Vec::new();
        let mut backoff = None;
        for _ in 0..8 {
            let wait = next_backoff(backoff);
            waits.push(wait.as_millis());
            backoff = Some(wait);
        }
        assert_eq!(waits, [50, 100, 200, 400, 800, 1000, 1000, 1000]);
        // Every failure waits at least the minimum, so the loop never spins.
        assert!(waits.iter().all(|&w| w >= 50));
    }

    /// An accepted connection is blocking: a read waits for its timeout. And
    /// a child process does not inherit it: the connection ends when the
    /// server closes it, while the child still runs.
    #[cfg(unix)]
    #[test]
    fn an_accepted_connection_is_blocking_and_not_inherited_loopback() {
        use std::process::{Command, Stdio};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (mut stream, _) = accept(&listener).unwrap().expect("it has an address");

        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let begun = Instant::now();
        let nothing = stream.read(&mut [0u8; 1]);
        let waited = begun.elapsed();
        assert!(
            nothing.is_err() && waited >= Duration::from_millis(50),
            "the read did not wait: {nothing:?} after {waited:?}"
        );

        // Runs until its input is closed.
        let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        drop(stream);
        let end = client.read(&mut [0u8; 1]);
        assert!(
            matches!(end, Ok(0)),
            "a child process holds the connection: {end:?}"
        );
        drop(child.stdin.take());
        child.wait().unwrap();
    }

    /// Connections without an address are closed and passed over without a
    /// wait between them. A Unix-domain listener behind the TCP type stands
    /// in for macOS, which hands out such a connection when it was reset in
    /// an IPv6 listener's queue: its connections have no IP address either.
    #[cfg(unix)]
    #[test]
    fn connections_without_an_address_are_passed_over_without_a_wait_loopback() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::{UnixListener, UnixStream};

        // With a wait after each, the last would be closed after 3.55 s.
        const QUEUED: usize = 8;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let listener = UnixListener::bind(&path).unwrap();
        let bound = tst_test_helpers::timing::scaled(Duration::from_millis(1500));
        // The timeout is set before the thread can close the other end:
        // macOS refuses a socket option after that.
        let clients: Vec<_> = (0..QUEUED)
            .map(|_| {
                let client = UnixStream::connect(&path).unwrap();
                client.set_read_timeout(Some(bound)).unwrap();
                client
            })
            .collect();

        let srv = crate::WhepServer::bind("whep://127.0.0.1:0").unwrap();
        let begun = Instant::now();
        let thread = AcceptThread::spawn(
            TcpListener::from(OwnedFd::from(listener)),
            Arc::clone(&srv.shared),
        )
        .unwrap();
        for (i, mut client) in clients.into_iter().enumerate() {
            let end = client.read(&mut [0u8; 1]);
            let after = begun.elapsed();
            assert!(
                matches!(end, Ok(0)) && after < bound,
                "connection {i} is not closed within {bound:?}: {end:?} after {after:?}"
            );
        }

        // Sets the flag both accept threads read, and wakes its own.
        srv.stop();
        // Refused when the thread read the flag after its last connection:
        // it has ended, and its listener with it.
        let _ = UnixStream::connect(&path);
        assert!(thread.join(Duration::from_secs(5)), "the thread still runs");
    }
}
