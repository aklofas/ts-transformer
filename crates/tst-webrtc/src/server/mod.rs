//! The WHEP server: [`WhepServer`].
//!
//! The submodules [`http`] and [`negotiate`] are public only for the
//! crate's integration tests and fuzz targets; they are not a supported
//! API.
//!
//! Each viewer session builds its own `Rtc`, so its DTLS certificate is
//! generated per session; no certificate is shared between viewers.

pub(crate) mod accept;
#[doc(hidden)]
pub mod http;
pub(crate) mod media;
#[doc(hidden)]
pub mod negotiate;
pub(crate) mod session;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
#[cfg(feature = "tls")]
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tracing::warn;

use crate::clock::{Clock, SystemClock};
use crate::config::MountConfig;
use crate::error::WhepServerError;
use crate::mount::{MediaMsg, MountHandle, MountId, MountState};
use crate::stats::{MountStats, ServerStats};
use crate::url::WhepUrl;

use accept::AcceptThread;
use media::{ControlMsg, MediaConfig, MediaThread, Waker};

pub(crate) use media::Published;

/// How long a control request (an offer, a delete) waits for the media
/// thread's reply.
const CONTROL_REPLY_TIMEOUT: Duration = Duration::from_secs(2);

/// How long [`WhepServer::stop`] waits for each of its two threads.
const STOP_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// How long `stop` and `Drop` wait for their own connection to the
/// signalling port, which wakes the accept thread.
const STOP_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Control requests queued for the media thread at most.
const CONTROL_QUEUE: usize = 64;

/// Mount messages (frames, KLV records) queued for the media thread at
/// most; a push that finds the queue full drops its frame and counts it.
const MEDIA_QUEUE: usize = 4096;

/// How long a viewer may take to connect (ICE and DTLS) before it is
/// closed.
const ICE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a connected viewer may stay disconnected, or its queue stay
/// full, before it is closed.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// The one path from the server's control side to the media thread.
///
/// A request queues a [`ControlMsg`] with `try_send` (never blocking), wakes
/// the thread, and waits a bounded time for the reply on a channel with
/// room for exactly one message; the media thread never blocks on a reply.
#[derive(Clone)]
pub(crate) struct ControlLink {
    tx: SyncSender<ControlMsg>,
    waker: Waker,
}

/// Why a control request got no reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unanswered {
    /// The queue was full (the request was not queued), the reply did not
    /// come within [`CONTROL_REPLY_TIMEOUT`] (the thread may still act on
    /// it), or a running thread dropped the request unanswered (whether it
    /// acted is unknown).
    Late,
    /// The media thread is gone, and has published that no session is
    /// open: its queue is disconnected, or dropped with the request in it.
    Gone,
}

impl ControlLink {
    /// Sends the request `make` builds around a fresh reply channel and
    /// waits up to [`CONTROL_REPLY_TIMEOUT`] for the reply.
    pub(crate) fn request<T>(
        &self,
        make: impl FnOnce(SyncSender<T>) -> ControlMsg,
    ) -> Result<T, Unanswered> {
        let deadline = Instant::now() + CONTROL_REPLY_TIMEOUT;
        let (reply, rx) = mpsc::sync_channel(1);
        match self.tx.try_send(make(reply)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => return Err(Unanswered::Late),
            Err(TrySendError::Disconnected(_)) => {
                // std's sender reads the disconnection with a Relaxed load;
                // the receiver's drop sets it with a SeqCst `fetch_or`. An
                // acquire fence after the load that saw it makes what the
                // media thread stored before that drop (the readers, the
                // flag) visible to what this thread reads next.
                fence(Ordering::Acquire);
                return Err(Unanswered::Gone);
            }
        }
        self.waker.wake();
        rx.recv_timeout(CONTROL_REPLY_TIMEOUT).map_err(|e| match e {
            RecvTimeoutError::Timeout => Unanswered::Late,
            // The thread answers every request it reads, and as it ends the
            // ones still queued. A reply dropped unanswered was dropped by a
            // panic: with the queue, which goes after the thread has
            // published that no session is open, or while the thread held
            // the request, before it has.
            RecvTimeoutError::Disconnected => self.confirm_gone(deadline),
        })
    }

