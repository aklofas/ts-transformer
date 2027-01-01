//! Internal hyper 1.x HTTP server (serves /playlist.m3u8 + /segment_*.ts).
//!
//! The server runs on one thread named `tst-hls` that owns a current-thread
//! tokio runtime, owned by [`HlsPublisher`]. Serving is single-threaded: a
//! segment read or a segment cut delays the other connections for its
//! duration.
//! Callers see only the sync `Publisher` API.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_METHOD, AUTHORIZATION, CACHE_CONTROL,
    CONTENT_TYPE, EXPIRES, HeaderValue, ORIGIN, VARY, WWW_AUTHENTICATE,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::time::{Instant, Sleep};
use tokio_util::sync::CancellationToken;
use tst_core::net::Source;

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
/// GET and HEAD are routed alike (hyper leaves the body off a response to
/// HEAD); every other method maps to `NotFound` (→ 404).
/// The `path` argument is the raw, percent-encoded URI path as delivered by
/// hyper — `%2F` sequences are intentionally left encoded so they never act
/// as real path separators in a lookup key.
pub(crate) fn route(method: &hyper::Method, path: &str) -> Route {
    if method != hyper::Method::GET && method != hyper::Method::HEAD {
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

/// How long a cache may keep a segment: the target duration times one more
/// than the window, in every mode. A publisher started again in the same
/// directory uses the same names for other segments, so nothing longer is
/// safe, not even where no segment is ever removed. At most 2^31 seconds,
/// what a cache reads a larger value as (RFC 9111 section 1.2.2).
pub(crate) fn segment_max_age(target_secs: u64, window: usize) -> Duration {
    let secs = target_secs.saturating_mul((window as u64).saturating_add(1));
    Duration::from_secs(secs.min(1 << 31))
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
    #[cfg(test)]
    holders: Holders,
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
        cors_origin: Option<String>,
        segment_max_age: Duration,
        #[cfg(feature = "tls")] tls_config: Option<Arc<rustls::ServerConfig>>,
    ) -> Result<Self, HlsError> {
        let cors_origin = cors_origin
            .map(|o| HeaderValue::from_str(&o))
            .transpose()
            .map_err(|e| HlsError::InvalidConfig(format!("cors_origin: {e}")))?;
        let cancel = CancellationToken::new();
        let counters = Arc::new(Counters::default());
        let server = Arc::new(Server {
            state,
            basic_auth,
            limits,
            cors_origin,
            segment_max_age,
            cancel: cancel.clone(),
            counters: Arc::clone(&counters),
            #[cfg(feature = "tls")]
            acceptor: tls_config.map(tokio_rustls::TlsAcceptor::from),
        });

        let holders: Holders = Arc::default();
        #[cfg(test)]
        let held_by_handle = Arc::clone(&holders);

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
                        let l = listen(bind)?;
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
                    accept_loop(listener, server, holders).await;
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
            #[cfg(test)]
            holders: held_by_handle,
        })
    }

    pub(crate) fn local_addr(&self) -> std::net::SocketAddr {
        self.local_addr
    }

    pub(crate) fn stats(&self) -> HlsServerStats {
        self.counters.snapshot()
    }

    pub(crate) fn stats_handle(&self) -> crate::stats::HlsServerStatsHandle {
        crate::stats::HlsServerStatsHandle::new(Arc::clone(&self.counters))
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
    connections_evicted: AtomicU64,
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
            connections_evicted: read(&self.connections_evicted),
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
    cors_origin: Option<HeaderValue>,
    /// How long a cache may keep a segment.
    segment_max_age: Duration,
    cancel: CancellationToken,
    counters: Arc<Counters>,
    #[cfg(feature = "tls")]
    acceptor: Option<tokio_rustls::TlsAcceptor>,
}

/// How many connections the system is asked to hold until the server
/// accepts them. At `max_connections`, after a newcomer has taken a place,
/// the connection whose place was taken gets a turn to close before the next
/// is accepted, so clients that connect faster than the server takes them fill
/// this queue, and a client that finds it full has its connect answered
/// only when it is repeated, a second or more later. The system may cut
/// the length (Linux: to `net.core.somaxconn`; macOS: to
/// `kern.ipc.somaxconn`).
const LISTEN_QUEUE: u32 = 4096;

/// The server's listening socket on `bind`.
fn listen(bind: std::net::SocketAddr) -> io::Result<TcpListener> {
    let socket = if bind.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    // As `TcpListener::bind` does: an address in use on Windows is not
    // taken from its holder.
    #[cfg(not(windows))]
    socket.set_reuseaddr(true)?;
    socket.bind(bind)?;
    socket.listen(LISTEN_QUEUE)
}

async fn accept_loop(listener: TcpListener, server: Arc<Server>, holders: Holders) {
    // A value past tokio's limit is as good as no cap.
    let places = Arc::new(Semaphore::new(
        size(server.limits.max_connections).min(Semaphore::MAX_PERMITS),
    ));
    let floor = EVICTABLE_STALL.min(server.limits.write_timeout / 2);
    let mut backoff = None;
    let mut look = tokio::time::interval(LOOK_EVERY);
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let accepted = tokio::select! {
            _ = server.cancel.cancelled() => return,
            // While every place is held, what each client has taken is
            // read, so a newcomer knows which have taken nothing for long.
            _ = look.tick(), if places.available_permits() == 0 => {
                unpoisoned(&holders).look(Instant::now());
                continue;
            }
            a = listener.accept() => a,
        };
        let (sock, source) = match accepted {
            Ok((sock, peer)) => {
                backoff = None;
                (sock, Source::of(peer.ip()))
            }
            Err(e) => {
                bump(&server.counters.accept_errors);
                if one_connection_failed(&e) {
                    continue;
                }
                // Out of descriptors or memory: wait, so the loop never
                // spins, and never past a stop.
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
        let mut taken_over = false;
        let place = match admit(&places).or_else(|| {
            taken_over = unpoisoned(&holders).free_taken();
            admit(&places)
        }) {
            Some(place) => place,
            None => match take_place(&holders, floor, source) {
                Some(place) => {
                    bump(&server.counters.connections_evicted);
                    taken_over = true;
                    place
                }
                None => {
                    bump(&server.counters.connections_refused_cap);
                    drop(sock);
                    continue;
                }
            },
        };
        bump(&server.counters.connections_accepted);
        let conn = setup(sock, &server);
        let holder = unpoisoned(&holders).join(Arc::clone(&conn.activity), source, Some(place));
        let leave = Leave(Arc::clone(&holders), holder);
        tokio::spawn(async move {
            // The place is freed only once the connection's socket is
            // closed, unless a newcomer has taken it.
            let _leave = leave;
            connection(conn).await;
        });
        if taken_over {
            // A connection whose place was taken or freed closes its socket
            // only when its task runs: without this, newcomers accepted
            // back to back would leave as many sockets open beyond the cap.
            tokio::task::yield_now().await;
        }
    }
}

/// A connection that holds a place.
struct Holder {
    activity: Arc<Activity>,
    source: Source,
    /// How many places its source holds: one count for all the source's
    /// holders, changed only under the holders' lock, so a newcomer reads
    /// it without looking the source up.
    places: Arc<AtomicUsize>,
    /// Its place, until the connection ends or a newcomer takes it.
    place: Mutex<Option<OwnedSemaphorePermit>>,
}

/// The connections that hold a place, oldest first, and the count of
/// places of each source; a source that holds none has no entry. The two
/// change together, under the one lock.
#[derive(Default)]
struct Held {
    list: VecDeque<Arc<Holder>>,
    per_source: HashMap<Source, Arc<AtomicUsize>>,
}

type Holders = Arc<Mutex<Held>>;

/// How a connection whose place a newcomer takes ends.
#[derive(Debug, PartialEq, Eq)]
enum Taking {
    /// It waits for a request ([`Activity::idle`]): it is closed.
    Idle,
    /// Its client has taken nothing for [`EVICTABLE_STALL`] (or half of
    /// `write_timeout`, when shorter) while the server has bytes for it
    /// ([`Activity::stalled_since`]): it is reset, and what it was sent is
    /// cut.
    Stalled,
}

impl Held {
    /// A connection from `source` takes `place`: its holder, last in the
    /// list and counted for its source.
    fn join(
        &mut self,
        activity: Arc<Activity>,
        source: Source,
        place: Option<OwnedSemaphorePermit>,
    ) -> Arc<Holder> {
        let places = Arc::clone(self.per_source.entry(source).or_default());
        places.fetch_add(1, Ordering::Relaxed);
        let holder = Arc::new(Holder {
            activity,
            source,
            places,
            place: Mutex::new(place),
        });
        self.list.push_back(Arc::clone(&holder));
        holder
    }

    /// Takes the holder at `at` out of the list and out of its source's
    /// count.
    fn remove(&mut self, at: usize) -> Option<Arc<Holder>> {
        let holder = self.list.remove(at)?;
        // Every holder in the list counts one: the count is at least one.
        if holder.places.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.per_source.remove(&holder.source);
        }
        Some(holder)
    }

    #[cfg(test)]
    fn places_of(&self, source: Source) -> usize {
        self.per_source
            .get(&source)
            .map_or(0, |n| n.load(Ordering::Relaxed))
    }

    /// The most places one source holds.
    fn most(&self) -> Option<usize> {
        self.per_source
            .values()
            .map(|n| n.load(Ordering::Relaxed))
            .max()
    }

    /// Frees the place of one connection the server has ended whose client
    /// has taken every byte ([`Activity::ended_and_taken`]), and closes it:
    /// the oldest, as a newcomer needs one place, and every other such
    /// connection is read on for the rest of its [`LINGER_READ_ON`]. A
    /// linger looks at the kernel's count only every [`LINGER_POLL`] and
    /// then reads on for up to [`LINGER_READ_ON`], so a newcomer at the cap
    /// would otherwise be refused a place about to be freed, as when a
    /// client reads its whole response and connects again at once. Whether
    /// it freed one.
    fn free_taken(&mut self) -> bool {
        let taken = |holder: &Arc<Holder>| holder.activity.ended_and_taken();
        let Some(holder) = self
            .list
            .iter()
            .position(taken)
            .and_then(|at| self.remove(at))
        else {
            return false;
        };
        unpoisoned(&holder.place).take();
        // Its socket goes with its place: the linger ends now.
        holder.activity.evict.cancel();
        true
    }

    /// Notes what each client has taken ([`Activity::note_taken`]).
    fn look(&self, now: Instant) {
        for holder in &self.list {
            if let Some(bytes) = holder.activity.taken() {
                holder.activity.note_taken(bytes, now);
            }
        }
    }

    /// At the cap, the connection a newcomer from `newcomer` takes the place
    /// of: the oldest idle connection of the source that holds the most
    /// places among the sources with one, ties going to the source of the
    /// oldest; failing that, the connection stalled longest of the source
    /// that holds the most places among the sources other than the
    /// newcomer's with one, ties going to the source of the one stalled
    /// longest. A newcomer never cuts a response of its own source, so
    /// clients that connect again and again cannot take each other's places
    /// before others can. A connection whose source cannot win is not asked.
    fn to_take(&self, now: Instant, floor: Duration, newcomer: Source) -> Option<(usize, Taking)> {
        self.oldest_idle().map(|at| (at, Taking::Idle)).or_else(|| {
            self.longest_stalled(now, floor, newcomer)
                .map(|at| (at, Taking::Stalled))
        })
    }

    fn oldest_idle(&self) -> Option<usize> {
        let most = self.most()?;
        // (places of its source, position)
        let mut best: Option<(usize, usize)> = None;
        for (at, holder) in self.list.iter().enumerate() {
            let places = holder.places.load(Ordering::Relaxed);
            if best.is_some_and(|(more, _)| places <= more) {
                continue;
            }
            if holder.activity.idle() {
                best = Some((places, at));
                if places == most {
                    // No later one can come before it.
                    break;
                }
            }
        }
        best.map(|(_, at)| at)
    }

    fn longest_stalled(&self, now: Instant, floor: Duration, newcomer: Source) -> Option<usize> {
        // (places of its source, stalled since, position)
        let mut best: Option<(usize, Instant, usize)> = None;
        for (at, holder) in self.list.iter().enumerate() {
            let places = holder.places.load(Ordering::Relaxed);
            if holder.source == newcomer || best.is_some_and(|(more, _, _)| places < more) {
                continue;
            }
            let Some(since) = holder.activity.stalled_since(now, floor) else {
                continue;
            };
            if best.is_none_or(|(more, longest, _)| places > more || since < longest) {
                best = Some((places, since, at));
            }
        }
        best.map(|(_, _, at)| at)
    }
}

/// Takes a holder out of the list when its task ends, and frees its place.
struct Leave(Holders, Arc<Holder>);

impl Drop for Leave {
    fn drop(&mut self) {
        let mut held = unpoisoned(&self.0);
        if let Some(at) = held.list.iter().position(|h| Arc::ptr_eq(h, &self.1)) {
            held.remove(at);
        }
    }
}

/// Nothing panics while these locks are held; a poisoned one is taken as
/// it is, never by a panic in a drop.
fn unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// At the cap, the place of the connection [`Held::to_take`] names goes to
/// the newcomer from `newcomer`: an idle one is closed, a stalled one reset.
/// `None` when there is none.
fn take_place(
    holders: &Holders,
    floor: Duration,
    newcomer: Source,
) -> Option<OwnedSemaphorePermit> {
    let mut held = unpoisoned(holders);
    let (at, taking) = held.to_take(Instant::now(), floor, newcomer)?;
    let taken = held.remove(at)?;
    match taking {
        Taking::Idle => taken.activity.evict.cancel(),
        Taking::Stalled => taken.activity.cut.cancel(),
    }
    unpoisoned(&taken.place).take()
}

/// Whether a failed `accept` failed for the one connection it was taking (a
/// connection reset or aborted while it waited, one that came out of the
/// queue without an address, a network error Linux passes on from it, a
/// signal): the next `accept` is tried at once. Any other failure, such as
/// running out of descriptors or memory, waits.
fn one_connection_failed(e: &io::Error) -> bool {
    use io::ErrorKind::*;
    // macOS hands out a connection reset in an IPv6 listener's queue
    // without an address. That error is made above the system and has no
    // code of its own; a listening socket's lasting `EINVAL` has one.
    if e.kind() == InvalidInput && e.raw_os_error().is_none() {
        return true;
    }
    // The rest of the network errors accept(2) lists for TCP, which have
    // no kind of their own.
    #[cfg(target_os = "linux")]
    if matches!(
        e.raw_os_error(),
        Some(libc::EPROTO | libc::ENOPROTOOPT | libc::EHOSTDOWN | libc::ENONET | libc::EOPNOTSUPP)
    ) {
        return true;
    }
    matches!(
        e.kind(),
        ConnectionAborted
            | ConnectionReset
            | ConnectionRefused
            | HostUnreachable
            | NetworkUnreachable
            | NetworkDown
            | Interrupted
    )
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
    activity: Arc<Activity>,
}

/// What a connection's task, its HTTP service and the accept loop share.
struct Activity {
    /// Responses in progress: from a request's arrival until hyper drops
    /// its response's body.
    responding: AtomicUsize,
    /// Counts the runs of responses: one begins at a request that finds
    /// none in progress.
    runs: AtomicU64,
    /// Ends the connection with a close: its place went to a newcomer,
    /// while it was idle or once its client had taken every byte
    /// ([`Held::free_taken`]). A child of the connection's own cancel, so
    /// the server's stop ends it too.
    evict: CancellationToken,
    /// Ends the connection with a reset: its place went to a newcomer while
    /// its client took nothing. The connection's own cancel, which the
    /// server's stop fires too.
    cut: CancellationToken,
    /// The bytes the server has handed the kernel.
    written: AtomicU64,
    /// What the client had taken when last seen ([`Activity::stalled_since`]).
    took: Mutex<Option<Took>>,
    /// hyper, or TLS under it, may hold bytes not yet handed to the
    /// kernel: set by every write, cleared by a flush, which each layer
    /// passes down only once it has handed on every byte it held. hyper
    /// drops a response's body with up to its write buffer of the response
    /// still to write.
    unflushed: AtomicBool,
    /// The server has ended the connection: it lingers, or its socket is
    /// closed.
    ended: AtomicBool,
    /// The connection's socket is closed, or about to be.
    closed: AtomicBool,
    /// Its linger has found that the client has taken every byte, and
    /// reads on what the client sends ([`LINGER_READ_ON`]).
    read_on: AtomicBool,
    /// The connection's socket, open until `closed`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fd: std::os::fd::RawFd,
}

/// What a client had taken of its connection, and since when it has taken
/// no more.
#[derive(Clone, Copy)]
struct Took {
    bytes: u64,
    since: Instant,
}

/// How long a client must have taken nothing while the server has bytes for
/// it before a newcomer at the cap may take its connection's place, or half
/// of `write_timeout` when that is shorter: a write stalled for
/// `write_timeout` resets the connection anyway, and the place it frees
/// goes to whoever connects first, so a newcomer must find the stall
/// before then. A client's kernel acknowledges in steps whose spacing
/// depends on the round trip: measured between two Linux network
/// namespaces with a 1 500-byte MTU, an application that reads 32 KiB a
/// second (`min_send_rate`'s default) left up to 4.0 s between two
/// acknowledgments at a round trip of about 0 ms, 10.8 s at 2 ms, 3.9 s at
/// 10 ms and 1.9 s at 40 ms, so at the cap such a reader on a short path
/// can lose its place; one behind a 285 kbit/s link left 0.15 s. Counting a
/// client as stalled only while its average since its response began is
/// also below `min_send_rate` would spare those readers, but it kept the
/// place of a client that took its opening buffer fill and then nothing
/// for 0.4 to 0.8 s longer, and with an 8 MiB receive buffer until
/// `write_timeout`.
const EVICTABLE_STALL: Duration = Duration::from_secs(3);

