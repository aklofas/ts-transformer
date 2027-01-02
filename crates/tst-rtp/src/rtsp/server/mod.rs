//! RTSP server — accepts client connections, manages sessions, fans out
//! one Muxer's TS bytes to N connected peers.
//!
//! What ends a mount, for each mount family, is tabulated in the
//! architecture reference's "Mount lifecycle" section
//! (`docs/reference/architecture.md`).

pub(crate) mod auth;
pub mod builder;
pub mod cancel;
pub(crate) mod fanout;
pub(crate) mod handlers;
pub(crate) mod listener;
pub mod mount;
pub mod mount_rules;
pub(crate) mod multicast;
mod path;
pub mod publish;
#[cfg(test)]
mod connection_sizes_tests;
#[cfg(all(test, target_os = "linux"))]
mod send_memory_tests;
pub(crate) mod session;
pub(crate) mod socket;
#[cfg(test)]
mod stalled_peer_tests;
#[cfg(test)]
mod test_support;
#[cfg(feature = "rtsp-server-tls")]
pub(crate) mod tls;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;
use tst_core::net::ended::EndedConnections;

use crate::error::RtspServerError;
use crate::rtsp::server::session::SessionWriter;

use self::builder::{AuthScheme, RtspServerBuilder};
use self::cancel::RtspServerCancelHandle;
use self::mount_rules::MountRules;
use crate::url::RtspScheme;

/// How often the server's hard-cancel watcher reads the cancel flag (see
/// [`watch_hard_cancel`]).
const HARD_CANCEL_POLL: Duration = Duration::from_millis(100);

/// How often a parked [`RtspServer::next_publisher`], and a graceful
/// [`RtspServer::stop`] waiting out its drain, re-check the shutdown flag:
/// the same period as the hard-cancel watcher.
const NEXT_PUBLISHER_SLICE: Duration = HARD_CANCEL_POLL;

/// Bound of the on-demand publish-mount queue (see
/// [`RtspServerBuilder::accept_unregistered_publishers`]): handles created
/// by ANNOUNCE and not yet taken by [`RtspServer::next_publisher`]. An
/// ANNOUNCE that would create one more answers `503`.
pub(crate) const PUBLISH_QUEUE_BOUND: usize = publish::limits::PublishLimits::DEFAULT.publish_queue;

/// Cap on on-demand publish mounts in the mount table (see
/// [`RtspServerBuilder::accept_unregistered_publishers`]), whether or not
/// their handles were taken: an ANNOUNCE that would create one more
/// answers `503`. Mounts registered with [`RtspServer::add_publish_mount`]
/// never count.
pub(crate) const ON_DEMAND_MOUNT_CAP: usize =
    publish::limits::PublishLimits::DEFAULT.on_demand_mounts;

/// Queue item: a publish mount an ANNOUNCE created on demand.
type PublishQueueItem = Arc<crate::rtsp::server::publish::mount::PublishMountState>;

/// Internal server state shared between the listener task, per-session
/// tasks, and mount handles. `Arc<ServerState>` lives as long as any
/// task references it; cloning is cheap.
pub(crate) struct ServerState {
    pub(crate) builder: RtspServerBuilder,
    /// Graceful-shutdown signal. `stop()` flips this; per-session tasks
    /// observe via `.cancelled()` await.
    pub(crate) cancel_token: CancellationToken,
    /// `stop()` fires this as it begins, before it notifies the sessions:
    /// the listener closes its listening socket at once and goes on reaping
    /// sessions until `cancel_token`, which ends them.
    pub(crate) stop_accepting: CancellationToken,
    /// Turns `true` once the listener has closed its listening socket on
    /// `stop_accepting`. `stop()` waits on it before it takes the session
    /// snapshot it notifies.
    pub(crate) listener_closed: tokio::sync::watch::Sender<bool>,
    /// Turns `true` once the listener task has drained every connection
    /// handler it spawned (bounded by `graceful_shutdown_drain`) and exited.
    /// `stop()` waits on it. The fanout, multicast and UDP-ingest tasks a
    /// handler spawns end on the cancel token on their own and are not
    /// tracked here.
    pub(crate) sessions_ended: Arc<tokio::sync::watch::Sender<bool>>,
    /// Hard-cancel signal (independent from graceful). Exposed publicly
    /// via [`RtspServer::cancel_handle`].
    pub(crate) hard_cancel: RtspServerCancelHandle,
    /// Mount path → mount entry; populated via `RtspServer::add_mount` /
    /// `add_multicast_mount` / `add_publish_mount`.
    pub(crate) mounts:
        std::sync::Mutex<std::collections::HashMap<String, crate::rtsp::server::mount::MountEntry>>,
    /// Per-path publish and read policies, editable while the server runs.
    pub(crate) mount_rules: crate::rtsp::server::mount_rules::MountRules,
    /// Live count of accepted (and not-yet-closed) client sessions.
    pub(crate) active_sessions: AtomicUsize,
    /// Where the connections that end with undelivered bytes go.
    pub(crate) ended: EndedConnections,
    /// The connections reset while they were live.
    pub(crate) resets: socket::ResetCounts,
    /// What was logged about the sizes of the connections' buffers.
    pub(crate) size_logs: socket::SizeLogs,
    /// Reader slots held (see `session::ReaderSlot`), against
    /// `max_readers`.
    pub(crate) active_readers: AtomicUsize,
    /// RTP packets and bytes sent to every reader and multicast group,
    /// shared with every fanout and multicast sender task.
    pub(crate) rtp_sent: Arc<crate::rtsp::server::fanout::SentCounters>,
    /// Publisher counters, shared with every publish mount so its receive
    /// path ticks them lock-free.
    pub(crate) publish_counters: Arc<crate::rtsp::server::publish::mount::ServerCounters>,
    /// TCP-interleaved frame write counters, shared with every fanout.
    pub(crate) interleaved_writes: Arc<crate::rtsp::server::fanout::InterleavedWriteProbe>,
    /// `start()` flips this once; `start()` returns AlreadyStarted on the
    /// second call.
    pub(crate) started: AtomicBool,
    /// `stop()` flips this. After this is true, public methods return
    /// `RtspServerError::Shutdown`. Shared with every local mount through
    /// [`ServerEnded`].
    pub(crate) shutdown: Arc<AtomicBool>,
    /// Bound address — set by the listener after kernel-assigns the port
    /// (when bind URL had `port = 0`). `start()` waits on a one-shot
    /// channel the listener signals after setting it.
    pub(crate) local_addr: std::sync::Mutex<Option<SocketAddr>>,
    /// Active session registry — populated by `session::serve_connection`
    /// on accept, removed on session end. Used by `stop()` to fan out the
    /// graceful-shutdown per-session cancel and the `Notice: 5402` `ANNOUNCE` (a convention of
    /// deployed servers, in no RFC).
    pub(crate) sessions: std::sync::Mutex<Vec<Arc<ActiveSession>>>,
    /// Server-allocated CSeq counter for server-initiated requests
    /// (the only one today is the Notice 5402 ANNOUNCE in `stop()`).
    /// Seeded at 1_000_000 so it can't collide with client-allocated
    /// CSeqs (which always start at 1). The client doesn't ACK
    /// ANNOUNCE; this is a unidirectional notification.
    pub(crate) notice_cseq: AtomicU64,
    /// Pre-loaded TLS acceptor config for `rtsps://` binds. Loaded
    /// SYNCHRONOUSLY by `start()` — so bad cert/key paths fail `start()`
    /// itself instead of killing the listener task after `start()` has
    /// returned (the old silent-death wart). Taken by the listener task;
    /// `None` for plaintext binds.
    #[cfg(feature = "rtsp-server-tls")]
    pub(crate) tls_config: std::sync::Mutex<Option<crate::rtsp::server::tls::TlsServerConfig>>,
    /// One-shot startup-result channel. `start()` installs the sender and
    /// blocks on the receiver; the listener task takes the sender and
    /// reports bind success (resolved local addr) or the typed bind error.
    /// This is what makes listener startup failures surface as `start()`
    /// errors instead of log-only silent death.
    pub(crate) startup_tx:
        std::sync::Mutex<Option<std::sync::mpsc::Sender<Result<SocketAddr, RtspServerError>>>>,
    /// Producer side of the on-demand publish-mount queue, bounded at
    /// [`PUBLISH_QUEUE_BOUND`]. The ANNOUNCE handler `try_send`s a mount
    /// it creates while holding the `mounts` lock (lock order: `mounts`,
    /// then this). `stop()` takes it, so a parked
    /// [`RtspServer::next_publisher`] wakes with `Shutdown` and a later
    /// on-demand ANNOUNCE answers `503`.
    pub(crate) publish_queue_tx:
        std::sync::Mutex<Option<std::sync::mpsc::SyncSender<PublishQueueItem>>>,
}

/// The server's end signal, held by every local mount so a push can tell
/// the server ended without a reference to it: the handle outlives the
/// server. Built only by [`ServerState::ended`]; the test-only `Default`
/// is a signal no server fires.
#[derive(Clone)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct ServerEnded {
    shutdown: Arc<AtomicBool>,
    hard_cancel: RtspServerCancelHandle,
}

impl ServerEnded {
    /// `stop()` ran, the server was dropped, or its hard cancel fired.
    pub(crate) fn is_ended(&self) -> bool {
        self.shutdown.load(Ordering::Acquire) || self.hard_cancel.is_cancelled()
    }
}

impl ServerState {
    /// `stop()` ran, the server was dropped, or its hard cancel fired.
    /// Public methods read this wherever they refuse work after shutdown.
    pub(crate) fn is_shut_down(&self) -> bool {
        self.ended().is_ended()
    }

    /// A shareable copy of the signal [`Self::is_shut_down`] reads.
    pub(crate) fn ended(&self) -> ServerEnded {
        ServerEnded {
            shutdown: Arc::clone(&self.shutdown),
            hard_cancel: self.hard_cancel.clone(),
        }
    }

    /// What a hard cancel ends, run by the hard-cancel watcher or by a
    /// `stop()` that finds the cancel fired: the cancel token (sessions, the
    /// listener and multicast senders end on it), then the publish side.
    /// Idempotent; never blocks.
    pub(crate) fn end_on_hard_cancel(&self) {
        self.cancel_token.cancel();
        self.shut_down();
    }

    /// The publish-side shutdown every terminal path performs (`stop()`,
    /// Drop and a hard cancel). Idempotent.
    ///
    /// Order matters. Dropping the queue's only sender first wakes a
    /// parked `next_publisher` with `Disconnected` (`Shutdown`), and an
    /// on-demand ANNOUNCE racing the rest finds no sender and answers 503
    /// instead of creating a mount the close below would miss. `shutdown`
    /// is set before the mounts snapshot, so a registration re-checking it
    /// under the mounts lock cannot insert a mount the snapshot missed.
    pub(crate) fn shut_down(&self) {
        self.refuse_publish_work();
        self.close_publish_mounts();
    }

    /// The first half of [`Self::shut_down`]: close the on-demand queue,
    /// set `shutdown` and close the rules table, but leave every publish
    /// mount's application transport open. Graceful `stop()` runs this,
    /// lets publisher sessions flush their adapters into those transports,
    /// then closes them. Idempotent.
    pub(crate) fn refuse_publish_work(&self) {
        self.publish_queue_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.shutdown.store(true, Ordering::Release);
        // A `MountRules` clone outlives the server; its edits are refused.
        self.mount_rules.close();
    }

    /// `close()` every publish mount in the table: snapshot them under the
    /// mounts lock, release it, then close each (synchronous, never
    /// blocks). A parked or later `recv_bytes` on a mount's application
    /// transport then reads `Closed`. A poisoned lock is recovered: the
    /// table is only read here, and Drop must still close the mounts.
    pub(crate) fn close_publish_mounts(&self) {
        let publish_mounts: Vec<_> = self
            .mounts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter_map(|m| match m {
                crate::rtsp::server::mount::MountEntry::Publish(p) => Some(p.clone()),
                crate::rtsp::server::mount::MountEntry::Local(_) => None,
            })
            .collect();
        for m in &publish_mounts {
            m.close();
        }
    }
}

/// Spawned on the server's runtime by `build()`, started or not.
/// `cancel()` is one atomic store (safe from a signal handler), so it cannot
/// run the shutdown itself: this task reads the flag every
/// [`HARD_CANCEL_POLL`], runs [`ServerState::end_on_hard_cancel`] once it
/// fires, and ends. It also ends when the cancel token fires for another
/// reason (`stop()`, Drop). It holds the state weakly so a dropped server's
/// state is never kept alive by it.
async fn watch_hard_cancel(
    state: std::sync::Weak<ServerState>,
    hard_cancel: RtspServerCancelHandle,
    token: CancellationToken,
) {
    loop {
        tokio::select! {
            () = token.cancelled() => return,
            () = tokio::time::sleep(HARD_CANCEL_POLL) => {}
        }
        if hard_cancel.is_cancelled() {
            // A fired token means `stop()` or Drop is already ending the
            // server (Drop fires it before setting the flag): nothing for
            // this task to end or report.
            if token.is_cancelled() {
                return;
            }
            tracing::info!(target: "tst_rtp::server", "hard cancel observed; ending the server");
            if let Some(state) = state.upgrade() {
                state.end_on_hard_cancel();
            }
            return;
        }
    }
}

/// Lightweight per-session record kept on [`ServerState::sessions`] for
/// graceful-shutdown coordination. `session::serve_connection`
/// populates `cancel` + `peer` + `writer` at accept and mirrors
/// `set_up` from [`session::ServerSessionState`] after
/// each SETUP / TEARDOWN. The `writer` mutex is the same `Arc` the
/// per-peer fanout task uses for
/// RFC 7826 §14 interleaved RTP frames — `RtspServer::stop` takes the
/// same lock to write the Notice 5402 ANNOUNCE before cancelling the
/// session.
pub(crate) struct ActiveSession {
    /// What the connection is set up on, once SETUP succeeded. Taken under
    /// [`ServerState::sessions`] or the `writer`, never the other way round,
    /// and never held over an await.
    set_up: std::sync::Mutex<Option<SetUp>>,
    /// Per-session cancel — flipped by `stop()` to give an individual
    /// session a chance to flush and close cleanly. Observed by the
    /// per-session task's `tokio::select!` alongside `cancel_token`.
    pub(crate) cancel: CancellationToken,
    /// Peer address — captured at accept for logging + diagnostics.
    pub(crate) peer: SocketAddr,
    /// The session's writer (plain TCP or TLS), shared with the fanout
    /// task and the per-session response writer; `RtspServer::stop` locks
    /// it to write the Notice 5402 ANNOUNCE.
    pub(crate) writer: SessionWriter,
}

