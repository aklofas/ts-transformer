//! Internal hyper 1.x HTTP server (serves /playlist.m3u8 + /segment_*.ts).
//!
//! The server runs on one thread named `tst-hls` that owns a current-thread
//! tokio runtime, owned by [`HlsPublisher`]. Serving is single-threaded: a
//! segment read or a segment cut delays the other connections for its
//! duration.
//! Callers see only the sync `Publisher` API.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Sleep;
use tokio_util::sync::CancellationToken;

use crate::auth::check_basic_auth;
use crate::body::ResponseBody;
use crate::config::HlsMode;
use crate::error::HlsError;
use crate::limits::HttpLimits;
use crate::playlist;
use crate::publisher::State;
use crate::stats::HlsServerStats;

/// Routing decision for a single HTTP request.
///
/// Kept as a standalone type so LL-HLS routes (blocking playlist queries,
/// media parts) can slot in alongside `Playlist` and `Segment` without
/// rewriting `serve()`.
pub(crate) enum Route {
    Playlist,
    Segment(String),
    NotFound,
}

/// Method + path dispatcher.
///
/// Only GET is routed; every other method maps to `NotFound` (→ 404).
/// The `path` argument is the raw, percent-encoded URI path as delivered by
/// hyper — `%2F` sequences are intentionally left encoded so they never act
/// as real path separators in a lookup key.
pub(crate) fn route(method: &hyper::Method, path: &str) -> Route {
    if method != hyper::Method::GET {
        return Route::NotFound;
    }
    if path == "/playlist.m3u8" {
        return Route::Playlist;
    }
    // Strip the leading `/`, reject anything with an embedded `/` or `\`
    // (multi-component paths, double-slashes, encoded or literal traversal).
    match path.strip_prefix('/') {
        Some(name) if !name.is_empty() && !name.contains('/') && !name.contains('\\') => {
            Route::Segment(name.to_string())
        }
        _ => Route::NotFound,
    }
}

/// Handle owned by the publisher. The server is one OS thread named
/// `tst-hls` that owns a current-thread runtime; the handle cancels it and
/// waits a bounded time for it to finish.
pub(crate) struct ServerHandle {
    pub(crate) cancel: CancellationToken,
    counters: Arc<Counters>,
    // Behind a mutex so the handle keeps the auto traits it had with a runtime.
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    done: Done,
    pub(crate) local_addr: std::net::SocketAddr,
}

/// Set when the server thread's body ends; `shutdown()` waits on it.
type Done = Arc<(Mutex<bool>, std::sync::Condvar)>;

/// Sets the completion flag when the server thread's body ends, including
/// on a panic.
struct DoneOnDrop(Done);

impl Drop for DoneOnDrop {
    fn drop(&mut self) {
        let (flag, cv) = &*self.0;
        *flag.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
    }
}

impl ServerHandle {
    pub(crate) fn start(
        state: Arc<Mutex<State>>,
        bind: std::net::SocketAddr,
        basic_auth: Option<(String, String)>,
        limits: HttpLimits,
        #[cfg(feature = "tls")] tls_config: Option<Arc<rustls::ServerConfig>>,
    ) -> Result<Self, HlsError> {
        let cancel = CancellationToken::new();
        let counters = Arc::new(Counters::default());
        let server = Arc::new(Server {
            state,
            basic_auth,
            limits,
            cancel: cancel.clone(),
            counters: Arc::clone(&counters),
            #[cfg(feature = "tls")]
            acceptor: tls_config.map(tokio_rustls::TlsAcceptor::from),
        });

        let (ready_tx, ready_rx) =
            std::sync::mpsc::channel::<Result<std::net::SocketAddr, HlsError>>();
        let done: Done = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let done_for_thread = Arc::clone(&done);

        let thread = std::thread::Builder::new()
            .name("tst-hls".into())
            .spawn(move || {
                let _done = DoneOnDrop(done_for_thread);
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(HlsError::Io(e)));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let (listener, local_addr) = match async {
                        let l = TcpListener::bind(bind).await?;
                        let a = l.local_addr()?;
                        Ok::<_, std::io::Error>((l, a))
                    }
                    .await
                    {
                        Ok(p) => p,
                        Err(e) => {
                            let _ = ready_tx.send(Err(HlsError::BindFailed(e.to_string())));
                            return;
                        }
                    };
                    let _ = ready_tx.send(Ok(local_addr));
                    accept_loop(listener, server).await;
                });
                // Dropping the runtime here ends any connection task still open.
            })
            .map_err(HlsError::Io)?;

        let local_addr = match ready_rx.recv() {
            Ok(Ok(a)) => a,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(HlsError::Io(std::io::Error::other(
                    "the HLS server thread ended before it bound",
                )));
            }
        };

        Ok(Self {
            cancel,
            counters,
            thread: Mutex::new(Some(thread)),
            done,
            local_addr,
        })
    }

    pub(crate) fn local_addr(&self) -> std::net::SocketAddr {
        self.local_addr
    }

    pub(crate) fn stats(&self) -> HlsServerStats {
        self.counters.snapshot()
    }

    /// Cancel, then wait up to 2 s for the server thread to finish; a thread
    /// that has not finished by then is detached.
    pub(crate) fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        self.cancel.cancel();
        let taken = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(thread) = taken else {
            return;
        };
        let (flag, cv) = &*self.done;
        let finished = flag.lock().unwrap_or_else(|e| e.into_inner());
        let (finished, _) = cv
            .wait_timeout_while(finished, std::time::Duration::from_secs(2), |f| !*f)
            .unwrap_or_else(|e| e.into_inner());
        if *finished {
            drop(finished);
            let _ = thread.join();
        }
    }
}