/// How often, while every place is held, what each client has taken is
/// read: a stall counts from at most this long after it began.
const LOOK_EVERY: Duration = Duration::from_millis(250);

impl Activity {
    fn new(sock: &TcpStream, cancel: &CancellationToken) -> Self {
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = sock;
        Self {
            responding: AtomicUsize::new(0),
            runs: AtomicU64::new(0),
            evict: cancel.child_token(),
            cut: cancel.clone(),
            written: AtomicU64::new(0),
            took: Mutex::new(None),
            unflushed: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            read_on: AtomicBool::new(false),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            fd: std::os::fd::AsRawFd::as_raw_fd(sock),
        }
    }

    fn responding(&self) -> bool {
        self.responding.load(Ordering::Relaxed) > 0
    }

    fn run(&self) -> u64 {
        self.runs.load(Ordering::Relaxed)
    }

    /// Whether the connection waits for its first request, or between two,
    /// with nothing of it in the kernel either way: no response in
    /// progress, not ended, no bytes of a response left above the kernel,
    /// no bytes from the client the server has not read, and, once the
    /// server has written to it, a count of zero bytes the client has not
    /// acknowledged. Where the kernel is not asked
    /// (neither Linux nor macOS), only a connection never written to is
    /// idle, and one whose request waits unread in the kernel is idle too.
    fn idle(&self) -> bool {
        !self.responding()
            && !self.ended.load(Ordering::Relaxed)
            && !self.unflushed.load(Ordering::Relaxed)
            && !self.has_unread()
            && !self.may_hold_bytes()
    }

    /// Whether bytes from the client wait in the kernel, not yet read: a
    /// request that came while the connection's task had not run since.
    /// hyper reads them at its next poll, so an attacker gains nothing by
    /// sending a few.
    fn has_unread(&self) -> bool {
        // The socket is open: the connection has not ended.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unread_fd(self.fd).is_some_and(|n| n > 0);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        false
    }

    fn may_hold_bytes(&self) -> bool {
        if self.written.load(Ordering::Relaxed) == 0 {
            return false;
        }
        // The socket is open: the connection has not ended.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unacknowledged_fd(self.fd) != Some(0);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        true
    }

    /// The bytes the client has taken of the connection, while the server
    /// has bytes for it; `None` when it has none. On Linux and macOS, the
    /// bytes the client's kernel has acknowledged (those written less the
    /// kernel's count of those it holds), while the kernel holds any;
    /// elsewhere, the bytes written, while a write has not been flushed
    /// through to the kernel.
    fn taken(&self) -> Option<u64> {
        if self.closed.load(Ordering::Relaxed) {
            return None;
        }
        let written = self.written.load(Ordering::Relaxed);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let held = unacknowledged_fd(self.fd)?;
            let holds = if self.ended.load(Ordering::Relaxed) {
                !all_taken(held)
            } else {
                held > 0
            };
            holds.then(|| written.saturating_sub(held as u64))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let holds =
                !self.ended.load(Ordering::Relaxed) && self.unflushed.load(Ordering::Relaxed);
            holds.then_some(written)
        }
    }

    /// Whether the server has ended the connection and its client has
    /// taken every byte: all its linger still does is read what the client
    /// sends, for up to [`LINGER_READ_ON`]. On every system the linger says
    /// so once it reads on. Before its look has found it (it looks every
    /// [`LINGER_POLL`]), the kernel's count says so where it is asked by
    /// descriptor (Linux and macOS), counted as the linger counts
    /// ([`all_taken`]: a client that keeps its socket open holds back its
    /// acknowledgement of the server's FIN for tens of milliseconds).
    fn ended_and_taken(&self) -> bool {
        if !self.ended.load(Ordering::Relaxed) || self.closed.load(Ordering::Relaxed) {
            return false;
        }
        if self.read_on.load(Ordering::Relaxed) {
            return true;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unacknowledged_fd(self.fd).is_some_and(all_taken);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        false
    }

    /// Notes that the client has taken `bytes` by `now`; the time it has
    /// taken nothing since moves only when it has taken more.
    fn note_taken(&self, bytes: u64, now: Instant) -> Took {
        let mut took = unpoisoned(&self.took);
        match *took {
            Some(was) if bytes <= was.bytes => was,
            _ => {
                let seen = Took { bytes, since: now };
                *took = Some(seen);
                seen
            }
        }
    }

    /// Since when the client has taken nothing, when that is at least
    /// `floor` and the server has bytes for it. What it has
    /// taken is read every [`LOOK_EVERY`] while every place is held, and
    /// when a newcomer looks for a place: "nothing since" counts from the
    /// last time the count was seen to grow, never from earlier.
    fn stalled_since(&self, now: Instant, floor: Duration) -> Option<Instant> {
        let took = self.note_taken(self.taken()?, now);
        (now.saturating_duration_since(took.since) >= floor).then_some(took.since)
    }
}

/// Holds a response in progress until dropped.
struct Responding(Arc<Activity>);

impl Responding {
    fn new(activity: &Arc<Activity>) -> Self {
        if activity.responding.fetch_add(1, Ordering::Relaxed) == 0 {
            activity.runs.fetch_add(1, Ordering::Relaxed);
        }
        Self(Arc::clone(activity))
    }
}

impl Drop for Responding {
    fn drop(&mut self) {
        self.0.responding.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A response body that holds its response in progress until hyper drops
/// it, its last byte handed to the connection or the connection ended.
struct Tracked {
    body: ResponseBody,
    _responding: Responding,
}

impl Body for Tracked {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        Pin::new(&mut self.get_mut().body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// The receive buffer set on every connection, in bytes: as large as the
/// largest request head, and the server takes no request body. The kernel's
/// own sizing can grow it to tens of megabytes for a client that sends on
/// while the server, whose response waits, reads nothing. What the kernel
/// holds can be more than this: Linux doubles the value (131 072 read back),
/// and another system may hold more too.
const RECV_BUFFER: usize = 64 * 1024;
const _: () = assert!(RECV_BUFFER as u64 >= crate::limits::MAX_HEADER_BYTES);

/// Every admitted socket passes through here before its task is spawned.
fn setup(sock: TcpStream, server: &Arc<Server>) -> Conn {
    // If this fails, the connection keeps the kernel's own sizing.
    let _ = socket2::SockRef::from(&sock).set_recv_buffer_size(RECV_BUFFER);
    set_send_buffer(&sock, server.limits.server_send_buffer());
    #[cfg(target_os = "macos")]
    allow_options_after_shutdown(&sock);
    let cancel = server.cancel.child_token();
    Conn {
        activity: Arc::new(Activity::new(&sock, &cancel)),
        sock,
        server: Arc::clone(server),
        cancel,
    }
}

/// Sets the socket's send buffer to `bytes`; 0 leaves the kernel's own
/// sizing. The call fails only on a descriptor that is not a socket.
fn set_send_buffer(sock: &TcpStream, bytes: u64) {
    if bytes > 0 {
        let _ = socket2::SockRef::from(sock).set_send_buffer_size(size(bytes));
    }
}

/// Lets the socket take options once both its directions are shut, which
/// macOS otherwise refuses (`EINVAL`, `sosetoptlock` in its
/// `uipc_socket.c`): the reset that ends a lingering connection whose client
/// has ended its side is such an option. The call fails only on a
/// descriptor that is not a socket.
#[cfg(target_os = "macos")]
fn allow_options_after_shutdown(sock: &TcpStream) {
    use std::os::fd::AsRawFd;
    /// `struct so_np_extensions` in macOS's `<sys/socket.h>`.
    #[repr(C)]
    struct NpExtensions {
        flags: u32,
        mask: u32,
    }
    /// `SONPX_SETOPTSHUT` there.
    const SETOPTSHUT: u32 = 1;
    let on = NpExtensions {
        flags: SETOPTSHUT,
        mask: SETOPTSHUT,
    };
    // SAFETY: `sock` keeps the descriptor open for the call, which reads
    // `len` bytes through the valid pointer.
    let _ = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NP_EXTENSIONS,
            (&on as *const NpExtensions).cast(),
            std::mem::size_of::<NpExtensions>() as libc::socklen_t,
        )
    };
}

/// A limit as the `usize` an allocation or a socket call takes. Every such
/// limit is bounded by `HttpLimits::validate` to what the platform's `usize`
/// holds.
fn size(limit: u64) -> usize {
    usize::try_from(limit).unwrap_or(usize::MAX)
}

/// One connection: the TLS handshake when the server has a certificate,
/// then HTTP until the client leaves, a limit ends it, or the server stops;
/// then, when the server ended it, the linger. The task's place is freed
/// only once this returns.
async fn connection(conn: Conn) {
    let Conn {
        sock,
        server,
        cancel,
        activity,
    } = conn;
    let (back, lingering) = oneshot::channel();
    let sock = StallGuard::new(
        sock,
        &server.limits,
        cancel.clone(),
        Arc::clone(&server.counters),
        Arc::clone(&activity),
        back,
    );
    let ended = handshake_and_serve(sock, &server, activity).await;
    // The guard comes back here unless it was reset or its socket failed.
    let mut guard = lingering.await.ok();
    if let Some(e) = ended {
        if e.is_timeout() {
            // hyper starts the head timer once a response is in the kernel:
            // a client still taking it is slow, not idle.
            let taking = guard
                .as_ref()
                .and_then(StallGuard::unacknowledged)
                .is_some_and(|n| n > 0);
            if !taking {
                bump(&server.counters.request_timeouts);
            }
        } else if e.is_parse_too_large() {
            bump(&server.counters.heads_too_large);
        }
    }
    if let Some(guard) = guard.as_mut() {
        guard.linger().await;
    }
}

/// The TLS handshake when the server has a certificate, then HTTP; the
/// error hyper ended the connection with, if any.
async fn handshake_and_serve(
    sock: StallGuard,
    server: &Arc<Server>,
    activity: Arc<Activity>,
) -> Option<hyper::Error> {
    #[cfg(feature = "tls")]
    if let Some(acceptor) = server.acceptor.clone() {
        // The handshake gets its own `request_timeout`; hyper's head timer
        // starts only once it is done.
        let handshake = tokio::time::timeout(server.limits.request_timeout, acceptor.accept(sock));
        let done = tokio::select! {
            biased;
            _ = activity.evict.cancelled() => return None,
            r = handshake => r,
        };
        // A handshake that fails or runs out of time drops the connection.
        match done {
            Ok(Ok(tls)) => return serve_conn(tls, Arc::clone(server), activity).await,
            Ok(Err(_)) => bump(&server.counters.tls_handshake_failures),
            Err(_) => bump(&server.counters.request_timeouts),
        }
        return None;
    }
    serve_conn(sock, Arc::clone(server), activity).await
}

/// hyper adds the head deadline to the clock, which panics past `Instant`'s
/// range; a longer timeout is as good as this one, and tokio's own timers
/// stop at the same bound.
const FAR_FUTURE: Duration = Duration::from_secs(86_400 * 365 * 30);

/// The one serve path for TLS and plain connections. hyper's head timer
/// bounds each request head, and also the idle time before the next one on
/// a keep-alive connection; a head over the limits gets hyper's 431. The
/// connection's socket is dropped by the time this returns.
async fn serve_conn<I>(io: I, server: Arc<Server>, activity: Arc<Activity>) -> Option<hyper::Error>
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let limits = server.limits;
    let evict = activity.evict.clone();
    let svc = service_fn(move |req| {
        let server = Arc::clone(&server);
        let responding = Responding::new(&activity);
        async move {
            let response = serve(req, &server).await;
            Ok::<_, Infallible>(response.map(|body| Tracked {
                body,
                _responding: responding,
            }))
        }
    });
    let served = http1::Builder::new()
        // A client's end of its side does not end a response: one that
        // shuts its side and reads nothing stalls the writer like any other.
        .half_close(true)
        .timer(TokioTimer::new())
        .header_read_timeout(limits.request_timeout.min(FAR_FUTURE))
        .max_header_size(size(limits.max_header_bytes))
        .max_headers(size(limits.max_headers))
        .serve_connection(TokioIo::new(io), svc);
    // hyper's own timer is the only timeout it reports; a write stall is
    // counted where it is seen. An eviction is seen before hyper is polled
    // again: an evicted connection begins no response.
    tokio::select! {
        biased;
        _ = evict.cancelled() => None,
        r = served => r.err(),
    }
}

/// The connection's socket from its admission to its end, under TLS when
/// the server has TLS, and the one place that decides how it ends
/// ([`StallGuard::ending`]):
///
/// - a write or flush that makes no progress for `write_timeout` fails with
///   `TimedOut`, and the connection is reset;
/// - a connection still open when the server stops is reset;
/// - one a newcomer took the place of is closed: it held nothing;
/// - one whose socket has failed (the client reset it) is closed;
/// - every other end lingers ([`StallGuard::linger`]): the kernel may still
///   hold bytes the client has not taken, and a close would leave them
///   there, outside the cap.
///
/// A lingering guard closes only once its client has taken every byte. One
/// that ends without that (its linger reset it, or it was dropped before
/// its linger ended, as when its task is dropped) is reset.
struct StallGuard {
    /// Taken only when the guard is dropped.
    sock: Option<TcpStream>,
    write_timeout: Duration,
    min_send_rate: u64,
    /// The most one write hands the kernel: `send_buffer`, unbounded when
    /// that is 0. A kernel that takes a whole write while it holds less than
    /// its buffer, as Windows appears to, then holds at most about twice the
    /// buffer, and takes a response in steps the rate rule can count: one
    /// large write it took at once would leave the next waiting while the
    /// client reads all of it, however fast.
    write_cap: usize,
    /// Armed while the client takes nothing.
    stall: Option<Pin<Box<Sleep>>>,
    /// Open while the client takes a response ([`StallGuard::keeps_pace`]).
    pace: Option<Pace>,
    activity: Arc<Activity>,
    /// The connection ends with a reset; every write fails from now on.
    reset: bool,
    /// A read, write or shutdown of the socket failed.
    failed: bool,
    /// A read gave no byte: the client has ended its side.
    client_ended: bool,
    /// The write side is shut.
    shut: bool,
    /// The linger ended with every byte taken.
    taken: bool,
    cancel: CancellationToken,
    counters: Arc<Counters>,
    /// Where the guard goes to linger; `None` once it lingers.
    back: Option<oneshot::Sender<StallGuard>>,
}

/// One window of the rate rule ([`StallGuard::keeps_pace`]).
struct Pace {
    /// The run of responses it belongs to.
    run: u64,
    began: Instant,
    /// Bytes handed to the kernel since `began`.
    written: usize,
}

/// Whether `taken` bytes in `elapsed` is less than `rate` bytes a second.
fn below_rate(taken: usize, elapsed: Duration, rate: u64) -> bool {
    (taken as u128) * 1_000_000_000 < (rate as u128) * elapsed.as_nanos()
}

/// How a connection ends, decided once, when its guard is dropped.
enum Ending {
    Reset,
    Close,
    Linger(oneshot::Sender<StallGuard>),
}

/// How often a lingering connection asks the kernel what it still holds.
const LINGER_POLL: Duration = Duration::from_millis(50);

/// The most a lingering connection reads and discards: four heads at the
/// default `max_header_bytes`. A client that sends more is reset.
const LINGER_DISCARD_CAP: usize = 64 * 1024;

/// How long a lingering connection whose client has taken every byte is
/// still read, for what the client sends, before it is closed: a close with
/// bytes from the client unread, or with more of them on their way, is a
/// reset, which can cost the client bytes its kernel has acknowledged and
/// its program has not read. A client that has ended its side is not waited
/// for. One that keeps its side open holds its place for this much longer,
/// unless a newcomer at the cap takes it. Before the close the server reads
/// what has arrived, without a wait: only a client whose bytes arrive after
/// that last read can be reset by the close. The server's stop does not wait
/// for that read: its runtime can drop the connection before it.
const LINGER_READ_ON: Duration = Duration::from_millis(250);

/// What ended a linger.
enum LingerEnd {
    /// The client has taken every byte, and has ended its side, or
    /// [`LINGER_READ_ON`] has passed since: the connection is closed.
    Taken,
    /// The kernel reports the connection gone: an error is pending on a
    /// socket it has closed (the client's reset, its own time-out); on
    /// macOS, the socket is closed with bytes the client never
    /// acknowledged; on Windows, a read fails; once the client has taken
    /// every byte, the shutdown of the server's side fails. On Linux and
    /// macOS an error that leaves the connection open, such as the one an
    /// ICMP unreachable leaves on Linux, does not end the linger; elsewhere
    /// every pending error does.
    Gone,
    /// The client took nothing for `write_timeout`, or less than
    /// `min_send_rate` over one.
    Stalled,
    /// The client sent more than [`LINGER_DISCARD_CAP`].
    Flooded,
    /// The server stopped, or a newcomer took the place of a connection
    /// whose client took nothing ([`Activity::cut`]) or had taken every
    /// byte ([`Activity::evict`]; that one is closed, what its client had
    /// sent read first).
    Stopped,
}

impl StallGuard {
    fn new(
        sock: TcpStream,
        limits: &HttpLimits,
        cancel: CancellationToken,
        counters: Arc<Counters>,
        activity: Arc<Activity>,
        back: oneshot::Sender<StallGuard>,
    ) -> Self {
        Self {
            sock: Some(sock),
            write_timeout: limits.write_timeout,
            min_send_rate: limits.min_send_rate,
            write_cap: match limits.server_send_buffer() {
                0 => usize::MAX,
                bytes => size(bytes),
            },
            stall: None,
            pace: None,
            activity,
            reset: false,
            failed: false,
            client_ended: false,
            shut: false,
            taken: false,
            cancel,
            counters,
            back: Some(back),
        }
    }