impl ActiveSession {
    pub(crate) fn new(peer: SocketAddr, writer: SessionWriter) -> Arc<Self> {
        Arc::new(Self {
            set_up: std::sync::Mutex::new(None),
            cancel: CancellationToken::new(),
            peer,
            writer,
        })
    }

    /// Read through a poisoned lock: a removal must not skip a connection
    /// because another thread panicked.
    pub(crate) fn set_up(&self) -> std::sync::MutexGuard<'_, Option<SetUp>> {
        self.set_up.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What a connection is set up on.
pub(crate) struct SetUp {
    pub(crate) session_id: String,
    pub(crate) mount_path: String,
    pub(crate) mount: crate::rtsp::server::mount::MountIdentity,
}

impl SetUp {
    /// Whether this is `mount`, not another one at the same path.
    pub(crate) fn is_on(&self, mount: &crate::rtsp::server::mount::MountEntry) -> bool {
        mount.is(&self.mount)
    }
}

/// Register an active session with the server. Called by
/// `session::serve_connection` on accept; the returned `Arc` is held
/// by the per-session task for the connection's lifetime.
pub(crate) fn register_session(
    state: &Arc<ServerState>,
    peer: SocketAddr,
    writer: SessionWriter,
) -> Arc<ActiveSession> {
    let entry = ActiveSession::new(peer, writer);
    if let Ok(mut g) = state.sessions.lock() {
        g.push(entry.clone());
    }
    entry
}

/// Remove an active session from the registry. Called by
/// `session::Registered` when a connection's task ends, however it ends.
pub(crate) fn unregister_session(state: &Arc<ServerState>, entry: &Arc<ActiveSession>) {
    if let Ok(mut g) = state.sessions.lock() {
        g.retain(|s| !Arc::ptr_eq(s, entry));
    }
}

/// RTSP server — accepts client connections, manages sessions, fans out
/// one Muxer's TS bytes to N connected peers.
///
/// Sync facade over an internal tokio `Runtime` (constructed in
/// `bind`/`build`, dropped in `Drop`). All public methods are sync; the
/// runtime is hidden from callers.
///
/// # Protocol subset
///
/// The server speaks RTSP 1.0 (RFC 2326) and serves OPTIONS, DESCRIBE,
/// ANNOUNCE, SETUP, PLAY, RECORD, PAUSE, TEARDOWN and GET_PARAMETER; any
/// other method (methods are case-sensitive) is answered `501 Not
/// Implemented`. A request whose request line or a header holds a control
/// byte other than a tab is answered `400 Bad Request`, whatever its
/// method, and of it only a `CSeq` that is digits is echoed (a
/// `Content-Length` such a byte makes unreadable is answered `413` and
/// the connection closed, as any malformed one). GET_PARAMETER
/// is a liveness ping: a body is ignored, and the answer is an empty `200`
/// that names the connection's session.
///
/// Request headers every method honours:
///
/// - `Require`: the server supports no option tag, so a request that names
///   any is answered `551 Option not supported` with the tags in
///   `Unsupported`. `Proxy-Require` is for proxies and is ignored.
/// - `Timestamp` is echoed on the reply, also on the `501` to a method the
///   server does not implement and the `400` to a start line it cannot
///   read. Not on the `400` or `501` to a request whose headers it does not
///   read (one that holds a control byte other than a tab, a first header
///   line that begins with a space or a tab, a line without a colon, a
///   second `CSeq` or `Session`), which echoes only a `CSeq` that is
///   digits, nor on the `413` to a request the framer refuses (a head over
///   64 KiB or not UTF-8, a `Content-Length` malformed, repeated or over
///   1 MiB).
/// - `Connection: close`: the connection is closed after the reply, on the
///   same replies as `Timestamp`; a request whose headers the server does
///   not read keeps it open. A `413`, a `453` at the reader cap, the third
///   refused credential and an accepted TEARDOWN close it in any case.
/// - `Session`: on PLAY, PAUSE, RECORD, TEARDOWN and GET_PARAMETER, and on
///   a publisher's SETUP after its first, an id that is not the
///   connection's is `454 Session Not Found`. A request
///   without the header is accepted: a session lives on the one connection
///   that set it up.
///
/// A DESCRIBE reply's `Content-Base` is absolute and holds no query: the
/// mount under the request URI's scheme and host (for a relative URI, the
/// server's scheme and the address the request arrived on), ending in `/`.
/// A client that resolves the description's controls against it sends
/// SETUP, PLAY and TEARDOWN without the query of the URL it described.
///
/// A PLAY reply's `RTP-Info` names a unicast stream by the URI of its SETUP;
/// a multicast PLAY reply has none (the group's stream did not start at
/// that PLAY).
///
/// **What is still sent to a unicast reader after a reply.** Over
/// TCP-interleaved, no media frame follows the reply to a TEARDOWN. After a
/// PAUSE at most one more packet is sent, the one the server had already
/// taken from the mount's queue and numbered; it belongs to the same
/// session, with the same SSRC and the next sequence number, and it
/// normally leaves before the reply. Frames queued behind it are not sent,
/// and a later PLAY starts with what the mount sends from then on. A PLAY
/// while the stream plays that is answered `200` changes nothing: no frame
/// is repeated or skipped, and `RTP-Info` names the next sequence number at
/// that moment. A PLAY to a mount that was removed is answered `404` and
/// ends the session. Over UDP a datagram already taken can leave just after
/// the reply to a PAUSE or a TEARDOWN, and the network can deliver it later
/// still. After the Notice 5402 of a removal, media frames can still be
/// sent to the reader until its connection is ended. A multicast mount's
/// group is sent the stream from the moment the mount is added until it is
/// removed or the server ends: no reader's PLAY, PAUSE or TEARDOWN starts
/// or stops it.
///
/// SETUP answers a `Transport` list with the first spec in it the server can
/// serve for the mount, and `461 Unsupported Transport` when there is none
/// (`400 Bad Request` when the first spec is malformed and none can be
/// served). A profile other than `RTP/AVP` (`RTP/SAVP`, SRTP) is not served,
/// nor `multicast` on a unicast mount; a `unicast` or unmarked spec on a
/// multicast mount is served the mount's group. A UDP reader's RTP goes to
/// the IP of its control
/// connection's peer at the `client_port` it named, a link-local IPv6 peer's
/// through the interface it connected by; no address is learned
/// from the media path (no NAT traversal). It leaves from the address the
/// reader connected to, also on a server bound to `0.0.0.0` or `::` (where
/// that address cannot be bound, a scoped IPv6 one, from the listener's). A UDP
/// publisher's media is admitted by source IP, the port re-latched from the
/// packets, so a host that shares the publisher's IP can inject packets:
/// for a mount whose integrity matters, publish TCP-interleaved over
/// `rtsps://` (see
/// [TLS and UDP media](https://github.com/aklofas/ts-transformer/blob/main/docs/cookbook/receiving/rtsp-publish-ingest.md#tls-and-udp-media)).
///
/// # Closing
///
/// Three shutdown patterns:
///
/// 1. **Drop** — fires the hard-cancel path: every session ends on the
///    server's cancel token, and the runtime is shut down with a 5 s
///    budget. Implicit; no acknowledgement to connected clients. Every publish
///    mount's application transport (see
///    [`crate::rtsp::server::publish::PublishMountHandle::into_recv_transport`])
///    ends with `TransportError::Closed`, as with [`Self::stop`], even
///    while a clone of its handle is still alive.
/// 2. **Graceful — `stop()`** — closes the listening socket first, sends
///    an RTSP Notice (5402) to each active session, allows up to
///    `RtspServerBuilder::graceful_shutdown_drain` for in-flight RTP to
///    drain, then ends the sessions; the runtime shuts down on `Drop`. Returns once drain is done. A publisher
///    session that outlives the drain window loses what it flushes later,
///    and that loss is not counted in any drop counter.
/// 3. **Hard cross-thread — `cancel_handle()`** — returns an
///    [`RtspServerCancelHandle`] that can be cancelled from any thread.
///    Cancelling it is terminal as `stop()` and Drop are, on a started
///    server or one never started: a parked or later `next_publisher`
///    returns `Shutdown`, every publish mount's application transport
///    reads `Closed`, mount registration, rule edits, mount pushes and
///    `start()` are refused, and sessions and multicast senders end. No
///    Notice is sent. What reads the flag itself refuses at once; a task on
///    the server's runtime notices the flag within 100 ms and ends the rest
///    (see [`Self::cancel_handle`]).
///
/// Dropping the server, [`Self::stop`] and [`Self::remove_mount`] block
/// the calling thread on the server's internal runtime. Call them from a
/// plain thread, never from inside a tokio runtime (an async task, or a
/// `block_on` closure): tokio panics when a runtime is blocked on or shut
/// down from within one.
pub struct RtspServer {
    pub(crate) state: Arc<ServerState>,
    pub(crate) runtime: Option<Runtime>,
    /// Consumer side of the on-demand publish-mount queue, read by
    /// [`Self::next_publisher`].
    publish_queue_rx: std::sync::Mutex<std::sync::mpsc::Receiver<PublishQueueItem>>,
}

impl std::fmt::Debug for RtspServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspServer")
            .field("bind_url", &self.state.builder.bind_url)
            .field("started", &self.state.started.load(Ordering::Relaxed))
            .field("shutdown", &self.state.is_shut_down())
            .field("local_addr", &*self.state.local_addr.lock().unwrap())
            .field(
                "active_sessions",
                &self.state.active_sessions.load(Ordering::Relaxed),
            )
            .field(
                "mounts",
                &self.state.mounts.lock().map(|m| m.len()).unwrap_or(0),
            )
            .finish()
    }
}

/// Shared path validation for `add_mount` / `add_multicast_mount` /
/// `add_publish_mount`, `MountRules::set` / `remove` and the on-demand
/// ANNOUNCE: must start with `/`, avoid the URL-reserved characters and
/// control bytes, and be canonical. A path is canonical when the request
/// normalizer (`path::extract_mount_path`) returns it unchanged and it
/// has no empty segment, so a mount, a rule and a request lookup can only
/// meet under one key.
pub(crate) fn validate_mount_path(path: &str) -> Result<(), RtspServerError> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(RtspServerError::InvalidMountPath {
            detail: format!("path must start with '/'; got '{path}'"),
        });
    }
    if path.contains('?') || path.contains('#') {
        return Err(RtspServerError::InvalidMountPath {
            detail: format!("path contains URL-reserved character: '{path}'"),
        });
    }
    // An on-demand ANNOUNCE hands this function the request URI's path
    // verbatim (a peer's request reaches it holding no control byte but TAB:
    // the request parser refuses the rest), and a caller's `add_*_mount`
    // path may hold any. Such a name would reach the
    // hand-rolled Notice 5402 request line, every log line, and the C
    // binding's `CString` (which cannot hold a NUL, so the C caller could
    // never name the mount to remove it). Refuse the whole control range.
    // The detail deliberately does not echo the path.
    if path.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(RtspServerError::InvalidMountPath {
            detail: "path contains a control byte".to_string(),
        });
    }
    // The normalizer keeps an interior empty segment, so `/a//b` is a key
    // no request spelling other than itself reaches; refuse it outright.
    if path.contains("//") {
        return Err(RtspServerError::InvalidMountPath {
            detail: "path has an empty segment".to_string(),
        });
    }
    // Safe to echo: the control-byte check above already ran.
    let canonical = path::extract_mount_path(path);
    if canonical != path {
        return Err(RtspServerError::InvalidMountPath {
            detail: format!("path is not canonical; use {canonical:?}"),
        });
    }
    Ok(())
}

/// Random 32-bit SSRC seed. Uses `getrandom`; falls back to zero on the
/// (impossible-in-practice) error path.
///
/// Drawn once per multicast mount (its sender) and once per reader session,
/// at its SETUP (`handle_setup`, through `ReaderRtp::new`): every PLAY of
/// that session sends with it.
pub(crate) fn rand_ssrc() -> u32 {
    ssrc_from(getrandom::fill)
}

fn ssrc_from(fill: impl FnOnce(&mut [u8]) -> Result<(), getrandom::Error>) -> u32 {
    let mut buf = [0u8; 4];
    match fill(&mut buf) {
        Ok(()) => u32::from_be_bytes(buf),
        Err(e) => {
            tracing::warn!(error = %e, "getrandom failed; using zero for RTP randomness field");
            0
        }
    }
}

/// Random initial RTP sequence per RFC 3550 §5.1. Falls back to zero,
/// like [`rand_ssrc`], when the fill fails.
///
/// Drawn once per multicast mount and once per reader session, at its
/// SETUP, like [`rand_ssrc`]: a later PLAY continues the session's count.
pub(crate) fn rand_seq() -> u16 {
    seq_from(getrandom::fill)
}

fn seq_from(fill: impl FnOnce(&mut [u8]) -> Result<(), getrandom::Error>) -> u16 {
    let mut buf = [0u8; 2];
    match fill(&mut buf) {
        Ok(()) => u16::from_be_bytes(buf),
        Err(e) => {
            tracing::warn!(error = %e, "getrandom failed; using zero for RTP randomness field");
            0
        }
    }
}