    /// After a reply was dropped unanswered: waits, at most until
    /// `deadline`, for a `Sync` through the same queue. It is dropped
    /// unanswered too only with the queue or `syncs`, both dropped after the
    /// unwinding thread's `NoSessionsOnUnwind` has published that no session
    /// is open, so `Gone` holds once the readers show no session; an answer
    /// means the thread still runs (`Late`).
    fn confirm_gone(&self, deadline: Instant) -> Unanswered {
        let (reply, rx) = mpsc::sync_channel(1);
        let mut msg = ControlMsg::Sync { reply };
        loop {
            match self.tx.try_send(msg) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => {
                    // As in `request`: the disconnection was read Relaxed.
                    fence(Ordering::Acquire);
                    return Unanswered::Gone;
                }
                Err(TrySendError::Full(back)) if Instant::now() < deadline => {
                    msg = back;
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TrySendError::Full(_)) => return Unanswered::Late,
            }
        }
        self.waker.wake();
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Err(RecvTimeoutError::Disconnected) => Unanswered::Gone,
            Ok(()) | Err(RecvTimeoutError::Timeout) => Unanswered::Late,
        }
    }
}

/// The state the server, its accept thread and its mounts share.
pub(crate) struct Shared {
    pub(crate) url: WhepUrl,
    pub(crate) shutdown: AtomicBool,
    pub(crate) control: ControlLink,
    media_tx: SyncSender<MediaMsg>,
    /// Also read by the media thread (offer lookup, viewer gauges).
    pub(crate) mounts: Arc<Mutex<HashMap<MountId, Arc<MountState>>>>,
    next_mount: AtomicU32,
    /// Requests (POST and DELETE) refused for a missing or wrong
    /// bearer token.
    pub(crate) rejected_auth: AtomicU64,
    /// The server session config of a `wheps://` server.
    #[cfg(feature = "tls")]
    pub(crate) tls: Option<Arc<rustls::ServerConfig>>,
    /// What the media thread publishes: its counters and the sessions'
    /// statistics.
    published: Arc<Published>,
    /// The most sessions open at once; the media thread reads it for each
    /// offer.
    max_viewers: Arc<AtomicUsize>,
}

impl Shared {
    /// The mount at `path`, if any.
    pub(crate) fn mount_by_path(&self, path: &str) -> Option<Arc<MountState>> {
        let mounts = self.mounts.lock().unwrap_or_else(PoisonError::into_inner);
        mounts.values().find(|m| m.path == path).cloned()
    }
}

/// The server's two threads, taken by the first `stop`.
struct Threads {
    media: MediaThread,
    accept: AcceptThread,
}