impl Drop for ServerHandle {
    /// Cancels and detaches: the thread ends on its own once it sees the
    /// cancel.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// The server's counters, behind [`HlsServerStats`].
#[derive(Default)]
pub(crate) struct Counters {
    connections_accepted: AtomicU64,
    connections_refused_cap: AtomicU64,
    request_timeouts: AtomicU64,
    heads_too_large: AtomicU64,
    write_timeouts: AtomicU64,
    accept_errors: AtomicU64,
    tls_handshake_failures: AtomicU64,
    auth_rejected: AtomicU64,
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

impl Counters {
    pub(crate) fn snapshot(&self) -> HlsServerStats {
        let read = |c: &AtomicU64| c.load(Ordering::Relaxed);
        HlsServerStats {
            connections_accepted: read(&self.connections_accepted),
            connections_refused_cap: read(&self.connections_refused_cap),
            request_timeouts: read(&self.request_timeouts),
            heads_too_large: read(&self.heads_too_large),
            write_timeouts: read(&self.write_timeouts),
            accept_errors: read(&self.accept_errors),
            tls_handshake_failures: read(&self.tls_handshake_failures),
            auth_rejected: read(&self.auth_rejected),
        }
    }
}

/// What the accept loop and every connection's task share.
struct Server {
    state: Arc<Mutex<State>>,
    basic_auth: Option<(String, String)>,
    limits: HttpLimits,
    cancel: CancellationToken,
    counters: Arc<Counters>,
    #[cfg(feature = "tls")]
    acceptor: Option<tokio_rustls::TlsAcceptor>,
}

async fn accept_loop(listener: TcpListener, server: Arc<Server>) {
    // A value past tokio's limit is as good as no cap.
    let places = Arc::new(Semaphore::new(
        server.limits.max_connections.min(Semaphore::MAX_PERMITS),
    ));
    let mut backoff = None;
    loop {
        let accepted = tokio::select! {
            _ = server.cancel.cancelled() => return,
            a = listener.accept() => a,
        };
        let sock = match accepted {
            Ok((sock, _peer)) => {
                backoff = None;
                sock
            }
            // Out of descriptors, or a connection aborted before it was
            // taken: wait, so the loop never spins, and never past a stop.
            Err(_) => {
                bump(&server.counters.accept_errors);
                let wait = next_backoff(backoff);
                backoff = Some(wait);
                tokio::select! {
                    _ = server.cancel.cancelled() => return,
                    _ = tokio::time::sleep(wait) => continue,
                }
            }
        };
        // The place is taken before the task exists, so a connection over
        // the cap holds nothing: it is closed at once, with nothing sent.
        let Some(place) = admit(&places) else {
            bump(&server.counters.connections_refused_cap);
            drop(sock);
            continue;
        };
        bump(&server.counters.connections_accepted);
        let conn = setup(sock, &server);
        tokio::spawn(async move {
            // Freed only once the connection's socket is closed.
            let _place = place;
            connection(conn).await;
        });
    }
}

/// The first wait after a failed `accept`.
const ACCEPT_BACKOFF_MIN: Duration = Duration::from_millis(50);

/// The longest wait after repeated `accept` failures.
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(1);

/// The wait after an `accept` failure, given the previous one: 50 ms
/// first, doubling to at most 1 s.
fn next_backoff(previous: Option<Duration>) -> Duration {
    previous.map_or(ACCEPT_BACKOFF_MIN, |d| {
        d.saturating_mul(2).min(ACCEPT_BACKOFF_MAX)
    })
}

/// A place under the cap for a connection just accepted, or `None` when
/// `max_connections` are open.
fn admit(places: &Arc<Semaphore>) -> Option<OwnedSemaphorePermit> {
    Arc::clone(places).try_acquire_owned().ok()
}

/// A connection admitted under the cap, before its task starts.
struct Conn {
    sock: TcpStream,
    server: Arc<Server>,
    /// Ends this connection alone; a child of the server's, so `stop()`
    /// ends every connection.
    cancel: CancellationToken,
}

/// Every admitted socket passes through here before its task is spawned.
fn setup(sock: TcpStream, server: &Arc<Server>) -> Conn {
    Conn {
        sock,
        server: Arc::clone(server),
        cancel: server.cancel.child_token(),
    }
}

/// One connection: the TLS handshake when the server has a certificate,
/// then HTTP until the client leaves, a limit ends it, or the server stops.
async fn connection(conn: Conn) {
    let Conn {
        sock,
        server,
        cancel,
    } = conn;
    let sock = StallGuard::new(
        sock,
        server.limits.write_timeout,
        cancel.clone(),
        Arc::clone(&server.counters),
    );
    #[cfg(feature = "tls")]
    if let Some(acceptor) = server.acceptor.clone() {
        // The handshake gets its own `request_timeout`; hyper's head timer
        // starts only once it is done.
        let handshake = tokio::time::timeout(server.limits.request_timeout, acceptor.accept(sock));
        let done = tokio::select! {
            _ = cancel.cancelled() => return,
            r = handshake => r,
        };
        // A handshake that fails or runs out of time drops the connection.
        match done {
            Ok(Ok(tls)) => serve_conn(tls, server, &cancel).await,
            Ok(Err(_)) => bump(&server.counters.tls_handshake_failures),
            Err(_) => bump(&server.counters.request_timeouts),
        }
        return;
    }
    serve_conn(sock, server, &cancel).await;
}

/// hyper adds the head deadline to the clock, which panics past `Instant`'s
/// range; a longer timeout is as good as this one, and tokio's own timers
/// stop at the same bound.
const FAR_FUTURE: Duration = Duration::from_secs(86_400 * 365 * 30);

/// The one serve path for TLS and plain connections. hyper's head timer
/// bounds each request head, and also the idle time before the next one on
/// a keep-alive connection; a head over the limits gets hyper's 431.
async fn serve_conn<I>(io: I, server: Arc<Server>, cancel: &CancellationToken)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let limits = server.limits;
    let counters = Arc::clone(&server.counters);
    let svc = service_fn(move |req| {
        let server = Arc::clone(&server);
        async move { Ok::<_, Infallible>(serve(req, &server).await) }
    });
    let served = http1::Builder::new()
        // A client's end of its side does not end a response: one that
        // shuts its side and reads nothing stalls the writer like any other.
        .half_close(true)
        .timer(TokioTimer::new())
        .header_read_timeout(limits.request_timeout.min(FAR_FUTURE))
        .max_header_size(limits.max_header_bytes)
        .max_headers(limits.max_headers)
        .serve_connection(TokioIo::new(io), svc);
    let ended = tokio::select! {
        _ = cancel.cancelled() => return,
        r = served => r,
    };
    // hyper's own timer is the only timeout it reports; a write stall is
    // counted where it is seen.
    if let Err(e) = ended {
        if e.is_timeout() {
            bump(&counters.request_timeouts);
        } else if e.is_parse_too_large() {
            bump(&counters.heads_too_large);
        }
    }
}

/// The connection's socket, under TLS when the server has TLS. A write or
/// flush that makes no progress for `write_timeout` fails with `TimedOut`.
/// A connection that ends that way, or is still open when the server stops,
/// is reset on drop rather than closed: the kernel would otherwise hold its
/// unsent bytes until the client leaves, outside the cap.
struct StallGuard {
    sock: TcpStream,
    write_timeout: Duration,
    /// Armed while the client takes nothing.
    stall: Option<Pin<Box<Sleep>>>,
    fired: bool,
    cancel: CancellationToken,
    counters: Arc<Counters>,
}

impl StallGuard {
    fn new(
        sock: TcpStream,
        write_timeout: Duration,
        cancel: CancellationToken,
        counters: Arc<Counters>,
    ) -> Self {
        Self {
            sock,
            write_timeout,
            stall: None,
            fired: false,
            cancel,
            counters,
        }
    }