/// Build the wire bytes for a server-initiated `ANNOUNCE` request
/// carrying `Notice: 5402` ("Server-Initiated TEARDOWN"; a convention of
/// deployed servers, defined in neither RFC 2326 nor RFC 7826). Hand-rolled
/// rather than going through
/// [`crate::rtsp::message::RtspRequest`] because the latter normalises
/// headers via a HashMap (unordered iteration) and we want the wire
/// form to be deterministic + readable.
///
/// `host` is the server's bind host (interpolated into the request
/// URI, an IPv6 literal in brackets); `port` is the listener's bound port. `mount_path` includes the
/// leading slash. The client doesn't ACK this request — there's no
/// response we wait for.
pub(crate) fn build_notice_5402_announce(
    host: &str,
    port: u16,
    mount_path: &str,
    session_id: &str,
    cseq: u64,
    server_value: &str,
) -> Vec<u8> {
    // The `Notice` header on a server-initiated ANNOUNCE conveys an
    // end-of-stream condition: a convention of deployed servers, defined in
    // neither RFC 2326 nor RFC 7826 (RFC 7826's own form is a server
    // TEARDOWN with `Terminate-Reason`). 5402 = "Server-Initiated TEARDOWN".
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(b"ANNOUNCE rtsp://");
    // The bind host is stored without brackets; only an IPv6 literal holds
    // a ':' (RFC 3986 section 3.2.2).
    if host.contains(':') {
        out.push(b'[');
        out.extend_from_slice(host.as_bytes());
        out.push(b']');
    } else {
        out.extend_from_slice(host.as_bytes());
    }
    out.push(b':');
    out.extend_from_slice(port.to_string().as_bytes());
    out.extend_from_slice(mount_path.as_bytes());
    out.extend_from_slice(b" RTSP/1.0\r\n");
    out.extend_from_slice(b"CSeq: ");
    out.extend_from_slice(cseq.to_string().as_bytes());
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(b"Notice: 5402 \"Server-Initiated TEARDOWN\"\r\n");
    out.extend_from_slice(b"Server: ");
    out.extend_from_slice(server_value.as_bytes());
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(b"Session: ");
    out.extend_from_slice(session_id.as_bytes());
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(b"\r\n");
    out
}

/// Shared test-only `ServerState` builder. Both `handlers::tests` and
/// `publish::handlers::tests` need one; this is the single definition
/// so they don't duplicate the (fairly long) field list.
#[cfg(test)]
pub(crate) fn test_state() -> Arc<ServerState> {
    test_state_with(RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap())
}

/// [`test_state`] for `builder`: a started server whose rules table is
/// built from the builder exactly as a real server's is, so a credential
/// or a default rule set on the builder reaches the table too. Unlike
/// [`RtspServer::from_builder`] it runs none of the builder's checks and
/// loads no TLS configuration.
#[cfg(test)]
pub(crate) fn test_state_with(builder: RtspServerBuilder) -> Arc<ServerState> {
    let hard_cancel = RtspServerCancelHandle::new();
    let mount_rules = initial_mount_rules(&builder, hard_cancel.clone());
    Arc::new(ServerState {
        ended: EndedConnections::new(
            builder.undelivered_timeout,
            builder.max_sessions,
            socket::warn_cut,
        ),
        resets: Default::default(),
        size_logs: Default::default(),
        builder,
        cancel_token: CancellationToken::new(),
        stop_accepting: CancellationToken::new(),
        listener_closed: tokio::sync::watch::channel(false).0,
        sessions_ended: Arc::new(tokio::sync::watch::channel(false).0),
        hard_cancel,
        mounts: std::sync::Mutex::new(std::collections::HashMap::new()),
        mount_rules,
        active_sessions: AtomicUsize::new(0),
        active_readers: AtomicUsize::new(0),
        rtp_sent: Arc::default(),
        publish_counters: Arc::default(),
        interleaved_writes: Arc::default(),
        started: AtomicBool::new(true),
        shutdown: Arc::default(),
        local_addr: std::sync::Mutex::new(Some("127.0.0.1:8554".parse().unwrap())),
        sessions: std::sync::Mutex::new(Vec::new()),
        notice_cseq: AtomicU64::new(1_000_000),
        #[cfg(feature = "rtsp-server-tls")]
        tls_config: std::sync::Mutex::new(None),
        startup_tx: std::sync::Mutex::new(None),
        publish_queue_tx: std::sync::Mutex::new(None),
    })
}

/// Test-only `ServerState` with `accept_unregistered_publishers` set to
/// `accept` and a live on-demand queue; returns the queue's receiver.
#[cfg(test)]
pub(crate) fn test_state_on_demand(
    accept: bool,
) -> (
    Arc<ServerState>,
    std::sync::mpsc::Receiver<PublishQueueItem>,
) {
    let mut builder = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
    builder.accept_unregistered_publishers(accept);
    let (tx, rx) = std::sync::mpsc::sync_channel(PUBLISH_QUEUE_BOUND);
    let st = test_state_with(builder);
    let st = Arc::new(ServerState {
        publish_queue_tx: std::sync::Mutex::new(Some(tx)),
        ..Arc::try_unwrap(st).ok().expect("fresh test state")
    });
    (st, rx)
}

/// Shared test-only one-program H.264 `MuxerConfig` (PID 0x1011 video,
/// program 1, PMT 0x1000) — the config every `rtsp::server` test module
/// builds a local mount from. One definition for the same reason as
/// [`test_state`].
#[cfg(test)]
pub(crate) fn test_muxer_cfg() -> tst_core::mpegts::mux::MuxerConfig {
    use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
    let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
    prog.add_video(0x1011, VideoCodec::H264);
    let mut b = MuxerConfig::builder();
    b.add_program(prog.build());
    b.build().unwrap()
}

/// The rules table a server built from `b` starts with: the builder's
/// default rule (or the default), and the builder credential's scheme and
/// realm as the challenge (Digest MD5, realm `tstrans`, without one). The
/// table shares the server's hard cancel so it reads closed the moment the
/// cancel fires, started or not.
pub(crate) fn initial_mount_rules(
    b: &RtspServerBuilder,
    hard_cancel: RtspServerCancelHandle,
) -> MountRules {
    let challenge = b.auth.as_ref().map_or_else(
        || (AuthScheme::DigestMd5, "tstrans".to_string()),
        |a| (a.scheme, a.realm.clone()),
    );
    MountRules::new(
        b.default_mount_rule.clone().unwrap_or_default(),
        challenge,
        hard_cancel,
    )
}