/// A WHEP (WebRTC-HTTP Egress Protocol) playback server.
///
/// [`bind`](Self::bind) binds the signalling port (HTTP) and the media
/// port (UDP, shared by every viewer) and serves at once: there is no
/// separate start. Mounts are added with [`add_mount`](Self::add_mount);
/// a browser plays one by POSTing its SDP offer to the mount's path and
/// receives the answer and a session resource
/// (`/<mount>/sessions/<id>`) it can DELETE.
///
/// ```no_run
/// use tst_webrtc::{MountConfig, WhepServer};
/// use tst_core::mpegts::common::Pts90khz;
///
/// let server = WhepServer::bind("whep://0.0.0.0:8889?advertise=192.0.2.10")?;
/// let cam = server.add_mount("/cam1", MountConfig::default())?;
/// # let (au, key) = (Vec::<u8>::new(), true);
/// cam.push_video(&au, Pts90khz::new(0), key)?;
/// server.stop();
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// Viewers send their media to the addresses the answer offers. A bind on
/// one address offers it, plus `advertise=` (the public address of a host
/// behind NAT) when set. A bind on the wildcard address (`0.0.0.0`, `::`)
/// with no `advertise=` offers each viewer the local address its request
/// arrived on, and loopback, so the embedder never has to know the host's
/// addresses: the bind succeeds before the host has one, and an address
/// change needs no rebind. The media socket then replies by the kernel's
/// route to the viewer, so the address a remote viewer reached has to be
/// the source address of that route; a reverse proxy on the same host puts
/// every request on loopback and needs `advertise=`.
///
/// A `wheps://` URL serves the signalling over HTTPS with the certificate
/// and key named by `cert=` and `key=` (feature `tls`, on by default);
/// the media stays on UDP, encrypted by DTLS-SRTP as always. Without the
/// feature a `wheps://` bind is refused.
///
/// # A panic in the WebRTC stack
///
/// One media thread serves every viewer, so a panic inside the WebRTC
/// stack ends only the session it belongs to: the session is closed in
/// the same pass, counted in [`ServerStats::sessions_ended_panic`], and its
/// resource answers 404 from then on. A connected session takes the
/// datagrams from its viewer's address without the stack being asked, so
/// only sessions still connecting are asked whether a datagram is theirs.
/// A panic there closes nothing and is counted in
/// [`ServerStats::datagrams_panicked`]: the session whose answer panicked
/// is skipped for that datagram only, so it cuts no other session off, and
/// a second panic for the same datagram drops it. One datagram costs at
/// most two panics, and only while a session whose answer panics is
/// connecting: it is closed when it has not connected 10 s after its
/// answer. A panic while an offer is applied refuses that offer with 500.
/// A panic in this crate's own code on the media thread, outside these
/// guards, ends the thread and every session with it: from then on the
/// readers show no session open or listed and no viewer on any mount (the
/// counters keep their last values), a new offer is answered 503, a push
/// returns [`PushError::Closed`](crate::PushError::Closed), and
/// [`add_mount`](Self::add_mount), [`set_max_viewers`](Self::set_max_viewers)
/// and [`end_sessions`](Self::end_sessions) return
/// [`WhepServerError::Shutdown`], as after [`stop`](Self::stop); a call
/// refused that way, or an `end_sessions` the thread was carrying out when
/// it panicked, returns only once the readers show no session.
/// [`remove_mount`](Self::remove_mount) still takes a mount out, as after
/// `stop`, and `stop` still frees the ports.
/// The default panic hook still
/// prints a line to stderr for each panic, so an application whose peers
/// could trigger one with every datagram may want its own hook. A build
/// with `panic = "abort"` has no containment: the first panic ends the
/// process.
///
/// # Closing
///
/// [`stop`](Self::stop) closes the server and is idempotent. It cancels
/// first: every mount is marked closed (a later push returns
/// [`PushError::Closed`](crate::PushError::Closed)), the media thread is
/// told to stop and the accept thread is woken, and only then does it
/// wait, at most 2 seconds for each thread. Only the first call waits: a
/// later call returns at once, even while the first is still waiting. A
/// request being read when the server stops is answered with 503 or its
/// connection is closed; an offer waiting for the media thread is answered
/// with 503. Both ports are free when the first `stop` call returns,
/// unless a thread has not exited within that bound (the accept thread
/// still writing a response to a slow client, up to its 5-second write
/// timeout); it keeps its socket until it finishes.
///
/// [`Drop`] cancels the same way and does not wait: the mounts are closed
/// when the drop returns, and each thread closes its port when it ends on
/// its own, normally a moment later. Call `stop` first when the ports must
/// be free before the next step, a rebind on the same port for instance.
///
/// ## Per-language idiom
///
/// | Language | Idiom |
/// |----------|-------|
/// | Rust | `server.stop();` to wait for both threads, or let the server drop to cancel without waiting |
/// | Java | `server.stop()`, or `close()` (try-with-resources) to also free the native server |
/// | Kotlin | `server.use { … }`, or `server.stop()` |
/// | Swift | Not exposed in this release |
/// | Python | `with WhepServer.bind(...) as server:`, or `server.stop()` |
/// | C | Not exposed by the C binding in this release |
pub struct WhepServer {
    shared: Arc<Shared>,
    local: SocketAddr,
    media_addr: SocketAddr,
    threads: Mutex<Option<Threads>>,
    /// Both threads exited within `stop`'s bound.
    threads_joined: AtomicBool,
}