    /// Every write and flush result passes through here: progress clears
    /// the stall, `Pending` arms it, and once it has run out the write
    /// fails.
    fn progress<T>(
        &mut self,
        cx: &mut Context<'_>,
        polled: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if polled.is_ready() {
            self.stall = None;
            return polled;
        }
        let timeout = self.write_timeout;
        let stall = self
            .stall
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        if stall.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        self.fired = true;
        bump(&self.counters.write_timeouts);
        Poll::Ready(Err(write_stalled()))
    }
}

fn write_stalled() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "the client took nothing for write_timeout",
    )
}

impl AsyncRead for StallGuard {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.sock).poll_read(cx, buf)
    }
}

impl AsyncWrite for StallGuard {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.fired {
            return Poll::Ready(Err(write_stalled()));
        }
        let polled = Pin::new(&mut self.sock).poll_write(cx, buf);
        self.progress(cx, polled)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.fired {
            return Poll::Ready(Err(write_stalled()));
        }
        let polled = Pin::new(&mut self.sock).poll_write_vectored(cx, bufs);
        self.progress(cx, polled)
    }

    fn is_write_vectored(&self) -> bool {
        self.sock.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.fired {
            return Poll::Ready(Err(write_stalled()));
        }
        let polled = Pin::new(&mut self.sock).poll_flush(cx);
        self.progress(cx, polled)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.sock).poll_shutdown(cx)
    }
}