impl RtspServer {
    /// Internal — called from [`crate::rtsp::server::builder::RtspServerBuilder::build`].
    /// Constructs the tokio Runtime and the shared `ServerState`.
    pub(crate) fn from_builder(b: RtspServerBuilder) -> Result<Self, RtspServerError> {
        if let Some(rule) = &b.default_mount_rule {
            crate::rtsp::server::mount_rules::check_rule(rule).map_err(|e| {
                RtspServerError::InvalidServerConfig {
                    detail: format!("default mount rule: {e}"),
                }
            })?;
        }
        if let Some(a) = b.auth.as_ref().filter(|a| !auth::realm_is_valid(&a.realm)) {
            return Err(RtspServerError::InvalidServerConfig {
                detail: format!("auth realm {:?}: control bytes are not allowed", a.realm),
            });
        }
        if b.auth.as_ref().is_some_and(|a| a.username.is_empty()) {
            return Err(RtspServerError::InvalidServerConfig {
                detail: "auth username: must not be empty".into(),
            });
        }
        // Basic carries `user:password` and the pair is split at its first
        // colon, so such a user name could never authenticate.
        if b.auth
            .as_ref()
            .is_some_and(|a| a.scheme == AuthScheme::Basic && a.username.contains(':'))
        {
            return Err(RtspServerError::InvalidServerConfig {
                detail: "auth username: must not contain ':' with Basic authentication".into(),
            });
        }
        if b.fanout_capacity > builder::MAX_FANOUT_CAPACITY {
            return Err(RtspServerError::InvalidServerConfig {
                detail: format!(
                    "fanout capacity {}: must be at most {} frames",
                    b.fanout_capacity,
                    builder::MAX_FANOUT_CAPACITY
                ),
            });
        }
        if !(Duration::from_secs(1)..=Duration::from_secs(60)).contains(&b.undelivered_timeout) {
            return Err(RtspServerError::InvalidServerConfig {
                detail: format!(
                    "undelivered timeout {:?}: must be from 1 s to 60 s",
                    b.undelivered_timeout
                ),
            });
        }
        if !(Duration::from_secs(1)..=Duration::from_secs(300)).contains(&b.write_timeout) {
            return Err(RtspServerError::InvalidServerConfig {
                detail: format!(
                    "write timeout {:?}: must be from 1 s to 300 s",
                    b.write_timeout
                ),
            });
        }
        for (name, bytes) in [
            ("publisher receive buffer", b.publisher_recv_buffer),
            ("reader send buffer", b.reader_send_buffer),
        ] {
            if bytes != 0 && !(65_536..=268_435_456).contains(&bytes) {
                return Err(RtspServerError::InvalidServerConfig {
                    detail: format!(
                        "{name} of {bytes} bytes: must be 0 or from 65536 to 268435456"
                    ),
                });
            }
        }
        // The URL cannot say a scheme or a realm, so user info there is never
        // the server's credential; dropping it would start an open server.
        if b.bind_url.username.is_some() || b.bind_url.password.is_some() {
            return Err(RtspServerError::InvalidServerConfig {
                detail: "bind URL: must not carry a user name or a password \
                         (configure the server's credential separately)"
                    .into(),
            });
        }
        // A bind URL says where to listen and nothing else. A path would
        // read like a mount and a query like a setting, and the server takes
        // neither from it: `?transport=tcp` would not make it TCP-only. A
        // fragment is no part of the parsed path and is refused with it.
        if !matches!(b.bind_url.path.as_str(), "" | "/") || b.bind_url.has_fragment() {
            return Err(RtspServerError::InvalidServerConfig {
                detail: "bind URL: must not carry a path (add mounts with the mount calls)".into(),
            });
        }
        if b.bind_url.has_query() {
            return Err(RtspServerError::InvalidServerConfig {
                detail: "bind URL: must not carry a query (its keys are a client's; \
                         whether media may go over UDP is allow_udp_media, not transport=)"
                    .into(),
            });
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .thread_name("tst-rtp-server")
            .build()
            .map_err(|e| RtspServerError::Io(e.kind()))?;
        let (publish_queue_tx, publish_queue_rx) =
            std::sync::mpsc::sync_channel(PUBLISH_QUEUE_BOUND);
        let hard_cancel = RtspServerCancelHandle::new();
        let mount_rules = initial_mount_rules(&b, hard_cancel.clone());
        let ended = EndedConnections::new(b.undelivered_timeout, b.max_sessions, socket::warn_cut);
        let state = Arc::new(ServerState {
            ended,
            resets: Default::default(),
            size_logs: Default::default(),
            builder: b,
            cancel_token: CancellationToken::new(),
            stop_accepting: CancellationToken::new(),
            listener_closed: tokio::sync::watch::channel(false).0,
            sessions_ended: Arc::new(tokio::sync::watch::channel(false).0),
            hard_cancel,
            mounts: std::sync::Mutex::new(std::collections::HashMap::new()),
            mount_rules,
            active_sessions: AtomicUsize::new(0),
            active_readers: AtomicUsize::new(0),
            rtp_sent: Arc::default(),
            publish_counters: Arc::default(),
            interleaved_writes: Arc::default(),
            started: AtomicBool::new(false),
            shutdown: Arc::default(),
            local_addr: std::sync::Mutex::new(None),
            sessions: std::sync::Mutex::new(Vec::new()),
            notice_cseq: AtomicU64::new(1_000_000),
            #[cfg(feature = "rtsp-server-tls")]
            tls_config: std::sync::Mutex::new(None),
            startup_tx: std::sync::Mutex::new(None),
            publish_queue_tx: std::sync::Mutex::new(Some(publish_queue_tx)),
        });
        runtime.spawn(watch_hard_cancel(
            Arc::downgrade(&state),
            state.hard_cancel.clone(),
            state.cancel_token.clone(),
        ));
        Ok(Self {
            state,
            runtime: Some(runtime),
            publish_queue_rx: std::sync::Mutex::new(publish_queue_rx),
        })
    }

    /// The live per-path rules table. Every call returns a handle to the
    /// same table, usable from any thread while the server runs; edits take
    /// effect on the next request. Once the server shuts down, by
    /// [`stop`](Self::stop), a hard cancel through
    /// [`cancel_handle`](Self::cancel_handle) or being dropped, edits return
    /// [`MountRuleError::Closed`](crate::MountRuleError::Closed).
    pub fn mount_rules(&self) -> MountRules {
        self.state.mount_rules.clone()
    }

    /// Convenience: `RtspServerBuilder::new(url)?.build()`. A URL that
    /// carries a path or a query is refused (see [`RtspServerBuilder::new`]).
    pub fn bind(url: &str) -> Result<Self, RtspServerError> {
        RtspServerBuilder::new(url)?.build()
    }

    /// Convenience: `RtspServerBuilder::with_url(url).build()`.
    pub fn bind_with(url: crate::url::RtspUrl) -> Result<Self, RtspServerError> {
        RtspServerBuilder::with_url(url).build()
    }

    /// The one mount-table insert behind every `add_*_mount`: refuse after
    /// `stop()`, validate the path, build the entry with `make`, then insert
    /// under the lock unless the server stopped meanwhile or the path is
    /// taken. Returns whatever `make` handed back beside the entry.
    fn register_mount<R>(
        &self,
        path: &str,
        make: impl FnOnce() -> Result<(crate::rtsp::server::mount::MountEntry, R), RtspServerError>,
    ) -> Result<R, RtspServerError> {
        if self.state.is_shut_down() {
            return Err(RtspServerError::Shutdown);
        }
        validate_mount_path(path)?;
        let (entry, made) = make()?;
        let mut mounts = self.state.mounts.lock().expect("mounts mutex");
        // Re-checked under the mounts lock: `stop()` sets `shutdown` before
        // it snapshots this table to close every publish mount, so a
        // registration that passed the early check while `stop()` ran
        // cannot insert a mount the snapshot missed (whose transport would
        // then never see end-of-stream until the server was dropped).
        if self.state.is_shut_down() {
            return Err(RtspServerError::Shutdown);
        }
        if mounts.contains_key(path) {
            return Err(RtspServerError::DuplicateMount {
                path: path.to_string(),
            });
        }
        mounts.insert(path.to_string(), entry);
        Ok(made)
    }

    /// Register a unicast mount under `path`. Returns a [`MountHandle`][crate::rtsp::server::mount::MountHandle]
    /// the caller pushes TS frames into. Multiple handles via
    /// [`MountHandle::clone`][crate::rtsp::server::mount::MountHandle::clone]
    /// can push from different threads.
    ///
    /// `path` must start with `/`, hold no `?`, `#`, control byte or empty
    /// segment (`//`, or a trailing `/` after a name), and not end in a
    /// segment that names a track (`trackID=…`, `streamid=…`, `stream=…`).
    ///
    /// # Errors
    /// - [`RtspServerError::InvalidMountPath`] if `path` breaks those rules.
    /// - [`RtspServerError::DuplicateMount`] if `path` is already registered.
    /// - [`RtspServerError::InvalidConfig`] if `MuxerConfig` validation fails.
    /// - [`RtspServerError::Shutdown`] if called after `stop()`.
    pub fn add_mount(
        &self,
        path: &str,
        cfg: tst_core::mpegts::mux::MuxerConfig,
    ) -> Result<crate::rtsp::server::mount::MountHandle, RtspServerError> {
        self.register_mount(path, || {
            let state = crate::rtsp::server::mount::MountState::new(
                path,
                crate::rtsp::server::mount::MountKind::Unicast,
                cfg,
                self.state.builder.fanout_capacity,
                self.state.ended(),
            )?;
            Ok((
                crate::rtsp::server::mount::MountEntry::Local(state.clone()),
                crate::rtsp::server::mount::MountHandle { state },
            ))
        })
    }

    /// Register a publish mount under `path`. The server now accepts
    /// ANNOUNCE/RECORD against this path (RFC 2326 §10.3 / §10.11); the
    /// returned [`crate::rtsp::server::publish::PublishMountHandle`]
    /// hands the application an [`crate::transport::RtpRecvTransport`]
    /// fed by whichever publisher currently holds the mount, and the
    /// mount re-serves PLAY readers from the same TS bytes.
    ///
    /// # Errors
    /// - [`RtspServerError::InvalidMountPath`] — same rules as
    ///   [`Self::add_mount`].
    /// - [`RtspServerError::DuplicateMount`] — path already registered.
    /// - [`RtspServerError::Shutdown`] — server stopped.
    pub fn add_publish_mount(
        &self,
        path: &str,
    ) -> Result<crate::rtsp::server::publish::PublishMountHandle, RtspServerError> {
        self.add_publish_mount_with(
            path,
            crate::rtsp::server::publish::PublishMountConfig::default(),
        )
    }

    /// [`Self::add_publish_mount`] with per-mount options; unset options
    /// inherit the builder's server-wide defaults.
    ///
    /// # Errors
    /// As [`Self::add_publish_mount`].
    pub fn add_publish_mount_with(
        &self,
        path: &str,
        options: crate::rtsp::server::publish::PublishMountConfig,
    ) -> Result<crate::rtsp::server::publish::PublishMountHandle, RtspServerError> {
        self.register_mount(path, || {
            let st = crate::rtsp::server::publish::mount::PublishMountState::new_with_exit(
                path,
                self.state.builder.fanout_capacity,
                options.resolve(self.state.builder.end_publish_mount_on_publisher_exit),
                self.state.publish_counters.clone(),
            );
            Ok((
                crate::rtsp::server::mount::MountEntry::Publish(st.clone()),
                crate::rtsp::server::publish::PublishMountHandle { state: st },
            ))
        })
    }

    /// Remove the mount at `path`, of any kind, and free the path for a
    /// later `add_mount` / `add_multicast_mount` / `add_publish_mount` (or
    /// an on-demand ANNOUNCE).
    ///
    /// A publish mount is closed first, as soon as it leaves the table: its
    /// publisher slot is released and can never be claimed again.
    ///
    /// Every session that is set up on the mount when its turn comes, readers
    /// and a publish mount's publisher alike, is sent the
    /// `Notice: 5402` `ANNOUNCE` (a convention of deployed servers, in no RFC)
    /// and then cancelled, as
    /// [`Self::stop`] does for every session; each cancelled session closes
    /// its connection. A reader's stream therefore ends because its
    /// session ended. The Notice writes are best-effort and bounded at 1 s
    /// per session; there is no drain wait. A connection that has meanwhile
    /// set up another mount, or whose session has ended, is left alone. A
    /// connection whose Notice was begun and could not be finished is ended
    /// even when it has left the mount meanwhile.
    ///
    /// - A publish mount's application transport (see
    ///   [`crate::rtsp::server::publish::PublishMountHandle::into_recv_transport`])
    ///   ends: a parked or later `recv_bytes` on it returns
    ///   `TransportError::Closed`. The mount's handles stay usable for
    ///   `stats()` and `generation()`; no publisher reaches it again.
    /// - A local mount is closed: a kept
    ///   [`crate::rtsp::server::mount::MountHandle`]'s pushes and `flush()`
    ///   return [`crate::error::MountError::Closed`], a multicast mount
    ///   stops sending to its group, and the handle's getters (`stats()`,
    ///   `mount_path()`, the stream handles) still answer. A mount added
    ///   later at the same path is a new mount; the old handle does not
    ///   feed it.
    ///
    /// This is also how an application removes idle on-demand mounts
    /// (see [`RtspServerBuilder::accept_unregistered_publishers`]). An
    /// ANNOUNCE that fails before its mount exists (a `500` while building
    /// the elementary-stream re-muxer) leaves nothing to remove: the
    /// re-muxer is built before the mount is created and queued. Removing
    /// an on-demand mount whose handle is still
    /// queued does not withdraw the handle: [`Self::next_publisher`] can
    /// still return it, and its transport reads `TransportError::Closed`
    /// at once. Treat such a handle as already expired.
    ///
    /// Blocks the calling thread on the server's runtime for the Notice
    /// writes: never call it from inside a tokio runtime (see
    /// [`RtspServer`]).
    ///
    /// Sessions that have not completed a SETUP on the mount get no Notice
    /// and are not cancelled. A publisher between its ANNOUNCE and its first
    /// SETUP loses its publisher slot and is refused at SETUP (`404`; `455`
    /// if a publish mount has been registered at the path again, `461` if
    /// a local mount has). An ANNOUNCE that found the mount before it left
    /// the table and claims it afterwards is refused with `403`. A SETUP
    /// answered while this call runs can still complete. Such a reader
    /// receives nothing further, because no push reaches a removed mount;
    /// it keeps its session (and its reader slot) until its TEARDOWN, its
    /// session timeout (which its keepalives postpone) or its next PLAY.
    /// That PLAY, once the mount rules admit it, is answered `404` and
    /// ends its role, also when a mount has been added at the path again:
    /// it never plays a mount it did not set up. A publisher's RECORD is
    /// refused with `455` because the closed mount no longer holds its
    /// publisher slot.
    ///
    /// # Errors
    /// - [`RtspServerError::MountNotFound`] — no mount is registered at
    ///   `path`.
    /// - [`RtspServerError::Shutdown`] — server stopped.
    pub fn remove_mount(&self, path: &str) -> Result<(), RtspServerError> {
        if self.state.is_shut_down() {
            return Err(RtspServerError::Shutdown);
        }
        // Take the entry under the mounts lock only; the Notice writes and
        // cancels below run with no server lock held.
        let entry = self
            .state
            .mounts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path)
            .ok_or_else(|| RtspServerError::MountNotFound {
                path: path.to_string(),
            })?;
        // Close a publish mount before the sessions snapshot, with the
        // mounts lock already released: from here on its publisher slot is
        // empty and cannot be claimed again, so a RECORD from a session the
        // snapshot misses is refused (455), and a session that recorded
        // before this point has its `set_up` mirrored and is in the
        // snapshot.
        match &entry {
            crate::rtsp::server::mount::MountEntry::Publish(m) => m.close(),
            // A local mount is closed too: its handle's pushes are refused
            // from here and a multicast mount's sender task ends.
            crate::rtsp::server::mount::MountEntry::Local(m) => m.removed.cancel(),
        }
        let sessions: Vec<Arc<ActiveSession>> = self
            .state
            .sessions
            .lock()
            .map(|g| {
                g.iter()
                    .filter(|s| s.set_up().as_ref().is_some_and(|u| u.is_on(&entry)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        self.notify_and_cancel(&sessions, Some(&entry));
        // A local mount needs nothing more: its readers ended with their
        // sessions, and nothing is pushed into its fanout any more.
        Ok(())
    }

    /// Wait up to `timeout` for the next publish mount an ANNOUNCE created
    /// on demand (see
    /// [`RtspServerBuilder::accept_unregistered_publishers`]). Mounts come
    /// out in the order their ANNOUNCEs created them; the announcing
    /// publisher holds each one's publisher slot before the handle is
    /// queued. The publisher that announced it may already be gone by the
    /// time you take the handle: the session end releases the claim. By
    /// default the mount then waits for its next publisher, and the
    /// handle's transport reads nothing until one arrives. When the server
    /// is built with
    /// [`RtspServerBuilder::end_publish_mount_on_publisher_exit`] (on-demand
    /// mounts follow that default), a publisher that reached RECORD closes
    /// the mount as it leaves, and a handle taken afterwards reads
    /// `TransportError::Closed` at once. Returns `Ok(None)`
    /// when none arrived in time, and always does when the flag is off.
    ///
    /// Concurrent callers are served one at a time, each mount to exactly
    /// one of them. A call made while another caller is waiting can
    /// therefore wait longer than its own `timeout`. The 100 ms hard-cancel
    /// wake below holds for the caller parked in this method; concurrent
    /// callers wait for the first to return.
    ///
    /// The returned handle can name a mount that [`Self::remove_mount`]
    /// already removed while its handle waited in the queue. Its transport
    /// then reads `TransportError::Closed` at once; treat it as already
    /// expired.
    ///
    /// # Errors
    /// - [`RtspServerError::Shutdown`] — the server was stopped, dropped or
    ///   hard-cancelled, including while this call waited (a hard cancel is
    ///   seen within 100 ms, on a server that was never started too).
    pub fn next_publisher(
        &self,
        timeout: Duration,
    ) -> Result<Option<crate::rtsp::server::publish::PublishMountHandle>, RtspServerError> {
        if self.state.is_shut_down() {
            return Err(RtspServerError::Shutdown);
        }
        let rx = self
            .publish_queue_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Wait in slices and re-check the shutdown flag between them: a
        // hard cancel is one atomic store (async-signal-safe), so the queue's
        // sender is dropped only at the watcher's next poll. `None` = no
        // deadline (a timeout too large for `Instant`).
        let deadline = std::time::Instant::now().checked_add(timeout);
        loop {
            let slice = match deadline {
                Some(d) => d
                    .saturating_duration_since(std::time::Instant::now())
                    .min(NEXT_PUBLISHER_SLICE),
                None => NEXT_PUBLISHER_SLICE,
            };
            match rx.recv_timeout(slice) {
                // A shutdown that landed while this call waited is terminal
                // even when a mount was already buffered: the mount stays in
                // the table, where the shutdown path closes it.
                Ok(_) if self.state.is_shut_down() => {
                    return Err(RtspServerError::Shutdown);
                }
                Ok(state) => {
                    return Ok(Some(crate::rtsp::server::publish::PublishMountHandle {
                        state,
                    }));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(RtspServerError::Shutdown);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if self.state.is_shut_down() {
                        return Err(RtspServerError::Shutdown);
                    }
                    if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                        return Ok(None);
                    }
                }
            }
        }
    }

    /// Register a multicast mount. The provided `group_url` is an
    /// `rtp://<mcast-ip>:<port>?ttl=N&iface=<interface>` URL pointing at the
    /// multicast group + port to publish on. A single per-mount
    /// background task drains the broadcast and sends to the group;
    /// per-client SETUP responses point clients at the group. The task
    /// holds its place in the mount's queue when this call returns: what is
    /// pushed while its socket is still being built waits in that queue and
    /// is sent once the socket is there. The queue holds
    /// [`RtspServerBuilder::fanout_capacity`] frames (rounded up to a power
    /// of two): past that the oldest are dropped, and counted in
    /// [`MountStats::frames_dropped_total`](crate::MountStats::frames_dropped_total).
    ///
    /// `iface` is, for an IPv4 group, the IPv4 address of a local interface
    /// (`iface=192.168.1.50`; an interface name such as `eth0` cannot be used
    /// there), and for an IPv6 group an interface name. An IPv6 group works on
    /// Unix only, with or without `iface`. The group's socket is built by a
    /// task this call starts and does not wait for: with an interface the
    /// system cannot use, or an IPv6 group off Unix, the call still returns
    /// `Ok`, one `error`-level log line names the reason, and the mount sends
    /// nothing.
    ///
    /// # Errors
    /// - [`RtspServerError::InvalidMountPath`] — same rules as
    ///   [`Self::add_mount`].
    /// - [`RtspServerError::InvalidMulticastGroup`] — `group_url` is
    ///   malformed or the host isn't multicast.
    /// - [`RtspServerError::DuplicateMount`] — path already registered.
    /// - [`RtspServerError::InvalidConfig`] — `MuxerConfig` validation
    ///   failed, or the server does not allow UDP media
    ///   ([`RtspServerBuilder::allow_udp_media`]; by default an `rtsps://`
    ///   server does not): a multicast mount's media would leave the TLS
    ///   connection, sent to its group without any session.
    /// - [`RtspServerError::Shutdown`] — server stopped.
    ///
    /// # Panics
    ///
    /// Only if the server's mount-table mutex is poisoned (a previous
    /// panic while it was held). The per-mount sender runs as a task on
    /// the server runtime: a panic inside it ends that task, not the
    /// server, and a failure to build the multicast socket is logged at
    /// `error` level and leaves the mount inactive.
    pub fn add_multicast_mount(
        &self,
        path: &str,
        cfg: tst_core::mpegts::mux::MuxerConfig,
        group_url: &str,
    ) -> Result<crate::rtsp::server::mount::MountHandle, RtspServerError> {
        let (mount_state, mcast) = self.register_mount(path, || {
            // A multicast mount sends to its group without any session, so
            // where readers and publishers may not use UDP media it is not
            // taken either.
            if !self.state.builder.udp_media_allowed() {
                return Err(RtspServerError::InvalidConfig {
                    detail: "multicast mount: this server does not allow UDP media".into(),
                });
            }
            let mcast = crate::url::MulticastGroup::parse(group_url).map_err(|e| {
                RtspServerError::InvalidMulticastGroup {
                    addr: group_url.to_string(),
                    detail: e.to_string(),
                }
            })?;
            let mount_state = crate::rtsp::server::mount::MountState::new(
                path,
                crate::rtsp::server::mount::MountKind::Multicast {
                    group: mcast.addr,
                    ttl: mcast.ttl,
                    iface: mcast.iface.clone(),
                },
                cfg,
                self.state.builder.fanout_capacity,
                self.state.ended(),
            )?;
            Ok((
                crate::rtsp::server::mount::MountEntry::Local(mount_state.clone()),
                (mount_state, mcast),
            ))
        })?;
        // Spawn the per-mount multicast sender task. The send socket is
        // built async on the runtime; we use spawn so add_multicast_mount
        // can return synchronously. If the socket build fails, the task
        // logs and exits — caller observes via tracing/stats, not via
        // the return value (matches the unicast handle pattern where
        // listener errors don't unwind to the caller).
        let rt = self.runtime.as_ref().expect("runtime present until Drop");
        let cancel = self.state.cancel_token.clone();
        let removed = mount_state.removed.clone();
        let group = mcast.addr;
        let ttl = mcast.ttl;
        let iface = mcast.iface.clone();
        let drop_counter = crate::rtsp::server::fanout::PeerDropCounter::with_mount_total(
            std::sync::Arc::clone(&mount_state.frames_dropped),
        );
        let rtp_sent = Arc::clone(&self.state.rtp_sent);
        // Subscribed here, not in the task: a push through the handle this
        // call returns must find the sender in the mount's queue, also
        // while its socket is still being built.
        let rx = mount_state.fanout.subscribe();
        rt.spawn(async move {
            match crate::rtsp::server::multicast::build_multicast_send_socket(
                group,
                ttl,
                iface.as_deref(),
            )
            .await
            {
                Ok(sock) => {
                    let sock = Arc::new(sock);
                    let _join = crate::rtsp::server::multicast::spawn_multicast_sender(
                        rx,
                        sock,
                        cancel,
                        removed,
                        rand_ssrc(),
                        rand_seq(),
                        drop_counter,
                        rtp_sent,
                    );
                    // The spawn_multicast_sender returns a JoinHandle we
                    // intentionally drop — the task lives until cancel,
                    // the mount's removal, or broadcast::Closed (which happens when MountState
                    // is dropped → fanout sender drops → all subscribers
                    // get Closed).
                }
                Err(e) => {
                    tracing::error!(
                        target: "tst_rtp::server::multicast",
                        error = ?e,
                        group = ?group,
                        "failed to build multicast send socket; mount inactive"
                    );
                }
            }
        });
        Ok(crate::rtsp::server::mount::MountHandle { state: mount_state })
    }

    /// Begin accepting client connections. Loads + validates any TLS
    /// config synchronously, then spawns the listener task on the
    /// internal runtime and blocks (bounded) on its startup report.
    /// Returns once `local_addr()` reflects the bound port.
    ///
    /// # Errors
    /// - [`RtspServerError::AlreadyStarted`] if called twice.
    /// - [`RtspServerError::Shutdown`] if called after `stop()`.
    /// - [`RtspServerError::Tls`] on a missing/malformed cert or key path
    ///   for an `rtsps://` bind, if the `rtsp-server-tls` feature isn't
    ///   enabled, or if TLS paths are configured on a plaintext `rtsp://`
    ///   bind (refusing to start an accidentally-unencrypted server).
    /// - [`RtspServerError::BindAddrInUse`] / [`RtspServerError::Io`] on
    ///   listener bind failure.
    pub fn start(&self) -> Result<(), RtspServerError> {
        if self.state.is_shut_down() {
            return Err(RtspServerError::Shutdown);
        }
        if self.state.started.swap(true, Ordering::AcqRel) {
            return Err(RtspServerError::AlreadyStarted);
        }
        // Load + validate the TLS config SYNCHRONOUSLY, before the
        // listener task exists: a bad cert/key path must fail start()
        // itself. The loaded config rides ServerState for the listener.
        let is_tls = matches!(self.state.builder.bind_url.scheme(), RtspScheme::Rtsps);
        // TLS material on a non-rtsps bind: refuse to start. The old
        // behavior silently ignored the configured TLS cert/key paths and came up
        // PLAINTEXT — the caller believed TLS was armed. Python feeds this
        // same builder, so erroring here closes both surfaces at once; the
        // JVM fails fast earlier at build(), and the C ABI reaches this guard
        // in a `tls` build (a build without it carries its own equivalent
        // refusal in build_server). The fields only exist under the
        // `rtsp-server-tls` feature, so no cfg(not(rtsp-server-tls)) twin is
        // needed.
        #[cfg(feature = "rtsp-server-tls")]
        if !is_tls
            && (self.state.builder.tls_cert_path.is_some()
                || self.state.builder.tls_key_path.is_some()
                || self.state.builder.tls_pem.is_some())
        {
            // Nothing was spawned — un-latch `started` so the caller
            // isn't left holding a wedged object (same contract as the
            // TLS-load failure path below).
            self.state.started.store(false, Ordering::Release);
            return Err(RtspServerError::Tls(
                "TLS cert/key paths are configured but the bind URL scheme is \
                 plaintext rtsp:// — bind an rtsps:// URL or drop the TLS config \
                 (refusing to start an accidentally-unencrypted server)"
                    .into(),
            ));
        }
        #[cfg(feature = "rtsp-server-tls")]
        if is_tls {
            let loaded = match (
                &self.state.builder.tls_pem,
                &self.state.builder.tls_cert_path,
                &self.state.builder.tls_key_path,
            ) {
                (Some((cert, key)), _, _) => {
                    crate::rtsp::server::tls::TlsServerConfig::from_pem(cert, key)
                }
                (None, Some(cert), Some(key)) => {
                    crate::rtsp::server::tls::TlsServerConfig::load(cert, key)
                }
                _ => Err(RtspServerError::Tls(
                    "rtsps:// bind requires tls_cert() or tls_cert_pem()".into(),
                )),
            };
            match loaded {
                Ok(cfg) => *self.state.tls_config.lock().unwrap() = Some(cfg),
                Err(e) => {
                    // Nothing was spawned — un-latch `started` so the
                    // caller isn't left holding a wedged object.
                    self.state.started.store(false, Ordering::Release);
                    return Err(e);
                }
            }
        }
        #[cfg(not(feature = "rtsp-server-tls"))]
        if is_tls {
            self.state.started.store(false, Ordering::Release);
            return Err(RtspServerError::Tls(
                "rtsps:// bind requires the 'rtsp-server-tls' cargo feature".into(),
            ));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        *self.state.startup_tx.lock().unwrap() = Some(tx);
        let state = self.state.clone();
        let rt = self.runtime.as_ref().expect("runtime present until Drop");
        rt.spawn(async move {
            if let Err(e) = crate::rtsp::server::listener::run_listener(state).await {
                tracing::error!(target: "tst_rtp::server", error = ?e, "listener exited with error");
            }
        });
        // Block (bounded) on the listener's startup report. Ok(addr)
        // means bound + local_addr published (callers may local_addr()
        // immediately). Err is the typed bind failure — BindAddrInUse
        // stops being log-only silent death here.
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(_addr)) => Ok(()),
            Ok(Err(e)) => {
                // The listener reported and exited — provably dead, so
                // un-latch `started`.
                self.state.started.store(false, Ordering::Release);
                Err(e)
            }
            // Runtime never scheduled the bind within 5 s. `started`
            // stays latched: the task state is unknown and a retry
            // could double-spawn a listener.
            Err(_) => Err(RtspServerError::Io(std::io::ErrorKind::TimedOut)),
        }
    }

    /// Graceful shutdown. From the moment `stop()` begins the server
    /// accepts no new connection, apart from at most the one accept already
    /// in progress, which is ended with the other sessions unless it is
    /// still in its TLS handshake (see below). The listening
    /// socket is closed before the Notices below are written: `stop()` waits
    /// up to 500 ms for the server's runtime to close it, so when it returns
    /// the socket is closed unless that runtime was too busy to run the
    /// listener in time (it then closes as soon as it runs). A connection
    /// still waiting in the socket's backlog when it closes is reset without
    /// an answer. It sends the `Notice: 5402` `ANNOUNCE`
    /// (a convention of deployed servers, in no RFC) over each session's TCP
    /// control channel, then cancels each session's per-session token,
    /// fires the global `cancel_token`, and waits for every session task to
    /// end — at most `graceful_shutdown_drain` plus 500 ms — to let
    /// in-flight RTP drain. Each session's connection is read on after its
    /// Notice once the server's side of it is shut, what arrives discarded,
    /// until the client closes it, 250 ms or `graceful_shutdown_drain`
    /// passes. Idempotent — a second call after a completed first call is a
    /// no-op.
    ///
    /// A connection the server accepted just before `stop()` began, whose
    /// session has not started yet, can miss the Notice and is ended with
    /// the others. One still in its TLS handshake is not ended by this call:
    /// the wait for the sessions covers it, so a handshake that does not end
    /// before holds that wait to its bound. It then keeps its
    /// socket and its place in [`Self::stats`] until the handshake ends, at
    /// the latest at the builder's `tls_handshake_timeout` (30 s by default),
    /// or until the server is dropped.
    ///
    /// The ANNOUNCE write is best-effort: a per-session write failure
    /// (peer already disconnected, TCP reset, etc.) logs a warning and
    /// continues. A 1 s per-session write timeout bounds each Notice (a
    /// stuck peer that has stopped reading), and the sessions are written
    /// one after another: peers that have stopped reading hold `stop()` up
    /// to about 1 s EACH (twelve such readers: about 12 s), and a session
    /// that outlives the drain up to 500 ms more for its write-half shutdown
    /// at the end. The total therefore grows with the number of sessions,
    /// up to [`RtspServerBuilder::max_sessions`].
    ///
    /// Sessions for which `mount_path` and `session_id` haven't been
    /// populated yet (the client hasn't completed a SETUP) are skipped
    /// for the ANNOUNCE write — there's no `Session:` value to put on
    /// the wire — and proceed straight to per-session cancel.
    ///
    /// Publisher sessions are treated like readers (notice, cancel). A
    /// [`Self::next_publisher`] call waiting on another thread wakes with
    /// [`RtspServerError::Shutdown`] at once, and once stop begins every
    /// ANNOUNCE, and every RECORD from a session not yet recording,
    /// answers `503`. Once the sessions have ended (or the drain window has
    /// passed), every publish mount's application transport (see
    /// [`crate::rtsp::server::publish::PublishMountHandle::into_recv_transport`])
    /// is ended: it first delivers what each publisher session flushed on
    /// its way out, then a parked or later `recv_bytes` on it returns
    /// `TransportError::Closed`.
    ///
    /// After a hard cancel through [`Self::cancel_handle`], started or not,
    /// it sends no Notice and waits for nothing: it ends what the cancel
    /// ends (see [`Self::cancel_handle`]) and returns `Ok(())` with every
    /// publish mount's application transport already reading `Closed`. The
    /// listening socket is then NOT closed at return: the cancel token
    /// `stop()` fires ends the listener when the server's runtime next runs
    /// it (without a `stop()` call, the hard-cancel watcher fires that token
    /// within 100 ms of the cancel), so a connect made just after `stop()`
    /// returns can still be accepted, and is then reset without an answer.
    ///
    /// Blocks the calling thread on the server's runtime, drain included:
    /// never call it from inside a tokio runtime (see [`RtspServer`]).
    ///
    /// # Errors
    /// - [`RtspServerError::NotStarted`] if called before `start()`, unless
    ///   the hard cancel has fired.
    pub fn stop(&self) -> Result<(), RtspServerError> {
        // Hard-cancelled, started or not: the watcher polls the flag every
        // 100 ms and may not have run yet, so end the server here too
        // (idempotent, non-blocking) so it is ended when this returns.
        if self.state.hard_cancel.is_cancelled() {
            self.state.end_on_hard_cancel();
            return Ok(());
        }
        if !self.state.started.load(Ordering::Relaxed) {
            return Err(RtspServerError::NotStarted);
        }
        // Idempotent: already stopped. The swap makes exactly one of two
        // racing `stop()` calls do the work.
        if self.state.shutdown.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        // Nobody is admitted from here on: a connection accepted while the
        // Notices below are written (up to 1 s per session that does not
        // read) would get none and be cut off a moment later.
        self.state.stop_accepting.cancel();
        // New publish work is refused first: a parked `next_publisher` wakes
        // with `Shutdown`, an on-demand ANNOUNCE answers 503, and rule edits
        // are refused. The application transports stay open until the
        // sessions have drained (below), so a publisher session's final
        // adapter flush still reaches them.
        self.state.refuse_publish_work();
        // The snapshot is taken once the listening socket is closed, so the
        // listener accepts nothing while the Notices are written. A session it
        // accepted earlier that has not registered yet is not in it and gets
        // no Notice (the window the rustdoc states). The bound covers the
        // listener's scheduling, as the drain's margin does below.
        if let Some(rt) = self.runtime.as_ref() {
            let mut closed = self.state.listener_closed.subscribe();
            rt.block_on(async {
                let _ = tokio::time::timeout(
                    Duration::from_millis(500),
                    closed.wait_for(|closed| *closed),
                )
                .await;
            });
        }
        // Snapshot the active session list. Iterate + send Notice 5402
        // ANNOUNCE + cancel each. The per-session task is responsible
        // for flushing any in-flight RTP + closing the TCP cleanly
        // within graceful_shutdown_drain.
        let sessions: Vec<Arc<ActiveSession>> = self
            .state
            .sessions
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        self.notify_and_cancel(&sessions, None);
        // Also fire the global cancel so the listener drains the sessions
        // and any per-task observers exit promptly.
        self.state.cancel_token.cancel();
        // Wait for every session task to end, but no longer than the
        // drain window — sessions observe their per-session cancel, flush,
        // and exit well inside it. A session that outlives the drain is
        // left to the write-half shutdown below.
        if let Some(rt) = self.runtime.as_ref() {
            let mut ended = self.state.sessions_ended.subscribe();
            // The listener bounds its own drain by `graceful_shutdown_drain`;
            // the margin only covers its scheduling.
            let bound = self
                .state
                .builder
                .graceful_shutdown_drain
                .saturating_add(Duration::from_millis(500));
            let state = &self.state;
            // The token fired above ended the hard-cancel watcher, so this
            // wait polls the hard cancel itself: a hard cancel closes the
            // publish side within one poll, as it does outside a graceful
            // stop. The wait itself still ends with the sessions or the bound.
            let hard_cancel = async {
                while !state.hard_cancel.is_cancelled() {
                    tokio::time::sleep(NEXT_PUBLISHER_SLICE).await;
                }
                state.shut_down();
                std::future::pending::<()>().await
            };
            rt.block_on(async move {
                tokio::select! {
                    _ = tokio::time::timeout(bound, ended.wait_for(|done| *done)) => {}
                    () = hard_cancel => {}
                }
            });
        }
        // Every publish mount's application transport now reads `Closed`.
        // A publisher session that outlived the drain loses what it flushes
        // later; the drain bound keeps `stop()` bounded.
        self.state.close_publish_mounts();
        // Explicitly shutdown each per-session TCP write half so peers
        // see FIN immediately instead of relying on Arc-drop. Without
        // this, lingering `SessionWriter` clones (held
        // by `state.sessions`, the fanout task, and any in-flight
        // handler) keep the write half open after the per-session task
        // returns — the kernel never sends FIN, and clients never see
        // the end of the stream.
        // Each shutdown is bounded by a 500 ms timeout to keep `stop()`
        // sync-bounded.
        if let Some(rt) = self.runtime.as_ref() {
            use tokio::io::AsyncWriteExt;
            for s in &sessions {
                let write_half = s.writer.clone();
                let peer = s.peer;
                rt.block_on(async {
                    let shutdown_fut = async {
                        let mut guard = write_half.lock().await;
                        guard.shutdown().await
                    };
                    match tokio::time::timeout(Duration::from_millis(500), shutdown_fut).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            tracing::debug!(
                                target: "tst_rtp::server",
                                peer = %peer,
                                error = %e,
                                "graceful shutdown: write half shutdown returned error (peer likely gone)"
                            );
                        }
                        Err(_) => {
                            tracing::warn!(
                                target: "tst_rtp::server",
                                peer = %peer,
                                "graceful shutdown: write half shutdown timed out"
                            );
                        }
                    }
                });
            }
        }
        Ok(())
    }