impl std::fmt::Debug for WhepServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WhepServer")
            .field("local_addr", &self.local)
            .field("media_addr", &self.media_addr)
            .finish_non_exhaustive()
    }
}

impl WhepServer {
    /// Binds a server on a `whep://` or `wheps://` URL and starts serving.
    ///
    /// The query keys are listed in [`url`](crate::url).
    ///
    /// # Errors
    ///
    /// [`WhepServerError::InvalidUrl`] when the URL does not parse, and
    /// the errors of [`bind_with`](Self::bind_with).
    pub fn bind(url: &str) -> Result<Self, WhepServerError> {
        Self::bind_with(WhepUrl::parse(url)?)
    }

    /// Binds a server on a parsed URL and starts serving.
    ///
    /// # Errors
    ///
    /// - [`WhepServerError::InvalidUrl`] when `url` fails
    ///   [`WhepUrl::validate`] (a hand-edited value). No port is bound.
    /// - [`WhepServerError::Tls`] for a `wheps://` URL whose certificate or
    ///   key cannot be loaded, or when the crate is built without the `tls`
    ///   feature. No port is bound in either case.
    /// - [`WhepServerError::Bind`] when the signalling or media port cannot
    ///   be bound, or a server thread cannot be started.
    pub fn bind_with(url: WhepUrl) -> Result<Self, WhepServerError> {
        Self::bind_with_clock(url, Arc::new(SystemClock))
    }

    /// [`bind_with`](Self::bind_with) with the media thread's clock
    /// supplied. A test seam; not a supported API.
    #[doc(hidden)]
    pub fn bind_with_clock(url: WhepUrl, clock: Arc<dyn Clock>) -> Result<Self, WhepServerError> {
        // Refused before any socket is bound, so a refused bind holds no port.
        url.validate()?;
        #[cfg(feature = "tls")]
        let tls = if url.tls { Some(load_tls(&url)?) } else { None };
        #[cfg(not(feature = "tls"))]
        if url.tls {
            return Err(WhepServerError::Tls("built without the tls feature".into()));
        }
        crate::ensure_crypto();

        let listener = TcpListener::bind(SocketAddr::new(url.addr, url.port))
            .map_err(|e| WhepServerError::Bind(e.kind()))?;
        let local = listener
            .local_addr()
            .map_err(|e| WhepServerError::Bind(e.kind()))?;

        let (media_tx, media_rx) = mpsc::sync_channel(MEDIA_QUEUE);
        let (ctrl_tx, ctrl_rx) = mpsc::sync_channel(CONTROL_QUEUE);
        let mounts = Arc::new(Mutex::new(HashMap::new()));
        let published = Arc::new(Published::default());
        let max_viewers = Arc::new(AtomicUsize::new(
            usize::try_from(url.max_viewers).unwrap_or(usize::MAX),
        ));
        let cfg = MediaConfig {
            bind: SocketAddr::new(url.addr, url.media_port),
            advertise: url.advertise,
            max_viewers: Arc::clone(&max_viewers),
            ice_timeout: ICE_TIMEOUT,
            disconnect_timeout: DISCONNECT_TIMEOUT,
        };
        let (media, waker, media_addr) = MediaThread::spawn(
            cfg,
            clock,
            media_rx,
            ctrl_rx,
            Arc::clone(&mounts),
            Arc::clone(&published),
        )
        .map_err(|e| WhepServerError::Bind(e.kind()))?;

        let shared = Arc::new(Shared {
            url,
            shutdown: AtomicBool::new(false),
            control: ControlLink { tx: ctrl_tx, waker },
            media_tx,
            mounts,
            next_mount: AtomicU32::new(0),
            rejected_auth: AtomicU64::new(0),
            #[cfg(feature = "tls")]
            tls,
            published,
            max_viewers,
        });
        let accept = match AcceptThread::spawn(listener, Arc::clone(&shared)) {
            Ok(accept) => accept,
            Err(e) => {
                let _ = shared.media_tx.try_send(MediaMsg::Stop);
                shared.control.waker.wake();
                media.join(STOP_JOIN_TIMEOUT);
                return Err(WhepServerError::Bind(e.kind()));
            }
        };
        Ok(Self {
            shared,
            local,
            media_addr,
            threads: Mutex::new(Some(Threads { media, accept })),
            threads_joined: AtomicBool::new(false),
        })
    }