    fn sock(&mut self) -> &mut TcpStream {
        self.sock
            .as_mut()
            .expect("the socket leaves its guard only on drop")
    }

    /// Decides, once, how the connection ends.
    fn ending(&mut self) -> Ending {
        if self.reset || self.cancel.is_cancelled() {
            return Ending::Reset;
        }
        if self.activity.evict.is_cancelled() {
            return Ending::Close;
        }
        match self.back.take() {
            Some(back) if !self.failed => Ending::Linger(back),
            _ if self.failed || self.taken => Ending::Close,
            _ => Ending::Reset,
        }
    }

    /// The bytes the kernel holds that the client has not acknowledged.
    fn unacknowledged(&self) -> Option<usize> {
        let written = self.activity.written.load(Ordering::Relaxed);
        self.sock
            .as_ref()
            .and_then(|sock| unacknowledged(sock, written))
    }

    /// A connection the server has ended keeps its place until the client
    /// has taken every byte the kernel holds for it. Its write side is shut;
    /// what the client still sends is read and discarded, never parsed or
    /// answered; it is reset when the client takes nothing for
    /// `write_timeout` or less than `min_send_rate` over one (counted in
    /// `write_timeouts`), sends more than [`LINGER_DISCARD_CAP`], the server
    /// stops, or the kernel reports the connection gone; its end of its side
    /// ends only the reading. Where the system gives no count of the bytes
    /// held, the client's end of its side ends it with a close, and it is
    /// reset one `write_timeout` after it began.
    ///
    /// A client that has taken every byte may still be sending, or have
    /// sent what the server has not read, and a close then is a reset. So
    /// the reading goes on, within the same [`LINGER_DISCARD_CAP`], until
    /// the client's end of its side or for [`LINGER_READ_ON`], and the close
    /// follows; a newcomer at the cap that takes the place, or the server's
    /// stop, ends it at once. A client whose end the server has read is
    /// closed without that wait. Before the close the server reads what has
    /// arrived, without a wait: only a client whose bytes arrive after that
    /// last read can be reset by the close, which cuts nothing of its
    /// response. The server's stop does not wait for that read: its runtime
    /// can drop the connection before it.
    ///
    /// On Windows the write side stays open until the client has taken
    /// every byte: there the zero linger chooses only how the shutdown that
    /// `closesocket` starts itself goes ("the closesocket function
    /// implicitly causes a shutdown sequence to occur if it has not already
    /// happened", Winsock's "Graceful Shutdown, Linger Options, and Socket
    /// Closure"), so a connection shut first is closed in order, never
    /// reset. Its FIN follows once the client has taken every byte, when
    /// nothing is left for a reset to cut: from then on a connection that
    /// the server stops, or whose client sends too much, is closed in order
    /// too, but for what a close does with bytes of the client's left
    /// unread. Where the kernel gives no count
    /// (`SIO_TCP_INFO` came with Windows 10, version 1703) nothing would
    /// tell the server when to send it, so there the write side is shut as
    /// elsewhere, and the close after it is in order.
    async fn linger(&mut self) {
        let written = self.activity.written.load(Ordering::Relaxed);
        self.linger_on(cfg!(windows), |sock| unacknowledged(sock, written))
            .await;
    }

    /// [`StallGuard::linger`] in its form for Windows or for the other
    /// systems, with `count` for the bytes the kernel holds: every form,
    /// one without a count included, runs on every system in the tests.
    async fn linger_on(&mut self, windows: bool, count: impl Fn(&TcpStream) -> Option<usize>) {
        let shut_first = !windows || self.sock.as_ref().and_then(&count).is_none();
        if !self.shut && shut_first {
            if self.sock().shutdown().await.is_err() {
                self.failed = true;
                return;
            }
            self.shut = true;
        }
        let Some(sock) = self.sock.as_ref() else {
            return;
        };
        let rule = Rule {
            write_timeout: self.write_timeout,
            min_send_rate: self.min_send_rate,
        };
        let ended = self.client_ended;
        let activity = &self.activity;
        match linger_until(sock, windows, count, ended, &mut self.shut, rule, activity).await {
            LingerEnd::Taken => self.taken = true,
            LingerEnd::Stopped => {}
            LingerEnd::Gone => self.reset = true,
            LingerEnd::Stalled => {
                self.reset = true;
                bump(&self.counters.write_timeouts);
            }
            LingerEnd::Flooded => self.reset = true,
        }
    }

    /// Every write and flush result passes through here, with what the
    /// write handed the kernel: progress clears the stall, `Pending` arms
    /// it, and once it has run out the write fails; so does one that finds
    /// the client below `min_send_rate`.
    fn progress<T>(
        &mut self,
        cx: &mut Context<'_>,
        polled: Poll<io::Result<T>>,
        wrote: usize,
    ) -> Poll<io::Result<T>> {
        if polled.is_ready() {
            self.stall = None;
            if let Poll::Ready(Err(_)) = &polled {
                self.failed = true;
                return polled;
            }
            if !self.keeps_pace(wrote) {
                return self.too_slow();
            }
            return polled;
        }
        let timeout = self.write_timeout;
        let stall = self
            .stall
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        if stall.as_mut().poll(cx).is_pending() {
            if !self.keeps_pace(0) {
                return self.too_slow();
            }
            return Poll::Pending;
        }
        self.reset = true;
        bump(&self.counters.write_timeouts);
        Poll::Ready(Err(write_stalled()))
    }

    /// Whether the client takes its response at `min_send_rate`, asked at
    /// each write and flush made while a response's body is held. A window
    /// opens at the first such write of a run of responses (requests that
    /// follow one another with a body always held); once it has lasted
    /// `write_timeout` it is judged on the bytes the kernel took from the
    /// server in it, and the next opens. The time between runs counts for
    /// nothing, nor do the writes hyper makes after it has dropped a body.
    fn keeps_pace(&mut self, wrote: usize) -> bool {
        if self.min_send_rate == 0 || !self.activity.responding() {
            return true;
        }
        let run = self.activity.run();
        let now = Instant::now();
        let Some(pace) = self.pace.as_mut().filter(|p| p.run == run) else {
            self.pace = Some(Pace {
                run,
                began: now,
                written: 0,
            });
            return true;
        };
        pace.written = pace.written.saturating_add(wrote);
        let elapsed = now.saturating_duration_since(pace.began);
        if elapsed < self.write_timeout {
            return true;
        }
        if below_rate(pace.written, elapsed, self.min_send_rate) {
            return false;
        }
        pace.began = now;
        pace.written = 0;
        true
    }

    fn too_slow<T>(&mut self) -> Poll<io::Result<T>> {
        self.reset = true;
        bump(&self.counters.write_timeouts);
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the client took less than min_send_rate over write_timeout",
        )))
    }
}

/// The two rules a lingering client is held to.
#[derive(Clone, Copy)]
struct Rule {
    write_timeout: Duration,
    min_send_rate: u64,
}

/// The linger's wait (see [`StallGuard::linger`]) on a socket whose write
/// side is shut (`shut`; open on Windows until the client has taken every
/// byte). The connection's `evict` ends it: the server's stop, or a newcomer
/// that takes the connection's place.
async fn linger_until(
    sock: &TcpStream,
    windows: bool,
    count: impl Fn(&TcpStream) -> Option<usize>,
    mut client_ended: bool,
    shut: &mut bool,
    rule: Rule,
    activity: &Activity,
) -> LingerEnd {
    let timeout = rule.write_timeout.min(FAR_FUTURE);
    let mut deadline = tokio::time::Instant::now() + timeout;
    let mut held = count(sock);
    // The rate rule's window: when it began and what the kernel held then.
    let mut window = (tokio::time::Instant::now(), held);
    let mut discarded = 0usize;
    let mut buf = [0u8; 4096];
    // Once the client has taken every byte: until when it is still read.
    let mut read_on_until = None;
    loop {
        // Once at most the server's FIN is left, the client has taken every
        // byte. A reset that came since the last look for one can make the
        // count on Windows fail, or read 0 (nothing is in flight any more).
        if read_on_until.is_none() && held.map_or(client_ended, all_taken) {
            if reset_pending(sock, windows) {
                return LingerEnd::Gone;
            }
            // Its end read, the client has sent all it will.
            if client_ended {
                return LingerEnd::Taken;
            }
            // It fails only on a connection the kernel has ended.
            if !*shut {
                let write_side = std::net::Shutdown::Write;
                if socket2::SockRef::from(sock).shutdown(write_side).is_err() {
                    return LingerEnd::Gone;
                }
                *shut = true;
            }
            read_on_until = Some(tokio::time::Instant::now() + LINGER_READ_ON);
            // A newcomer at the cap may take the place from here on.
            activity.read_on.store(true, Ordering::Relaxed);
        }
        let now = tokio::time::Instant::now();
        let wake = match (read_on_until, held) {
            (Some(until), _) if now >= until => {
                // A pass that comes late has read one piece of what the
                // client sent in time: the rest is read before the close.
                return if discard_arrived(sock, &mut buf, &mut discarded) {
                    LingerEnd::Taken
                } else {
                    LingerEnd::Flooded
                };
            }
            (Some(until), _) => until,
            (None, _) if now >= deadline => return LingerEnd::Stalled,
            // The kernel tells nobody when the client takes a byte: ask it.
            (None, Some(_)) => deadline.min(now + LINGER_POLL),
            (None, None) => deadline,
        };
        tokio::select! {
            // In this order: a newcomer that has taken the place, or the
            // server's stop, ends the linger before more of the client's
            // input is read and before the timer, however fast a client
            // sends.
            biased;
            // The server's stop fires it too.
            _ = activity.evict.cancelled() => {
                // A close follows when a newcomer has the place: what has
                // arrived is read first.
                return if discard_arrived(sock, &mut buf, &mut discarded) {
                    LingerEnd::Stopped
                } else {
                    LingerEnd::Flooded
                };
            }
            r = sock.readable(), if !client_ended => {
                if r.is_err() {
                    return LingerEnd::Gone;
                }
                match sock.try_read(&mut buf) {
                    Ok(0) => client_ended = true,
                    Ok(n) => {
                        discarded += n;
                        if discarded > LINGER_DISCARD_CAP {
                            return LingerEnd::Flooded;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => return LingerEnd::Gone,
                }
            }
            _ = tokio::time::sleep_until(wake) => {}
        }
        // Every byte is taken: only the reading above goes on.
        if read_on_until.is_some() {
            if client_ended {
                return LingerEnd::Taken;
            }
            continue;
        }
        if reset_pending(sock, windows) {
            return LingerEnd::Gone;
        }
        let now_held = count(sock);
        // macOS sets no error for a reset that comes once the client has
        // ended its side (in `CLOSING` or `LAST_ACK`, `tcp_input.c`), and
        // its count keeps the bytes never acknowledged: closed with any is
        // gone. Closed with none, the client took every byte (above).
        if cfg!(target_os = "macos") && now_held != Some(0) && connection_ended(sock) {
            return LingerEnd::Gone;
        }
        let now = tokio::time::Instant::now();
        if let (Some(before), Some(after)) = (held, now_held)
            && after < before
        {
            deadline = now + timeout;
        }
        held = now_held;
        // What the client took over a whole window, where the kernel
        // counts it; a client that has taken every byte is let go above.
        let elapsed = now.saturating_duration_since(window.0);
        if rule.min_send_rate > 0 && elapsed >= timeout {
            if let (Some(before), Some(after)) = (window.1, now_held)
                && !all_taken(after)
                && below_rate(before.saturating_sub(after), elapsed, rule.min_send_rate)
            {
                return LingerEnd::Stalled;
            }
            window = (now, now_held);
        }
    }
}

/// Reads and discards what has arrived on a lingering `sock`, without a
/// wait, before a close: a close with input unread is a reset. Counts it in
/// `discarded`; whether that is still within [`LINGER_DISCARD_CAP`]. The
/// socket itself is asked: the runtime may not have heard of the bytes yet.
fn discard_arrived(sock: &TcpStream, buf: &mut [u8], discarded: &mut usize) -> bool {
    use std::io::Read as _;
    let raw = socket2::SockRef::from(sock);
    while let Ok(n @ 1..) = (&*raw).read(buf) {
        *discarded += n;
        if *discarded > LINGER_DISCARD_CAP {
            return false;
        }
    }
    true
}

/// Whether the kernel reports `sock`'s connection gone. A pending error that
/// leaves the connection open (on Linux, the soft error an ICMP unreachable
/// leaves) is cleared by this look, and the linger goes on.
///
/// Windows sets no pending error for a reset that comes while no call is in
/// progress; a read finds it ("If the connection has been reset, a recv will
/// fail with the error WSAECONNRESET", Winsock's `recv`), here a peek, which
/// leaves what the client sent for the linger to count.
fn reset_pending(sock: &TcpStream, windows: bool) -> bool {
    if windows {
        let peeked = socket2::SockRef::from(sock).peek(&mut [std::mem::MaybeUninit::uninit(); 1]);
        if matches!(peeked, Err(e) if e.kind() != io::ErrorKind::WouldBlock) {
            return true;
        }
    }
    !matches!(sock.take_error(), Ok(None)) && connection_ended(sock)
}

/// Whether a count from [`unacknowledged`] on a lingering socket means the
/// client has taken every byte: Linux counts the server's FIN as one.
#[cfg(target_os = "linux")]
fn all_taken(n: usize) -> bool {
    n <= 1
}

/// macOS and Windows count data only; elsewhere there is no count.
#[cfg(not(target_os = "linux"))]
fn all_taken(n: usize) -> bool {
    n == 0
}

/// The bytes the kernel holds for `sock` that the client has not
/// acknowledged, sent or not: `SIOCOUTQ` on Linux (tcp(7)), the server's
/// FIN included; `SO_NWRITE` on macOS, the bytes in the socket's send
/// buffer, which TCP drops only once they are acknowledged, the FIN not
/// included. `None` when the call fails.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unacknowledged(sock: &TcpStream, _written: u64) -> Option<usize> {
    use std::os::fd::AsRawFd;
    unacknowledged_fd(sock.as_raw_fd())
}

/// [`unacknowledged`] on a descriptor the caller keeps open for the call.
#[cfg(target_os = "macos")]
fn unacknowledged_fd(fd: std::os::fd::RawFd) -> Option<usize> {
    let mut n: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: the option writes at most `len` bytes through the valid
    // pointer; on a descriptor that is not a socket it fails.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_NWRITE,
            (&mut n as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    if rc == 0 {
        usize::try_from(n).ok()
    } else {
        None
    }
}

/// [`unacknowledged`] on a descriptor the caller keeps open for the call.
#[cfg(target_os = "linux")]
fn unacknowledged_fd(fd: std::os::fd::RawFd) -> Option<usize> {
    let mut n: libc::c_int = 0;
    // SAFETY: the request writes one `c_int` through the valid pointer; on
    // a descriptor that is not a socket it fails. `TIOCOUTQ` is
    // `SIOCOUTQ`'s other name; its type differs between C libraries.
    let rc = unsafe { libc::ioctl(fd, libc::TIOCOUTQ as _, &mut n) };
    if rc == 0 {
        usize::try_from(n).ok()
    } else {
        None
    }
}

/// The bytes from the client in the kernel's receive queue the server has
/// not read: `FIONREAD`, `SIOCINQ`'s other name on Linux (tcp(7)), the
/// socket's receive buffer on macOS. `None` when the call fails.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unread_fd(fd: std::os::fd::RawFd) -> Option<usize> {
    let mut n: libc::c_int = 0;
    // SAFETY: the request writes one `c_int` through the valid pointer; on
    // a descriptor that is not a socket it fails. Its type differs between
    // C libraries.
    let rc = unsafe { libc::ioctl(fd, libc::FIONREAD as _, &mut n) };
    if rc == 0 {
        usize::try_from(n).ok()
    } else {
        None
    }
}

/// The bytes the kernel holds for `sock` that the client has not
/// acknowledged, on Windows: of the `written` bytes the kernel took, those
/// not acknowledged by its TCP statistics (`SIO_TCP_INFO`, `TCP_INFO_v0`;
/// [`held_by_statistics`]). `None` when the call fails.
///
/// Whether `BytesOut` counts a byte sent again a second time is not
/// documented, and was not measured on a path that loses packets. If it
/// does, the count reads low by every byte sent again since the connection
/// began: once those are more than the kernel holds it reads 0, and a client
/// that has not taken the last bytes is let go, as one that has taken them
/// all: the server's side is shut, and the connection is closed once the
/// client has ended its side or [`LINGER_READ_ON`] has passed. Its place is
/// then free while the kernel goes on holding the bytes, outside the cap,
/// `write_timeout` and `min_send_rate`. No byte is cut unless bytes of the
/// client's arrive after the server's last read: that close is a reset, and
/// cuts what the kernel holds.
#[cfg(windows)]
fn unacknowledged(sock: &TcpStream, written: u64) -> Option<usize> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SIO_TCP_INFO, SOCKET, TCP_INFO_v0, WSAIoctl};
    held_by_statistics(written, || {
        let version: u32 = 0;
        let mut info = TCP_INFO_v0::default();
        let mut returned: u32 = 0;
        // SAFETY: `sock` keeps the socket open for the call; the input and
        // output buffers are valid for the sizes given; with no overlapped
        // structure the call completes before it returns.
        let rc = unsafe {
            WSAIoctl(
                sock.as_raw_socket() as SOCKET,
                SIO_TCP_INFO,
                (&version as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
                (&mut info as *mut TCP_INFO_v0).cast(),
                std::mem::size_of::<TCP_INFO_v0>() as u32,
                &mut returned,
                std::ptr::null_mut(),
                None,
            )
        };
        let whole = rc == 0 && returned as usize >= std::mem::size_of::<TCP_INFO_v0>();
        whole.then_some((info.BytesOut, info.BytesInFlight))
    })
}