    /// Send the `Notice: 5402` `ANNOUNCE` (a convention of deployed servers, in no RFC) over
    /// each of
    /// `sessions`' TCP control channel, then cancel each session. Shared
    /// by [`Self::stop`] (every session) and [`Self::remove_mount`] (the
    /// sessions on the `removed` mount). Callers hold no server lock.
    ///
    /// A session that is not set up on anything gets no ANNOUNCE, only the
    /// cancel. With `removed`, one that is no longer set up on that mount
    /// gets neither: the wait for one reader gives the others time to leave.
    /// A connection whose Notice was begun and could not be finished is ended
    /// even when it has left the mount meanwhile.
    fn notify_and_cancel(
        &self,
        sessions: &[Arc<ActiveSession>],
        removed: Option<&crate::rtsp::server::mount::MountEntry>,
    ) {
        let concerned = |s: &SetUp| removed.is_none_or(|m| s.is_on(m));
        // Send the Notice 5402 ANNOUNCE over each session's TCP control
        // channel BEFORE cancelling. The write needs an async context
        // (the write half lives behind a tokio AsyncMutex); we
        // block-on the runtime to keep the caller sync. Each per-session
        // write is bounded by a 1 s timeout so a stuck peer can't hang
        // the caller indefinitely.
        if let Some(rt) = self.runtime.as_ref() {
            let bind_host = self.state.builder.bind_url.host.clone();
            let bind_port = self
                .state
                .local_addr
                .lock()
                .ok()
                .and_then(|g| *g)
                .map(|a| a.port())
                .unwrap_or(self.state.builder.bind_url.port);
            let server_value = format!("tst-rtp/{}", env!("CARGO_PKG_VERSION"));
            for s in sessions {
                // Before the wait for the writer, which a peer can keep busy
                // without a credential.
                if !s.set_up().as_ref().is_some_and(concerned) {
                    continue;
                }
                let write_half = s.writer.clone();
                let peer = s.peer;
                rt.block_on(async {
                    let write_fut = async {
                        let mut guard = write_half.lock().await;
                        // Again: the connection may have left while this
                        // waited.
                        let bytes = match s.set_up().as_ref().filter(|u| concerned(u)) {
                            None => return Ok(false),
                            Some(u) => build_notice_5402_announce(
                                &bind_host,
                                bind_port,
                                &u.mount_path,
                                &u.session_id,
                                self.state.notice_cseq.fetch_add(1, Ordering::Relaxed),
                                &server_value,
                            ),
                        };
                        // The peer cannot read past half a Notice: one that
                        // is cut or fails ends the connection, wherever it
                        // has moved. Dropped before the writer is released.
                        let unless_whole = s.cancel.clone().drop_guard();
                        guard.write_all(&bytes).await?;
                        guard.flush().await?;
                        unless_whole.disarm();
                        Ok::<_, std::io::Error>(true)
                    };
                    match tokio::time::timeout(Duration::from_secs(1), write_fut).await {
                        Ok(Ok(false)) => {}
                        Ok(Ok(true)) => {
                            tracing::info!(
                                target: "tst_rtp::server",
                                peer = %peer,
                                "Notice 5402 ANNOUNCE sent"
                            );
                        }
                        Ok(Err(e)) if socket::is_given_up(&e) => {
                            tracing::debug!(
                                target: "tst_rtp::server",
                                peer = %peer,
                                error = %e,
                                "Notice 5402 ANNOUNCE write failed"
                            );
                        }
                        Ok(Err(e)) => {
                            tracing::warn!(
                                target: "tst_rtp::server",
                                peer = %peer,
                                error = %e,
                                "Notice 5402 ANNOUNCE write failed"
                            );
                        }
                        Err(_) => {
                            tracing::warn!(
                                target: "tst_rtp::server",
                                peer = %peer,
                                "Notice 5402 ANNOUNCE timed out"
                            );
                        }
                    }
                });
            }
        }
        for s in sessions {
            if removed.is_some() {
                // Held over the cancel, so the connection cannot leave
                // between the look and the cancel.
                let set_up = s.set_up();
                if !set_up.as_ref().is_some_and(concerned) {
                    continue;
                }
                s.cancel.cancel();
            } else {
                s.cancel.cancel();
            }
            tracing::info!(
                target: "tst_rtp::server",
                peer = %s.peer,
                "server-initiated teardown: signaling session"
            );
        }
    }