    /// Adds a mount at `path` and returns its push handle.
    ///
    /// A path starts with `/`, names at least one segment, has no empty
    /// segment (no `//`, no trailing `/`), and holds printable ASCII other
    /// than `?` and `#`: the bytes a request target can carry, routed
    /// without decoding. Its next-to-last segment is not `sessions`, since
    /// `/<mount>/sessions/<id>` names a session. The RTSP server's rules
    /// differ: it takes a space and non-ASCII text, and refuses a last
    /// segment that names a track (`trackID=…`, `streamid=…`, `stream=…`).
    ///
    /// # Errors
    ///
    /// - [`WhepServerError::InvalidMountPath`] for a path that breaks
    ///   those rules.
    /// - [`WhepServerError::InvalidConfig`] when [`MountConfig::validate`]
    ///   refuses `cfg`.
    /// - [`WhepServerError::MountExists`] when `path` is already mounted.
    /// - [`WhepServerError::Shutdown`] after [`stop`](Self::stop), and once
    ///   the media thread has died (see the type's `# A panic in the WebRTC
    ///   stack`), whatever the arguments.
    pub fn add_mount(&self, path: &str, cfg: MountConfig) -> Result<MountHandle, WhepServerError> {
        let mut mounts = self
            .shared
            .mounts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Read under the lock both sweeps hold: `stop` sets its flag before
        // it takes the lock, a dying media thread sets its own while it holds
        // it. A mount inserted here is either refused or already in the map
        // when the sweep runs.
        if self.ended() {
            return Err(WhepServerError::Shutdown);
        }
        validate_mount_path(path)?;
        if mounts.values().any(|m| m.path == path) {
            return Err(WhepServerError::MountExists {
                path: path.to_string(),
            });
        }
        let id = MountId(self.shared.next_mount.fetch_add(1, Ordering::Relaxed));
        let state = Arc::new(MountState::new(
            id,
            path.to_string(),
            cfg,
            self.shared.media_tx.clone(),
            self.shared.control.waker.clone(),
            Some(Arc::clone(&self.shared.published)),
        )?);
        mounts.insert(id, Arc::clone(&state));
        Ok(MountHandle { state })
    }

    /// Removes the mount at `path`: its handles' pushes return
    /// [`PushError::Closed`](crate::PushError::Closed) and its viewers'
    /// sessions are closed. It does not wait for the media thread: the
    /// mount's [`sessions`](crate::MountHandle::sessions) is empty at once,
    /// and the server's [`stats`](Self::stats) stops counting its sessions
    /// once the media thread has removed them. After [`stop`](Self::stop),
    /// and once the media thread has died, it still takes the mount out of
    /// the server: nothing is left to close.
    ///
    /// # Errors
    ///
    /// [`WhepServerError::MountNotFound`] when nothing is mounted at
    /// `path`.
    pub fn remove_mount(&self, path: &str) -> Result<(), WhepServerError> {
        let removed = {
            let mut mounts = self
                .shared
                .mounts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let id = mounts
                .iter()
                .find(|(_, m)| m.path == path)
                .map(|(id, _)| *id);
            id.and_then(|id| mounts.remove(&id))
        };
        let Some(state) = removed else {
            return Err(WhepServerError::MountNotFound {
                path: path.to_string(),
            });
        };
        state.closed.store(true, Ordering::Release);
        // The mount is out of the map the media thread's gauge pass walks,
        // so a retained handle must not keep the last counts.
        state.stats.viewers.store(0, Ordering::Relaxed);
        state
            .stats
            .viewers_waiting_keyframe
            .store(0, Ordering::Relaxed);
        // The media thread also closes the sessions of a closed mount on
        // its own, so a full queue cannot keep them open.
        let _ = self
            .shared
            .media_tx
            .try_send(MediaMsg::MountRemoved(state.id));
        self.shared.control.waker.wake();
        Ok(())
    }