/// Of `written` bytes the kernel took, those the client has not
/// acknowledged, by the bytes sent and the bytes in flight that `ask`
/// reads: `None` when it reads none. It is not asked when nothing was
/// written.
#[cfg(any(windows, test))]
fn held_by_statistics(written: u64, ask: impl FnOnce() -> Option<(u64, u32)>) -> Option<usize> {
    if written == 0 {
        return Some(0);
    }
    let (sent, in_flight) = ask()?;
    let acknowledged = sent.saturating_sub(u64::from(in_flight));
    usize::try_from(written.saturating_sub(acknowledged)).ok()
}

/// No count of the bytes held is read here on this system.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn unacknowledged(_sock: &TcpStream, _written: u64) -> Option<usize> {
    None
}

/// Whether the kernel has ended the connection: its state is `TCP_CLOSE`
/// (`TCP_INFO`, tcp(7)), as after the client's reset or the kernel's own
/// time-out. A failed read of the state counts as an end.
#[cfg(target_os = "linux")]
fn connection_ended(sock: &TcpStream) -> bool {
    use std::os::fd::AsRawFd;
    /// `TCP_CLOSE` in the kernel's `include/net/tcp_states.h`.
    const TCP_CLOSE: u8 = 7;
    // SAFETY: `tcp_info` is plain integers, for which zero is valid.
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
    // SAFETY: `sock` keeps the descriptor open for the call, and the
    // option writes at most `len` bytes through the valid pointer.
    let rc = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            (&mut info as *mut libc::tcp_info).cast(),
            &mut len,
        )
    };
    rc != 0 || info.tcpi_state == TCP_CLOSE
}

/// Whether the kernel has ended the connection: its state is `TCPS_CLOSED`
/// (`TCP_CONNECTION_INFO`), as after the client's reset or the kernel's own
/// time-out. A failed read of the state counts as an end.
#[cfg(target_os = "macos")]
fn connection_ended(sock: &TcpStream) -> bool {
    use std::os::fd::AsRawFd;
    /// `TCPS_CLOSED` in the kernel's `bsd/netinet/tcp_fsm.h`.
    const TCPS_CLOSED: u8 = 0;
    // SAFETY: `tcp_connection_info` is plain integers, for which zero is
    // valid.
    let mut info: libc::tcp_connection_info = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::tcp_connection_info>() as libc::socklen_t;
    // SAFETY: `sock` keeps the descriptor open for the call, and the
    // option writes at most `len` bytes through the valid pointer.
    let rc = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_CONNECTION_INFO,
            (&mut info as *mut libc::tcp_connection_info).cast(),
            &mut len,
        )
    };
    rc != 0 || info.tcpi_state == TCPS_CLOSED
}

/// The state is not read here: every pending error counts as an end.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn connection_ended(_sock: &TcpStream) -> bool {
    true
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
        let before = buf.filled().len();
        let polled = Pin::new(self.sock()).poll_read(cx, buf);
        match &polled {
            Poll::Ready(Ok(())) if buf.filled().len() == before && buf.remaining() > 0 => {
                self.client_ended = true;
            }
            Poll::Ready(Err(_)) => self.failed = true,
            _ => {}
        }
        polled
    }
}

impl StallGuard {
    /// What a write handed the kernel, counted in the connection's total.
    fn written(&self, polled: &Poll<io::Result<usize>>) -> usize {
        match polled {
            Poll::Ready(Ok(n)) if *n > 0 => {
                self.activity
                    .written
                    .fetch_add(*n as u64, Ordering::Relaxed);
                *n
            }
            _ => 0,
        }
    }
}

impl AsyncWrite for StallGuard {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.reset {
            return Poll::Ready(Err(write_stalled()));
        }
        self.activity.unflushed.store(true, Ordering::Relaxed);
        let buf = &buf[..buf.len().min(self.write_cap)];
        let polled = Pin::new(self.sock()).poll_write(cx, buf);
        let wrote = self.written(&polled);
        self.progress(cx, polled, wrote)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.reset {
            return Poll::Ready(Err(write_stalled()));
        }
        // Over the cap, the first buffer alone, cut to it.
        if bufs.iter().map(|b| b.len()).sum::<usize>() > self.write_cap {
            let first = bufs
                .iter()
                .find(|b| !b.is_empty())
                .map_or(&[][..], |b| &b[..]);
            return self.poll_write(cx, first);
        }
        self.activity.unflushed.store(true, Ordering::Relaxed);
        let polled = Pin::new(self.sock()).poll_write_vectored(cx, bufs);
        let wrote = self.written(&polled);
        self.progress(cx, polled, wrote)
    }

    fn is_write_vectored(&self) -> bool {
        self.sock.as_ref().is_some_and(|s| s.is_write_vectored())
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.reset {
            return Poll::Ready(Err(write_stalled()));
        }
        let polled = Pin::new(self.sock()).poll_flush(cx);
        let polled = self.progress(cx, polled, 0);
        if matches!(polled, Poll::Ready(Ok(()))) {
            self.activity.unflushed.store(false, Ordering::Relaxed);
        }
        polled
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // The end of a response waits for the linger on Windows, where a
        // connection whose write side is shut is never reset (see `linger`).
        if cfg!(windows) {
            return Poll::Ready(Ok(()));
        }
        let polled = Pin::new(self.sock()).poll_shutdown(cx);
        match &polled {
            Poll::Ready(Ok(())) => self.shut = true,
            Poll::Ready(Err(_)) => self.failed = true,
            Poll::Pending => {}
        }
        polled
    }
}

impl Drop for StallGuard {
    fn drop(&mut self) {
        let Some(sock) = self.sock.take() else {
            return;
        };
        // Before the socket is closed or goes to linger: from here on no
        // newcomer takes this connection's place as an idle one.
        self.activity.ended.store(true, Ordering::Relaxed);
        let ending = self.ending();
        if !matches!(ending, Ending::Linger(_)) {
            self.activity.closed.store(true, Ordering::Relaxed);
        }
        match ending {
            Ending::Reset => {
                let _ = sock.set_zero_linger();
            }
            Ending::Close => {}
            Ending::Linger(back) => {
                let guard = StallGuard {
                    sock: Some(sock),
                    write_timeout: self.write_timeout,
                    min_send_rate: self.min_send_rate,
                    write_cap: self.write_cap,
                    stall: None,
                    pace: None,
                    activity: Arc::clone(&self.activity),
                    reset: false,
                    failed: false,
                    client_ended: self.client_ended,
                    shut: self.shut,
                    taken: false,
                    cancel: self.cancel.clone(),
                    counters: Arc::clone(&self.counters),
                    back: None,
                };
                // The connection's task takes it to linger. When the task is
                // dropped instead (a panic, the runtime's drop), the guard
                // goes with the channel, or comes back refused, undecided:
                // a reset.
                let _ = back.send(guard);
            }
        }
    }
}

/// The answer when the publisher's lock is poisoned: a thread panicked while
/// holding it, so its state cannot be trusted.
fn internal_error() -> Response<ResponseBody> {
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .body(ResponseBody::whole(Bytes::from_static(
            b"Internal Server Error",
        )))
        .unwrap()
}