    /// Listener's bound address, populated once `start()` returns
    /// (`start()` waits on a one-shot channel the listener signals after
    /// setting it). `None` before `start()` is called.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        *self.state.local_addr.lock().unwrap()
    }

    /// Hard-cancel handle. Cloning is cheap; multiple holders can race
    /// the cancel call (idempotent).
    ///
    /// Cancelling it is terminal as [`Self::stop`] and Drop are, whether
    /// or not the server was started: a parked or later
    /// [`Self::next_publisher`] returns [`RtspServerError::Shutdown`],
    /// every publish mount's application transport reads `Closed`, mount
    /// registration, rule edits, mount pushes and [`Self::start`] are
    /// refused, and sessions and multicast senders end. No Notice is sent.
    ///
    /// `cancel()` is one atomic store, safe from a signal handler. What
    /// reads the flag itself refuses at once: `next_publisher` (a parked
    /// call within 100 ms), registration, rule edits, mount pushes and
    /// `start()`. The rest is done by a task on the server's runtime that
    /// polls the flag every 100 ms: it fires the cancel token that ends the
    /// sessions, the listener and multicast senders, drops the on-demand
    /// queue and closes the publish mounts' application transports. While
    /// a graceful [`Self::stop`] waits out its drain, that `stop()` closes
    /// them within 100 ms instead; a [`Self::stop`] called after the cancel
    /// does it before returning.
    pub fn cancel_handle(&self) -> RtspServerCancelHandle {
        self.state.hard_cancel.clone()
    }

    /// What counts [`ServerStats::connections_reset_undelivered`], for the C
    /// binding, whose counter outlives its server. Not a stable API.
    #[doc(hidden)]
    pub fn ended_connections(&self) -> EndedConnections {
        self.state.ended.clone()
    }

    /// What counts [`ServerStats::write_timeouts`] and
    /// [`ServerStats::connections_reset_send_memory`], in this order, for the
    /// C binding, whose counters outlive their server. Not a stable API.
    #[doc(hidden)]
    pub fn reset_counters(&self) -> (Arc<AtomicU64>, Arc<AtomicU64>) {
        let resets = &self.state.resets;
        (resets.write_timeouts.clone(), resets.send_memory.clone())
    }

    /// Test probe, not a stable API: `(in_flight, written)` over every
    /// session's TCP-interleaved RTP frames. `in_flight` counts frames
    /// whose write holds the session's writer lock and has not finished;
    /// `written` counts frames written and flushed in full. A non-zero
    /// `in_flight` with `written` unchanged means a fanout is parked on a
    /// peer that stopped reading, holding that session's writer.
    #[doc(hidden)]
    pub fn interleaved_write_probe(&self) -> (u64, u64) {
        let p = &self.state.interleaved_writes;
        (
            p.in_flight.load(Ordering::Relaxed),
            p.written.load(Ordering::Relaxed),
        )
    }

    /// Snapshot of aggregate server stats.
    pub fn stats(&self) -> ServerStats {
        ServerStats {
            active_sessions: self.state.active_sessions.load(Ordering::Relaxed),
            // Packets first, with `Acquire`: the bytes then cover every
            // packet counted (`SentCounters::add`).
            total_rtp_packets_sent: self.state.rtp_sent.packets.load(Ordering::Acquire),
            total_rtp_bytes_sent: self.state.rtp_sent.bytes.load(Ordering::Relaxed),
            mounts: self.state.mounts.lock().map(|m| m.len()).unwrap_or(0),
            active_publishers: self
                .state
                .publish_counters
                .active_publishers
                .load(Ordering::Relaxed),
            total_rtp_packets_received: self
                .state
                .publish_counters
                .rtp_packets_received
                .load(Ordering::Relaxed),
            total_rtp_bytes_received: self
                .state
                .publish_counters
                .rtp_bytes_received
                .load(Ordering::Relaxed),
            connections_reset_undelivered: self.state.ended.resets(),
            write_timeouts: self.state.resets.write_timeouts.load(Ordering::Relaxed),
            connections_reset_send_memory: self.state.resets.send_memory.load(Ordering::Relaxed),
        }
    }
}

impl Drop for RtspServer {
    fn drop(&mut self) {
        // End the publish side first, without blocking: no new on-demand
        // mount can be queued, and every publish mount's application
        // transport reads `Closed` (it outlives the server whenever a
        // handle clone is alive, so the runtime shutdown alone would leave
        // it parked, or reading `Broken` once the last handle drops).
        self.state.shut_down();
        // Hard-cancel path on Drop — graceful shutdown blocks too long
        // for an implicit Drop. The token first: the watcher reads the flag
        // only while the token is unfired, so it does not report a plain
        // drop as a hard cancel.
        self.state.cancel_token.cancel();
        self.state.hard_cancel.cancel();
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_secs(5));
        }
    }
}

tst_core::binding_record! {
    /// Aggregate server stats snapshot.
    ///
    /// <!-- rust-only -->
    /// Returned from [`RtspServer::stats`].
    #[must_use]
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct ServerStats {
        /// Live count of accepted, not yet closed client sessions.
        pub active_sessions: usize,
        /// RTP packets sent to readers and multicast groups, cumulative over
        /// the server's life: one per packet a send or write delivered to
        /// the operating system, per reader (a multicast mount's packet
        /// counts once, whatever its audience). RTCP is not counted.
        pub total_rtp_packets_sent: u64,
        /// Bytes of those RTP packets, headers included (without the 4-byte
        /// TCP-interleaved prefix); same consistency as
        /// `total_rtp_packets_sent`.
        pub total_rtp_bytes_sent: u64,
        /// Number of registered mounts, of every kind.
        pub mounts: usize,
        /// Publish mounts that currently have a publisher (an ANNOUNCE that
        /// claimed the mount and has not yet ended by TEARDOWN, a dropped
        /// connection, the mount's removal or the server's stop).
        pub active_publishers: usize,
        /// RTP packets received from publishers across every publish mount,
        /// cumulative over the server's life. Counted with relaxed atomics
        /// beside each mount's own counter, so a snapshot taken while packets
        /// arrive may differ from the sum of the mounts' own received-packet
        /// counters by the packets in flight.
        pub total_rtp_packets_received: u64,
        /// Bytes of those RTP packets, headers included; same consistency as
        /// `total_rtp_packets_received`.
        pub total_rtp_bytes_received: u64,
        /// Ended connections the server reset with bytes the peer had not
        /// yet acknowledged: when the undelivered timeout had passed since
        /// the end, earlier to make room for another ended connection, or at
        /// the end itself when the connection could not be followed. One
        /// reset to make room can be a healthy end whose peer has everything
        /// and whose acknowledgement was still on the way. Cumulative over
        /// the server's life and still counting for one timeout after its
        /// end. A connection the peer resets is not counted. Always 0 off
        /// Linux and Android, where an ended connection is not followed.
        pub connections_reset_undelivered: u64,
        /// Connections the server reset because the peer had taken nothing
        /// for the write timeout while a write waited: it had acknowledged
        /// nothing or, where the system does not count that (Windows), no
        /// write was taken. Cumulative over the server's life; none of them
        /// is counted in `connections_reset_undelivered`.
        pub write_timeouts: u64,
        /// Connections the server reset because the kernel's memory for what
        /// they had to send was more than their send buffer allows, which a
        /// client that reads does not normally bring about. Cumulative over
        /// the server's life; none of them is counted in `write_timeouts` or
        /// `connections_reset_undelivered`. Always 0 off Linux and Android,
        /// where that memory is not looked at.
        pub connections_reset_send_memory: u64,
    }
}