    /// Sets the most viewer sessions open at once across all mounts, from 0
    /// to 64. It applies to the next offer, and a full control queue cannot
    /// refuse it. 0 refuses every new viewer and keeps the connected ones;
    /// the URL's `max_viewers` takes 1 to 64, so 0 exists only here.
    /// Lowering the limit below the sessions open ends none of them, and an
    /// offer the media thread is already admitting when the limit falls is
    /// admitted.
    ///
    /// # Errors
    ///
    /// [`WhepServerError::Shutdown`] after [`stop`](Self::stop), and once
    /// the media thread has died, whatever `n`;
    /// [`WhepServerError::InvalidServerConfig`] above 64.
    pub fn set_max_viewers(&self, n: usize) -> Result<(), WhepServerError> {
        if self.ended() {
            return Err(WhepServerError::Shutdown);
        }
        check_max_viewers(n)?;
        // The media thread loads the limit once per offer: an offer that
        // arrives after this returns reads the new limit.
        self.shared.max_viewers.store(n, Ordering::Relaxed);
        Ok(())
    }

    /// Closes every viewer session on the mount at `path` and returns how
    /// many were open. The mount stays and admits new viewers; an ended
    /// session's resource answers 404 to its DELETE, as after a reap, and
    /// the browser sees its media stop. The readers no longer list the ended
    /// sessions once this returns.
    ///
    /// The sessions live on the media thread, so this asks it and waits at
    /// most 2 s for the answer.
    ///
    /// # Errors
    ///
    /// [`WhepServerError::Shutdown`] after [`stop`](Self::stop), and once
    /// the media thread has died (see the type's `# A panic in the WebRTC
    /// stack`), whatever `path`; [`WhepServerError::MountNotFound`] when no
    /// mount is at `path`; [`WhepServerError::Timeout`] when the media
    /// thread did not answer in time: busy (the sessions may still close
    /// once it gets to the request), or its request queue full (the request
    /// was not queued).
    pub fn end_sessions(&self, path: &str) -> Result<usize, WhepServerError> {
        if self.ended() {
            return Err(WhepServerError::Shutdown);
        }
        let mount =
            self.shared
                .mount_by_path(path)
                .ok_or_else(|| WhepServerError::MountNotFound {
                    path: path.to_string(),
                })?;
        let answer = self
            .shared
            .control
            .request(|reply| ControlMsg::EndSessions {
                mount: mount.id,
                reply,
            });
        match answer {
            Ok(Some(n)) => Ok(n),
            // The thread was ending when it read the request, or is gone.
            Ok(None) | Err(Unanswered::Gone) => Err(WhepServerError::Shutdown),
            Err(Unanswered::Late) if self.ended() => Err(WhepServerError::Shutdown),
            Err(Unanswered::Late) => Err(WhepServerError::Timeout),
        }
    }