impl Drop for StallGuard {
    fn drop(&mut self) {
        if self.fired || self.cancel.is_cancelled() {
            let _ = self.sock.set_zero_linger();
        }
    }
}

/// Per-request handler.
async fn serve(req: Request<Incoming>, server: &Server) -> Response<ResponseBody> {
    let state = &server.state;
    // Auth check (if configured) — runs before routing so every route is
    // covered, including the playlist endpoint.
    if let Some((user, pass)) = &server.basic_auth {
        let header = req
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        if !check_basic_auth(user, pass, header) {
            bump(&server.counters.auth_rejected);
            return Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(WWW_AUTHENTICATE, r#"Basic realm="tst-hls""#)
                .body(ResponseBody::whole(Bytes::from_static(b"Unauthorized")))
                .unwrap();
        }
    }

    match route(req.method(), req.uri().path()) {
        Route::Playlist => {
            let pl = {
                let s = state.lock().expect("HlsPublisher poisoned");
                // A VOD playlist must not change once served (RFC 8216
                // section 4.3.3.5), so none exists until finish.
                if s.segmenter.mode() == HlsMode::Vod && !s.finished {
                    None
                } else {
                    Some(playlist::render(&s.segmenter, s.finished))
                }
            };
            let Some(pl) = pl else {
                return Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(ResponseBody::whole(Bytes::new()))
                    .unwrap();
            };
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/vnd.apple.mpegurl")
                .body(ResponseBody::whole(pl))
                .unwrap()
        }
        Route::Segment(name) => {
            // Resolve under the lock, then release it before doing I/O.
            let dir = {
                let s = state.lock().expect("HlsPublisher poisoned");
                s.segmenter.serve_lookup(&name)
            };
            let opened = match dir {
                Some(d) => d.open_read(&name).and_then(ResponseBody::file),
                None => Err(std::io::ErrorKind::NotFound.into()),
            };
            match opened {
                Ok(body) => Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, "video/mp2t")
                    .body(body)
                    .unwrap(),
                // Not in known set, or grace-purge race: both map to 404.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(ResponseBody::whole(Bytes::from_static(b"Not Found")))
                    .unwrap(),
                // Out of descriptors, or a permission: the segment is not
                // gone, so a 404 would mislead a player.
                Err(_) => Response::builder()
                    .status(StatusCode::SERVICE_UNAVAILABLE)
                    .body(ResponseBody::whole(Bytes::from_static(
                        b"Service Unavailable",
                    )))
                    .unwrap(),
            }
        }
        Route::NotFound => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(ResponseBody::whole(Bytes::from_static(b"Not Found")))
            .unwrap(),
    }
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
    }
}