#[cfg(test)]
mod runtime_tests {
    use super::*;

    #[test]
    fn bind_returns_server_with_runtime() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        // local_addr not set until start()
        assert!(server.local_addr().is_none());
        let stats = server.stats();
        assert_eq!(stats.active_sessions, 0);
        assert_eq!(stats.mounts, 0);
    }

    #[test]
    fn start_binds_listener_and_populates_local_addr() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        server.start().unwrap();
        // After start() returns, local_addr() should reflect the
        // kernel-assigned port.
        let addr = server.local_addr().expect("listener bound");
        assert_eq!(addr.ip().to_string(), "127.0.0.1");
        assert!(addr.port() > 0);
    }

    #[test]
    fn stop_before_start_errors() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let e = server.stop().unwrap_err();
        assert!(matches!(e, RtspServerError::NotStarted));
    }

    #[test]
    fn cancel_handle_clone_shares_flag() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let h1 = server.cancel_handle();
        let h2 = server.cancel_handle();
        h1.cancel();
        assert!(h2.is_cancelled());
    }

    #[test]
    fn drop_shuts_down_runtime() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        drop(server);
        // No panic / hang means shutdown_timeout completed cleanly.
    }

    #[test]
    fn drop_ends_a_publish_transport_with_closed_while_a_handle_clone_lives() {
        use tst_core::transport::{RecvTransport, TransportError};
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let handle = server.add_publish_mount("/p").unwrap();
        let keep = handle.clone(); // kept for stats(), as the docs suggest
        let mut t = handle.into_recv_transport().unwrap();
        // The timeout only bounds a failure.
        t.set_recv_timeout(Some(Duration::from_secs(5)));
        let parked = std::thread::spawn(move || {
            let mut buf = vec![0u8; 2048];
            let parked = t.recv_bytes(&mut buf).map(|_| ());
            let next = t.recv_bytes(&mut buf).map(|_| ());
            (parked, next)
        });
        drop(server);
        let (parked, next) = parked.join().unwrap();
        assert!(matches!(parked, Err(TransportError::Closed)), "{parked:?}");
        assert!(matches!(next, Err(TransportError::Closed)), "{next:?}");
        drop(keep);
    }

    #[test]
    fn drop_ends_a_publish_transport_with_closed_when_no_handle_lives() {
        use tst_core::transport::{RecvTransport, TransportError};
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let mut t = server
            .add_publish_mount("/p")
            .unwrap()
            .into_recv_transport()
            .unwrap();
        t.set_recv_timeout(Some(Duration::from_secs(5)));
        drop(server);
        let mut buf = vec![0u8; 2048];
        let r = t.recv_bytes(&mut buf);
        assert!(matches!(r, Err(TransportError::Closed)), "{r:?}");
    }

    /// A panic while the mount table was locked does not stop Drop from
    /// closing the publish mounts in it.
    #[test]
    fn drop_with_a_poisoned_mount_table_still_closes_publish_transports() {
        use tst_core::transport::{RecvTransport, TransportError};
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let handle = server.add_publish_mount("/p").unwrap();
        let keep = handle.clone();
        let mut t = handle.into_recv_transport().unwrap();
        t.set_recv_timeout(Some(Duration::from_secs(5)));
        std::thread::scope(|s| {
            let poisoner = s.spawn(|| {
                let _held = server.state.mounts.lock().unwrap();
                panic!("poison the mount table");
            });
            assert!(poisoner.join().is_err());
        });
        assert!(server.state.mounts.is_poisoned());
        drop(server);
        let mut buf = vec![0u8; 2048];
        let r = t.recv_bytes(&mut buf);
        assert!(matches!(r, Err(TransportError::Closed)), "{r:?}");
        drop(keep);
    }

    #[test]
    fn server_stats_default() {
        let s = ServerStats::default();
        assert_eq!(s.active_sessions, 0);
        assert_eq!(s.total_rtp_packets_sent, 0);
    }
}

#[cfg(test)]
mod listener_tests {
    use super::*;

    #[test]
    fn start_then_local_addr_returns_port() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        server.start().unwrap();
        assert!(server.local_addr().unwrap().port() > 0);
    }

    #[test]
    fn second_bind_to_same_port_fails() {
        let first = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        first.start().unwrap();
        let port = first.local_addr().unwrap().port();
        // Try to bind ANOTHER server to the same port. start() now blocks
        // on the listener's startup-result channel, so the bind failure
        // surfaces as a typed error from start() itself instead of only
        // being observable by polling local_addr() afterward.
        let second = RtspServer::bind(&format!("rtsp://127.0.0.1:{port}")).unwrap();
        let e = second.start().unwrap_err();
        assert!(matches!(e, RtspServerError::BindAddrInUse), "got {e:?}");
        assert!(
            second.local_addr().is_none(),
            "second bind should have failed"
        );
    }

    #[test]
    fn a_failed_bind_leaves_sessions_ended_false() {
        let blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = blocker.local_addr().unwrap().port();
        let server = RtspServer::bind(&format!("rtsp://127.0.0.1:{port}")).unwrap();
        let e = server.start().unwrap_err();
        assert!(matches!(e, RtspServerError::BindAddrInUse), "got {e:?}");
        // start() returns as soon as the failed listener reports, before
        // that task has finished exiting: give it the time to flip the
        // flag if it were going to.
        let mut ended = server.state.sessions_ended.subscribe();
        let flipped = server.runtime.as_ref().unwrap().block_on(async {
            tokio::time::timeout(Duration::from_millis(500), ended.wait_for(|d| *d))
                .await
                .is_ok()
        });
        assert!(!flipped, "a failed bind latched sessions_ended");
        assert!(!*server.state.sessions_ended.borrow());
    }
}

#[cfg(test)]
mod add_mount_tests {
    use super::*;
    #[test]
    fn a_non_canonical_mount_path_is_invalid() {
        for p in [
            "/live/",
            "/live//",
            "/a//b",
            "/live/trackID=0",
            "/live/stream=1",
            "/live/streamid=2",
        ] {
            assert!(
                matches!(
                    validate_mount_path(p),
                    Err(RtspServerError::InvalidMountPath { .. })
                ),
                "{p:?}"
            );
        }
    }

    #[test]
    fn root_is_canonical_and_accepted() {
        assert!(validate_mount_path("/").is_ok());
        assert!(validate_mount_path("/live").is_ok());
        assert!(validate_mount_path("/a/b").is_ok());
    }

    #[test]
    fn a_mount_path_with_a_control_byte_is_invalid() {
        for p in ["/a\0b", "/a\tb", "/a\nb", "/a\rb", "/a\x7fb", "/\x01"] {
            assert!(
                matches!(
                    validate_mount_path(p),
                    Err(RtspServerError::InvalidMountPath { .. })
                ),
                "{p:?} must be refused"
            );
        }
        assert!(
            validate_mount_path("/a-b_c.d~e").is_ok(),
            "visible ASCII stays valid"
        );
    }

    #[test]
    fn add_mount_rejects_empty_path() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let e = server.add_mount("", test_muxer_cfg()).unwrap_err();
        assert!(matches!(e, RtspServerError::InvalidMountPath { .. }));
    }

    #[test]
    fn add_mount_path_with_query_char_rejected() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let e = server.add_mount("/live?x=1", test_muxer_cfg()).unwrap_err();
        assert!(matches!(e, RtspServerError::InvalidMountPath { .. }));
    }
}

#[cfg(test)]
mod add_multicast_mount_tests {
    use super::*;

    /// A multicast mount sends to its group without any session, so a
    /// server that does not allow UDP media refuses it before a socket or
    /// a task exists.
    #[test]
    fn a_multicast_mount_is_refused_where_udp_media_is_off() {
        let mut b = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        b.allow_udp_media(false);
        let server = b.build().unwrap();
        let e = server
            .add_multicast_mount("/mc", test_muxer_cfg(), "rtp://239.0.0.1:5004")
            .unwrap_err();
        assert!(
            matches!(&e, RtspServerError::InvalidConfig { detail } if detail.contains("UDP media")),
            "{e:?}"
        );
        assert_eq!(server.stats().mounts, 0, "no mount was registered");
    }

    /// An `rtsps://` server does not allow UDP media unless told to, so it
    /// refuses a multicast mount by default.
    #[test]
    fn a_tls_server_refuses_a_multicast_mount_by_default() {
        let server = RtspServerBuilder::new("rtsps://127.0.0.1:0")
            .unwrap()
            .build()
            .unwrap();
        let e = server
            .add_multicast_mount("/mc", test_muxer_cfg(), "rtp://239.0.0.1:5004")
            .unwrap_err();
        assert!(matches!(e, RtspServerError::InvalidConfig { .. }), "{e:?}");
        assert_eq!(server.stats().mounts, 0, "no mount was registered");
    }

    /// The opt-out: an `rtsps://` server that allows UDP media takes a
    /// multicast mount. The mount is registered whether or not the host can
    /// route the group (the sender's socket is built on the runtime), so the
    /// test needs no multicast capability.
    #[test]
    fn a_tls_server_accepts_a_multicast_mount_when_udp_media_is_allowed() {
        let mut b = RtspServerBuilder::new("rtsps://127.0.0.1:0").unwrap();
        b.allow_udp_media(true);
        let server = b.build().unwrap();
        let mount = server
            .add_multicast_mount("/mc", test_muxer_cfg(), "rtp://239.0.0.1:5004")
            .unwrap();
        assert!(matches!(
            mount.mount_kind(),
            crate::rtsp::server::mount::MountKind::Multicast { .. }
        ));
    }
    #[test]
    fn add_multicast_mount_returns_handle_for_v4_group() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let mount = server
            .add_multicast_mount("/mc", test_muxer_cfg(), "rtp://239.0.0.1:5004")
            .unwrap();
        assert_eq!(mount.mount_path(), "/mc");
        assert!(matches!(
            mount.mount_kind(),
            crate::rtsp::server::mount::MountKind::Multicast { .. }
        ));
    }

    #[test]
    fn add_multicast_mount_rejects_unicast_group() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let e = server
            .add_multicast_mount("/mc", test_muxer_cfg(), "rtp://10.0.0.1:5004")
            .unwrap_err();
        assert!(matches!(e, RtspServerError::InvalidMulticastGroup { .. }));
    }

    #[test]
    fn add_multicast_mount_rejects_malformed_url() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let e = server
            .add_multicast_mount("/mc", test_muxer_cfg(), "not-a-url")
            .unwrap_err();
        assert!(matches!(e, RtspServerError::InvalidMulticastGroup { .. }));
    }

    #[test]
    fn add_multicast_mount_rejects_duplicate_path() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        server
            .add_multicast_mount("/mc", test_muxer_cfg(), "rtp://239.0.0.1:5004")
            .unwrap();
        let e = server
            .add_multicast_mount("/mc", test_muxer_cfg(), "rtp://239.0.0.2:5004")
            .unwrap_err();
        assert!(matches!(e, RtspServerError::DuplicateMount { .. }));
    }

    #[test]
    fn add_multicast_mount_carries_ttl_and_iface() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let mount = server
            .add_multicast_mount(
                "/mc",
                test_muxer_cfg(),
                "rtp://239.0.0.1:5004?ttl=2&iface=127.0.0.1",
            )
            .unwrap();
        match mount.mount_kind() {
            crate::rtsp::server::mount::MountKind::Multicast { ttl, iface, .. } => {
                assert_eq!(*ttl, 2);
                assert_eq!(iface.as_deref(), Some("127.0.0.1"));
            }
            _ => panic!("expected Multicast"),
        }
    }
}

#[cfg(test)]
mod add_publish_mount_tests {
    use super::*;
    #[test]
    fn add_publish_mount_registers_and_rejects_duplicates() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let h = server.add_publish_mount("/pub").unwrap();
        assert_eq!(h.mount_path(), "/pub");
        assert!(matches!(
            server.add_publish_mount("/pub"),
            Err(RtspServerError::DuplicateMount { .. })
        ));
        assert!(matches!(
            server.add_mount("/pub", test_muxer_cfg()),
            Err(RtspServerError::DuplicateMount { .. })
        ));
        assert!(matches!(
            server.add_publish_mount("nope"),
            Err(RtspServerError::InvalidMountPath { .. })
        ));
        assert_eq!(server.stats().mounts, 1);
    }
}

#[cfg(test)]
mod graceful_shutdown_tests {
    use super::*;
    use crate::rtsp::server::mount::{MountEntry, MountState};
    use tokio::io::DuplexStream;

    /// The Notice's request URI names an IPv6 host in brackets; an IPv4
    /// address and a name are written as they are.
    #[test]
    fn the_notice_brackets_an_ipv6_host_and_no_other() {
        let request_line = |host: &str| {
            let notice = build_notice_5402_announce(host, 8554, "/live", "abc", 7, "tst-rtp/0");
            let text = String::from_utf8(notice).unwrap();
            text.lines().next().unwrap().to_owned()
        };
        assert_eq!(
            request_line("::1"),
            "ANNOUNCE rtsp://[::1]:8554/live RTSP/1.0"
        );
        assert_eq!(
            request_line("127.0.0.1"),
            "ANNOUNCE rtsp://127.0.0.1:8554/live RTSP/1.0"
        );
        assert_eq!(
            request_line("camera.example"),
            "ANNOUNCE rtsp://camera.example:8554/live RTSP/1.0"
        );
    }