    /// The server's counters, as the media thread last published them: the
    /// call never waits for that thread. A change of the set of sessions (an
    /// offer answered, a DELETE answered, a session closed) is published
    /// before anything is answered, so a read after a `201` or a DELETE's
    /// `200` counts it. Once the media thread has ended, `active_sessions` is
    /// 0 and the other counters keep their last values: after
    /// [`stop`](Self::stop), which waits up to 2 s for the thread (a thread
    /// still busy then ends on its own, and until it has, this and the mount
    /// gauges `viewers` and `viewers_waiting_keyframe` show what it last
    /// published), and from the moment a panic outside the containment
    /// ended it (see the type's `# A panic in the WebRTC stack`).
    pub fn stats(&self) -> ServerStats {
        let counters = self.shared.published.counters();
        let mounts = self
            .shared
            .mounts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len() as u64;
        counters.into_stats(mounts, self.shared.rejected_auth.load(Ordering::Relaxed))
    }

    /// The counters of the mount at `path`, or `None` when nothing is
    /// mounted there.
    pub fn mount_stats(&self, path: &str) -> Option<MountStats> {
        self.shared.mount_by_path(path).map(|m| m.stats.snapshot())
    }

    /// The signalling (HTTP) socket's address, with the kernel's port when
    /// the URL asked for port 0.
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// The media (UDP) socket's address, shared by every viewer.
    pub fn media_addr(&self) -> SocketAddr {
        self.media_addr
    }

    /// Stops the server; see the type's `# Closing` section. Idempotent and
    /// bounded: the first call waits at most 2 seconds for each of its two
    /// threads; a later call returns at once.
    pub fn stop(&self) {
        if !self.begin_stop() {
            return;
        }
        let threads = self
            .threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(Threads { media, accept }) = threads {
            let media_joined = media.join(STOP_JOIN_TIMEOUT);
            if !media_joined {
                warn!("WHEP server stop: the media thread did not exit within 2 s");
            }
            let accept_joined = accept.join(STOP_JOIN_TIMEOUT);
            if !accept_joined {
                warn!("WHEP server stop: the accept thread did not exit within 2 s");
            }
            self.threads_joined
                .store(media_joined && accept_joined, Ordering::Release);
        }
    }

    /// `stop` has begun, or the media thread has died: the calls that need
    /// that thread are refused as after `stop`.
    fn ended(&self) -> bool {
        self.shared.shutdown.load(Ordering::Acquire) || self.shared.published.media_thread_died()
    }

    /// The cancel half of [`stop`](Self::stop), and all of `Drop`: closes
    /// every mount and tells both threads to stop, without waiting for
    /// them. `true` when this call was the first.
    fn begin_stop(&self) -> bool {
        if self.shared.shutdown.swap(true, Ordering::AcqRel) {
            return false;
        }
        {
            let mounts = self
                .shared
                .mounts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for m in mounts.values() {
                m.closed.store(true, Ordering::Release);
            }
        }
        let _ = self.shared.media_tx.try_send(MediaMsg::Stop);
        // The message is lost when the queue is full, and the queue never
        // disconnects (every mount holds a sender): the thread's own flag
        // is what stops it.
        if let Some(threads) = self
            .threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            threads.media.signal();
        }
        // A connection wakes the accept thread out of accept(); it sees the
        // flag and exits.
        let begun = std::time::Instant::now();
        let woken = TcpStream::connect_timeout(&reachable(self.local), STOP_CONNECT_TIMEOUT);
        eprintln!(
            "TRACE whep stop wake took={:?} error={:?}",
            begun.elapsed(),
            woken.as_ref().err().map(|e| (e.kind(), e.raw_os_error()))
        );
        if let Err(e) = woken {
            warn!(error = %e, "WHEP server stop: could not wake the accept thread");
        }
        true
    }

    /// Wakes the media thread and waits (at most 2 s) until it has run one
    /// full pass (timers, reapers, gauges) after this call, so the pass saw
    /// the clock as it is now, and has published its statistics, the
    /// sessions' own counters included. `false` when the thread did not
    /// answer. A
    /// test seam for a server bound with a manual clock; not a supported
    /// API.
    #[doc(hidden)]
    pub fn wake_for_test(&self) -> bool {
        self.shared
            .control
            .request(|reply| ControlMsg::Sync { reply })
            .is_ok()
    }

    /// When the media thread's last test-hook stall began, and when it woke
    /// from it. A test seam; not a supported API.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn stall_for_test(&self) -> (Option<std::time::Instant>, Option<std::time::Instant>) {
        *self
            .shared
            .published
            .stall
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// `true` once [`stop`](Self::stop) has joined both server threads
    /// within its bound. A test seam; not a supported API.
    #[doc(hidden)]
    pub fn threads_joined_for_test(&self) -> bool {
        self.threads_joined.load(Ordering::Acquire)
    }
}