/// Per-request handler: the one place every response of this server passes,
/// so the headers all of them carry are added here.
async fn serve(req: Request<Incoming>, server: &Server) -> Response<ResponseBody> {
    let mut response = if server.cors_origin.is_some() && is_preflight(&req) {
        preflight_answer()
    } else {
        answer(req, server).await
    };
    let headers = response.headers_mut();
    // A segment has set its own; anything else may differ the next time.
    headers
        .entry(CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-cache"));
    if let Some(origin) = &server.cors_origin {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        if origin != "*" {
            headers.insert(VARY, HeaderValue::from_static("Origin"));
        }
    }
    response
}

/// Whether a browser asks what a cross-origin request may do before it sends
/// it. It never adds credentials to this request.
fn is_preflight(req: &Request<Incoming>) -> bool {
    req.method() == hyper::Method::OPTIONS
        && req.headers().contains_key(ORIGIN)
        && req.headers().contains_key(ACCESS_CONTROL_REQUEST_METHOD)
}

/// The answer to every preflight. It is given before auth, so it is made
/// from nothing in the request and nothing of the publisher.
fn preflight_answer() -> Response<ResponseBody> {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(ACCESS_CONTROL_ALLOW_METHODS, "GET, OPTIONS")
        .header(ACCESS_CONTROL_ALLOW_HEADERS, "Authorization, Range")
        .header(ACCESS_CONTROL_MAX_AGE, "600")
        .body(ResponseBody::whole(Bytes::new()))
        .unwrap()
}

/// Auth, then the route.
async fn answer(req: Request<Incoming>, server: &Server) -> Response<ResponseBody> {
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
                let Ok(s) = state.lock() else {
                    return internal_error();
                };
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
                let Ok(s) = state.lock() else {
                    return internal_error();
                };
                s.segmenter.serve_lookup(&name)
            };
            let opened = match dir {
                Some(d) => d.open_read(&name).and_then(ResponseBody::file),
                None => Err(std::io::ErrorKind::NotFound.into()),
            };
            match opened {
                Ok(body) => {
                    let max_age = server.segment_max_age;
                    let expires = std::time::SystemTime::now() + max_age;
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_TYPE, "video/mp2t")
                        .header(CACHE_CONTROL, format!("max-age={}", max_age.as_secs()))
                        // RFC 8216 section 6.2.2.
                        .header(EXPIRES, httpdate::fmt_http_date(expires))
                        .body(body)
                        .unwrap()
                }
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
    fn only_a_failure_of_the_one_connection_is_retried_at_once() {
        use io::ErrorKind::*;
        for kind in [ConnectionAborted, ConnectionReset, Interrupted] {
            assert!(one_connection_failed(&kind.into()), "{kind:?}");
        }
        // The network errors accept(2) says Linux passes on from the
        // connection it takes, for TCP.
        #[cfg(target_os = "linux")]
        for code in [
            libc::ENETDOWN,
            libc::EPROTO,
            libc::ENOPROTOOPT,
            libc::EHOSTDOWN,
            libc::ENONET,
            libc::EHOSTUNREACH,
            libc::EOPNOTSUPP,
            libc::ENETUNREACH,
        ] {
            let e = io::Error::from_raw_os_error(code);
            assert!(one_connection_failed(&e), "{e}");
        }
        #[cfg(unix)]
        let out_of_resources = [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM];
        // WSAEMFILE, WSAENOBUFS
        #[cfg(windows)]
        let out_of_resources = [10024, 10055];
        for code in out_of_resources {
            let e = io::Error::from_raw_os_error(code);
            assert!(!one_connection_failed(&e), "{e}");
        }
        assert!(!one_connection_failed(&io::Error::other("unknown")));
    }

    /// As accept answers on macOS for a connection reset in an IPv6
    /// listener's queue: `InvalidInput` with no system code. That
    /// connection is gone. `EINVAL` from the listening socket itself has
    /// the same kind, and lasts: it is told apart by its system code.
    #[test]
    fn a_connection_accepted_without_an_address_is_retried_at_once() {
        let no_address: io::Error = io::ErrorKind::InvalidInput.into();
        assert_eq!(no_address.raw_os_error(), None);
        assert!(one_connection_failed(&no_address), "{no_address}");
        #[cfg(unix)]
        let einval = libc::EINVAL;
        // WSAEINVAL
        #[cfg(windows)]
        let einval = 10022;
        let lasting = io::Error::from_raw_os_error(einval);
        assert_eq!(
            lasting.kind(),
            io::ErrorKind::InvalidInput,
            "the row's precondition is not met: the system's code {einval} reads {lasting}"
        );
        assert!(!one_connection_failed(&lasting), "{lasting}");
    }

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

    #[test]
    fn the_send_buffer_is_set_on_the_socket_and_zero_leaves_the_kernels() {
        on_a_runtime(async {
            let size = |s: &TcpStream| socket2::SockRef::from(s).send_buffer_size().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let _client = std::net::TcpStream::connect(addr).unwrap();
            let (sock, _) = listener.accept().await.unwrap();
            let own = size(&sock);
            set_send_buffer(&sock, 0);
            assert_eq!(size(&sock), own);
            let _client = std::net::TcpStream::connect(addr).unwrap();
            let (sock, _) = listener.accept().await.unwrap();
            set_send_buffer(&sock, 64 * 1024);
            let set = size(&sock);
            // Linux doubles the value set for its own bookkeeping.
            #[cfg(target_os = "linux")]
            assert_eq!(set, 2 * 64 * 1024);
            #[cfg(not(target_os = "linux"))]
            assert!(set >= 64 * 1024, "{set}");
        });
    }

    /// [`setup`] runs before the connection's task, which makes the TLS
    /// handshake. The socket starts with another size: Linux gives an
    /// accepted one the very size asked for here. The client stays open until
    /// the size is read, so that nothing arrives in between: a system may
    /// enlarge a set buffer as the connection is used.
    #[test]
    fn the_receive_buffer_is_set_before_the_handshake() {
        let dir = std::env::temp_dir().join(format!("hls-recv-buffer-{}", std::process::id()));
        let config = crate::HlsConfig {
            output_dir: dir.clone(),
            ..Default::default()
        };
        let server = Arc::new(Server {
            state: Arc::new(Mutex::new(State {
                segmenter: crate::segmenter::Segmenter::new_at(&config, std::time::Instant::now())
                    .unwrap(),
                finished: false,
            })),
            basic_auth: None,
            limits: HttpLimits::default(),
            cors_origin: None,
            segment_max_age: Duration::ZERO,
            cancel: CancellationToken::new(),
            counters: Arc::default(),
            #[cfg(feature = "tls")]
            acceptor: None,
        });
        on_a_runtime(async {
            let size = |s: &TcpStream| socket2::SockRef::from(s).recv_buffer_size().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let _client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (sock, _) = listener.accept().await.unwrap();
            socket2::SockRef::from(&sock)
                .set_recv_buffer_size(16 * 1024)
                .unwrap();
            assert!(size(&sock) < 64 * 1024, "{}", size(&sock));
            let conn = setup(sock, &server);
            // Linux doubles the value set for its own bookkeeping.
            let set = if cfg!(any(target_os = "linux", target_os = "android")) {
                2 * 64 * 1024
            } else {
                64 * 1024
            };
            assert_eq!(size(&conn.sock), set);
        });
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A server for the accept loop alone, with `cap` places; `dir` is the
    /// caller's to remove.
    fn server_with_places(cap: u64, dir: &std::path::Path) -> Arc<Server> {
        let config = crate::HlsConfig {
            output_dir: dir.to_path_buf(),
            ..Default::default()
        };
        Arc::new(Server {
            state: Arc::new(Mutex::new(State {
                segmenter: crate::segmenter::Segmenter::new_at(&config, std::time::Instant::now())
                    .unwrap(),
                finished: false,
            })),
            basic_auth: None,
            limits: HttpLimits {
                max_connections: cap,
                ..Default::default()
            },
            cors_origin: None,
            segment_max_age: Duration::ZERO,
            cancel: CancellationToken::new(),
            counters: Arc::default(),
            #[cfg(feature = "tls")]
            acceptor: None,
        })
    }

    /// A client of the server at `addr` whose reads never wait.
    fn waiting_client(addr: std::net::SocketAddr) -> std::net::TcpStream {
        let client = std::net::TcpStream::connect(addr).unwrap();
        client.set_nonblocking(true).unwrap();
        client
    }

    /// The most sockets the server holds open at once, from now until it
    /// has accepted every one of `clients` and holds no more than `cap`.
    async fn most_open_at_once(
        mut clients: Vec<std::net::TcpStream>,
        counters: Arc<Counters>,
        cap: u64,
    ) -> u64 {
        let all = clients.len() as u64;
        // The clients whose connection the server has closed leave the
        // list; the rest of the accepted ones are open at the server.
        let mut closed = 0;
        let mut open = move |accepted: u64| {
            use std::io::Read;
            clients.retain_mut(|client| {
                let ended = !matches!(
                    client.read(&mut [0u8; 1]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock
                );
                closed += u64::from(ended);
                !ended
            });
            // Every newcomer gets a place here: the server closes no
            // connection it has not counted as accepted.
            accepted.checked_sub(closed).unwrap_or_else(|| {
                panic!(
                    "{closed} clients have seen their connection closed, and the server \
                     counts {accepted} accepted: it closed a newcomer without a place"
                )
            })
        };
        // This task and the accept loop take turns on the one thread, so
        // every state the loop leaves behind is seen here.
        tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut most = 0;
            loop {
                let accepted = counters.snapshot().connections_accepted;
                let mut now = open(accepted);
                // A close may reach its client a moment later: while this
                // waits, the server's one thread does nothing else.
                let settle = Instant::now() + Duration::from_secs(2);
                while now > cap + 1 && Instant::now() < settle {
                    std::thread::sleep(Duration::from_millis(1));
                    now = open(accepted);
                }
                most = most.max(now);
                if accepted == all && now <= cap {
                    return most;
                }
                assert!(
                    Instant::now() < deadline,
                    "{accepted} of {all} clients accepted, {now} open"
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    }

    /// A connection whose place a newcomer takes keeps its socket until its
    /// own task runs. Forty clients wait to be accepted at a cap of four:
    /// the server never holds more sockets open than the cap and the one
    /// whose place has just been taken.
    #[test]
    fn a_connection_whose_place_is_taken_closes_before_the_next_newcomer_is_accepted() {
        const CAP: u64 = 4;
        const CLIENTS: u64 = 40;
        let dir = std::env::temp_dir().join(format!("hls-hand-over-{}", std::process::id()));
        let server = server_with_places(CAP, &dir);
        let counters = Arc::clone(&server.counters);
        let most_open = on_a_runtime(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            // Every client is connected before the accept loop first runs.
            let clients: Vec<_> = (0..CLIENTS).map(|_| waiting_client(addr)).collect();
            tokio::spawn(accept_loop(listener, server, Holders::default()));
            most_open_at_once(clients, counters, CAP).await
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            most_open <= CAP + 1,
            "{most_open} sockets open at once at a cap of {CAP}"
        );
    }

    /// The connections whose places a newcomer finds freed, their clients
    /// having taken every byte, keep their sockets until their own tasks
    /// run too. Four of them hold a cap of four, and four newcomers wait to
    /// be accepted: the server never holds more sockets open than the cap
    /// and the first newcomer.
    #[test]
    fn connections_whose_places_are_freed_close_before_the_next_newcomer_is_accepted() {
        const CAP: u64 = 4;
        let dir = std::env::temp_dir().join(format!("hls-freed-{}", std::process::id()));
        let server = server_with_places(CAP, &dir);
        let counters = Arc::clone(&server.counters);
        let (most_open, stats) = on_a_runtime(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut clients: Vec<_> = (0..CAP).map(|_| waiting_client(addr)).collect();
            let holders = Holders::default();
            tokio::spawn(accept_loop(listener, server, Arc::clone(&holders)));
            let deadline = Instant::now() + Duration::from_secs(5);
            while counters.snapshot().connections_accepted < CAP {
                assert!(
                    Instant::now() < deadline,
                    "the row's precondition is not met: the cap is not held"
                );
                tokio::task::yield_now().await;
            }
            // As when the linger of each reads on: the server has ended it,
            // and its client has taken every byte.
            for holder in &unpoisoned(&holders).list {
                holder.activity.ended.store(true, Ordering::Relaxed);
                holder.activity.read_on.store(true, Ordering::Relaxed);
            }
            // Every newcomer is connected before the accept loop runs again.
            clients.extend((0..CAP).map(|_| waiting_client(addr)));
            let most_open = most_open_at_once(clients, Arc::clone(&counters), CAP).await;
            (most_open, counters.snapshot())
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            most_open <= CAP + 1,
            "{most_open} sockets open at once at a cap of {CAP}"
        );
        // Their places were free for the newcomers: none was refused, and
        // none had to take a place.
        assert_eq!(
            (stats.connections_refused_cap, stats.connections_evicted),
            (0, 0),
            "{stats:?}"
        );
    }

    /// Waits up to 5 s for `done`, looking every millisecond.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn soon(done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        done()
    }

    #[test]
    fn a_connection_is_idle_only_with_nothing_of_it_in_progress() {
        use std::io::Write;
        use tokio::io::AsyncReadExt;
        on_a_runtime(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (sock, _) = listener.accept().await.unwrap();
            let (back, _lingering) = oneshot::channel();
            let cancel = CancellationToken::new();
            let activity = Arc::new(Activity::new(&sock, &cancel));
            let mut guard = StallGuard::new(
                sock,
                &HttpLimits::default(),
                cancel,
                Arc::new(Counters::default()),
                Arc::clone(&activity),
                back,
            );
            assert!(activity.idle(), "a new connection");
            let responding = Responding::new(&activity);
            assert!(!activity.idle(), "a response in progress");
            drop(responding);
            assert!(activity.idle(), "the response done");

            client.write_all(b"GET").unwrap();
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                assert!(soon(|| activity.has_unread()).await, "the bytes arrive");
                assert!(!activity.idle(), "a request not yet read");
            }
            let mut got = [0u8; 3];
            guard.read_exact(&mut got).await.unwrap();
            assert!(activity.idle(), "the request read");

            guard.write_all(b"HTTP").await.unwrap();
            assert!(!activity.idle(), "a write not yet flushed");
            guard.flush().await.unwrap();
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            assert!(
                soon(|| activity.idle()).await,
                "flushed, and acknowledged by the client"
            );
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            assert!(!activity.idle(), "written to, where the count is not read");

            drop(guard);
            assert!(!activity.idle(), "ended");
        });
    }

    #[test]
    fn a_source_is_an_ipv4_address_or_the_64_of_an_ipv6_one() {
        let of = |a: &str| Source::of(a.parse().unwrap());
        assert_eq!(of("192.0.2.1"), of("192.0.2.1"));
        assert_ne!(of("192.0.2.1"), of("192.0.2.2"));
        assert_eq!(
            of("2001:db8:1:2::1"),
            of("2001:db8:1:2:ffff:ffff:ffff:ffff")
        );
        assert_ne!(of("2001:db8:1:2::1"), of("2001:db8:1:3::1"));
        assert_ne!(of("2001:db8:1:2::1"), of("2001:db9:1:2::1"));
        // A dual-stack listener sees an IPv4 client so.
        assert_eq!(of("::ffff:192.0.2.1"), of("192.0.2.1"));
        assert_ne!(of("::ffff:192.0.2.1"), of("::ffff:192.0.2.2"));
        assert_ne!(of("::1"), of("127.0.0.1"));
    }

    /// The server's side of a connection made here.
    async fn accepted() -> TcpStream {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        listener.accept().await.unwrap().0
    }

    /// Joins a connection from each of `sources`, all over `sock`: what is
    /// asked of the socket does not matter to the count.
    fn join_from(held: &mut Held, sources: &[Source], sock: &TcpStream) -> Vec<Arc<Holder>> {
        sources
            .iter()
            .map(|&source| {
                let activity = Arc::new(Activity::new(sock, &CancellationToken::new()));
                held.join(activity, source, None)
            })
            .collect()
    }

    #[test]
    fn each_source_counts_its_places_until_they_are_given_up() {
        let a = Source::of("192.0.2.1".parse().unwrap());
        let b = Source::of("2001:db8::1".parse().unwrap());
        on_a_runtime(async {
            let holders: Holders = Arc::default();
            let sock = accepted().await;
            let made = join_from(&mut unpoisoned(&holders), &[a, a, a, b, b], &sock);
            let mut leaves: Vec<_> = made
                .iter()
                .map(|h| Leave(Arc::clone(&holders), Arc::clone(h)))
                .collect();
            let places = |s| unpoisoned(&holders).places_of(s);
            assert_eq!((places(a), places(b)), (3, 2));
            // A newcomer takes a place of b's.
            let at = unpoisoned(&holders)
                .list
                .iter()
                .position(|h| Arc::ptr_eq(h, &made[3]))
                .unwrap();
            assert!(unpoisoned(&holders).remove(at).is_some());
            assert_eq!((places(a), places(b)), (3, 1));
            // Its task ends later: nothing more is given up.
            drop(leaves.remove(3));
            assert_eq!((places(a), places(b)), (3, 1));
            // A task that ends by a panic gives its place up too.
            let leave = leaves.remove(0);
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _leave = leave;
                panic!("in a connection's task");
            }));
            assert!(unwound.is_err());
            assert_eq!((places(a), places(b)), (2, 1));
            drop(leaves);
            let held = unpoisoned(&holders);
            assert!(held.list.is_empty());
            assert!(held.per_source.is_empty(), "{:?}", held.per_source);
        });
    }

    #[test]
    fn a_newcomer_takes_the_oldest_idle_place_of_the_source_holding_the_most() {
        let a = Source::of("192.0.2.1".parse().unwrap());
        let b = Source::of("192.0.2.2".parse().unwrap());
        on_a_runtime(async {
            let mut held = Held::default();
            let sock = accepted().await;
            let made = join_from(&mut held, &[b, a, b, a, a], &sock);
            let busy = |h: &Holder| h.activity.responding.fetch_add(1, Ordering::Relaxed);
            busy(&made[1]);
            let now = Instant::now();
            // a holds three places, b two: a's oldest idle one, also for a
            // newcomer from a.
            for newcomer in [a, b] {
                assert_eq!(
                    held.to_take(now, EVICTABLE_STALL, newcomer),
                    Some((3, Taking::Idle))
                );
            }
            // Two each: the source of the oldest idle connection.
            assert!(held.remove(4).is_some());
            assert_eq!(
                held.to_take(now, EVICTABLE_STALL, a),
                Some((0, Taking::Idle))
            );
            // A source with no idle connection is passed over.
            busy(&made[3]);
            assert!(held.remove(0).is_some());
            assert_eq!(
                held.to_take(now, EVICTABLE_STALL, a),
                Some((1, Taking::Idle))
            );
            // Nothing idle, nothing stalled: the newcomer is refused.
            busy(&made[2]);
            assert_eq!(held.to_take(now, EVICTABLE_STALL, a), None);
        });
    }

    #[test]
    fn of_sources_below_the_top_that_tie_the_oldest_idle_place_is_taken() {
        let a = Source::of("192.0.2.1".parse().unwrap());
        let b = Source::of("192.0.2.2".parse().unwrap());
        let c = Source::of("192.0.2.3".parse().unwrap());
        on_a_runtime(async {
            let mut held = Held::default();
            let sock = accepted().await;
            let made = join_from(&mut held, &[a, c, b, a, b, c, a], &sock);
            // a holds three places, none idle; b and c two each, all idle.
            for at in [0, 3, 6] {
                made[at].activity.responding.fetch_add(1, Ordering::Relaxed);
            }
            assert_eq!(
                held.to_take(Instant::now(), EVICTABLE_STALL, a),
                Some((1, Taking::Idle))
            );
        });
    }

    /// At the cap, a connection the server has ended whose client has taken
    /// every byte gives its place up at once, its FIN acknowledged or not;
    /// one whose kernel still holds bytes for its client keeps it, as does
    /// one the server has not ended.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_ended_connection_whose_client_has_taken_every_byte_gives_up_its_place() {
        let source = Source::of("192.0.2.1".parse().unwrap());
        on_a_runtime(async {
            let places = Arc::new(Semaphore::new(3));
            let mut held = Held::default();
            let (taken, _a) = accepted_pair(None).await;
            assert_eq!(taken.try_write(&[0u8; 376]).unwrap(), 376);
            let (holding, _b) = accepted_pair(Some(4096)).await;
            // More than the client's kernel takes: the rest waits
            // unacknowledged.
            set_send_buffer(&holding, HOLDING_SEND_BUFFER);
            holding.writable().await.unwrap();
            while holding.try_write(&[0u8; 64 * 1024]).is_ok() {}
            let (open, _c) = accepted_pair(None).await;
            let mut join = |sock: &TcpStream, ended: bool| {
                let activity = Arc::new(Activity::new(sock, &CancellationToken::new()));
                activity.ended.store(ended, Ordering::Relaxed);
                held.join(activity, source, admit(&places))
            };
            let freed = join(&taken, true);
            join(&holding, true);
            join(&open, false);
            assert_eq!(places.available_permits(), 0);
            until("the client has acknowledged what it was sent", || {
                unacknowledged(&taken, 376) == Some(0)
            });
            // Shut, as an ended connection is. A client that keeps its
            // socket open holds back its acknowledgement of the FIN, which
            // Linux counts until then.
            let write_side = std::net::Shutdown::Write;
            socket2::SockRef::from(&taken).shutdown(write_side).unwrap();
            held.free_taken();
            assert_eq!(places.available_permits(), 1);
            assert_eq!(held.places_of(source), 2);
            assert!(!held.list.iter().any(|h| Arc::ptr_eq(h, &freed)));
            // Its linger, which may still read what its client sends, ends.
            assert!(freed.activity.evict.is_cancelled());
            assert!(!held.list.iter().any(|h| h.activity.evict.is_cancelled()));
        });
    }

    /// A connection whose socket is closed is not asked whether its client
    /// has taken every byte, whatever its linger had said: the descriptor
    /// is no longer its own, and its task frees its place as it ends.
    #[test]
    fn a_closed_connection_is_not_asked_for_a_place_to_free() {
        let source = Source::of("192.0.2.1".parse().unwrap());
        on_a_runtime(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let _client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (sock, _) = listener.accept().await.unwrap();
            let places = Arc::new(Semaphore::new(1));
            let mut held = Held::default();
            let activity = Arc::new(Activity::new(&sock, &CancellationToken::new()));
            // Ended, and read on: its linger had found every byte taken.
            activity.ended.store(true, Ordering::Relaxed);
            activity.read_on.store(true, Ordering::Relaxed);
            activity.closed.store(true, Ordering::Relaxed);
            let holder = held.join(Arc::clone(&activity), source, admit(&places));
            assert!(!held.free_taken());
            assert_eq!(places.available_permits(), 0);
            assert_eq!(held.places_of(source), 1);
            assert!(!holder.activity.evict.is_cancelled());
            // Only that it is closed kept its place: open, it gives it up.
            activity.closed.store(false, Ordering::Relaxed);
            assert!(held.free_taken());
            assert_eq!(places.available_permits(), 1);
            assert!(holder.activity.evict.is_cancelled());
        });
    }

    /// The send buffer a row sets on the server's socket to have its kernel
    /// hold bytes for a client that reads nothing through a 4 096-byte
    /// receive buffer; 0, elsewhere than on macOS, leaves the system's own.
    /// macOS enlarges a set receive buffer as it fills, at most twice, each
    /// time by 16 segments (`tcp_sbrcv_grow_rwin` in its `tcp_subr.c`): over
    /// loopback such a client's kernel acknowledges at most about 530 KB
    /// while the client reads nothing.
    const HOLDING_SEND_BUFFER: u64 = if cfg!(target_os = "macos") {
        4 * 1024 * 1024
    } else {
        0
    };

    /// An accepted connection and its client, whose receive buffer is
    /// `client_buffer` when given.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn accepted_pair(client_buffer: Option<usize>) -> (TcpStream, std::net::TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        if let Some(bytes) = client_buffer {
            client.set_recv_buffer_size(bytes).unwrap();
        }
        client
            .connect(&listener.local_addr().unwrap().into())
            .unwrap();
        (listener.accept().await.unwrap().0, client.into())
    }

    /// A publisher with a server under `query` and one segment of `bytes`.
    fn serving(query: &str, bytes: usize) -> (crate::HlsPublisher, std::path::PathBuf) {
        serving_on("127.0.0.1", query, bytes)
    }

    /// [`serving`] with the server bound to `host`.
    fn serving_on(
        host: &str,
        query: &str,
        bytes: usize,
    ) -> (crate::HlsPublisher, std::path::PathBuf) {
        use tst_core::publisher::Publisher;
        let dir = std::env::temp_dir().join(format!(
            "hls-server-unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let mut p =
            crate::HlsPublisherBuilder::from_url(&format!("hls://{host}:0?mode=event&{query}"))
                .unwrap()
                .output_dir(&dir)
                .build()
                .unwrap();
        let mut seg = vec![0u8; bytes];
        for packet in seg.chunks_mut(188) {
            packet[0] = 0x47;
        }
        p.push_ts(&seg).unwrap();
        p.cut_segment().unwrap();
        (p, dir)
    }

    /// Whether every place has been given up within 10 s.
    fn all_given_up(holders: &Holders) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            {
                let held = unpoisoned(holders);
                if held.list.is_empty() && held.per_source.is_empty() {
                    return true;
                }
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The preflight's answer waits for nothing the publisher does, and a
    /// poisoned lock changes only the answers that need it.
    #[test]
    fn a_preflight_is_answered_while_the_publishers_lock_is_held_and_once_it_is_poisoned() {
        use std::io::{Read, Write};
        fn ask(addr: std::net::SocketAddr, line: &str) -> String {
            let mut s = std::net::TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            write!(
                s,
                "{line} HTTP/1.1\r\nHost: t\r\nOrigin: https://ui.example\r\n\
                 Access-Control-Request-Method: GET\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut resp = String::new();
            let _ = s.read_to_string(&mut resp);
            resp.to_ascii_lowercase()
        }
        let (p, dir) = serving("cors_origin=https://ui.example", 188);
        let addr = p.local_addr().unwrap();
        {
            let _held = p.state.lock().unwrap();
            let resp = ask(addr, "OPTIONS /segment_00000.ts");
            assert!(resp.starts_with("http/1.1 204 "), "{resp:?}");
        }
        let state = Arc::clone(&p.state);
        let _ = std::thread::spawn(move || {
            let _held = state.lock().unwrap();
            panic!("poison the publisher's lock");
        })
        .join();
        let resp = ask(addr, "OPTIONS /segment_00000.ts");
        assert!(resp.starts_with("http/1.1 204 "), "{resp:?}");
        for path in ["/playlist.m3u8", "/segment_00000.ts"] {
            let resp = ask(addr, &format!("GET {path}"));
            assert!(resp.starts_with("http/1.1 500 "), "{resp:?}");
            assert!(
                resp.contains("access-control-allow-origin: https://ui.example"),
                "{resp:?}"
            );
            assert!(resp.contains("cache-control: no-cache\r\n"), "{resp:?}");
        }
        drop(p);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_count_is_empty_once_ten_thousand_connections_have_ended() {
        use std::io::{Read, Write};
        use tst_core::publisher::Publisher;
        let (p, dir) = serving("max_connections=8", 188 * 10);
        let server = p.server.as_ref().unwrap();
        let (addr, holders) = (server.local_addr(), Arc::clone(&server.holders));
        // Clients that close at once, that take a response, that reset:
        // some are admitted, some closed for a newcomer, some refused.
        let connects = Arc::new(AtomicU64::new(0));
        let threads: Vec<_> = (0..16)
            .map(|t| {
                let connects = Arc::clone(&connects);
                std::thread::spawn(move || {
                    for i in 0..625 {
                        let Ok(mut s) = std::net::TcpStream::connect(addr) else {
                            continue;
                        };
                        connects.fetch_add(1, Ordering::Relaxed);
                        match (t + i) % 3 {
                            0 => {}
                            1 => {
                                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                                let _ =
                                    s.write_all(b"GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\n\r\n");
                                let _ = s.read(&mut [0u8; 1024]);
                            }
                            _ => {
                                let _ = socket2::SockRef::from(&s).set_linger(Some(Duration::ZERO));
                            }
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let connects = connects.load(Ordering::Relaxed);
        assert!(connects >= 9_000, "{connects} connects");
        // A connection reset while it waited to be accepted may fail its
        // accept. The last ones may still wait to be accepted.
        let seen = |st: &HlsServerStats| {
            st.connections_accepted + st.connections_refused_cap + st.accept_errors
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while seen(&server.stats()) < connects && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(all_given_up(&holders));
        let st = server.stats();
        assert_eq!(seen(&st), connects, "{st:?}");
        p.finish().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stopping_the_server_gives_up_every_place() {
        use std::io::Write;
        use tst_core::publisher::Publisher;
        let (p, dir) = serving("max_connections=4", 188 * 178_000);
        let server = p.server.as_ref().unwrap();
        let (addr, holders) = (server.local_addr(), Arc::clone(&server.holders));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let mut s = std::net::TcpStream::connect(addr).unwrap();
                s.write_all(b"GET /segment_00000.ts HTTP/1.1\r\nHost: t\r\n\r\n")
                    .unwrap();
                s
            })
            .collect();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while unpoisoned(&holders).list.len() < 4 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(unpoisoned(&holders).list.len(), 4);
        p.finish().unwrap();
        assert!(all_given_up(&holders));
        drop(readers);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Connections the server has not accepted yet wait in the listen
    /// queue. It holds more of them than the 128 a listener gets by
    /// default: one that came to a full queue would be answered only when
    /// its client repeats the connect, a second later.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_listen_queue_holds_more_than_128_connections_not_yet_accepted_loopback() {
        const WAITING: usize = 300;
        let most: usize = std::fs::read_to_string("/proc/sys/net/core/somaxconn")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .expect("net.core.somaxconn");
        assert!(
            most >= WAITING,
            "the row's precondition is not met: this system cuts a listen queue to {most}",
        );
        on_a_runtime(async {
            // Nothing accepts.
            let listener = listen("127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = listener.local_addr().unwrap();
            let mut waiting = Vec::new();
            for n in 1..=WAITING {
                match tokio::time::timeout(Duration::from_millis(500), TcpStream::connect(addr))
                    .await
                {
                    Ok(Ok(s)) => waiting.push(s),
                    Ok(Err(e)) => panic!("connection {n} of {WAITING}: {e}"),
                    Err(_) => panic!(
                        "connection {n} of {WAITING} was not taken within 500 ms: the listen queue was full",
                    ),
                }
            }
        });
    }

    /// The listener of a started server holds them too. One connection asks
    /// for the playlist while the test holds the publisher's lock, which
    /// holds the server's one thread: it accepts nothing meanwhile.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_started_servers_listener_holds_more_than_128_connections_not_yet_accepted_loopback() {
        use std::io::{Read, Write};
        const WAITING: usize = 300;
        let most: usize = std::fs::read_to_string("/proc/sys/net/core/somaxconn")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .expect("net.core.somaxconn");
        assert!(
            most >= WAITING,
            "the row's precondition is not met: this system cuts a listen queue to {most}",
        );
        let (p, dir) = serving("cors_origin=https://ui.example", 188);
        let server = p.server.as_ref().unwrap();
        let addr = server.local_addr();
        let held = p.state.lock().unwrap();
        // Two requests in one write. The preflight needs no lock: its answer
        // says the connection's task runs, and the playlist's request, read
        // with it, is the next thing that task does.
        let mut asking = std::net::TcpStream::connect(addr).unwrap();
        asking
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        asking
            .write_all(
                b"OPTIONS /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nOrigin: https://ui.example\r\n\
                  Access-Control-Request-Method: GET\r\n\r\n\
                  GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\n\r\n",
            )
            .unwrap();
        let mut answer = Vec::new();
        while !answer.ends_with(b"\r\n\r\n") {
            let mut byte = [0u8; 1];
            asking
                .read_exact(&mut byte)
                .expect("the preflight's answer");
            answer.push(byte[0]);
        }
        assert!(answer.starts_with(b"HTTP/1.1 204 "), "{answer:?}");
        on_a_runtime(async {
            let mut waiting = Vec::new();
            for n in 1..=WAITING {
                match tokio::time::timeout(Duration::from_millis(500), TcpStream::connect(addr))
                    .await
                {
                    Ok(Ok(s)) => waiting.push(s),
                    Ok(Err(e)) => panic!("connection {n} of {WAITING}: {e}"),
                    Err(_) => panic!(
                        "connection {n} of {WAITING} was not taken within 500 ms: the listen queue was full",
                    ),
                }
            }
            let accepted = server.stats().connections_accepted;
            assert_eq!(
                accepted, 1,
                "the row's precondition is not met: the server accepted {accepted} connections, \
                 the one that asks and some of the {WAITING} that were to wait",
            );
        });
        drop(held);
        drop(p);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A server that has ended a client's connection and is then stopped
    /// starts again on the same port at once. The system keeps the address
    /// of a connection the server ended first for a while after it; a
    /// listener that does not allow an address in such use is refused it.
    ///
    /// Another process that takes the port between the stop and the second
    /// start gives the same "address in use": the test does not tell the two
    /// apart, so a single failure is read with that in mind.
    #[cfg(not(windows))]
    #[test]
    fn a_server_starts_again_on_its_port_right_after_it_ended_a_connection_loopback() {
        use std::io::{Read, Write};
        use tst_core::publisher::Publisher;
        let (p, dir) = serving("max_connections=8", 188);
        let addr = p.local_addr().unwrap();
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        client
            .write_all(b"GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        // Read to the end before the client closes: the server ended first.
        let mut answer = Vec::new();
        client
            .read_to_end(&mut answer)
            .expect("the server's end of the connection");
        assert!(answer.starts_with(b"HTTP/1.1 200 "), "{answer:?}");
        drop(client);
        p.finish().unwrap();
        let again = dir.with_extension("again");
        let started = crate::HlsPublisherBuilder::from_url(&format!("hls://{addr}?mode=event"))
            .unwrap()
            .output_dir(&again)
            .build();
        if let Err(e) = &started {
            panic!("the second start on {addr}: {e}");
        }
        drop(started);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(again);
    }

    /// The server listens on an IPv6 address as on an IPv4 one.
    #[test]
    fn a_server_bound_to_the_ipv6_loopback_serves_its_playlist() {
        use std::io::{Read, Write};
        // Asked of the system, not of the server: a server that cannot bind
        // the address must not read as a system without it.
        if let Err(e) = std::net::TcpListener::bind("[::1]:0") {
            eprintln!("skipped: no IPv6 loopback here: {e}");
            return;
        }
        let (p, dir) = serving_on("[::1]", "max_connections=8", 188);
        let addr = p.local_addr().unwrap();
        assert!(addr.is_ipv6(), "{addr}");
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        client
            .write_all(b"GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).expect("the answer");
        assert!(
            answer.starts_with("HTTP/1.1 200 ") && answer.contains("#EXTM3U"),
            "{answer:?}"
        );
        println!("ran: a server on {addr} served its playlist");
        drop(p);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// How many connections the system holds for a listener of this server
    /// that accepts nothing, said on standard output: a system may cut the
    /// length asked for, each by a rule of its own. A connection the queue
    /// has no room for is not taken until its client repeats the connect,
    /// or is refused.
    #[test]
    fn the_listen_queue_of_a_loopback_listener_says_how_many_connections_it_holds() {
        /// Where the count stops: past the length asked for.
        const MOST: usize = LISTEN_QUEUE as usize + 1_000;
        const BOUND: Duration = Duration::from_millis(500);
        // Each waiting connection is a descriptor of this process; the soft
        // limit may be as low as 256, macOS's default. Where the process
        // may not hold as many as the count needs, the count stops short of
        // its limit and says so: it is then not the queue's length.
        #[cfg(unix)]
        let may_open = {
            let want = MOST as libc::rlim_t + 200;
            let mut l = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: each call reads or writes one `rlimit` through a valid
            // pointer.
            unsafe {
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 && l.rlim_cur < want {
                    l.rlim_cur = want.min(l.rlim_max);
                    libc::setrlimit(libc::RLIMIT_NOFILE, &l);
                }
                // What the process has now, whether or not the raise was taken.
                match libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) {
                    0 => usize::try_from(l.rlim_cur).unwrap_or(usize::MAX),
                    _ => usize::MAX,
                }
            }
        };
        #[cfg(not(unix))]
        let may_open = usize::MAX;
        // The test's own descriptors: the standard streams, the runtime's,
        // the listener.
        let may_wait = may_open.saturating_sub(64);
        let (held, end, at_own_limit) = on_a_runtime(async {
            let listener = listen("127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = listener.local_addr().unwrap();
            let mut waiting = Vec::new();
            let (end, at_own_limit) = loop {
                if waiting.len() == MOST {
                    break ("and has room for more".to_string(), false);
                }
                if waiting.len() >= may_wait {
                    break (
                        format!(
                            "the count stopped at this process's limit of {may_open} descriptors: the queue has room for more"
                        ),
                        true,
                    );
                }
                match tokio::time::timeout(BOUND, TcpStream::connect(addr)).await {
                    Ok(Ok(s)) => waiting.push(s),
                    Ok(Err(e)) => break (format!("the next connect failed: {e}"), false),
                    Err(_) => break (format!("the next was not taken within {BOUND:?}"), false),
                }
            };
            // The listener goes first, so each waiting connection is reset
            // and leaves no port in its closing wait.
            drop(listener);
            (waiting.len(), end, at_own_limit)
        });
        println!(
            "ran: listen queue holds {held} connections not yet accepted, {LISTEN_QUEUE} asked for ({end})"
        );
        assert!(held >= 1, "{end}");
        #[cfg(target_os = "linux")]
        {
            let most: usize = std::fs::read_to_string("/proc/sys/net/core/somaxconn")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .expect("net.core.somaxconn");
            // The length the documents name, written out: Linux holds as
            // many as were asked for and one more, cut to its own limit.
            let least = most.min(4096);
            assert!(
                held >= least || !at_own_limit,
                "the row's precondition is not met: {held} connections, {least} needed, and {end}",
            );
            assert!(
                held >= least,
                "{held} held, {least} expected (net.core.somaxconn is {most}): {end}",
            );
            // A few more than the one: a connect is answered before the
            // system has counted the connection before it, so one that comes
            // to the last free place may be answered too, and its client
            // counts a connection the queue then has no room for.
            assert!(
                held <= 4096 + 16,
                "{held} held, at most 4112 expected (net.core.somaxconn is {most}): {end}",
            );
        }
        #[cfg(not(target_os = "linux"))]
        let _ = at_own_limit;
        // A system that cuts the length hides a longer one asked for.
        assert_eq!(LISTEN_QUEUE, 4096, "the length the documents name");
    }

    fn on_a_runtime<T>(f: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    /// A runtime whose clock is paused: it moves only while every task
    /// waits, and then to the next timer, so a wait takes no real time and
    /// what it took is read from the clock exactly.
    fn on_a_paused_runtime<T>(f: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(f)
    }

    /// What a client does on a thread of its own; a paused clock stands
    /// still meanwhile.
    async fn busy<T: Send + 'static>(client: impl FnOnce() -> T + Send + 'static) -> T {
        tokio::task::spawn_blocking(client).await.unwrap()
    }

    /// Waits until `met`, a row's precondition `what`.
    fn until(what: &str, mut met: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !met() {
            assert!(
                std::time::Instant::now() < deadline,
                "the row's precondition is not met: {what}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// No write hands the kernel more than `send_buffer`, one buffer or
    /// several.
    #[test]
    fn no_write_hands_the_kernel_more_than_the_send_buffer() {
        use tokio::io::AsyncWriteExt;
        on_a_runtime(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let _client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (sock, _) = listener.accept().await.unwrap();
            let cancel = CancellationToken::new();
            let activity = Arc::new(Activity::new(&sock, &cancel));
            let mut guard = StallGuard::new(
                sock,
                &HttpLimits::default().with_send_buffer(4096),
                cancel,
                Arc::new(Counters::default()),
                activity,
                oneshot::channel().0,
            );
            let chunk = [0u8; 64 * 1024];
            let one = guard.write(&chunk).await.unwrap();
            let slices = [io::IoSlice::new(&chunk), io::IoSlice::new(&chunk)];
            let several = guard.write_vectored(&slices).await.unwrap();
            assert!(
                one <= 4096 && several <= 4096,
                "{one} and {several} bytes in one write"
            );
        });
    }

    /// The server writes from one thread: a send buffer of a few bytes would
    /// have it write a segment a few bytes at a time.
    #[test]
    fn a_send_buffer_below_4096_bytes_counts_as_4096() {
        use tokio::io::AsyncWriteExt;
        on_a_runtime(async {
            for (asked, one_write) in [(1, 4096), (4095, 4096), (4097, 4097)] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let _client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                let (sock, _) = listener.accept().await.unwrap();
                let cancel = CancellationToken::new();
                let activity = Arc::new(Activity::new(&sock, &cancel));
                let mut guard = StallGuard::new(
                    sock,
                    &HttpLimits::default().with_send_buffer(asked),
                    cancel,
                    Arc::new(Counters::default()),
                    activity,
                    oneshot::channel().0,
                );
                let wrote = guard.write(&[0u8; 64 * 1024]).await.unwrap();
                assert_eq!(wrote, one_write, "send_buffer={asked}");
            }
        });
    }

    /// A guard whose kernel holds 16 KiB its client has not read, where it
    /// goes to linger, and the client.
    async fn guard_holding_bytes() -> (
        StallGuard,
        oneshot::Receiver<StallGuard>,
        std::net::TcpStream,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        guard_holding(16 * 1024, listener, client).await
    }

    /// [`guard_holding_bytes`] with `bytes` for a client that connected to
    /// `listener`.
    async fn guard_holding(
        bytes: usize,
        listener: TcpListener,
        client: std::net::TcpStream,
    ) -> (
        StallGuard,
        oneshot::Receiver<StallGuard>,
        std::net::TcpStream,
    ) {
        let (sock, _) = listener.accept().await.unwrap();
        guard_holding_on(bytes, sock, client).await
    }

    /// [`guard_holding`] on the server's side `sock` of the connection.
    async fn guard_holding_on(
        bytes: usize,
        sock: TcpStream,
        client: std::net::TcpStream,
    ) -> (
        StallGuard,
        oneshot::Receiver<StallGuard>,
        std::net::TcpStream,
    ) {
        let (back, lingering) = oneshot::channel();
        let cancel = CancellationToken::new();
        let activity = Arc::new(Activity::new(&sock, &cancel));
        let mut guard = StallGuard::new(
            sock,
            &HttpLimits::default().with_write_timeout(Duration::from_secs(10)),
            cancel,
            Arc::new(Counters::default()),
            activity,
            back,
        );
        guard.write_all(&vec![0; bytes]).await.unwrap();
        (guard, lingering, client)
    }

    /// The option that resets a connection is still taken once both its
    /// directions are shut, as when a lingering connection's client has
    /// ended its side.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_socket_shut_both_ways_still_takes_the_reset() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        on_a_runtime(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (mut sock, _) = listener.accept().await.unwrap();
            allow_options_after_shutdown(&sock);
            client.shutdown(std::net::Shutdown::Write).unwrap();
            sock.shutdown().await.unwrap();
            assert_eq!(sock.read(&mut [0u8; 1]).await.unwrap(), 0);
            sock.set_zero_linger().unwrap();
        });
    }

    /// Whether the client, reading everything, sees its connection reset
    /// rather than closed.
    fn reset_seen_by(client: std::net::TcpStream) -> bool {
        read_to_the_end(client).1
    }

    /// What the client reads to the end of its connection: the bytes, and
    /// whether the end is a reset rather than a close.
    fn read_to_the_end(mut client: std::net::TcpStream) -> (usize, bool) {
        use std::io::Read;
        // macOS refuses every socket option (`EINVAL`) once both directions
        // are shut, as after the reset; a read there never waits.
        match client.set_read_timeout(Some(Duration::from_secs(5))) {
            Err(e) if cfg!(target_os = "macos") && e.kind() == io::ErrorKind::InvalidInput => {}
            set => set.unwrap(),
        }
        let (mut got, mut buf) = (0, [0u8; 16 * 1024]);
        loop {
            match client.read(&mut buf) {
                Ok(0) => return (got, false),
                Ok(n) => got += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    return (got, true);
                }
                Err(e) => panic!("{e}"),
            }
        }
    }

    /// What the client has sent that the server has not read.
    #[derive(Debug, PartialEq)]
    enum Unread {
        Nothing,
        Bytes(usize),
        /// No bytes, and the client has ended its side.
        Ended,
    }

    fn unread(sock: &TcpStream) -> Unread {
        unread_on(&socket2::SockRef::from(sock))
    }

    /// [`unread`], for a second handle of the server's socket: it looks
    /// while the linger holds the guard.
    fn unread_on(sock: &socket2::Socket) -> Unread {
        let mut buf = vec![std::mem::MaybeUninit::uninit(); 128 * 1024];
        match sock.peek(&mut buf) {
            Ok(0) => Unread::Ended,
            Ok(n) => Unread::Bytes(n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Unread::Nothing,
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn a_guard_handed_back_and_dropped_with_its_channel_resets() {
        let client = on_a_runtime(async {
            let (guard, lingering, client) = guard_holding_bytes().await;
            // As when the connection's task is dropped while hyper holds
            // the guard: the handback succeeds, then the channel goes.
            drop(guard);
            drop(lingering);
            client
        });
        assert!(reset_seen_by(client));
    }

    #[test]
    fn a_guard_dropped_before_its_linger_ends_resets() {
        let client = on_a_runtime(async {
            let (guard, lingering, client) = guard_holding_bytes().await;
            drop(guard);
            drop(lingering.await.unwrap());
            client
        });
        assert!(reset_seen_by(client));
    }

    #[test]
    fn a_linger_that_ends_with_every_byte_taken_closes() {
        on_a_runtime(async {
            let (guard, lingering, mut client) = guard_holding_bytes().await;
            drop(guard);
            let mut guard = lingering.await.unwrap();
            let reader = std::thread::spawn(move || {
                use std::io::Read;
                let mut buf = vec![0u8; 16 * 1024];
                client.read_exact(&mut buf).unwrap();
                // Where the kernel's count is not read, the client's end
                // of its side ends the linger.
                client.shutdown(std::net::Shutdown::Write).unwrap();
                client
            });
            guard.linger().await;
            assert!(matches!(guard.ending(), Ending::Close));
            drop(reader.join().unwrap());
        });
    }

    #[test]
    fn the_statistics_give_the_bytes_written_and_not_acknowledged() {
        let held =
            |written, sent, in_flight| held_by_statistics(written, || Some((sent, in_flight)));
        assert_eq!(held_by_statistics(0, || panic!("asked")), Some(0));
        assert_eq!(held_by_statistics(100, || None), None);
        assert_eq!(held(100, 0, 0), Some(100));
        assert_eq!(held(100, 60, 10), Some(50));
        assert_eq!(held(100, 100, 0), Some(0));
        // More sent than written, as when a byte sent again counts twice.
        assert_eq!(held(100, 130, 20), Some(0));
    }

    /// [`guard_holding_bytes`]'s guard as it begins to linger, and the client.
    async fn lingering_guard() -> (StallGuard, std::net::TcpStream) {
        let (guard, lingering, client) = guard_holding_bytes().await;
        drop(guard);
        (lingering.await.unwrap(), client)
    }

    /// Without a count nothing says when the client has taken every byte,
    /// so the server's side is shut first on Windows too, and the client's
    /// end of its side ends the linger.
    #[test]
    fn without_a_count_a_linger_shuts_first_and_ends_with_the_clients_side() {
        on_a_runtime(async {
            let (mut guard, mut client) = lingering_guard().await;
            let reader = std::thread::spawn(move || {
                use std::io::Read;
                client
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut got = Vec::new();
                client.read_to_end(&mut got).map(|_| got.len())
            });
            guard.linger_on(true, |_| None).await;
            assert_eq!(reader.join().unwrap().unwrap(), 16 * 1024);
            assert!(guard.shut);
            assert!(matches!(guard.ending(), Ending::Close));
        });
    }

    #[test]
    fn without_a_count_a_client_that_keeps_its_side_open_ends_at_the_write_timeout() {
        on_a_runtime(async {
            let (mut guard, _client) = lingering_guard().await;
            guard.write_timeout = Duration::from_millis(200);
            let began = Instant::now();
            guard.linger_on(true, |_| None).await;
            assert!(began.elapsed() >= Duration::from_millis(200));
            assert_eq!(guard.counters.write_timeouts.load(Ordering::Relaxed), 1);
            assert!(matches!(guard.ending(), Ending::Reset));
        });
    }

    /// The look that ends a rate window can be the first to find every
    /// byte taken: that client is closed in order, however few bytes it took
    /// over the window, and no write timeout is counted.
    #[test]
    fn a_client_that_has_taken_every_byte_when_a_rate_window_ends_is_closed_in_order() {
        use std::cell::Cell;
        const WINDOW: Duration = Duration::from_millis(400);
        on_a_runtime(async {
            let (mut guard, _client) = lingering_guard().await;
            guard.write_timeout = WINDOW;
            // 16 KiB over a window is far below this rate.
            guard.min_send_rate = 1 << 30;
            let first = Cell::new(None::<Instant>);
            let (with_bytes, read_zero) = (Cell::new(0), Cell::new(false));
            let count = |_: &TcpStream| {
                let began = first.get().unwrap_or_else(Instant::now);
                first.set(Some(began));
                if began.elapsed() < WINDOW / 2 {
                    with_bytes.set(with_bytes.get() + 1);
                    return Some(16 * 1024);
                }
                // This look takes a whole window, as over a pause of the
                // server's thread: a window that began before it has ended
                // when it reads 0.
                std::thread::sleep(WINDOW);
                read_zero.set(true);
                Some(0)
            };
            guard.linger_on(true, count).await;
            // The linger asks twice before its wait, and its window begins
            // there: only a later look can end it.
            assert!(
                read_zero.get() && with_bytes.get() >= 3,
                "the row's precondition is not met: no look of the linger's wait ended a rate \
                 window with 0 (read 0: {}, looks with bytes before it: {})",
                read_zero.get(),
                with_bytes.get()
            );
            assert_eq!(guard.counters.write_timeouts.load(Ordering::Relaxed), 0);
            assert!(guard.taken);
            assert!(matches!(guard.ending(), Ending::Close));
        });
    }

    /// A count that reads 0 too early lets the client go with a close in
    /// order: it still gets every byte.
    #[test]
    fn a_count_that_reads_low_ends_the_linger_early_and_cuts_no_byte() {
        use std::io::Read;
        on_a_runtime(async {
            let (mut guard, mut client) = lingering_guard().await;
            let linger = guard.linger_on(true, |_| Some(0));
            tokio::time::timeout(Duration::from_secs(5), linger)
                .await
                .expect("a count of 0 ends the linger");
            assert!(guard.shut, "the server's end follows the bytes it holds");
            assert!(matches!(guard.ending(), Ending::Close));
            drop(guard);
            let mut got = Vec::new();
            client.read_to_end(&mut got).unwrap();
            assert_eq!(got.len(), 16 * 1024);
        });
    }

    /// What the kernel says of the server's socket `sock`, and whether the
    /// client's reset is in: on Windows by a peek, elsewhere by the socket's
    /// state, which leaves the pending error for the linger to find.
    fn look_for_a_reset(sock: &TcpStream, written: u64) -> (String, bool) {
        let count = unacknowledged(sock, written);
        if cfg!(windows) {
            let peeked =
                socket2::SockRef::from(sock).peek(&mut [std::mem::MaybeUninit::uninit(); 1]);
            let reset = matches!(&peeked, Err(e) if e.kind() != io::ErrorKind::WouldBlock);
            (format!("peek {peeked:?}, count {count:?}"), reset)
        } else {
            let ended = connection_ended(sock);
            (format!("closed {ended}, count {count:?}"), ended)
        }
    }

    /// The client's reset can come after the linger has looked for one and
    /// before it asks for the count, which may then fail or read 0: as from
    /// a client that has ended its side, or has taken every byte.
    #[test]
    fn a_reset_that_comes_as_the_count_is_asked_does_not_read_as_taken() {
        for (client_ends, after) in [
            (true, None),
            (true, Some(0)),
            (false, None),
            (false, Some(0)),
        ] {
            on_a_runtime(async {
                // Through a small window most of the bytes stay with the
                // server, whose kernel goes on sending them to a client that
                // has closed: Windows may answer only those with a reset.
                const BYTES: usize = 64 * 1024;
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let client =
                    socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)
                        .unwrap();
                client.set_recv_buffer_size(4096).unwrap();
                client
                    .connect(&listener.local_addr().unwrap().into())
                    .unwrap();
                let (guard, lingering, client) =
                    guard_holding(BYTES, listener, client.into()).await;
                drop(guard);
                let mut guard = lingering.await.unwrap();
                if client_ends {
                    client.shutdown(std::net::Shutdown::Write).unwrap();
                }
                let client = std::cell::Cell::new(Some(client));
                let (asked, reset) = (std::cell::Cell::new(0), std::cell::Cell::new(false));
                let looks = std::cell::RefCell::new(Vec::new());
                let began = Instant::now();
                let count = |sock: &TcpStream| {
                    let look = || {
                        let (seen, reset) = look_for_a_reset(sock, BYTES as u64);
                        let at = began.elapsed().as_millis();
                        looks.borrow_mut().push(format!("{at} ms {seen}"));
                        reset
                    };
                    asked.set(asked.get() + 1);
                    // By the fourth the linger has read the client's end.
                    if asked.get() < 4 {
                        look();
                        return Some(BYTES);
                    }
                    // Closed with bytes unread: the client's kernel resets.
                    drop(client.take());
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !reset.get() && Instant::now() < deadline {
                        reset.set(look());
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    after
                };
                let linger =
                    tokio::time::timeout(Duration::from_secs(8), guard.linger_on(true, count));
                let ended = linger.await.is_ok();
                let read = guard.sock().try_read(&mut [0u8; 1]);
                let pending = guard.sock().take_error();
                let seen = format!(
                    "the client ended its side first: {client_ends}, the count after its reset \
                     {after:?}; the linger ended: {ended}, reset {}, taken {}; a read then \
                     {read:?}, the pending error then {pending:?}; at each count {:?}",
                    guard.reset,
                    guard.taken,
                    looks.borrow()
                );
                assert!(reset.get(), "no reset reached the server's socket; {seen}");
                assert!(ended, "the linger went on after the reset; {seen}");
                assert!(!guard.taken, "the reset read as every byte taken; {seen}");
                assert!(guard.reset, "the linger did not see the reset; {seen}");
                assert_eq!(
                    guard.counters.write_timeouts.load(Ordering::Relaxed),
                    0,
                    "{seen}"
                );
            });
        }
    }

    /// The count can say that the client has taken every byte while bytes
    /// it sent wait unread, and a close with those unread is a reset: the
    /// first end the client sees where the server's side is still open, as
    /// on Windows. They are read first, in each form.
    #[test]
    fn what_a_client_sent_is_read_before_the_close_that_follows_every_byte_taken() {
        use std::io::Write;
        const SENT: usize = 16 * 1024;
        let seen = [false, true].map(|windows| {
            on_a_runtime(async {
                let (mut guard, mut client) = lingering_guard().await;
                client.write_all(&[b'x'; SENT]).unwrap();
                until("the client's bytes have arrived", || {
                    unread(guard.sock()) != Unread::Nothing
                });
                guard.linger_on(windows, |_| Some(0)).await;
                let left = unread(guard.sock());
                drop(guard);
                (left, read_to_the_end(client))
            })
        });
        // Nothing of the client's left unread; every byte, then a close.
        let whole = || (Unread::Nothing, (16 * 1024, false));
        assert_eq!(
            seen,
            [whole(), whole()],
            "in the form for the other systems, then in the form for Windows"
        );
    }

    /// What the client sends once it has taken every byte is read too, up
    /// to its end of its side, which ends the wait.
    #[test]
    fn what_a_client_sends_after_it_has_taken_every_byte_is_read_up_to_its_end() {
        use std::io::Write;
        const PART: usize = 8 * 1024;
        for windows in [false, true] {
            on_a_paused_runtime(async {
                let (mut guard, mut client) = lingering_guard().await;
                client.write_all(&[b'x'; PART]).unwrap();
                until("the client's first bytes have arrived", || {
                    unread(guard.sock()) != Unread::Nothing
                });
                let began = Instant::now();
                let read = Arc::new(AtomicBool::new(false));
                let linger = async {
                    guard.linger_on(windows, |_| Some(0)).await;
                    read.store(true, Ordering::Relaxed);
                    began.elapsed()
                };
                let later = async {
                    // The clock moves only while the server waits: by now it
                    // has read what had come.
                    tokio::time::sleep(LINGER_READ_ON / 2).await;
                    let read = Arc::clone(&read);
                    busy(move || {
                        client.write_all(&[b'x'; PART]).unwrap();
                        client.shutdown(std::net::Shutdown::Write).unwrap();
                        // The clock stands still until the linger has ended,
                        // or has not for long.
                        let deadline = std::time::Instant::now() + Duration::from_secs(5);
                        while !read.load(Ordering::Relaxed) && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        client
                    })
                    .await
                };
                let (took, client) = tokio::join!(linger, later);
                assert!(
                    took >= LINGER_READ_ON / 2 && took < LINGER_READ_ON,
                    "windows={windows}: the linger ended after {took:?}: before the client's \
                     later bytes, or only at its bound"
                );
                assert_eq!(unread(guard.sock()), Unread::Ended, "windows={windows}");
                assert!(matches!(guard.ending(), Ending::Close));
                drop(guard);
                assert_eq!(read_to_the_end(client), (16 * 1024, false));
            });
        }
    }

    /// A client that has taken every byte and keeps its side open is read
    /// for `LINGER_READ_ON` more, the server's side shut, and then closed.
    #[test]
    fn a_client_that_keeps_its_side_open_is_closed_a_read_on_after_it_has_taken_every_byte() {
        for windows in [false, true] {
            on_a_paused_runtime(async {
                // The figure the documentation gives.
                assert_eq!(LINGER_READ_ON, Duration::from_millis(250));
                let (mut guard, client) = lingering_guard().await;
                let began = Instant::now();
                guard.linger_on(windows, |_| Some(0)).await;
                let took = began.elapsed();
                // The paused clock moves from timer to timer: to this
                // wait's own, within a timer's millisecond.
                assert!(
                    took >= LINGER_READ_ON && took < LINGER_READ_ON + Duration::from_millis(10),
                    "windows={windows}: the linger ended after {took:?}"
                );
                assert!(guard.shut, "windows={windows}");
                assert!(matches!(guard.ending(), Ending::Close));
                drop(guard);
                assert_eq!(read_to_the_end(client), (16 * 1024, false));
            });
        }
    }

    /// The reading on is counted from when the client has taken every byte,
    /// however long that took.
    #[test]
    fn the_read_on_is_counted_from_when_the_client_has_taken_every_byte() {
        use std::cell::Cell;
        const TAKES: Duration = Duration::from_millis(500);
        const _: () = assert!(TAKES.as_millis() > LINGER_READ_ON.as_millis());
        for windows in [false, true] {
            on_a_paused_runtime(async {
                let (mut guard, _client) = lingering_guard().await;
                let began = Instant::now();
                let taken_at = Cell::new(None::<Instant>);
                let count = |_: &TcpStream| {
                    if began.elapsed() < TAKES {
                        return Some(16 * 1024);
                    }
                    taken_at.set(taken_at.get().or_else(|| Some(Instant::now())));
                    Some(0)
                };
                guard.linger_on(windows, count).await;
                let took = taken_at
                    .get()
                    .expect("the row's precondition is not met: the count never read 0")
                    .elapsed();
                assert!(
                    took >= LINGER_READ_ON && took < LINGER_READ_ON + Duration::from_millis(10),
                    "windows={windows}: the linger ended {took:?} after the count read 0"
                );
                assert!(matches!(guard.ending(), Ending::Close));
            });
        }
    }

    /// How a linger with a `write_timeout` shorter than `LINGER_READ_ON`
    /// and a rate no client meets ends, on a paused clock, with `count`
    /// told whether the linger reads on yet: after how long, the write
    /// timeouts counted, and whether with a close.
    fn read_on_under_a_short_write_timeout(
        windows: bool,
        count: impl Fn(bool) -> Option<usize>,
    ) -> (Duration, u64, bool) {
        const SHORT: Duration = Duration::from_millis(100);
        const _: () = assert!(SHORT.as_millis() < LINGER_READ_ON.as_millis());
        on_a_paused_runtime(async {
            let (mut guard, _client) = lingering_guard().await;
            guard.write_timeout = SHORT;
            guard.min_send_rate = 1 << 30;
            let activity = Arc::clone(&guard.activity);
            let began = Instant::now();
            let count = |_: &TcpStream| count(activity.read_on.load(Ordering::Relaxed));
            guard.linger_on(windows, count).await;
            let took = began.elapsed();
            (
                took,
                guard.counters.write_timeouts.load(Ordering::Relaxed),
                matches!(guard.ending(), Ending::Close),
            )
        })
    }

    /// `write_timeout` judges a client that takes nothing: one that has
    /// taken every byte is read for the whole of `LINGER_READ_ON` and
    /// closed, also under a `write_timeout` shorter than that.
    #[test]
    fn a_write_timeout_shorter_than_the_read_on_does_not_end_it() {
        for windows in [false, true] {
            let (took, write_timeouts, closes) =
                read_on_under_a_short_write_timeout(windows, |_| Some(0));
            assert!(
                took >= LINGER_READ_ON && took < LINGER_READ_ON + Duration::from_millis(10),
                "windows={windows}: the linger ended after {took:?}"
            );
            assert_eq!((write_timeouts, closes), (0, true), "windows={windows}");
        }
    }

    /// Once the client has taken every byte, the kernel's count is not
    /// asked again and no rate is judged: a count that reads more later,
    /// over a whole rate window, ends nothing.
    #[test]
    fn a_count_that_reads_more_once_every_byte_was_taken_is_not_judged() {
        for windows in [false, true] {
            let (took, write_timeouts, closes) =
                read_on_under_a_short_write_timeout(windows, |reads_on| {
                    Some(if reads_on { 16 * 1024 } else { 0 })
                });
            assert!(
                took >= LINGER_READ_ON && took < LINGER_READ_ON + Duration::from_millis(10),
                "windows={windows}: the linger ended after {took:?}"
            );
            assert_eq!((write_timeouts, closes), (0, true), "windows={windows}");
        }
    }

    /// A client that has ended its side is not waited for, whether the
    /// server had read its end before or reads it now.
    #[test]
    fn a_client_that_has_ended_its_side_is_closed_as_soon_as_it_has_taken_every_byte() {
        use tokio::io::AsyncReadExt;
        for (windows, end_read) in [(false, false), (false, true), (true, false), (true, true)] {
            on_a_paused_runtime(async {
                let (mut guard, client) = lingering_guard().await;
                client.shutdown(std::net::Shutdown::Write).unwrap();
                if end_read {
                    assert_eq!(guard.read(&mut [0u8; 1]).await.unwrap(), 0);
                    assert!(guard.client_ended);
                } else {
                    until("the client's end has arrived", || {
                        unread(guard.sock()) == Unread::Ended
                    });
                }
                let began = Instant::now();
                guard.linger_on(windows, |_| Some(0)).await;
                // No timer ended it: the paused clock has not moved.
                assert_eq!(
                    began.elapsed(),
                    Duration::ZERO,
                    "windows={windows}, its end read before: {end_read}"
                );
                assert!(matches!(guard.ending(), Ending::Close));
                drop(guard);
                assert_eq!(read_to_the_end(client), (16 * 1024, false));
            });
        }
    }

    /// What a lingering client sends is held to `LINGER_DISCARD_CAP` over
    /// the whole linger: the bytes discarded before it had taken every byte
    /// count on. The cap to the byte is within it: the linger reads on and
    /// closes; one byte more is a reset.
    #[test]
    fn the_discard_cap_counts_on_once_the_client_has_taken_every_byte() {
        use std::io::Write;
        for (windows, later) in cap_edges() {
            on_a_runtime(async {
                let (mut guard, mut client) = lingering_guard().await;
                client.write_all(&vec![b'x'; SENT_FIRST]).unwrap();
                until("the client's bytes have arrived", || {
                    unread(guard.sock()) == Unread::Bytes(SENT_FIRST)
                });
                let client = std::cell::RefCell::new(client);
                let sent_again = std::cell::Cell::new(false);
                let count = |sock: &TcpStream| {
                    if sent_again.get() {
                        return Some(0);
                    }
                    // The kernel holds bytes until the linger has discarded
                    // what the client sent first; then the client sends
                    // more and has taken every byte.
                    if unread(sock) != Unread::Nothing {
                        return Some(16 * 1024);
                    }
                    client.borrow_mut().write_all(&vec![b'x'; later]).unwrap();
                    until("the client's later bytes have arrived", || {
                        unread(sock) == Unread::Bytes(later)
                    });
                    sent_again.set(true);
                    Some(0)
                };
                tokio::time::timeout(Duration::from_secs(5), guard.linger_on(windows, count))
                    .await
                    .expect("the linger ends");
                assert!(
                    sent_again.get(),
                    "the row's precondition is not met: the client sent nothing once the \
                     linger had discarded its first bytes"
                );
                assert_held_to_the_cap(&mut guard, windows, later);
            });
        }
    }

    /// What a client sends first in the discard-cap tests: within
    /// `LINGER_DISCARD_CAP`, as is what it sends later, alone.
    const SENT_FIRST: usize = 40 * 1024;

    /// What the client sends later: with [`SENT_FIRST`] the cap to the
    /// byte, then one byte more, each in the form for the other systems and
    /// in the form for Windows.
    fn cap_edges() -> [(bool, usize); 4] {
        const FILLS: usize = LINGER_DISCARD_CAP - SENT_FIRST;
        [
            (false, FILLS),
            (false, FILLS + 1),
            (true, FILLS),
            (true, FILLS + 1),
        ]
    }

    /// The end of a linger that has discarded [`SENT_FIRST`] bytes and then
    /// `later`: within the cap a close with nothing left unread, over it a
    /// reset.
    fn assert_held_to_the_cap(guard: &mut StallGuard, windows: bool, later: usize) {
        let over = SENT_FIRST + later > LINGER_DISCARD_CAP;
        let seen = (
            guard.reset,
            matches!(guard.ending(), Ending::Reset),
            !over && unread(guard.sock()) != Unread::Nothing,
        );
        assert_eq!(
            seen,
            (over, over, false),
            "windows={windows}: {SENT_FIRST} bytes, then {later}, at a cap of \
             {LINGER_DISCARD_CAP}: the linger's reset, the ending a reset, bytes left unread"
        );
    }

    /// While a connection whose client has taken every byte is still read,
    /// a newcomer that takes its place closes it at once, and the server's
    /// stop resets it at once.
    #[test]
    fn a_newcomer_or_the_servers_stop_ends_the_reading_on_at_once() {
        for (windows, stop) in [(false, false), (false, true), (true, false), (true, true)] {
            on_a_paused_runtime(async {
                let (mut guard, _client) = lingering_guard().await;
                let ends = if stop {
                    guard.cancel.clone()
                } else {
                    guard.activity.evict.clone()
                };
                let began = Instant::now();
                let linger = async {
                    guard.linger_on(windows, |_| Some(0)).await;
                    began.elapsed()
                };
                let end = async {
                    tokio::time::sleep(LINGER_READ_ON / 2).await;
                    ends.cancel();
                };
                let (took, ()) = tokio::join!(linger, end);
                assert!(
                    took >= LINGER_READ_ON / 2 && took < LINGER_READ_ON,
                    "windows={windows}, the server's stop: {stop}: the linger ended after {took:?}"
                );
                match guard.ending() {
                    Ending::Reset => assert!(stop, "windows={windows}: a newcomer reset it"),
                    Ending::Close => assert!(!stop, "windows={windows}: the stop closed it"),
                    Ending::Linger(_) => unreachable!("it lingers already"),
                }
            });
        }
    }

    /// A newcomer that takes the place ends the linger at once, and a close
    /// follows: what the client has sent by then is read first, without a
    /// wait, or the close would be a reset.
    #[test]
    fn what_a_client_has_sent_is_read_before_the_close_for_a_newcomer() {
        use std::io::Write;
        const SENT: usize = 16 * 1024;
        let seen = [false, true].map(|windows| {
            on_a_runtime(async {
                let (mut guard, mut client) = lingering_guard().await;
                // As after the linger's last read: the runtime knows of
                // nothing to read, and hears of nothing before the newcomer.
                let nothing = guard.sock().try_read(&mut [0u8; 1]).map_err(|e| e.kind());
                assert_eq!(nothing, Err(io::ErrorKind::WouldBlock));
                client.write_all(&[b'x'; SENT]).unwrap();
                until("the client's bytes have arrived", || {
                    unread(guard.sock()) != Unread::Nothing
                });
                guard.activity.evict.cancel();
                guard.linger_on(windows, |_| Some(0)).await;
                let left = unread(guard.sock());
                let closes = matches!(guard.ending(), Ending::Close);
                drop(guard);
                (left, closes, read_to_the_end(client))
            })
        });
        // Nothing of the client's left unread; every byte, then a close.
        let whole = || (Unread::Nothing, true, (16 * 1024, false));
        assert_eq!(
            seen,
            [whole(), whole()],
            "in the form for the other systems, then in the form for Windows"
        );
    }

    /// What is read before the close for a newcomer counts under
    /// `LINGER_DISCARD_CAP` with what the linger has discarded: the cap
    /// to the byte is within it, one byte more is a reset.
    #[test]
    fn what_is_read_before_the_close_for_a_newcomer_is_held_to_the_discard_cap() {
        use std::io::Write;
        for (windows, later) in cap_edges() {
            on_a_runtime(async {
                let (mut guard, mut client) = lingering_guard().await;
                client.write_all(&vec![b'x'; SENT_FIRST]).unwrap();
                until("the client's bytes have arrived", || {
                    unread(guard.sock()) == Unread::Bytes(SENT_FIRST)
                });
                let client = std::cell::RefCell::new(client);
                let newcomer = guard.activity.evict.clone();
                let count = |sock: &TcpStream| {
                    if newcomer.is_cancelled() {
                        return Some(0);
                    }
                    // The kernel holds bytes until the linger has discarded
                    // what the client sent first; then the client sends
                    // more, and a newcomer takes the place while those
                    // bytes wait.
                    if unread(sock) != Unread::Nothing {
                        return Some(16 * 1024);
                    }
                    client.borrow_mut().write_all(&vec![b'x'; later]).unwrap();
                    until("the client's later bytes have arrived", || {
                        unread(sock) == Unread::Bytes(later)
                    });
                    newcomer.cancel();
                    Some(0)
                };
                tokio::time::timeout(Duration::from_secs(5), guard.linger_on(windows, count))
                    .await
                    .expect("the linger ends");
                assert!(
                    newcomer.is_cancelled(),
                    "the row's precondition is not met: no newcomer came once the linger had \
                     discarded the client's first bytes"
                );
                assert_held_to_the_cap(&mut guard, windows, later);
            });
        }
    }

    /// A server whose thread is late at the end of `LINGER_READ_ON` has had
    /// one look at what the client sent in time, and a close with the rest
    /// unread would be a reset: it reads what has arrived first, without a
    /// wait.
    #[test]
    fn what_a_client_sent_in_time_is_read_before_the_close_by_a_late_server() {
        use std::io::Write;
        const SENT: usize = 16 * 1024;
        let seen = [false, true].map(|windows| {
            on_a_paused_runtime(async {
                let (mut guard, mut client) = lingering_guard().await;
                let server = socket2::SockRef::from(&*guard.sock()).try_clone().unwrap();
                let late = async move {
                    tokio::time::sleep(LINGER_READ_ON * 4 / 5).await;
                    client.write_all(&[b'x'; SENT]).unwrap();
                    until("the client's bytes have arrived", || {
                        unread_on(&server) == Unread::Bytes(SENT)
                    });
                    // The time passes with no turn of the server's thread.
                    tokio::time::advance(LINGER_READ_ON * 2 / 5).await;
                    client
                };
                let began = Instant::now();
                let (_, client) = tokio::join!(guard.linger_on(windows, |_| Some(0)), late);
                assert!(
                    began.elapsed() >= LINGER_READ_ON,
                    "the row's precondition is not met: the linger ended after {:?}",
                    began.elapsed()
                );
                let left = unread(guard.sock());
                let closes = matches!(guard.ending(), Ending::Close);
                drop(guard);
                (left, closes, read_to_the_end(client))
            })
        });
        // Nothing of the client's left unread; every byte, then a close.
        let whole = || (Unread::Nothing, true, (16 * 1024, false));
        assert_eq!(
            seen,
            [whole(), whole()],
            "in the form for the other systems, then in the form for Windows"
        );
    }

    /// What a late server reads before that close counts under
    /// `LINGER_DISCARD_CAP` with what the linger has discarded: the cap
    /// to the byte is within it, one byte more is a reset.
    #[test]
    fn what_a_late_server_reads_before_the_close_is_held_to_the_discard_cap() {
        use std::io::Write;
        for (windows, later) in cap_edges() {
            on_a_paused_runtime(async {
                let (mut guard, mut client) = lingering_guard().await;
                let server = socket2::SockRef::from(&*guard.sock()).try_clone().unwrap();
                let late = async move {
                    tokio::time::sleep(LINGER_READ_ON / 5).await;
                    client.write_all(&vec![b'x'; SENT_FIRST]).unwrap();
                    until("the client's bytes have arrived", || {
                        unread_on(&server) == Unread::Bytes(SENT_FIRST)
                    });
                    // The linger discards them: the clock stands still
                    // while this task takes its turns.
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while unread_on(&server) != Unread::Nothing {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "the row's precondition is not met: the linger has not \
                             discarded the client's first bytes"
                        );
                        tokio::task::yield_now().await;
                    }
                    client.write_all(&vec![b'x'; later]).unwrap();
                    until("the client's later bytes have arrived", || {
                        unread_on(&server) == Unread::Bytes(later)
                    });
                    // The time passes with no turn of the server's thread.
                    tokio::time::advance(LINGER_READ_ON).await;
                    client
                };
                let began = Instant::now();
                // The client stays open: its close would reset the server.
                let (_, _client) = tokio::join!(guard.linger_on(windows, |_| Some(0)), late);
                assert!(
                    began.elapsed() >= LINGER_READ_ON,
                    "the row's precondition is not met: the linger ended after {:?}",
                    began.elapsed()
                );
                assert_held_to_the_cap(&mut guard, windows, later);
            });
        }
    }

    /// [`StallGuard::linger_on`] for a client that has taken every byte:
    /// how long it went on.
    async fn read_on_for(guard: &mut StallGuard, windows: bool) -> Duration {
        let began = Instant::now();
        guard.linger_on(windows, |_| Some(0)).await;
        began.elapsed()
    }

    /// A newcomer at the cap needs one place. Of three connections that are
    /// still read, their clients having taken every byte, it takes the
    /// place of the oldest and ends that one's reading alone: the other two
    /// are read for the whole of `LINGER_READ_ON` and keep their places.
    #[test]
    fn a_newcomer_at_the_cap_ends_the_reading_on_of_one_connection_only() {
        let source = Source::of("192.0.2.1".parse().unwrap());
        for windows in [false, true] {
            on_a_paused_runtime(async {
                let places = Arc::new(Semaphore::new(3));
                let mut held = Held::default();
                let mut conns = Vec::new();
                for _ in 0..3 {
                    // The client stays open, so its connection is read on.
                    let (guard, client) = lingering_guard().await;
                    held.join(Arc::clone(&guard.activity), source, admit(&places));
                    conns.push((guard, client));
                }
                let [(oldest, _), (second, _), (third, _)] = &mut conns[..] else {
                    unreachable!("three connections");
                };
                let newcomer = async {
                    tokio::time::sleep(LINGER_READ_ON / 2).await;
                    let read_on = |h: &&Arc<Holder>| h.activity.read_on.load(Ordering::Relaxed);
                    let reading = held.list.iter().filter(read_on).count();
                    let freed = held.free_taken();
                    (reading, freed, places.available_permits(), held.list.len())
                };
                let (took, took_second, took_third, seen) = tokio::join!(
                    read_on_for(oldest, windows),
                    read_on_for(second, windows),
                    read_on_for(third, windows),
                    newcomer
                );
                let (reading, freed, free, holding) = seen;
                assert_eq!(
                    reading, 3,
                    "windows={windows}: the row's precondition is not met: {reading} of the \
                     three connections were read on when the newcomer came"
                );
                assert_eq!(
                    (freed, free, holding),
                    (true, 1, 2),
                    "windows={windows}: whether the newcomer freed a place, the places free \
                     after it, the connections that still hold one"
                );
                assert!(
                    took >= LINGER_READ_ON / 2 && took < LINGER_READ_ON,
                    "windows={windows}: the oldest connection's linger ended after {took:?}"
                );
                for took in [took_second, took_third] {
                    assert!(
                        took >= LINGER_READ_ON && took < LINGER_READ_ON + Duration::from_millis(10),
                        "windows={windows}: the linger of a connection whose place the \
                         newcomer did not need ended after {took:?} (the oldest's after \
                         {:?})",
                        LINGER_READ_ON / 2
                    );
                }
                for (guard, _) in &mut conns {
                    assert!(matches!(guard.ending(), Ending::Close), "windows={windows}");
                }
            });
        }
    }

    /// A newcomer at the cap takes the place of a connection that is still
    /// read once its client has taken every byte, on the linger's word: on
    /// every system, also where the newcomer's own look at the kernel's
    /// count does not exist, or says otherwise (a count the linger read
    /// low). Before the linger has said so, that look alone decides.
    #[test]
    fn a_newcomer_at_the_cap_takes_the_place_of_a_connection_that_is_still_read() {
        // More than the client's kernel takes while the client reads nothing:
        // the server's holds the rest unacknowledged.
        const BYTES: usize = if cfg!(target_os = "macos") {
            2 * 1024 * 1024
        } else {
            16 * 1024
        };
        let source = Source::of("192.0.2.1".parse().unwrap());
        for windows in [false, true] {
            on_a_paused_runtime(async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let (domain, stream) = (socket2::Domain::IPV4, socket2::Type::STREAM);
                let client = socket2::Socket::new(domain, stream, None).unwrap();
                client.set_recv_buffer_size(4096).unwrap();
                client
                    .connect(&listener.local_addr().unwrap().into())
                    .unwrap();
                let (sock, _) = listener.accept().await.unwrap();
                // Room for every byte at once: a write that waited would let
                // the paused clock run on to the write timeout.
                set_send_buffer(&sock, HOLDING_SEND_BUFFER);
                let (guard, lingering, client) = guard_holding_on(BYTES, sock, client.into()).await;
                drop(guard);
                let mut guard = lingering.await.unwrap();
                let places = Arc::new(Semaphore::new(1));
                let mut held = Held::default();
                held.join(Arc::clone(&guard.activity), source, admit(&places));
                held.free_taken();
                assert_eq!(
                    places.available_permits(),
                    0,
                    "windows={windows}: the row's precondition is not met: the place was free \
                     before the linger had said that the client has taken every byte; of {BYTES} \
                     bytes written the kernel holds {:?} unacknowledged, the client's receive \
                     buffer reads {:?}, the server's send buffer {:?}",
                    guard.unacknowledged(),
                    socket2::SockRef::from(&client).recv_buffer_size(),
                    socket2::SockRef::from(&*guard.sock()).send_buffer_size(),
                );
                let began = Instant::now();
                let linger = async {
                    guard.linger_on(windows, |_| Some(0)).await;
                    began.elapsed()
                };
                let newcomer = async {
                    tokio::time::sleep(LINGER_READ_ON / 2).await;
                    held.free_taken();
                    places.available_permits()
                };
                let (took, free) = tokio::join!(linger, newcomer);
                assert_eq!(free, 1, "windows={windows}: the newcomer found no place");
                assert!(
                    took >= LINGER_READ_ON / 2 && took < LINGER_READ_ON,
                    "windows={windows}: the linger ended after {took:?}"
                );
                assert!(matches!(guard.ending(), Ending::Close));
            });
        }
    }
}