    #[test]
    fn stop_iterates_and_cancels_active_sessions() {
        // Wire up: register a session manually, then call stop() and
        // verify the session's per-session cancel was fired. We don't
        // need a real per-session task here — the unit-of-behavior is
        // "stop() walks state.sessions and cancels each".
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        server.start().unwrap();
        let peer: std::net::SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let entry = register_session(
            &server.state,
            peer,
            crate::rtsp::server::session::session_writer(tokio::io::sink()),
        );
        assert_eq!(server.state.sessions.lock().unwrap().len(), 1);
        assert!(!entry.cancel.is_cancelled());
        server.stop().unwrap();
        assert!(entry.cancel.is_cancelled());
    }

    /// A started server with a mount at `/a`, and the mount.
    fn server_with_mount() -> (RtspServer, MountEntry) {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        server.add_mount("/a", test_muxer_cfg()).unwrap();
        server.start().unwrap();
        let mount = server.state.mounts.lock().unwrap()["/a"].clone();
        (server, mount)
    }

    /// Another mount than the server's own, at `path`.
    fn another_mount(server: &RtspServer, path: &str) -> MountEntry {
        let kind = crate::rtsp::server::mount::MountKind::Unicast;
        let ended = server.state.ended();
        MountEntry::Local(MountState::new(path, kind, test_muxer_cfg(), 8, ended).unwrap())
    }

    /// What a connection's peer can hold unread.
    const PIPE: usize = 4096;

    /// A registered connection, and what its peer reads.
    fn registered(server: &RtspServer) -> (Arc<ActiveSession>, DuplexStream) {
        let (ours, theirs) = tokio::io::duplex(PIPE);
        let entry = register_session(
            &server.state,
            "127.0.0.1:50000".parse().unwrap(),
            crate::rtsp::server::session::session_writer(ours),
        );
        (entry, theirs)
    }

    fn set_up(entry: &ActiveSession, session_id: &str, path: &str, mount: &MountEntry) {
        *entry.set_up() = Some(SetUp {
            session_id: session_id.into(),
            mount_path: path.into(),
            mount: mount.identity(),
        });
    }

    /// What was written to the connection so far.
    fn written(server: &RtspServer, theirs: &mut DuplexStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0; PIPE];
        let n = server.runtime.as_ref().unwrap().block_on(async {
            tokio::time::timeout(Duration::ZERO, theirs.read(&mut buf))
                .await
                .map_or(0, |n| n.unwrap())
        });
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    /// Remove `/a` and run `change` while the removal waits for `entry`'s
    /// writer to write its Notice.
    fn remove_while_the_notice_waits(
        server: &RtspServer,
        entry: &ActiveSession,
        change: impl FnOnce(),
    ) {
        let held = entry.writer.blocking_lock();
        let before = Arc::strong_count(&entry.writer);
        let began = std::time::Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| server.remove_mount("/a").unwrap());
            // The removal takes the writer once it has found the connection
            // on the mount, and then waits for it.
            while Arc::strong_count(&entry.writer) == before {
                assert!(
                    began.elapsed() < Duration::from_secs(10),
                    "the row's precondition is not met: the removal never asked for the writer"
                );
                std::thread::yield_now();
            }
            change();
            drop(held);
            assert!(
                began.elapsed() < Duration::from_secs(1),
                "the row's precondition is not met: the Notice's time ran out first"
            );
        });
    }

    /// A mount added again at the path is another mount: a reader of it is
    /// not ended by the removal of the first.
    #[test]
    fn a_removal_does_not_end_a_reader_of_the_mount_added_again_at_the_path() {
        let (server, removed) = server_with_mount();
        let again = another_mount(&server, "/a");
        let (on_removed, mut removed_reads) = registered(&server);
        let (on_again, mut again_reads) = registered(&server);
        set_up(&on_removed, "1", "/a", &removed);
        set_up(&on_again, "2", "/a", &again);
        server.remove_mount("/a").unwrap();
        assert!(on_removed.cancel.is_cancelled());
        assert!(written(&server, &mut removed_reads).contains("Notice: 5402"));
        assert!(!on_again.cancel.is_cancelled());
        assert_eq!(written(&server, &mut again_reads), "");
    }

    #[test]
    fn a_reader_that_moves_while_its_notice_waits_gets_none() {
        let (server, removed) = server_with_mount();
        let other = another_mount(&server, "/b");
        let (entry, mut reads) = registered(&server);
        set_up(&entry, "1", "/a", &removed);
        remove_while_the_notice_waits(&server, &entry, || set_up(&entry, "2", "/b", &other));
        assert_eq!(written(&server, &mut reads), "");
        assert!(!entry.cancel.is_cancelled());
    }

    /// A new session on the same mount does not escape the removal, and its
    /// Notice names the session it has now.
    #[test]
    fn a_reader_that_set_up_the_same_mount_again_is_still_ended() {
        let (server, removed) = server_with_mount();
        let (entry, mut reads) = registered(&server);
        set_up(&entry, "old", "/a", &removed);
        remove_while_the_notice_waits(&server, &entry, || set_up(&entry, "new", "/a", &removed));
        assert!(entry.cancel.is_cancelled());
        let notice = written(&server, &mut reads);
        assert!(notice.contains("Session: new"), "{notice:?}");
    }

    /// Remove `/a` while the peer has room for the first bytes of its Notice
    /// only, and run `change` while the write waits for more.
    fn remove_while_the_notice_is_cut(
        server: &RtspServer,
        entry: &ActiveSession,
        change: impl FnOnce(),
    ) {
        use tokio::io::AsyncWriteExt;
        const ROOM: usize = 40;
        server.runtime.as_ref().unwrap().block_on(async {
            let mut w = entry.writer.lock().await;
            w.write_all(&[b'x'; PIPE - ROOM]).await.unwrap();
            w.flush().await.unwrap();
        });
        let cseq = || server.state.notice_cseq.load(Ordering::Relaxed);
        let before = cseq();
        let began = std::time::Instant::now();
        std::thread::scope(|s| {
            let removal = s.spawn(|| server.remove_mount("/a").unwrap());
            // The Notice takes its number with the writer held, after the
            // last look at what the connection is set up on.
            while cseq() == before {
                assert!(began.elapsed() < Duration::from_secs(10), "never written");
                std::thread::yield_now();
            }
            change();
            assert!(
                !removal.is_finished(),
                "the row's precondition is not met: the Notice's time ran out first"
            );
        });
    }

    /// A peer cannot read past half a Notice, so its connection is ended
    /// also when it has left the mount meanwhile.
    #[test]
    fn a_connection_that_leaves_behind_a_cut_notice_is_ended() {
        let (server, removed) = server_with_mount();
        let other = another_mount(&server, "/b");
        // Kept: a dropped read half would fail the write, not park it.
        let (entry, mut reads) = registered(&server);
        set_up(&entry, "1", "/a", &removed);
        remove_while_the_notice_is_cut(&server, &entry, || set_up(&entry, "2", "/b", &other));
        assert!(
            entry.cancel.is_cancelled(),
            "left open behind half a Notice"
        );
        let got = written(&server, &mut reads);
        assert!(got.contains("xANNOUNCE ") && !got.contains("Notice: 5402"));
    }

    #[test]
    fn a_connection_that_stays_behind_a_cut_notice_is_ended() {
        let (server, removed) = server_with_mount();
        let (entry, _reads) = registered(&server);
        set_up(&entry, "1", "/a", &removed);
        remove_while_the_notice_is_cut(&server, &entry, || {});
        assert!(entry.cancel.is_cancelled());
    }

    /// A Notice that never got the writer wrote nothing: a connection that
    /// has left the mount meanwhile stays open.
    #[test]
    fn a_reader_that_moves_while_its_notice_never_gets_the_writer_is_left_open() {
        let (server, removed) = server_with_mount();
        let other = another_mount(&server, "/b");
        let (entry, mut reads) = registered(&server);
        set_up(&entry, "1", "/a", &removed);
        let held = entry.writer.blocking_lock();
        let before = Arc::strong_count(&entry.writer);
        let began = std::time::Instant::now();
        std::thread::scope(|s| {
            let removal = s.spawn(|| server.remove_mount("/a").unwrap());
            while Arc::strong_count(&entry.writer) == before {
                assert!(began.elapsed() < Duration::from_secs(10), "never asked");
                std::thread::yield_now();
            }
            set_up(&entry, "2", "/b", &other);
            // Returns once the Notice's time has run out.
            removal.join().unwrap();
        });
        drop(held);
        assert!(!entry.cancel.is_cancelled());
        assert_eq!(written(&server, &mut reads), "");
    }

    /// A connection that is on `/a`, whose `set_up` a panicking thread has
    /// poisoned.
    fn poisoned(server: &RtspServer, a: &MountEntry) -> (Arc<ActiveSession>, DuplexStream) {
        let (entry, reads) = registered(server);
        set_up(&entry, "1", "/a", a);
        std::thread::scope(|s| {
            let panicked = s.spawn(|| {
                let _held = entry.set_up();
                panic!("poisons the lock");
            });
            panicked.join().unwrap_err();
        });
        assert!(entry.set_up.is_poisoned());
        (entry, reads)
    }

    #[test]
    fn a_removal_ends_a_connection_whose_set_up_is_poisoned() {
        let (server, removed) = server_with_mount();
        let (entry, mut reads) = poisoned(&server, &removed);
        server.remove_mount("/a").unwrap();
        assert!(entry.cancel.is_cancelled());
        assert!(written(&server, &mut reads).contains("Notice: 5402"));
    }

    #[test]
    fn stop_notifies_a_connection_whose_set_up_is_poisoned() {
        let (server, mount) = server_with_mount();
        let (entry, mut reads) = poisoned(&server, &mount);
        server.stop().unwrap();
        assert!(entry.cancel.is_cancelled());
        assert!(written(&server, &mut reads).contains("Notice: 5402"));
    }

    /// A connection without a session gets no Notice, so `stop()` does not
    /// wait for its writer, which its peer can keep busy without a
    /// credential. The wait would be the whole second a Notice has.
    #[test]
    fn stop_does_not_wait_for_the_writer_of_a_connection_without_a_session() {
        let (server, _) = server_with_mount();
        let (entry, _reads) = registered(&server);
        let held = entry.writer.blocking_lock();
        let began = std::time::Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| server.stop().unwrap());
            while !entry.cancel.is_cancelled() {
                assert!(began.elapsed() < Duration::from_secs(10), "never cancelled");
                std::thread::yield_now();
            }
            let took = began.elapsed();
            drop(held);
            assert!(took < Duration::from_secs(1), "cancelled after {took:?}");
        });
    }

    #[test]
    fn unregister_session_drops_from_list() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let peer: std::net::SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let entry = register_session(
            &server.state,
            peer,
            crate::rtsp::server::session::session_writer(tokio::io::sink()),
        );
        assert_eq!(server.state.sessions.lock().unwrap().len(), 1);
        unregister_session(&server.state, &entry);
        assert_eq!(server.state.sessions.lock().unwrap().len(), 0);
    }

    #[test]
    fn register_session_records_peer() {
        let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let peer: std::net::SocketAddr = "10.0.0.1:12345".parse().unwrap();
        let entry = register_session(
            &server.state,
            peer,
            crate::rtsp::server::session::session_writer(tokio::io::sink()),
        );
        assert_eq!(entry.peer, peer);
    }

    /// A mount that reaches the queue after the hard cancel fired is never
    /// handed to a `next_publisher` call already parked on the queue: the
    /// call returns `Shutdown`, the terminal outcome, not the mount. The
    /// server drops its queue sender after the cancel, never started too.
    #[test]
    fn a_parked_next_publisher_returns_shutdown_not_a_mount_queued_after_a_hard_cancel() {
        let mut b = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        b.accept_unregistered_publishers(true);
        let server = b.build().unwrap();
        // Stands in for an ANNOUNCE that took the sender before the cancel
        // and queues its mount after it.
        let late_tx = server
            .state
            .publish_queue_tx
            .lock()
            .unwrap()
            .clone()
            .expect("queue sender before the cancel");
        std::thread::scope(|s| {
            let parked = s.spawn(|| server.next_publisher(Duration::from_secs(30)));
            // Parked: past its shutdown check and holding the receiver.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while server.publish_queue_rx.try_lock().is_ok() {
                assert!(std::time::Instant::now() < deadline, "never parked");
                std::thread::yield_now();
            }
            server.cancel_handle().cancel();
            let mount = crate::rtsp::server::publish::mount::PublishMountState::new_on_demand(
                "/late",
                8,
                server.state.publish_counters.clone(),
            );
            late_tx.try_send(mount).unwrap();
            let r = parked.join().unwrap();
            assert!(
                matches!(r, Err(RtspServerError::Shutdown)),
                "got {:?}",
                r.as_ref().map(|h| h.is_some())
            );
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while server.state.publish_queue_tx.lock().unwrap().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "the queue sender outlived the hard cancel"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod rand_ssrc_tests {
    use super::*;

    #[test]
    fn ssrc_generation_error_is_not_a_panic() {
        // A failed fill leaves the buffer unspecified; the documented fallback
        // is zero whatever it wrote before failing.
        let failing = |buf: &mut [u8]| {
            buf.fill(0xff);
            Err(getrandom::Error::UNSUPPORTED)
        };
        assert_eq!(ssrc_from(failing), 0);
        let ok = |buf: &mut [u8]| {
            buf.copy_from_slice(&[1, 2, 3, 4]);
            Ok(())
        };
        assert_eq!(ssrc_from(ok), 0x0102_0304);
    }

    #[test]
    fn seq_is_zero_on_a_failed_fill() {
        let failing = |buf: &mut [u8]| {
            buf.fill(0xff);
            Err(getrandom::Error::UNSUPPORTED)
        };
        assert_eq!(seq_from(failing), 0);
        let ok = |buf: &mut [u8]| {
            buf.copy_from_slice(&[1, 2]);
            Ok(())
        };
        assert_eq!(seq_from(ok), 0x0102);
    }
}