/// Cancels and detaches: the threads end on their own once they see the
/// stop. After [`stop`](WhepServer::stop) it does nothing.
impl Drop for WhepServer {
    fn drop(&mut self) {
        self.begin_stop();
    }
}

/// The address `stop` connects to: `local`, with loopback for a wildcard
/// bind.
fn reachable(local: SocketAddr) -> SocketAddr {
    let ip = match local.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, local.port())
}

/// The server certificate and key a `wheps://` URL names. `WhepUrl::parse`
/// guarantees both are present.
#[cfg(feature = "tls")]
fn load_tls(url: &WhepUrl) -> Result<Arc<rustls::ServerConfig>, WhepServerError> {
    match (&url.cert, &url.key) {
        (Some(cert), Some(key)) => crate::tls::load_server_config(Path::new(cert), Path::new(key)),
        _ => Err(WhepServerError::Tls(
            "wheps:// needs both cert= and key=".into(),
        )),
    }
}

/// Checks a mount path. The first three rules are the RTSP server's: a
/// leading `/`, no URL-reserved `?` or `#`, no control byte (C0 or DEL; the
/// detail does not echo such a path). The last two follow from how a WHEP
/// request reaches a mount: a request target is printable ASCII and is
/// routed by segment without decoding, so a space, a non-ASCII byte or an
/// empty segment would name a mount no request can reach, and a path shaped
/// `/<mount>/sessions/<id>` would be read as a session resource.
pub(crate) fn validate_mount_path(path: &str) -> Result<(), WhepServerError> {
    let invalid = |detail: String| Err(WhepServerError::InvalidMountPath { detail });
    if path.is_empty() || !path.starts_with('/') {
        return invalid(format!("path must start with '/'; got '{path}'"));
    }
    if path.contains('?') || path.contains('#') {
        return invalid(format!("path contains URL-reserved character: '{path}'"));
    }
    if path.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return invalid("path contains a control byte".to_string());
    }
    if !path.bytes().all(|b| b.is_ascii_graphic()) {
        return invalid(format!(
            "path contains a space or a non-ASCII byte: '{path}'"
        ));
    }
    if path[1..].split('/').any(str::is_empty) {
        return invalid(format!("path has an empty segment: '{path}'"));
    }
    if http::is_session_target(path) {
        return invalid(format!(
            "path has a session resource's shape (`/<mount>/sessions/<id>`): '{path}'"
        ));
    }
    Ok(())
}

/// The largest viewer limit, the URL's and [`WhepServer::set_max_viewers`]'s.
const MAX_VIEWERS: usize = 64;

/// Refuses a viewer limit above [`MAX_VIEWERS`].
fn check_max_viewers(n: usize) -> Result<(), WhepServerError> {
    if n > MAX_VIEWERS {
        return Err(WhepServerError::InvalidServerConfig {
            detail: format!("max_viewers must be 0 to {MAX_VIEWERS}; got {n}"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_viewer_limit_takes_0_to_64() {
        assert!(check_max_viewers(0).is_ok());
        assert!(check_max_viewers(64).is_ok());
        match check_max_viewers(65) {
            Err(e @ WhepServerError::InvalidServerConfig { .. }) => {
                assert_eq!(
                    e.to_string(),
                    "invalid server config: max_viewers must be 0 to 64; got 65"
                );
            }
            other => panic!("{other:?}"),
        }
    }
}
