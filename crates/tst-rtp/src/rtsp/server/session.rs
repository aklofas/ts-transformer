//! Per-connection async task — runs the RTSP request/response loop
//! against one client. Reads requests via tokio AsyncRead, dispatches
//! to handlers, writes responses back.
//!
//! Per-connection state lives in [`ServerSessionState`], whose [`Role`] is one
//! of `Idle` (before SETUP/ANNOUNCE and after TEARDOWN), `Reader` (SETUP done;
//! its `Playback` is `Ready`, `Playing` with the fanout task, or `Paused`) or
//! `Publisher` (ANNOUNCE claimed a publish mount). The reader's mount, session
//! id and transport (a UDP socket pair, interleaved channels or multicast)
//! live in the `Reader` variant; a SETUP while a reader is `Playing` or
//! `Paused` is refused with 455. TEARDOWN or a disconnect retires the fanout
//! and ends a publisher. DESCRIBE is stateless. A connection holds one role.
//!
//! Plain `rtsp://` and `rtsps://` connections share one request loop:
//! `handle_tcp_connection` and the `rtsp-server-tls`-gated
//! `handle_tls_connection` each box their write half as a [`SessionWriter`].

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::BufMut;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::clock::RtpClock;
use crate::error::RtspServerError;
use crate::packet::RtpHeader;
use crate::rtsp::message::{RtspFraming, RtspMethod, RtspRequest};
use crate::rtsp::server::auth::generate_nonce;
use crate::rtsp::server::fanout::PeerDropCounter;
use crate::rtsp::server::handlers;
use crate::rtsp::server::mount::MountIdentity;
use crate::rtsp::server::publish;
use crate::rtsp::server::publish::session::{PublishSession, TrackTransport};
use crate::rtsp::server::socket::{EndGuard, SharedTcp, Side, is_given_up};
use crate::rtsp::server::{ServerState, SetUp};
use crate::rtsp::transport_negotiation::TransportResponse;

/// How long a session's exit path waits to shut its write half down.
const EXIT_SHUTDOWN_BOUND: std::time::Duration = std::time::Duration::from_millis(500);

/// How long a connection is read on after its last message and its FIN
/// (see [`linger`]); on the `stop()` and `remove_mount` exit no longer than
/// `graceful_shutdown_drain`. This library's RTSP client closes as soon as it
/// reads the end; the bound is for a peer that does not.
const LINGER_BOUND: std::time::Duration = std::time::Duration::from_millis(250);

/// The most a lingering connection discards: a peer that sends more before
/// it closes is cut off, with a reset. It holds [`LINGER_BOUND`] of media
/// at about 33 Mbit/s, so for a publisher the bound decides, not the cap (a
/// publisher at 10 Mbit/s that is 50 ms slow to read the end has sent
/// about 61 KiB by then).
const LINGER_DISCARD_CAP: usize = 1024 * 1024;

/// The write half of one RTSP session's connection — plain TCP or TLS —
/// shared by the response writer, the interleaved fanout and
/// `RtspServer::stop`'s Notice 5402. The mutex keeps an RTSP response and
/// a `$`-framed RTP packet from interleaving mid-bytes.
///
/// Every writer of a `SessionWriter` flushes after its write, because the
/// TLS half may hold encoded records until flushed; [`write_flushed`] does
/// both under the caller's lock.
pub(crate) type SessionWriter = Arc<AsyncMutex<Box<dyn AsyncWrite + Send + Unpin>>>;

/// `write_all` then `flush` on a locked session writer (a no-op flush on
/// plain TCP).
pub(crate) async fn write_flushed<W: AsyncWrite + Unpin + ?Sized>(
    w: &mut W,
    bytes: &[u8],
) -> std::io::Result<()> {
    w.write_all(bytes).await?;
    w.flush().await
}

/// The session's publish idle window: its publisher and the configured
/// timeout, when `publish_idle_timeout` is set and the connection holds a
/// publisher. Only a recording publisher has an idle time
/// ([`PublishSession::idle_for`]); before RECORD the window never fires.
fn publish_window<'a>(
    state: &ServerState,
    session: &'a ServerSessionState,
) -> Option<(&'a PublishSession, std::time::Duration)> {
    Some((session.publisher()?, state.builder.publish_idle_timeout?))
}

/// A session deadline that has run out.
enum Expired {
    /// No session within `READ_IDLE_TIMEOUT` of the request loop starting
    /// or of the end of the connection's last session.
    Admission,
    /// A recording publisher received no media for its publish idle timeout.
    PublishIdle(std::time::Duration),
}

/// Which of the admission deadline and the publish idle window has run out,
/// read from the clocks themselves. The session loop checks this before
/// every read and every request, so a deadline holds even when a peer keeps
/// the read ready and a timer racing it in a `select!` never gets to fire.
fn expired_deadline(
    admission_deadline: Option<tokio::time::Instant>,
    state: &ServerState,
    session: &ServerSessionState,
) -> Option<Expired> {
    if admission_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
        return Some(Expired::Admission);
    }
    let t = state.builder.publish_idle_timeout?;
    let idle = session.publisher()?.idle_for()?;
    (idle >= t).then_some(Expired::PublishIdle(t))
}

/// Log why an expired deadline closes the session.
fn warn_expired(peer: SocketAddr, expired: &Expired) {
    match expired {
        Expired::Admission => tracing::warn!(
            target: "tst_rtp::server",
            peer = %peer,
            timeout_secs = READ_IDLE_TIMEOUT.as_secs(),
            "no session within the admission deadline; closing session"
        ),
        Expired::PublishIdle(t) => tracing::warn!(
            target: "tst_rtp::server",
            peer = %peer,
            timeout_ms = t.as_millis() as u64,
            "publish idle timeout; closing session"
        ),
    }
}

/// Log a reply that could not be written.
fn log_write_failed(peer: SocketAddr, e: &std::io::Error) {
    if is_given_up(e) {
        tracing::debug!(target: "tst_rtp::server", peer = %peer, error = %e, "write failed");
    } else {
        tracing::warn!(target: "tst_rtp::server", peer = %peer, error = %e, "write failed");
    }
}

/// The bound for a reply write: the idle bound, cut to what is left of the
/// admission deadline while that deadline stands, so a reply parked on a
/// peer that stopped reading cannot carry the connection past it.
fn reply_bound(
    idle_bound: std::time::Duration,
    admission_deadline: Option<tokio::time::Instant>,
) -> std::time::Duration {
    admission_deadline.map_or(idle_bound, |d| {
        idle_bound.min(d.saturating_duration_since(tokio::time::Instant::now()))
    })
}

/// Thirty years: tokio's own far-future horizon for a sleep with no end.
const FAR_FUTURE: std::time::Duration = std::time::Duration::from_secs(86_400 * 365 * 30);

/// `now + bound`, or `now` plus [`FAR_FUTURE`] when that overflows: a
/// session timeout near `u64::MAX` seconds makes the post-SETUP bound reach
/// `Duration::MAX`, and `Instant + Duration` panics on overflow.
fn deadline_after(now: tokio::time::Instant, bound: std::time::Duration) -> tokio::time::Instant {
    now.checked_add(bound).unwrap_or(now + FAR_FUTURE)
}

/// The one bounded writer for every reply a session sends: take the
/// writer lock, write and flush `bytes` and, when `shutdown_after`, shut
/// the write half, all raced against `bound`, the publish idle window and
/// both cancel tokens. `None` means a bound or a cancel won; the caller then
/// leaves the serve loop so the session drops (its Drop aborts a fanout
/// parked on the lock).
///
/// The lock is shared with the fanout task, which holds it for RFC 7826
/// §14 interleaved frames and may be parked mid-frame on a peer that never
/// reads. Unbounded, a reply would wait on it out of reach of the idle
/// reaper and the server's cancel.
///
/// With `publish` set, a recording publisher that receives no media for its
/// timeout ends the wait too, so a publisher that stops reading replies
/// cannot outlast the publish idle timeout. When that window runs out but
/// UDP media arrived meanwhile, the write keeps waiting, up to `bound`
/// (interleaved frames are not read while a write is parked). The
/// write future is created once and never restarted, so a partial reply is
/// never sent twice.
async fn write_bounded(
    write_half: &SessionWriter,
    bytes: &[u8],
    bound: std::time::Duration,
    publish: Option<(&PublishSession, std::time::Duration)>,
    server_cancel: &CancellationToken,
    session_cancel: &CancellationToken,
    shutdown_after: bool,
) -> Option<std::io::Result<()>> {
    let write = async {
        let mut guard = write_half.lock().await;
        write_flushed(&mut **guard, bytes).await?;
        if shutdown_after {
            guard.shutdown().await?;
        }
        Ok(())
    };
    tokio::pin!(write);
    let bound_at = deadline_after(tokio::time::Instant::now(), bound);
    loop {
        let mut wait = bound_at.saturating_duration_since(tokio::time::Instant::now());
        if let Some((p, t)) = publish
            && let Some(idle) = p.idle_for()
        {
            wait = wait.min(t.saturating_sub(idle));
        }
        tokio::select! {
            r = &mut write => return Some(r),
            _ = tokio::time::sleep(wait) => {
                if tokio::time::Instant::now() >= bound_at {
                    return None;
                }
                if publish.is_some_and(|(p, t)| p.idle_for().is_some_and(|d| d >= t)) {
                    return None;
                }
                // Media arrived during the wait: the window moved.
            }
            _ = server_cancel.cancelled() => return None,
            _ = session_cancel.cancelled() => return None,
        }
    }
}

pub(crate) fn session_writer<W: AsyncWrite + Send + Unpin + 'static>(w: W) -> SessionWriter {
    Arc::new(AsyncMutex::new(Box::new(w)))
}

/// RAII guard for one reserved `active_sessions` slot.
///
/// The accept loop reserves a slot atomically (a compare-exchange loop that
/// increments only while below `max_sessions`, so the counter never
/// overshoots the cap — over-cap connections are refused without touching
/// it) *before* spawning the per-session task, then moves this guard into
/// the task. `Drop` releases the slot (`fetch_sub`) on EVERY task exit path —
/// normal close, session error, or (for `rtsps://`) a TLS-handshake
/// failure that returns before the session loop ever runs. Centralizing
/// the decrement here is what prevents a leaked slot on the handshake-fail
/// path, where the old in-handler `fetch_sub` was never
/// reached.
pub(crate) struct SessionSlot(Arc<ServerState>);

impl SessionSlot {
    /// Construct a guard for an already-reserved slot (the accept loop has
    /// done the CAS reserve). Dropping it releases the slot.
    pub(crate) fn new(state: Arc<ServerState>) -> Self {
        SessionSlot(state)
    }
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.0.active_sessions.fetch_sub(1, Ordering::Relaxed);
    }
}

/// RAII guard for one of the server's reader slots
/// ([`RtspServerBuilder::max_readers`](super::RtspServerBuilder::max_readers)),
/// held by a session from its reader SETUP to the end of its role.
pub(crate) struct ReaderSlot(Arc<ServerState>);

impl ReaderSlot {
    /// Reserve a slot: a compare-exchange loop that increments only while
    /// below the cap (the accept loop's pattern), so a burst of SETUPs never
    /// takes more than the cap. `None` when every slot is held.
    pub(crate) fn reserve(state: &Arc<ServerState>) -> Option<Self> {
        let cap = state.builder.max_readers.unwrap_or(usize::MAX);
        let mut n = state.active_readers.load(Ordering::Relaxed);
        loop {
            if n >= cap {
                return None;
            }
            match state.active_readers.compare_exchange_weak(
                n,
                n + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self(Arc::clone(state))),
                Err(current) => n = current,
            }
        }
    }
}

impl Drop for ReaderSlot {
    fn drop(&mut self) {
        self.0.active_readers.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Per-read idle bound BEFORE a session exists (pre-SETUP): closes the
/// slow-loris window on a connection that has nothing to keep alive yet.
/// It is also the admission deadline: a connection that holds no session
/// this long after its request loop started (or after its last session
/// ended) is closed, whatever it sends meanwhile.
/// Once SETUP has advertised a timeout the window is deliberately the
/// longer `timeout + grace` of [`post_setup_idle_bound`] (90 s at the
/// default) per RFC 7826 §18.49 — do not shorten it back to this constant;
/// memory is still bounded by the request-buffer cap, not by this timer.
const READ_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Idle bound once SETUP has advertised `Session: <id>;timeout=N`:
/// RFC 7826 §18.49 lets the server reap a session that sent
/// nothing for `timeout`; clients ping at `timeout / 2` (ours, ffmpeg) or
/// close to `timeout` (live555 derivatives), so the bound is
/// `timeout + max(timeout / 2, 2 s)` — never less than advertised. A fixed
/// 30 s bound would reap every default (60 s) session at its second ping.
fn post_setup_idle_bound(session_timeout: std::time::Duration) -> std::time::Duration {
    session_timeout.saturating_add((session_timeout / 2).max(std::time::Duration::from_secs(2)))
}

/// The read buffer for a UDP reader's RTCP: a datagram that fills it may
/// have been cut and is not read as liveness. A report with its SDES is
/// about 100 bytes, one with the most report blocks (31) under 1 KiB.
const READER_RTCP_BUF: usize = 2048;

/// After a receive error on a UDP reader's RTCP socket the next receive
/// waits this long, so a socket that failed on every receive could not
/// spin the session loop. No test reaches it: a receive on this unconnected
/// socket does not fail on Linux.
const READER_RTCP_ERROR_PAUSE: std::time::Duration = std::time::Duration::from_millis(10);

/// How a reader's SETUP-allocated transport reaches the client.
#[derive(Clone)]
pub(crate) enum ReaderTransport {
    /// TCP-interleaved: RTP and RTCP ride the control connection on these
    /// channel numbers.
    Interleaved { channels: (u8, u8) },
    /// Unicast UDP: the server-allocated RTP+RTCP socket pair, plus the
    /// negotiated transport (it carries the client's ports).
    Udp {
        sockets: (Arc<tokio::net::UdpSocket>, Arc<tokio::net::UdpSocket>),
        negotiated: TransportResponse,
    },
    /// Multicast: the mount's own sender drives the group; nothing is
    /// allocated per session.
    Multicast,
}

/// Where a reader is in SETUP / PLAY / PAUSE.
pub(crate) enum Playback {
    /// SETUP done, no PLAY yet (also what a multicast PLAY leaves, since no
    /// per-session fanout exists).
    Ready,
    /// PLAY spawned the per-peer fanout task.
    Playing {
        fanout: tokio::task::JoinHandle<()>,
        /// Kept so the counter outlives the task's own clone for as long as
        /// the session is playing.
        #[allow(dead_code)]
        drop_counter: Arc<PeerDropCounter>,
    },
    /// PAUSE retired the fanout; a later PLAY spawns a new one.
    Paused,
}

/// A reader session: set up against one mount.
pub(crate) struct ReaderSession {
    pub(crate) session_id: String,
    pub(crate) mount_path: String,
    /// The mount the SETUP found at `mount_path`: PLAY plays it only while
    /// it is still the one at that path.
    pub(crate) mount: MountIdentity,
    /// The URI of the SETUP request, which a PLAY reply's `RTP-Info` names
    /// the stream by (RFC 2326 §12.33).
    pub(crate) setup_uri: String,
    pub(crate) transport: ReaderTransport,
    pub(crate) playback: Playback,
    /// The session's one RTP source, made at SETUP and used by every PLAY.
    pub(crate) rtp: ReaderRtp,
}

/// A reader session's one RTP source: its SSRC, its 90 kHz clock and its
/// sequence counter, made at SETUP and used by every fanout of the session,
/// so a PLAY after PAUSE continues the source: RFC 3550 §8 changes an SSRC
/// only on a collision or a restart, and at a resume RFC 7826 Appendix C has
/// the RTP time represent the time delivery was halted and the sequence
/// number be the next one.
#[derive(Clone)]
pub(crate) struct ReaderRtp {
    pub(crate) ssrc: u32,
    pub(crate) clock: RtpClock,
    /// The next sequence number; every fanout of the session takes its
    /// numbers from it. Starts at a random value (RFC 3550 §5.1).
    pub(crate) next_seq: Arc<crate::rtsp::server::fanout::SeqCounter>,
}

impl ReaderRtp {
    pub(crate) fn new() -> Self {
        Self {
            ssrc: crate::rtsp::server::rand_ssrc(),
            clock: RtpClock::new(0),
            next_seq: Arc::new(crate::rtsp::server::fanout::SeqCounter::new(
                crate::rtsp::server::rand_seq(),
            )),
        }
    }
}

/// The one role a connection holds. A connection is a reader or a publisher,
/// never both; TEARDOWN returns it to `Idle`.
pub(crate) enum Role {
    /// Before SETUP / ANNOUNCE, and after TEARDOWN. DESCRIBE is stateless
    /// and leaves it here.
    Idle,
    /// SETUP made this connection a reader of one mount.
    Reader(ReaderSession),
    /// ANNOUNCE claimed a publish mount's publisher slot.
    Publisher(PublishSession),
}

/// Per-session state. Lives for the duration of one client's TCP
/// connection: the connection-scoped auth fields, the writer and peer
/// address, and the connection's [`Role`].
pub struct ServerSessionState {
    /// Nonce for Digest auth — generated per connection and emitted in
    /// every WWW-Authenticate; replaced by `challenge_response` when it
    /// answers a Digest header under another nonce with `stale=true` (which
    /// also resets `auth_nc_hwm`).
    pub auth_nonce: String,
    /// Digest nc (nonce-count) high-water mark for replay detection.
    /// Tracks the highest nc observed/consumed under the
    /// current nonce — it advances even when the digest-response check
    /// subsequently fails (see `verify_digest`), so a captured header
    /// can never be replayed. Reset to 0 whenever the nonce is rotated.
    pub(crate) auth_nc_hwm: u32,
    /// Count of consecutive 401-bounced auth requests on this connection
    /// since the last successful authentication. Increments on every 401
    /// but the one that answers a stale nonce ([`Self::stale_challenged`]),
    /// which leaves the count as it is;
    /// resets to 0 on a successful (2xx) response to a request that passed a
    /// credential check (DESCRIBE/SETUP/PLAY/PAUSE/TEARDOWN/ANNOUNCE/RECORD
    /// under a `Require` or builder-auth `Inherit` policy; never `Open`). Non-auth-gated methods
    /// (OPTIONS, GET_PARAMETER) never reset it, so an attacker cannot bypass
    /// the 3-strike limit by interleaving OPTIONS between bad-auth requests.
    /// After 3 consecutive failures the session closes. A mount rule's
    /// `Refuse` status is not a 401 and leaves the count unchanged.
    pub auth_failures: u8,
    /// Set by the auth check when the request in flight passed a credential
    /// check (`Require`, or `Inherit` with builder auth); cleared before each
    /// dispatch. An `Open` mount or credential-less `Inherit` leaves it false,
    /// so its 2xx does not reset [`Self::auth_failures`].
    pub(crate) request_authenticated: bool,
    /// Set by the auth check when the request in flight carried a Digest
    /// answer under another nonce than this connection's and was challenged
    /// with `stale=true`; cleared before each dispatch. That 401 asks the
    /// client to answer again, so it is no strike in [`Self::auth_failures`].
    pub(crate) stale_challenged: bool,
    /// CancellationToken for the per-peer fanout task. PAUSE cancels + replaces
    /// with a fresh token so a subsequent PLAY can re-spawn, and so does a
    /// mount rule's refusal that ends the role; TEARDOWN cancels it without
    /// replacement.
    pub peer_cancel: tokio_util::sync::CancellationToken,
    /// Fired by [`Self::end_role`] alone, which leaves a fresh one for the
    /// connection's next role. Every fanout of the reader holds it, those
    /// retired earlier by PAUSE included: the next SETUP may be given the
    /// same interleaved channels, so none of them may write a frame behind
    /// the last reply of the role.
    pub(crate) role_ended: tokio_util::sync::CancellationToken,
    /// Fanouts retired by PAUSE or TEARDOWN (see
    /// [`Self::retire_fanout`]). Their token is cancelled and they exit at
    /// their next frame boundary — which an interleaved peer that never
    /// reads defers indefinitely (the task stays parked inside its frame
    /// write, holding the session writer). The session's `Drop` aborts whatever
    /// is left here so a retired fanout never outlives its session.
    /// Finished entries are pruned on each retire.
    pub(crate) retired_fanouts: Vec<tokio::task::JoinHandle<()>>,
    /// The session's writer; `None` only in unit tests that build a session without a connection.
    pub(crate) writer: Option<SessionWriter>,
    /// The TCP peer address for this session. Set by `serve_connection`
    /// from the accepted socket's peer address. Used by `handle_play` to
    /// direct UDP RTP packets to the client's actual IP, not loopback.
    /// Defaults to `0.0.0.0:0` for unit-test sessions that don't go
    /// through `serve_connection`.
    pub(crate) peer_addr: std::net::SocketAddr,
    /// The accepted socket's local address: the server's address this
    /// client connected to, which DESCRIBE names in its SDP (a listener
    /// bound to a wildcard address has no address of its own to name).
    /// Set by `serve_connection`; `None` for unit-test sessions that don't
    /// go through it, and DESCRIBE then names the listener's address.
    pub(crate) local_addr: Option<std::net::SocketAddr>,
    /// The connection's role. A publisher's `PublishSession` is ended
    /// exactly once however the connection goes away: TEARDOWN ends it
    /// explicitly, and any other exit runs the session's own `Drop`
    /// (which also calls `end`, idempotently).
    pub(crate) role: Role,
    /// Set by every change of role or of the ids the registry mirrors;
    /// `serve_requests` copies the ids onto the `ActiveSession` entry when
    /// it is set (see [`Self::take_role_change`]).
    role_changed: bool,
    /// The reader slot a reader role holds. Kept when a reader is set up
    /// again (so re-pointing never needs a second slot); released when the
    /// role ends ([`Self::end_role`]) and by the session's `Drop`. Only a
    /// reader holds one: a publisher's role is entered from `Idle`.
    pub(crate) reader_slot: Option<ReaderSlot>,
    /// Set when a reader's SETUP was refused for want of a reader slot, by a
    /// request whose `Connection` lists `close`, and at a third refused
    /// credential: the connection is closed once that reply is written.
    pub(crate) close_after_reply: bool,
}

impl ServerSessionState {
    pub(crate) fn new() -> Self {
        Self {
            auth_nonce: generate_nonce(),
            auth_nc_hwm: 0,
            auth_failures: 0,
            request_authenticated: false,
            stale_challenged: false,
            peer_cancel: tokio_util::sync::CancellationToken::new(),
            role_ended: tokio_util::sync::CancellationToken::new(),
            retired_fanouts: Vec::new(),
            writer: None,
            peer_addr: std::net::SocketAddr::from(([0, 0, 0, 0], 0)),
            local_addr: None,
            role: Role::Idle,
            role_changed: false,
            reader_slot: None,
            close_after_reply: false,
        }
    }

    /// The RTSP session id: a reader's from SETUP, a publisher's from its
    /// first SETUP. `None` while `Idle` and for an announced publisher that
    /// has not set a track up.
    pub(crate) fn session_id(&self) -> Option<&str> {
        match &self.role {
            Role::Idle => None,
            Role::Reader(r) => Some(&r.session_id),
            Role::Publisher(p) => p.session_id.as_deref(),
        }
    }

    /// The mount path the session was set up against (same rule as
    /// [`Self::session_id`]).
    pub(crate) fn mount_path(&self) -> Option<&str> {
        match &self.role {
            Role::Idle => None,
            Role::Reader(r) => Some(&r.mount_path),
            Role::Publisher(p) => p.mount_path.as_deref(),
        }
    }

    /// What the registry mirrors: `None` while [`Self::session_id`] or
    /// [`Self::mount_path`] is.
    pub(crate) fn set_up(&self) -> Option<SetUp> {
        let mount = match &self.role {
            Role::Idle => return None,
            Role::Reader(r) => r.mount.clone(),
            Role::Publisher(p) => MountIdentity::Publish(Arc::downgrade(&p.mount)),
        };
        Some(SetUp {
            session_id: self.session_id()?.to_owned(),
            mount_path: self.mount_path()?.to_owned(),
            mount,
        })
    }

    pub(crate) fn publisher(&self) -> Option<&PublishSession> {
        match &self.role {
            Role::Publisher(p) => Some(p),
            _ => None,
        }
    }

    pub(crate) fn publisher_mut(&mut self) -> Option<&mut PublishSession> {
        match &mut self.role {
            Role::Publisher(p) => Some(p),
            _ => None,
        }
    }

    /// A UDP reader's RTCP socket and the SSRC its session sends as: where
    /// the session loop reads the reader's reports, and the source they must
    /// report on to be liveness. `None` for every other role: a
    /// TCP-interleaved reader's reports arrive on its connection, a multicast
    /// reader's go to the group and are never read.
    pub(crate) fn reader_rtcp(&self) -> Option<(Arc<tokio::net::UdpSocket>, u32)> {
        match &self.role {
            Role::Reader(ReaderSession {
                transport: ReaderTransport::Udp { sockets, .. },
                rtp,
                ..
            }) => Some((sockets.1.clone(), rtp.ssrc)),
            _ => None,
        }
    }

    /// Whether a fanout task is running for this reader.
    #[cfg(test)]
    pub(crate) fn is_playing(&self) -> bool {
        matches!(
            &self.role,
            Role::Reader(ReaderSession {
                playback: Playback::Playing { .. },
                ..
            })
        )
    }

    /// Enter a role from `Idle` or a reader's SETUP.
    pub(crate) fn set_role(&mut self, role: Role) {
        self.role = role;
        self.role_changed = true;
    }

    /// A publisher's first track SETUP gives the session its id and mount.
    pub(crate) fn publisher_set_up(&mut self, session_id: String, mount_path: String) {
        if let Role::Publisher(p) = &mut self.role {
            p.session_id = Some(session_id);
            p.mount_path = Some(mount_path);
            self.role_changed = true;
        }
    }

    /// Leave the current role for `Idle`: retire the reader's fanout, which
    /// drops a TCP-interleaved frame it has not begun to write, end a
    /// publisher (once), and drop the transport state with it.
    pub(crate) fn end_role(&mut self) {
        self.retire_fanout();
        std::mem::take(&mut self.role_ended).cancel();
        self.reader_slot = None;
        if let Role::Publisher(mut p) = std::mem::replace(&mut self.role, Role::Idle) {
            // Frees the mount's publisher slot (bumping its generation) so a
            // fresh ANNOUNCE can claim it right away; the `Drop` that follows
            // finds it ended.
            p.end();
        }
        self.role_changed = true;
    }

    /// Unit tests: make the reader `Playing` a stand-in fanout task (an
    /// `Idle` session becomes a bare multicast reader first).
    #[cfg(test)]
    pub(crate) fn install_test_fanout(&mut self, fanout: tokio::task::JoinHandle<()>) {
        if matches!(self.role, Role::Idle) {
            self.role = Role::Reader(ReaderSession {
                session_id: String::new(),
                mount_path: String::new(),
                mount: MountIdentity::none(),
                setup_uri: String::new(),
                transport: ReaderTransport::Multicast,
                playback: Playback::Ready,
                rtp: ReaderRtp::new(),
            });
        }
        if let Role::Reader(r) = &mut self.role {
            r.playback = Playback::Playing {
                fanout,
                drop_counter: Arc::new(PeerDropCounter::default()),
            };
        }
    }

    /// True once after a change of role or of the ids the registry mirrors.
    pub(crate) fn take_role_change(&mut self) -> bool {
        std::mem::take(&mut self.role_changed)
    }

    /// Retire the current fanout: cancel its token so it exits at its next
    /// frame boundary and keep its handle in `retired_fanouts` for `Drop`
    /// to abort if it is still running when the session ends. Never
    /// `abort()`s here — an interleaved fanout may be parked inside a
    /// multi-poll `write_all` under the shared session-writer mutex, and
    /// aborting it there releases the lock with a partial `$` frame on the
    /// wire, which the next RTSP response then completes with RTSP text
    /// (framing desync). A reader that was playing becomes `Paused`.
    /// Callers that allow a later PLAY use [`Self::retire_fanout_and_rearm`].
    pub(crate) fn retire_fanout(&mut self) {
        self.peer_cancel.cancel();
        if let Role::Reader(r) = &mut self.role
            && let Playback::Playing { fanout, .. } =
                std::mem::replace(&mut r.playback, Playback::Paused)
        {
            self.retired_fanouts.retain(|h| !h.is_finished());
            self.retired_fanouts.push(fanout);
        }
    }

    /// [`Self::retire_fanout`], then a fresh `peer_cancel`, so a later PLAY's
    /// fanout does not start cancelled (the retired fanout holds the old
    /// token and still exits). PAUSE.
    pub(crate) fn retire_fanout_and_rearm(&mut self) {
        self.retire_fanout();
        self.peer_cancel = tokio_util::sync::CancellationToken::new();
    }

    /// [`Self::end_role`] for a connection that stays open and may set up a
    /// new role: a fresh `peer_cancel`, as [`Self::retire_fanout_and_rearm`].
    pub(crate) fn end_role_keeping_the_connection(&mut self) {
        self.end_role();
        self.peer_cancel = tokio_util::sync::CancellationToken::new();
    }
}

impl Drop for ServerSessionState {
    /// Every exit of `serve_requests` — clean EOF, read error, idle reap,
    /// graceful or per-session cancel — drops the session; without this the
    /// fanout task would keep streaming RTP to the departed peer and hold its
    /// UDP port pair until the server was dropped.
    /// TEARDOWN and PAUSE still cancel explicitly; this is the safety net.
    fn drop(&mut self) {
        self.peer_cancel.cancel();
        if let Role::Reader(ReaderSession {
            playback: Playback::Playing { fanout, .. },
            ..
        }) = &self.role
        {
            fanout.abort();
        }
        // Fanouts retired by PAUSE or TEARDOWN exit at their
        // next frame boundary — which a peer that never reads defers
        // indefinitely. This terminal path (FIN follows) is their backstop;
        // a frame cut here is acceptable exactly as for the current one.
        for handle in self.retired_fanouts.drain(..) {
            handle.abort();
        }
    }
}

/// Serve one plain-TCP connection until disconnect or cancel.
///
/// `slot` is the [`SessionSlot`] guard for the `active_sessions` slot the
/// accept loop reserved before spawning this task; it is dropped when this
/// future ends, releasing the slot on every exit path.
pub(crate) async fn handle_tcp_connection(
    state: Arc<ServerState>,
    tcp: TcpStream,
    peer: SocketAddr,
    slot: SessionSlot,
) -> Result<(), RtspServerError> {
    let (guard, tcp) = EndGuard::new(
        tcp,
        peer,
        state.builder.write_timeout,
        state.ended.clone(),
        state.resets.clone(),
    );
    let connection = std::pin::pin!(serve_connection(
        state,
        tcp.clone(),
        session_writer(tcp.clone()),
        peer,
        Some(tcp),
        slot,
        "session opened",
    ));
    guard.watch(connection).await.unwrap_or(Ok(()))
}

/// Serve one connection whose TLS handshake completed. The accept loop
/// reserved the slot before the handshake and moved it here, so a failed
/// handshake released it without reaching this function; it also holds the
/// socket's [`EndGuard`], which covers the handshake too.
#[cfg(feature = "rtsp-server-tls")]
pub(crate) async fn handle_tls_connection(
    state: Arc<ServerState>,
    tls: tokio_rustls::server::TlsStream<SharedTcp>,
    peer: SocketAddr,
    slot: SessionSlot,
) -> Result<(), RtspServerError> {
    let tcp = tls.get_ref().0.clone();
    let (read_half, write_half) = tokio::io::split(tls);
    serve_connection(
        state,
        read_half,
        session_writer(write_half),
        peer,
        Some(tcp),
        slot,
        "TLS session opened",
    )
    .await
}

/// Takes a session out of the server's registry, also when its task is
/// aborted or panics: the entry holds the session's writer, so its socket
/// could not close, or be reset, while it is listed.
struct Registered<'a> {
    state: &'a Arc<ServerState>,
    entry: &'a Arc<crate::rtsp::server::ActiveSession>,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        crate::rtsp::server::unregister_session(self.state, self.entry);
    }
}

/// `tcp` is the socket under `read_half` and `writer`; `None` for unit-test
/// sessions over an in-memory pipe.
async fn serve_connection<R: AsyncRead + Unpin + Send>(
    state: Arc<ServerState>,
    mut read_half: R,
    writer: SessionWriter,
    peer: SocketAddr,
    tcp: Option<SharedTcp>,
    _slot: SessionSlot,
    opened: &'static str,
) -> Result<(), RtspServerError> {
    tracing::info!(target: "tst_rtp::server", peer = %peer, "{opened}");
    // The registry entry holds the same writer so `RtspServer::stop` can
    // send the Notice 5402 ANNOUNCE and shut the write side down.
    let entry = crate::rtsp::server::register_session(&state, peer, writer.clone());
    let registered = Registered {
        state: &state,
        entry: &entry,
    };
    let mut session = ServerSessionState::new();
    // PLAY clones it into `PeerTransport::Interleaved` (plain TCP and TLS).
    session.writer = Some(writer.clone());
    // `handle_play`'s UDP branch sends RTP to the client's real address.
    session.peer_addr = peer;
    // DESCRIBE names the address this client connected to.
    session.local_addr = tcp.as_ref().and_then(|t| t.local_addr().ok());
    let res = serve_requests(
        state.clone(),
        peer,
        entry.clone(),
        session,
        &mut read_half,
        writer,
        tcp,
    )
    .await;
    drop(registered);
    if let Ok(Some(bound)) = res {
        linger(&mut read_half, bound, &state.hard_cancel).await;
    }
    res.map(|_| ())
}

/// The most one read takes: enough for a request, and a stranger costs no more.
const READ_SIZE: usize = 4096;

/// The same while a publisher's media fills the connection: measured, faster.
const MEDIA_READ_SIZE: usize = 64 * 1024;

/// The RTSP request/response loop, generic over the read half so the plain
/// `rtsp://` (TCP) and `rtsps://` (TLS) sessions share one implementation.
///
/// Reads requests, dispatches each to its handler, writes the response,
/// and enforces the auth-failure + TEARDOWN close semantics. The connection
/// handler owns the writer; plain TCP and TLS sessions get the same one.
///
/// Returns how long to [`linger`] once the session has ended, when the
/// connection ends after a last message and its FIN: a reply that closes
/// (an accepted TEARDOWN, `Connection: close`, a `413`, a `453` at the
/// reader cap, the third refused credential), or the session's own cancel,
/// which `stop()` and `remove_mount` fire after the Notice (a connection
/// with no SETUP yet gets no Notice). Any other end (the peer's own end, a
/// failed write or shutdown, a shutdown that does not finish within its
/// bound, an idle reap, a peer that has stalled, a hard cancel) ends the
/// connection's task at once; `EndGuard` resets a stalled peer's connection
/// and one that holds too much send memory, and follows what any other peer
/// has not acknowledged.
async fn serve_requests<R>(
    state: Arc<ServerState>,
    peer: SocketAddr,
    session_entry: Arc<crate::rtsp::server::ActiveSession>,
    mut session: ServerSessionState,
    read_half: &mut R,
    write_half: SessionWriter,
    tcp: Option<SharedTcp>,
) -> Result<Option<std::time::Duration>, RtspServerError>
where
    R: AsyncRead + Unpin,
{
    // Bounded read buffer — RTSP requests are typically << 4 KiB.
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut read_size = READ_SIZE;
    // What is known of the incomplete request at the head of `buf`, so that
    // a header or a body that arrives a byte at a time is searched once, not
    // once per read. Kept from one read to the next only while that request
    // is incomplete: whatever leaves the front of `buf` leaves no scan
    // behind, and the bytes behind it are framed from their own start.
    let mut front: Option<crate::rtsp::message::RtspFrameScanner> = None;
    // When the request (or `$` frame) now at the head of `buf` started
    // arriving. `None` while `buf` is empty. The read-idle bound below is
    // per READ; without this a peer trickling one byte per 29 s holds its
    // session slot (and, after ANNOUNCE, a mount's publisher slot) until
    // the 64 KiB header cap — about 22 days — and `max_sessions` such
    // connections refuse every new peer before any of them authenticates.
    // A message must frame within the same bound a silent peer gets.
    let mut msg_started: Option<tokio::time::Instant> = None;
    // Until SETUP gives the connection a session it holds a session slot on
    // nothing but its own say-so, whatever credential it presented (a
    // credential for one path is no reason to hold a connection with no
    // role). This absolute deadline bounds that however many OPTIONS,
    // GET_PARAMETERs or interleaved frames it sends, however slowly it reads
    // the replies: `expired_deadline` is checked before every read and every
    // request, and reply writes are cut to what is left of it. A session
    // clears it; a session that ends while the connection stays arms it
    // again from that moment.
    let mut admission_deadline = Some(tokio::time::Instant::now() + READ_IDLE_TIMEOUT);
    // Base of the per-read idle wait while no message is in progress. Every
    // read moves it, except a read that an `Idle` connection spent only on
    // interleaved frames: those belong to no session and are dropped, so
    // they are not activity. An `Idle` connection is always under the
    // admission deadline too, which starts no later than this base and is
    // as long as the wait, so the deadline closes it first and this rule
    // cannot be seen from outside; it keeps the per-read wait right on its
    // own.
    let mut quiet_since = tokio::time::Instant::now();
    // A UDP reader's RTCP is liveness (RFC 7826 section 10.5): a datagram
    // on its session's RTCP socket moves `quiet_since` when it comes from
    // the control connection's IP (the port is not compared: RFC 3550
    // section 6.4 lets it differ, NAT rewrites it), walks whole as an RTCP
    // compound that opens with a sender or receiver report, and one of its
    // reports names the session's SSRC in a report block, the test RFC 7826
    // section 10.5 gives: the client "is reporting on the server's RTP
    // sender sources". That moves nothing else: no deadline of the admission
    // or of a message in progress, no strike, no statistic, no log line.
    // Anything else is ignored, and so is a receive error (Windows reports
    // an oversized datagram and an ICMP port unreachable as one), which never
    // ends the session. So a report without blocks keeps nothing: ffmpeg
    // sends one right after SETUP, every receiver that has received nothing
    // sends one (RFC 3550 section 6.4.2), a paused reader's lose their
    // block; such a reader, and a multicast reader, whose reports go to the
    // group, keep their sessions with RTSP requests. Read one datagram a
    // wake of the loop below; its buffer is allocated for a UDP reader only.
    let mut rtcp_buf: Vec<u8> = Vec::new();
    let mut rtcp_error_at: Option<tokio::time::Instant> = None;

    'serve: loop {
        // Cancellation guard — hard cancel exits the loop immediately,
        // graceful cancel observed via the tokio::select! below.
        if state.hard_cancel.is_cancelled() {
            break;
        }
        if let Some(expired) = expired_deadline(admission_deadline, &state, &session) {
            warn_expired(peer, &expired);
            break;
        }

        // Read more bytes, at most `read_size`. tokio::select! with the
        // cancel_token gives prompt graceful-shutdown response.
        //
        // The idle-read timeout arm closes a slow-loris window: a client
        // that advertises a large Content-Length but then sends bytes very
        // slowly would cause the buffer cap (below) to trigger eventually,
        // but could hold the connection open for a long time before it does.
        // The per-read bound closes that window: `READ_IDLE_TIMEOUT` before
        // SETUP, `post_setup_idle_bound` (the advertised session timeout
        // plus grace) once a session exists — so a conformant client's
        // keepalives at `timeout / 2` are never raced. Without a session,
        // the admission deadline caps the whole connection at
        // `READ_IDLE_TIMEOUT` from the start of this loop (or from the end of
        // its last session).
        let idle_bound = if session.session_id().is_some() {
            post_setup_idle_bound(state.builder.session_timeout)
        } else {
            READ_IDLE_TIMEOUT
        };
        // A message in progress shortens the wait to what is left of its own
        // deadline; a peer with nothing in progress gets what is left of the
        // bound since its last activity.
        // An opt-in publish idle timeout shortens the wait while a
        // recording publisher exists; the timeout arm decides whether the
        // publisher really was idle.
        // The wait is what is left of the window, so control-channel traffic
        // that is not media (keepalives) cannot postpone it.
        let publish_idle = state.builder.publish_idle_timeout;
        let publish_left = publish_idle.and_then(|t| {
            session
                .publisher()
                .and_then(|p| p.idle_for())
                .map(|d| t.saturating_sub(d))
        });
        // The two deadlines are independent: a partial request must not
        // suspend the publish idle timeout, and media must not extend a
        // request's framing deadline.
        let framing_left = match msg_started {
            Some(t0) => idle_bound.saturating_sub(t0.elapsed()),
            None => idle_bound.saturating_sub(quiet_since.elapsed()),
        };
        let mut read_bound = publish_left.map_or(framing_left, |left| framing_left.min(left));
        if let Some(d) = admission_deadline {
            read_bound = read_bound.min(d.saturating_duration_since(tokio::time::Instant::now()));
        }
        if buf.capacity() < read_size {
            // What waits in `buf` takes its share of the room: the buffer
            // would double for a whole read behind it.
            buf.reserve_exact(read_size - buf.len());
        }
        // Every read is offered at least a small read's room; a frame that
        // leaves less of a media read's room doubles the buffer here.
        buf.reserve(READ_SIZE);
        let mut room = (&mut buf).limit(read_size);
        // Taken from the role on every pass: a TEARDOWN, a refused PLAY or a
        // new SETUP changes it between passes.
        let reader_rtcp = session.reader_rtcp();
        if reader_rtcp.is_some() && rtcp_buf.is_empty() {
            rtcp_buf.resize(READER_RTCP_BUF, 0);
        }
        let rtcp_resume = rtcp_error_at.map(|t| t + READER_RTCP_ERROR_PAUSE);
        // Once the request's deadline or the quiet bound has passed, the
        // pass takes nothing more and ends in the timer arm's decision,
        // which alone ends a session on either. A zero-length sleep is not
        // ready at its first poll, so a peer that kept a datagram or a byte
        // waiting at every pass, neither of which moves the deadline that
        // passed, would keep that arm from being taken. The admission
        // deadline and the publish idle window are read from their clocks
        // at the top of every pass and do not need this.
        let wait_over = framing_left.is_zero();
        tokio::select! {
            r = read_half.read_buf(&mut room), if !wait_over => match r {
                Ok(0) => {
                    // Clean EOF — client disconnected.
                    break;
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(target: "tst_rtp::server", peer = %peer, error = %e, "read failed");
                    break;
                }
            },
            // One datagram, then the loop goes round: every deadline above is
            // recomputed from its own instant, and the select is not biased,
            // so a request ready at the same time is taken first four times
            // in five.
            r = async {
                if let Some(t) = rtcp_resume {
                    tokio::time::sleep_until(t).await;
                }
                match &reader_rtcp {
                    Some((socket, _)) => socket.recv_from(&mut rtcp_buf).await,
                    None => std::future::pending().await,
                }
            }, if reader_rtcp.is_some() && !wait_over => {
                match r {
                    Ok((len, from)) => {
                        rtcp_error_at = None;
                        let live = len < rtcp_buf.len()
                            && publish::udp_ingest::same_ip(from, peer.ip())
                            && reader_rtcp.as_ref().is_some_and(|(_, ssrc)| {
                                crate::rtcp::reports_on(&rtcp_buf[..len], *ssrc)
                            });
                        if live {
                            quiet_since = tokio::time::Instant::now();
                        }
                    }
                    Err(_) => rtcp_error_at = Some(tokio::time::Instant::now()),
                }
                continue 'serve;
            },
            _ = async {
                if !wait_over {
                    tokio::time::sleep(read_bound).await;
                }
            } => {
                // A publisher's media is liveness too: a TCP-interleaved
                // publisher already re-arms this sleep by landing bytes on
                // the read above (next iteration starts a fresh timer), but
                // a UDP-transport publisher sends its RTP on a
                // different socket this read loop never touches — without
                // this check such a publisher would be reaped on schedule
                // despite media flowing.
                if let Some(expired) = expired_deadline(admission_deadline, &state, &session) {
                    warn_expired(peer, &expired);
                    break;
                }
                if let Some(t0) = msg_started {
                    if t0.elapsed() >= idle_bound {
                        tracing::warn!(
                            target: "tst_rtp::server",
                            peer = %peer,
                            buffered = buf.len(),
                            timeout_secs = idle_bound.as_secs(),
                            "request not completed within the idle bound; closing session"
                        );
                        break;
                    }
                    // Woken by the publish deadline with media still
                    // flowing: the request has time left.
                    continue 'serve;
                }
                // A UDP publisher's RTCP reports are its liveness too, as
                // a TCP-interleaved publisher's RTCP frames are reads. The
                // bound runs from when it was last heard, not from this
                // wake (else a packet anywhere inside the bound would buy a
                // whole new one). This arm runs once the bound from the
                // last read has passed, or earlier on a publish-idle wake
                // that finds the publisher's media live. Either way what was
                // heard came after the last read: inside the bound, or (the
                // publish deadline is taken afresh on every pass, after
                // every read) a packet newer than that deadline. So the
                // `max` only absorbs the media stamps' millisecond rounding.
                if let Some(ago) = session.publisher().and_then(|p| p.heard_within(idle_bound)) {
                    let now = tokio::time::Instant::now();
                    quiet_since = quiet_since.max(now.checked_sub(ago).unwrap_or(now));
                    continue 'serve;
                }
                tracing::warn!(
                    target: "tst_rtp::server",
                    peer = %peer,
                    timeout_secs = idle_bound.as_secs(),
                    "idle read timeout; closing session"
                );
                break;
            },
            _ = state.cancel_token.cancelled() => {
                tracing::info!(target: "tst_rtp::server", peer = %peer, "server cancel token observed (stop or hard cancel)");
                break;
            }
            _ = session_entry.cancel.cancelled() => {
                tracing::info!(target: "tst_rtp::server", peer = %peer, "per-session cancel observed");
                break;
            }
            // A fanout's write found the peer stalled; what the peer still
            // sends does not keep the session.
            _ = async {
                match &tcp {
                    Some(tcp) => tcp.given_up().await,
                    None => std::future::pending().await,
                }
            } => break,
        }
        if msg_started.is_none() {
            msg_started = Some(tokio::time::Instant::now());
        }
        let len_after_read = buf.len();

        // Process the buffer head until neither an interleaved frame nor
        // a complete RTSP request can be taken from it. One loop, because
        // the two interleave freely on a publisher's connection (RFC 2326
        // §10.12): `[REQ][$frame][REQ]` can land in one read, and the
        // frame between the requests must be drained before the second
        // request is framed.
        //
        // - Interleaved frames, every session: a `$`-headed buffer is an
        //   interleaved frame. On a publisher session (ANNOUNCE done) a
        //   complete one is routed to its track (unknown channels are
        //   counted and dropped, never fatal); on a reader session it is
        //   dropped (RTCP receiver reports). Either way the loop goes round
        //   again, and a partial one waits for the next read. The RTSP
        //   framing below — and its 64 KiB unterminated-header cap — never
        //   sees a `$`-headed buffer, so binary payload (which may well
        //   contain `\r\n\r\n`) is never parsed as a request.
        //
        // - RTSP direction: body-aware cap, coherent with the client
        //   engine (both share
        //   `RtspFrameScanner` + the same MAX_RTSP_MESSAGE_BYTES /
        //   MAX_RTSP_BODY_BYTES constants). A blanket "buf.len() > 64 KiB
        //   → 413" cap would wrongly reject a valid request whose body
        //   legitimately runs up to MAX_RTSP_BODY_BYTES (1 MiB). Instead:
        //
        //   Headers: 413 once they exceed MAX_RTSP_MESSAGE_BYTES (64 KiB),
        //     before or after the terminator arrives — the header DoS bound.
        //   After the terminator (CRLFCRLF seen): parse the declared
        //     Content-Length up front. An over-cap (> 1 MiB) / malformed /
        //     duplicate value is a 413 NOW (don't read toward EOF). A
        //     legitimate body up to 1 MiB is awaited in full; the exact
        //     header + 4 + content_length ceiling bounds a peer dribbling
        //     past its declared body.
        //
        //   The cap is checked on every pass, so an oversized pipelined
        //   request whose entirety already arrived behind a good one gets
        //   its 413 immediately rather than waiting on another socket read
        //   (or the idle timeout) that may never come. A complete frame
        //   that does not parse is answered — 501 for a method we don't
        //   implement, 400 otherwise — and DRAINED, so a `SET_PARAMETER`
        //   never wedges every request queued behind it until the idle
        //   timeout. `NeedMore` loops back to read more (bounded: header
        //   ≤ 64 KiB, body ≤ 1 MiB).
        let mut rtsp_consumed = false;
        loop {
            let drained = match session.publisher() {
                Some(publish) => {
                    let mut route = |ch: u8, payload: &[u8]| match publish.track_for_channel(ch) {
                        Some((track, false)) => {
                            publish
                                .adapter
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .on_rtp(track, payload);
                            // Liveness only for a packet the track would
                            // accept, as on the UDP path.
                            let expected_pt = publish.tracks[track].announced.payload_type;
                            if RtpHeader::decode(payload)
                                .is_ok_and(|p| p.header.payload_type == expected_pt)
                            {
                                publish
                                    .last_media_ms
                                    .rtp
                                    .store(PublishSession::now_ms(), Ordering::Relaxed);
                            }
                        }
                        Some((track, true)) => publish
                            .adapter
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .on_rtcp(track, payload),
                        None => publish.mount.tick(|s| s.malformed_packets += 1),
                    };
                    super::publish::drain_interleaved_head(&mut buf, &mut route)
                }
                None => {
                    // A reader's interleaved frames (RTCP receiver reports on
                    // its RTCP channel, RFC 7826 section 14, which live555, VLC
                    // and GStreamer send over TCP) are consumed and dropped:
                    // nothing ingests them yet. Left at the head they were
                    // framed as a non-UTF-8 request and earned a 413 at the
                    // reader's next keepalive.
                    let mut drop_frame = |_ch: u8, _payload: &[u8]| {};
                    super::publish::drain_interleaved_head(&mut buf, &mut drop_frame)
                }
            };
            if !drained {
                break; // partial frame: read more
            }
            // Before each request, after any interleaved media at the head
            // was routed: a pipelined batch must not carry the connection
            // past a deadline that ran out while it was being answered.
            if let Some(expired) = expired_deadline(admission_deadline, &state, &session) {
                warn_expired(peer, &expired);
                break 'serve;
            }

            // One framing decision per pass, for the cap check and for the
            // request's length alike.
            let mut scan = front.take().unwrap_or_default();
            let decision = scan.decide(&buf);
            match reject_if_over_cap(
                decision,
                buf.len(),
                peer,
                &write_half,
                reply_bound(idle_bound, admission_deadline),
                publish_window(&state, &session),
                &state.cancel_token,
                &session_entry.cancel,
            )
            .await
            {
                CapCheck::WithinCaps => {}
                CapCheck::Answered => return Ok(Some(LINGER_BOUND)),
                CapCheck::Failed => return Ok(None),
                CapCheck::Stalled => break 'serve,
            }
            let RtspFraming::Complete { total_len } = decision else {
                front = Some(scan);
                break; // NeedMore (empty buffer included): read more
            };
            let (req, consumed) = match RtspRequest::parse(&buf[..total_len]) {
                Ok(t) => t,
                Err(e) => {
                    let reply =
                        crate::rtsp::message::classify_unparseable_request(&buf[..total_len]);
                    tracing::warn!(
                        target: "tst_rtp::server",
                        peer = %peer,
                        error = ?e,
                        status = reply.status,
                        "unparseable RTSP request; answering and draining it"
                    );
                    buf.drain(..total_len);
                    rtsp_consumed = true;
                    let mut response = unparseable_reply(&reply);
                    if let Some(headers) = &reply.headers {
                        honour_timestamp_and_connection(headers, &mut response, &mut session);
                    }
                    match write_bounded(
                        &write_half,
                        &response.encode(),
                        reply_bound(idle_bound, admission_deadline),
                        publish_window(&state, &session),
                        &state.cancel_token,
                        &session_entry.cancel,
                        false,
                    )
                    .await
                    {
                        Some(Ok(())) => {}
                        Some(Err(e)) => {
                            log_write_failed(peer, &e);
                            return Ok(None);
                        }
                        None => {
                            match expired_deadline(admission_deadline, &state, &session) {
                                Some(expired) => warn_expired(peer, &expired),
                                None => tracing::warn!(
                                    target: "tst_rtp::server",
                                    peer = %peer,
                                    timeout_secs = idle_bound.as_secs(),
                                    publish_idle_timeout_ms = state.builder.publish_idle_timeout.map(|d| d.as_millis() as u64),
                                    "reply write parked past the idle bound or the publish idle timeout, or cancelled; closing session"
                                ),
                            }
                            break 'serve;
                        }
                    }
                    if session.close_after_reply {
                        // The clean close of a parsed request's reply (below).
                        match write_bounded(
                            &write_half,
                            &[],
                            reply_bound(idle_bound, admission_deadline),
                            publish_window(&state, &session),
                            &state.cancel_token,
                            &session_entry.cancel,
                            true,
                        )
                        .await
                        {
                            Some(Ok(())) => return Ok(Some(LINGER_BOUND)),
                            Some(Err(_)) => return Ok(None),
                            None => break 'serve,
                        }
                    }
                    continue;
                }
            };
            debug_assert_eq!(
                consumed, total_len,
                "parser and framer disagree on the frame length"
            );
            buf.drain(..consumed);
            rtsp_consumed = true;
            session.request_authenticated = false;
            session.stale_challenged = false;
            let response = dispatch(&req, &state, &mut session);
            if session.session_id().is_some() {
                admission_deadline = None;
            } else if admission_deadline.is_none() {
                // The session ended and the connection stays: it holds a
                // slot on nothing again.
                admission_deadline = Some(tokio::time::Instant::now() + READ_IDLE_TIMEOUT);
            }
            // Mirror what the session is set up on onto the `ActiveSession`
            // registry entry when a transition changed it (SETUP on its 200
            // path, TEARDOWN, a refusal that ends the role). The registry's
            // copy is what `RtspServer::stop` and `remove_mount` read to
            // build the Notice 5402 ANNOUNCE, and what `remove_mount` ends a
            // connection by: written at once and before the reply, so a
            // connection that has left a mount is not ended with it.
            if session.take_role_change() {
                *session_entry.set_up() = session.set_up();
            }
            if response.status == 200
                && let Some(side) = media_side(req.method, &session.role)
            {
                let size = match side {
                    Side::Receive => {
                        read_size = MEDIA_READ_SIZE;
                        state.builder.publisher_recv_buffer
                    }
                    Side::Send => state.builder.reader_send_buffer,
                };
                if let Some(tcp) = &tcp {
                    tcp.open(side, size, &state.size_logs);
                }
            }
            let bytes = response.encode();
            // Every reply (this one, the unparseable-request reply, the 413
            // and the close after a reply) goes through `write_bounded`, the one
            // bounded writer: it serializes against the fanout task on the
            // writer lock under the same idle bound and cancels as the
            // read. A fanout this very request retired (PAUSE or
            // TEARDOWN) may be parked mid-frame on a peer that never
            // reads, holding the lock; unbounded, the session (its slot,
            // its registry entry, the retired fanout's subscription) would
            // live as long as the peer kept the TCP open. On the bound we
            // leave the loop: the exit path drops the session, whose Drop
            // aborts the retired fanout and frees the lock, then shuts the
            // write half so the peer sees FIN once it drains. A write cut
            // by the bound mid-`write_all` leaves a partial RTSP response
            // on the wire before that FIN — fine on a terminal path, the
            // same class as the frame the Drop's abort may cut.
            let written = write_bounded(
                &write_half,
                &bytes,
                reply_bound(idle_bound, admission_deadline),
                publish_window(&state, &session),
                &state.cancel_token,
                &session_entry.cancel,
                false,
            )
            .await;
            match written {
                Some(Ok(())) => {}
                Some(Err(e)) => {
                    log_write_failed(peer, &e);
                    return Ok(None);
                }
                None => {
                    match expired_deadline(admission_deadline, &state, &session) {
                        Some(expired) => warn_expired(peer, &expired),
                        None => tracing::warn!(
                            target: "tst_rtp::server",
                            peer = %peer,
                            timeout_secs = idle_bound.as_secs(),
                            publish_idle_timeout_ms = state.builder.publish_idle_timeout.map(|d| d.as_millis() as u64),
                            "response write parked past the idle bound or the publish idle timeout, or cancelled; closing session"
                        ),
                    }
                    break 'serve;
                }
            }
            // After the reply, which would otherwise wait until a full send
            // side has drained to the smaller size.
            if matches!(session.role, Role::Idle) {
                read_size = READ_SIZE;
                if let Some(tcp) = &tcp {
                    tcp.start_sizes();
                }
            }
            // The 401 that says "answer again under the new nonce" refuses no
            // credential: it neither raises the count nor resets it. Before
            // a session the admission deadline still closes a peer that
            // sends nothing else.
            if response.status == 401 && !session.stale_challenged {
                session.auth_failures = session.auth_failures.saturating_add(1);
                if session.auth_failures >= 3 {
                    tracing::warn!(
                        target: "tst_rtp::server",
                        peer = %peer,
                        "3 auth failures; closing session"
                    );
                    session.close_after_reply = true;
                }
            } else if (200..=299).contains(&response.status) {
                // Only reset the failure counter on a successful (2xx) response
                // that passed a credential check (`request_authenticated`):
                // an `Open` mount's 2xx proves nothing about the peer. OPTIONS
                // and GET_PARAMETER are never auth-gated (they always return 200), so resetting on
                // them would let an attacker alternate OPTIONS with bad-auth
                // requests to bypass the 3-strike limit indefinitely.
                // 3xx is excluded: no handler emits a redirect on a gated method,
                // and a redirect is not an auth success.
                if handlers::gated_method(req.method).is_some() && session.request_authenticated {
                    session.auth_failures = 0;
                }
            }
            if session.close_after_reply
                || (req.method == RtspMethod::Teardown && response.status == 200)
            {
                // The connection ends after this reply: an accepted TEARDOWN,
                // `Connection: close`, a reader refused at the cap, a third
                // refused credential. One clean close for all: `shutdown`
                // lives on the write half (over TLS it sends close_notify
                // first); the bounded writer serializes it against any
                // in-flight fanout write (the fanout exits on session
                // cancel; the lock is the safety net) without waiting on a
                // parked one past the bound. Once the write half is shut the
                // connection lingers (a failed flush or shutdown closes at
                // once): requests behind this one are never served.
                match write_bounded(
                    &write_half,
                    &[],
                    reply_bound(idle_bound, admission_deadline),
                    publish_window(&state, &session),
                    &state.cancel_token,
                    &session_entry.cancel,
                    true,
                )
                .await
                {
                    Some(Ok(())) => return Ok(Some(LINGER_BOUND)),
                    Some(Err(_)) => return Ok(None),
                    None => break 'serve,
                }
            }
        }
        // Re-arm the message clock for whatever the processing loop left:
        // nothing → no message in progress; a partial message that was
        // already there → keep its start; a new partial behind a request
        // that was consumed → it started now.
        msg_started = if buf.is_empty() {
            None
        } else if buf.len() < len_after_read {
            Some(tokio::time::Instant::now())
        } else {
            msg_started
        };
        if rtsp_consumed || !matches!(session.role, Role::Idle) {
            quiet_since = tokio::time::Instant::now();
        }
    }
    // Stop the fanout BEFORE shutting the write half so no RTP frame STARTS
    // after FIN (the Drop above is what cancels it; `abort` drops the task
    // at its next poll, so a frame already mid-`write_all` may still land
    // partially — acceptable ONLY here because FIN follows and nothing else
    // is written; PLAY/PAUSE/TEARDOWN never abort, see `retire_fanout`). Idle
    // / EOF / error / cancel exits all land here (TEARDOWN and the cap
    // rejections shut down on their own path).
    //
    // The shutdown is bounded like `stop()`'s write-half pass: over TLS it
    // first flushes close_notify and any pending ciphertext, which never
    // finishes against a peer that stopped reading, and the session keeps
    // its `active_sessions` slot until this future ends. Not
    // `write_bounded`: a cancel already fired on most of these exits and
    // would skip the FIN. Plain TCP's SHUT_WR does not block.
    drop(session);
    let shut = tokio::time::timeout(EXIT_SHUTDOWN_BOUND, async {
        let mut guard = write_half.lock().await;
        guard.shutdown().await
    })
    .await;
    tracing::info!(target: "tst_rtp::server", peer = %peer, "session closed");
    // Only `stop()` and `remove_mount` fire the session's own cancel, after
    // any Notice they write: the peer may still be sending, as at a closing
    // reply.
    // `stop()` waits for this linger through the listener's drain, so it is
    // held to the drain. A shutdown that failed or did not finish within its
    // bound sent no FIN: the connection's task ends at once. What the peer
    // has not acknowledged by then is `EndGuard`'s.
    let lingers = matches!(shut, Ok(Ok(()))) && session_entry.cancel.is_cancelled();
    Ok(lingers.then(|| LINGER_BOUND.min(state.builder.graceful_shutdown_drain)))
}

/// Read and discard what the peer still sends after the session's last
/// message and FIN, until the peer's end of stream, a read error, `bound`
/// or [`LINGER_DISCARD_CAP`] bytes; the caller then drops the connection,
/// which its `EndGuard` holds on to while the peer lacks bytes.
///
/// A socket closed with the peer's bytes unread, or that receives bytes
/// after its close, answers with a reset instead of an orderly end, and a
/// Windows peer that reads a reset loses what it had not read yet: the last
/// message and the end. Nothing read here is parsed, answered or counted.
/// The session is over when this runs: its roles, reader slot and fanout
/// are gone and `stop()` no longer lists it; it holds its `active_sessions`
/// slot until this returns. The server's hard cancel ends it within
/// [`HARD_CANCEL_POLL`](super::HARD_CANCEL_POLL), as it ends the rest of the
/// server, on every exit that lingers.
async fn linger<R: AsyncRead + Unpin>(
    read_half: &mut R,
    bound: std::time::Duration,
    hard_cancel: &crate::rtsp::server::cancel::RtspServerCancelHandle,
) {
    let deadline = tokio::time::Instant::now() + bound;
    let mut chunk = [0u8; 4096];
    let mut discarded = 0usize;
    // The hard cancel is an atomic store that wakes nothing, so the wait for
    // a read is cut into slices of the hard-cancel watcher's period.
    while discarded < LINGER_DISCARD_CAP && !hard_cancel.is_cancelled() {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return;
        }
        let slice_end = deadline.min(now + super::HARD_CANCEL_POLL);
        // The read first: bytes that arrived by the deadline are taken
        // rather than reset (the deadline is checked at the loop top).
        tokio::select! {
            biased;
            r = read_half.read(&mut chunk) => match r {
                Ok(0) | Err(_) => return,
                Ok(n) => discarded += n,
            },
            () = tokio::time::sleep_until(slice_end) => {}
        }
    }
}

/// What [`reject_if_over_cap`] found.
enum CapCheck {
    /// The buffer head is within caps (`NeedMore` or `Complete`).
    WithinCaps,
    /// A violation was answered with `413` and the write half shut; the
    /// caller closes the session.
    Answered,
    /// A violation, but the `413` write or the shutdown failed; the caller
    /// closes the session at once.
    Failed,
    /// A violation, but the `413` write did not finish within `bound` or a
    /// cancel won; the caller leaves the serve loop.
    Stalled,
}

/// Check the framing decision for the buffer head (`buf_len` bytes) against
/// the RTSP framing caps (64 KiB headers / 1 MiB body — see
/// [`crate::rtsp::message::rtsp_frame_decision`]) and, on
/// a violation, answer `413 Request Entity Too Large` and shut the write
/// half through [`write_bounded`] under `bound`, the publish idle
/// window and the two cancel tokens.
#[allow(clippy::too_many_arguments)]
async fn reject_if_over_cap(
    decision: RtspFraming,
    buf_len: usize,
    peer: SocketAddr,
    write_half: &SessionWriter,
    bound: std::time::Duration,
    publish: Option<(&PublishSession, std::time::Duration)>,
    server_cancel: &CancellationToken,
    session_cancel: &CancellationToken,
) -> CapCheck {
    let cap_rejection = match decision {
        RtspFraming::HeadersTooLong => Some("headers exceed maximum"),
        RtspFraming::NonUtf8Headers { .. } => Some("non-UTF8 RTSP headers"),
        RtspFraming::BadContentLength(detail) => Some(detail),
        RtspFraming::BodyOffsetOverflow => Some("RTSP body offset overflow"),
        // NeedMore / Complete: not a cap rejection.
        RtspFraming::NeedMore | RtspFraming::Complete { .. } => None,
    };
    let Some(detail) = cap_rejection else {
        return CapCheck::WithinCaps;
    };
    tracing::warn!(
        target: "tst_rtp::server",
        peer = %peer,
        buf_len,
        detail,
        "request exceeded RTSP header/body caps; sending 413 and closing"
    );
    let response_413 = b"RTSP/1.0 413 Request Entity Too Large\r\nContent-Length: 0\r\n\r\n";
    match write_bounded(
        write_half,
        response_413,
        bound,
        publish,
        server_cancel,
        session_cancel,
        true,
    )
    .await
    {
        Some(Ok(())) => CapCheck::Answered,
        Some(Err(_)) => CapCheck::Failed,
        None => CapCheck::Stalled,
    }
}

/// The reply to an [`crate::rtsp::message::UnparseableRequestReply`]:
/// CSeq echoed when it was clean, `Server:` like every other response,
/// `Content-Length: 0` so the client's framing needs no guess.
fn unparseable_reply(
    reply: &crate::rtsp::message::UnparseableRequestReply,
) -> crate::rtsp::message::RtspResponse {
    let mut headers = std::collections::HashMap::new();
    if let Some(cseq) = &reply.cseq {
        headers.insert("cseq".to_string(), cseq.clone());
    }
    headers.insert("server".to_string(), handlers::server_header());
    headers.insert("content-length".to_string(), "0".to_string());
    crate::rtsp::message::RtspResponse {
        version: crate::url::RtspVersion::V1_0,
        status: reply.status,
        reason: reply.reason.to_string(),
        headers,
        body: bytes::Bytes::new(),
    }
}

/// Dispatch an RTSP request to the appropriate handler, after admitting
/// it: a gated method passes the mount rules here, once, before its
/// handler reads anything else of the request. Every reply honours the
/// request's `Timestamp` and `Connection` ([`honour_timestamp_and_connection`]).
pub(crate) fn dispatch(
    req: &RtspRequest,
    state: &Arc<ServerState>,
    session: &mut ServerSessionState,
) -> crate::rtsp::message::RtspResponse {
    let mut response = admit_and_handle(req, state, session);
    honour_timestamp_and_connection(&req.headers, &mut response, session);
    response
}

/// The two request headers every reply honours, whatever its status: the
/// request's `Timestamp` goes back on the reply unchanged (RFC 2326
/// §12.38), and a `Connection` that lists `close` has the connection closed
/// once the reply is written. `request_headers` are a parsed request's, or
/// those of a request answered unparsed whose head the request parser reads.
fn honour_timestamp_and_connection(
    request_headers: &std::collections::HashMap<String, String>,
    response: &mut crate::rtsp::message::RtspResponse,
    session: &mut ServerSessionState,
) {
    if let Some(timestamp) = request_headers.get("timestamp") {
        response
            .headers
            .insert("timestamp".into(), timestamp.clone());
    }
    if request_headers.get("connection").is_some_and(|v| {
        v.split(',')
            .any(|token| token.trim().eq_ignore_ascii_case("close"))
    }) {
        session.close_after_reply = true;
    }
}

/// The side of the connection that carries the media which an accepted
/// `method` starts; `None` when that is no media, or media on sockets of its
/// own.
fn media_side(method: RtspMethod, role: &Role) -> Option<Side> {
    match (method, role) {
        (RtspMethod::Record, Role::Publisher(p)) => p
            .tracks
            .iter()
            .any(|t| matches!(t.transport, Some(TrackTransport::Interleaved { .. })))
            .then_some(Side::Receive),
        (
            RtspMethod::Play,
            Role::Reader(ReaderSession {
                transport: ReaderTransport::Interleaved { .. },
                ..
            }),
        ) => Some(Side::Send),
        _ => None,
    }
}

/// Admission, then the checks every method shares, then the method's
/// handler. A `551` or a `454` is decided only for an admitted request (a
/// peer that has not authenticated is challenged first) and refuses no
/// credential: it is not counted on the rule, and it changes nothing on the
/// session.
fn admit_and_handle(
    req: &RtspRequest,
    state: &Arc<ServerState>,
    session: &mut ServerSessionState,
) -> crate::rtsp::message::RtspResponse {
    if let Some(method) = handlers::gated_method(req.method)
        && let Err(refusal) = handlers::authorize_request(req, state, session, method)
    {
        return refusal;
    }
    // The server supports no option tag: every one a `Require` names is
    // refused (RFC 2326 §12.32, RFC 7826 §18.43). `Proxy-Require` is for
    // proxies and is not read.
    if let Some(require) = req.headers.get("require") {
        let tags: Vec<&str> = require
            .split(',')
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .collect();
        if !tags.is_empty() {
            let mut refusal = handlers::error_response(req, 551, "Option not supported");
            refusal
                .headers
                .insert("unsupported".into(), tags.join(", "));
            return refusal;
        }
    }
    // A request without a `Session` header still names the connection's
    // session; one that names another is refused (RFC 2326 §12.37).
    if matches!(
        req.method,
        RtspMethod::Play
            | RtspMethod::Pause
            | RtspMethod::Record
            | RtspMethod::Teardown
            | RtspMethod::GetParameter
    ) && handlers::names_another_session(req, session)
    {
        return handlers::error_response(req, 454, "Session Not Found");
    }
    match req.method {
        RtspMethod::Options => handlers::handle_options(req, state),
        RtspMethod::Describe => handlers::handle_describe(req, state, session),
        RtspMethod::Announce => publish::handlers::handle_announce(req, state, session),
        RtspMethod::Setup => handlers::handle_setup(req, state, session),
        RtspMethod::Play => handlers::handle_play(req, state, session),
        RtspMethod::Record => publish::handlers::handle_record(req, state, session),
        RtspMethod::Pause => handlers::handle_pause(req, state, session),
        RtspMethod::Teardown => handlers::handle_teardown(req, state, session),
        RtspMethod::GetParameter => handlers::handle_get_parameter(req, state, session),
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn deadline_after_saturates_near_duration_max() {
        use std::time::Duration;
        let now = tokio::time::Instant::now();
        assert!(deadline_after(now, Duration::MAX) >= now + Duration::from_secs(86_400));
        assert_eq!(
            deadline_after(now, Duration::from_secs(60)),
            now + Duration::from_secs(60)
        );
    }

    #[test]
    fn post_setup_idle_bound_is_never_below_the_advertised_timeout() {
        use std::time::Duration;
        assert_eq!(
            post_setup_idle_bound(Duration::from_secs(60)),
            Duration::from_secs(90)
        );
        assert_eq!(
            post_setup_idle_bound(Duration::from_secs(1)),
            Duration::from_secs(3)
        );
        assert_eq!(
            post_setup_idle_bound(Duration::ZERO),
            Duration::from_secs(2)
        );
    }

    /// The RTCP socket the session loop reads is the role's: a UDP
    /// reader's with its SSRC, none for a multicast or TCP-interleaved
    /// reader, a publisher or a connection without a role, and none once
    /// the role has ended.
    #[tokio::test]
    async fn only_a_udp_reader_role_has_an_rtcp_socket_to_read() {
        use crate::rtsp::transport_negotiation::RtspTransportKind;
        let reader = |transport| {
            Role::Reader(ReaderSession {
                session_id: "s".into(),
                mount_path: "/live".into(),
                mount: MountIdentity::none(),
                setup_uri: "rtsp://h/live".into(),
                transport,
                playback: Playback::Ready,
                rtp: ReaderRtp::new(),
            })
        };
        let mut session = ServerSessionState::new();
        assert!(session.reader_rtcp().is_none(), "Idle");
        let rtp = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let rtcp = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        session.set_role(reader(ReaderTransport::Udp {
            sockets: (rtp, rtcp.clone()),
            negotiated: TransportResponse {
                kind: RtspTransportKind::Udp,
                client_port: Some((5000, 5001)),
                interleaved: None,
                mode: None,
                rtp_avp: true,
                multicast: false,
            },
        }));
        let ssrc = match &session.role {
            Role::Reader(r) => r.rtp.ssrc,
            _ => unreachable!(),
        };
        let (socket, named) = session.reader_rtcp().expect("a UDP reader");
        assert!(Arc::ptr_eq(&socket, &rtcp));
        assert_eq!(named, ssrc);
        drop(socket);
        session.end_role_keeping_the_connection();
        assert!(session.reader_rtcp().is_none(), "after the role ended");
        assert_eq!(Arc::strong_count(&rtcp), 1, "the role let the socket go");
        session.set_role(reader(ReaderTransport::Multicast));
        assert!(session.reader_rtcp().is_none(), "a multicast reader");
        session.set_role(reader(ReaderTransport::Interleaved { channels: (0, 1) }));
        assert!(session.reader_rtcp().is_none(), "a TCP-interleaved reader");
    }

    /// An aborted session task runs nothing more of its own; the registry
    /// must not keep its writer, and with it the socket.
    #[tokio::test]
    async fn an_aborted_session_leaves_the_registry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (tcp, peer) = listener.accept().await.unwrap();
        let state = crate::rtsp::server::test_state();
        state
            .active_sessions
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let slot = SessionSlot::new(state.clone());
        let task = tokio::spawn(handle_tcp_connection(state.clone(), tcp, peer, slot));
        while state.sessions.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(state.sessions.lock().unwrap().is_empty());
    }

    /// A task that is aborted or panics ends its connection like any other:
    /// a client that lacks bytes is followed, and reset at the bound.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_aborted_and_a_panicking_task_leave_no_connection_unfollowed() {
        use std::io::{ErrorKind, Read};
        use std::time::{Duration, Instant};

        use tst_test_helpers::timing::scaled;

        /// A client that reads nothing, and the server's side of it with
        /// more written than the client's kernel takes.
        async fn stalled(listener: &TcpListener) -> (std::net::TcpStream, TcpStream, SocketAddr) {
            use socket2::{Domain, Socket, Type};
            let client = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            client.set_recv_buffer_size(4096).unwrap();
            client
                .connect(&listener.local_addr().unwrap().into())
                .unwrap();
            let (tcp, peer) = listener.accept().await.unwrap();
            // Less than a connection may hold at its start size, which is set
            // later here than by the server.
            socket2::SockRef::from(&tcp)
                .set_send_buffer_size(16 * 1024)
                .unwrap();
            tcp.writable().await.unwrap();
            let mut taken = Instant::now();
            while taken.elapsed() < Duration::from_millis(50) {
                match tcp.try_write(&[0u8; 4096]) {
                    Ok(_) => taken = Instant::now(),
                    Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
                }
            }
            (client.into(), tcp, peer)
        }

        let mut b =
            crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        b.undelivered_timeout(Duration::from_secs(1));
        let state = crate::rtsp::server::test_state_with(b);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

        let (aborted, tcp, peer) = stalled(&listener).await;
        state
            .active_sessions
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let slot = SessionSlot::new(state.clone());
        let task = tokio::spawn(handle_tcp_connection(state.clone(), tcp, peer, slot));
        while state.sessions.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        let (panicked, tcp, peer) = stalled(&listener).await;
        let (ended, resets) = (state.ended.clone(), state.resets.clone());
        let task = tokio::spawn(async move {
            let (_guard, _tcp) = EndGuard::new(tcp, peer, Duration::from_secs(30), ended, resets);
            panic!("on purpose");
        });
        assert!(task.await.unwrap_err().is_panic());

        let deadline = Instant::now() + scaled(Duration::from_secs(10));
        while state.ended.resets() < 2 {
            assert!(
                Instant::now() < deadline,
                "{} of 2 reset",
                state.ended.resets()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for (how, mut client) in [("aborted", aborted), ("panicked", panicked)] {
            client
                .set_read_timeout(Some(scaled(Duration::from_secs(5))))
                .unwrap();
            let end = client.read_to_end(&mut Vec::new());
            assert_eq!(
                end.map_err(|e| e.kind()),
                Err(ErrorKind::ConnectionReset),
                "{how}"
            );
        }
    }

    /// Spin up a local TCP listener, accept one connection, run the
    /// session loop. Client sends OPTIONS, we read the 200 OK response.
    #[tokio::test]
    async fn session_responds_to_options() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (tcp, peer) = listener.accept().await.unwrap();
            // Build a minimal ServerState for the test.
            let builder =
                crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
            let state = crate::rtsp::server::test_state_with(builder);
            // Mimic the accept loop: reserve a slot, then move the guard
            // into the session task.
            state
                .active_sessions
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let slot = SessionSlot::new(state.clone());
            handle_tcp_connection(state, tcp, peer, slot).await
        });

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        client
            .write_all(b"OPTIONS rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .await
            .unwrap();
        // Read until we see a complete response.
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = client.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&buf);
        assert!(text.contains("200 OK"), "got: {}", text);
        assert!(
            text.to_lowercase().contains("public:"),
            "expected Public header in: {}",
            text
        );

        // Close client; session should exit cleanly.
        drop(client);
        let _ = server_handle.await;
    }

    #[tokio::test]
    async fn session_responds_to_teardown_and_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (tcp, peer) = listener.accept().await.unwrap();
            let builder =
                crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
            let state = crate::rtsp::server::test_state_with(builder);
            // Mimic the accept loop: reserve a slot, then move the guard
            // into the session task.
            state
                .active_sessions
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let slot = SessionSlot::new(state.clone());
            handle_tcp_connection(state, tcp, peer, slot).await
        });

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        // The TEARDOWN handler answers 200 OK after auth
        // (no auth configured here), session state cleared, TCP closed
        // by the dispatcher after observing 200 + TEARDOWN method.
        client
            .write_all(b"TEARDOWN rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .await
            .unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = client.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&buf);
        assert!(text.contains("200"), "got: {}", text);

        drop(client);
        let _ = server_handle.await;
    }

    /// Helper: build a minimal `ServerState` with Basic auth configured.
    fn make_state_with_basic_auth() -> Arc<ServerState> {
        let mut builder =
            crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        builder.auth_basic(
            "test",
            "user",
            secrecy::SecretString::from("secret".to_owned()),
        );
        crate::rtsp::server::test_state_with(builder)
    }

    /// Every method on a server with a credential, from a peer that sends
    /// none: the seven gated methods are answered 401 before their handler
    /// looks at the request (an ANNOUNCE whose body is not SDP is not a
    /// 400, a DESCRIBE of a path with no mount is not a 404, a SETUP
    /// without a Transport header is not a 400); OPTIONS and GET_PARAMETER
    /// are never gated.
    #[test]
    fn every_gated_method_is_refused_before_its_handler_runs() {
        let state = make_state_with_basic_auth();
        let cases = [
            (RtspMethod::Options, 200),
            (RtspMethod::Describe, 401),
            (RtspMethod::Announce, 401),
            (RtspMethod::Setup, 401),
            (RtspMethod::Play, 401),
            (RtspMethod::Record, 401),
            (RtspMethod::Pause, 401),
            (RtspMethod::Teardown, 401),
            (RtspMethod::GetParameter, 200),
        ];
        for (method, expected) in cases {
            let mut headers = std::collections::HashMap::new();
            headers.insert("cseq".into(), "1".into());
            let body = if method == RtspMethod::Announce {
                headers.insert("content-type".into(), "application/sdp".into());
                bytes::Bytes::from_static(b"not an SDP body")
            } else {
                bytes::Bytes::new()
            };
            let req = RtspRequest {
                method,
                uri: "rtsp://127.0.0.1:8554/no-such-mount".into(),
                version: crate::url::RtspVersion::V1_0,
                headers,
                body,
            };
            let mut session = ServerSessionState::new();
            let resp = dispatch(&req, &state, &mut session);
            assert_eq!(resp.status, expected, "{method:?}");
            assert_eq!(
                resp.headers.contains_key("www-authenticate"),
                expected == 401,
                "{method:?}"
            );
        }
    }

    /// An OPTIONS request (which never requires auth and always returns 200)
    /// must NOT reset the auth-failure counter. Without this guard an attacker
    /// can alternate OPTIONS with bad-auth DESCRIBE requests and never reach
    /// the 3-strike session-close limit.
    ///
    /// Sequence:
    ///   DESCRIBE (no auth) → 401  [failures = 1]
    ///   DESCRIBE (no auth) → 401  [failures = 2]
    ///   OPTIONS            → 200  [must NOT reset to 0; failures stays 2]
    ///   DESCRIBE (no auth) → 401  [failures = 3 → server closes session]
    ///
    /// The test verifies that the server closes the TCP connection after the
    /// third DESCRIBE (reads EOF) rather than continuing to serve.
    #[tokio::test]
    async fn auth_failures_not_reset_by_options() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (tcp, peer) = listener.accept().await.unwrap();
            let state = make_state_with_basic_auth();
            state
                .active_sessions
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let slot = SessionSlot::new(state.clone());
            handle_tcp_connection(state, tcp, peer, slot).await
        });

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();

        /// Read from `client` until we see a complete RTSP header block
        /// (terminated by `\r\n\r\n`), then return the accumulated bytes.
        async fn read_response(client: &mut tokio::net::TcpStream) -> Vec<u8> {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = client.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break; // EOF
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            buf
        }

        // DESCRIBE #1 — no Authorization header → 401 (failures = 1).
        client
            .write_all(b"DESCRIBE rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .await
            .unwrap();
        let resp1 = read_response(&mut client).await;
        assert!(
            String::from_utf8_lossy(&resp1).contains("401"),
            "expected 401, got: {}",
            String::from_utf8_lossy(&resp1)
        );

        // DESCRIBE #2 — still no auth → 401 (failures = 2).
        client
            .write_all(b"DESCRIBE rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 2\r\n\r\n")
            .await
            .unwrap();
        let resp2 = read_response(&mut client).await;
        assert!(
            String::from_utf8_lossy(&resp2).contains("401"),
            "expected 401, got: {}",
            String::from_utf8_lossy(&resp2)
        );

        // OPTIONS — always 200, never auth-gated. Must NOT reset the counter.
        client
            .write_all(b"OPTIONS rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 3\r\n\r\n")
            .await
            .unwrap();
        let resp3 = read_response(&mut client).await;
        assert!(
            String::from_utf8_lossy(&resp3).contains("200"),
            "expected 200 from OPTIONS, got: {}",
            String::from_utf8_lossy(&resp3)
        );

        // DESCRIBE #3 — failures reaches 3 → server must close the session.
        client
            .write_all(b"DESCRIBE rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 4\r\n\r\n")
            .await
            .unwrap();
        // Read until EOF. The server closes the connection after the 3rd auth
        // failure, so this read eventually returns 0 (after the 401 response).
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = client.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let text = String::from_utf8_lossy(&buf);
        // The server sends a final 401 then closes.
        assert!(
            text.contains("401"),
            "expected 401 response before EOF, got: {}",
            text
        );

        let _ = server_handle.await;
    }

    /// A successful auth on a gated method (DESCRIBE returning 200) resets the
    /// failure counter, letting a client who had temporary bad credentials
    /// recover without losing their session.
    ///
    /// Sequence:
    ///   DESCRIBE (no auth)      → 401  [failures = 1]
    ///   DESCRIBE (correct auth) → 200  [failures reset to 0]
    ///   DESCRIBE (no auth)      → 401  [failures = 1, not 2]
    ///   DESCRIBE (no auth)      → 401  [failures = 2; below the 3-strike limit]
    ///   OPTIONS                 → 200  [session still alive]
    ///
    /// No-reset trace (hypothetical buggy code): without the reset, failures
    /// would be 1→(no change on 200)→2→3 at the 4th DESCRIBE, closing the
    /// session. The 5th request would receive EOF instead of a 200 OPTIONS
    /// response, causing the distinguishing assertion to fail.
    ///
    /// A real mount is registered so the auth-passing DESCRIBE returns 200
    /// (a 2xx on an auth-gated method) rather than 404.
    #[tokio::test]
    async fn auth_failures_reset_on_successful_auth() {
        use crate::rtsp::server::mount::{MountEntry, MountKind, MountState};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (tcp, peer) = listener.accept().await.unwrap();
            let state = make_state_with_basic_auth();
            // DESCRIBE reads local_addr to build the SDP; set it before
            // handle_tcp_connection runs.
            *state.local_addr.lock().unwrap() = Some("127.0.0.1:8554".parse().unwrap());
            // Register a real mount at /test so an auth-passing DESCRIBE
            // returns 200 (2xx), triggering the counter reset.
            let mux_cfg = crate::rtsp::server::test_muxer_cfg();
            let mount =
                MountState::new("/test", MountKind::Unicast, mux_cfg, 16, state.ended()).unwrap();
            state
                .mounts
                .lock()
                .unwrap()
                .insert("/test".into(), MountEntry::Local(mount));
            state
                .active_sessions
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let slot = SessionSlot::new(state.clone());
            handle_tcp_connection(state, tcp, peer, slot).await
        });

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();

        async fn read_response(client: &mut tokio::net::TcpStream) -> Vec<u8> {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = client.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            buf
        }

        // Step 1: DESCRIBE without auth → 401 (failures = 1).
        client
            .write_all(b"DESCRIBE rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .await
            .unwrap();
        let resp1 = read_response(&mut client).await;
        assert!(
            String::from_utf8_lossy(&resp1).contains("401"),
            "step 1: expected 401, got: {}",
            String::from_utf8_lossy(&resp1)
        );

        // Step 2: DESCRIBE with correct Basic auth → 200.
        // "user:secret" base64 = "dXNlcjpzZWNyZXQ=".
        // DESCRIBE is auth-gated; status 200 (2xx) → failures reset to 0.
        client
            .write_all(
                b"DESCRIBE rtsp://127.0.0.1/test RTSP/1.0\r\n\
                  CSeq: 2\r\n\
                  Authorization: Basic dXNlcjpzZWNyZXQ=\r\n\r\n",
            )
            .await
            .unwrap();
        let resp2 = read_response(&mut client).await;
        assert!(
            String::from_utf8_lossy(&resp2).contains("200"),
            "step 2: expected 200 OK from auth-passing DESCRIBE to real mount, got: {}",
            String::from_utf8_lossy(&resp2)
        );

        // Step 3: DESCRIBE without auth → 401 (failures = 1, not 2 — reset fired).
        client
            .write_all(b"DESCRIBE rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 3\r\n\r\n")
            .await
            .unwrap();
        let resp3 = read_response(&mut client).await;
        assert!(
            String::from_utf8_lossy(&resp3).contains("401"),
            "step 3: expected 401, got: {}",
            String::from_utf8_lossy(&resp3)
        );

        // Step 4: DESCRIBE without auth → 401 (failures = 2; still below the limit).
        // Without the reset, this would be the 3rd failure → server closes.
        client
            .write_all(b"DESCRIBE rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 4\r\n\r\n")
            .await
            .unwrap();
        let resp4 = read_response(&mut client).await;
        assert!(
            String::from_utf8_lossy(&resp4).contains("401"),
            "step 4: expected 401, got: {}",
            String::from_utf8_lossy(&resp4)
        );

        // Step 5 — distinguishing assertion.
        // With reset:    failures = 2; session still open → OPTIONS returns 200.
        // Without reset: failures = 3 after step 4 → server closed after sending
        //   the step-4 401; this read returns EOF, failing the is_empty check.
        client
            .write_all(b"OPTIONS rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 5\r\n\r\n")
            .await
            .unwrap();
        let resp5 = read_response(&mut client).await;
        assert!(
            !resp5.is_empty(),
            "step 5: session must still be open after only 2 post-reset failures \
             (got EOF — reset on step 2 did not fire)"
        );
        assert!(
            String::from_utf8_lossy(&resp5).contains("200"),
            "step 5: expected 200 from OPTIONS on live session, got: {}",
            String::from_utf8_lossy(&resp5)
        );

        drop(client);
        let _ = server_handle.await;
    }

    /// A 2xx from an `Open` mount checks no credential, so it must not
    /// reset the 401 counter: bad-auth, bad-auth, open DESCRIBE, bad-auth
    /// is the third strike and closes the connection.
    #[tokio::test]
    async fn auth_failures_not_reset_by_open_mount_success() {
        use crate::rtsp::server::mount::{MountEntry, MountKind, MountState};
        use crate::rtsp::server::mount_rules::{MountPolicy, MountRule};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (tcp, peer) = listener.accept().await.unwrap();
            let state = make_state_with_basic_auth();
            *state.local_addr.lock().unwrap() = Some("127.0.0.1:8554".parse().unwrap());
            let mux_cfg = crate::rtsp::server::test_muxer_cfg();
            for p in ["/locked", "/open"] {
                let mount =
                    MountState::new(p, MountKind::Unicast, mux_cfg.clone(), 16, state.ended())
                        .unwrap();
                state
                    .mounts
                    .lock()
                    .unwrap()
                    .insert(p.into(), MountEntry::Local(mount));
            }
            state
                .mount_rules
                .set("/open", MountRule::both(MountPolicy::Open))
                .unwrap();
            state
                .active_sessions
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let slot = SessionSlot::new(state.clone());
            handle_tcp_connection(state, tcp, peer, slot).await
        });

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();

        async fn exchange(client: &mut tokio::net::TcpStream, req: &str) -> String {
            client.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = client.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        }

        let r1 = exchange(
            &mut client,
            "DESCRIBE rtsp://127.0.0.1/locked RTSP/1.0\r\nCSeq: 1\r\n\r\n",
        )
        .await;
        assert!(r1.contains("401"), "{r1}");
        let r2 = exchange(
            &mut client,
            "DESCRIBE rtsp://127.0.0.1/locked RTSP/1.0\r\nCSeq: 2\r\n\r\n",
        )
        .await;
        assert!(r2.contains("401"), "{r2}");
        let r3 = exchange(
            &mut client,
            "DESCRIBE rtsp://127.0.0.1/open RTSP/1.0\r\nCSeq: 3\r\n\r\n",
        )
        .await;
        assert!(r3.contains("200"), "open mount DESCRIBE: {r3}");
        // Third strike: the 401 is written, then the connection closes.
        let r4 = exchange(
            &mut client,
            "DESCRIBE rtsp://127.0.0.1/locked RTSP/1.0\r\nCSeq: 4\r\n\r\n",
        )
        .await;
        assert!(r4.contains("401"), "{r4}");
        let r5 = exchange(
            &mut client,
            "OPTIONS rtsp://127.0.0.1/locked RTSP/1.0\r\nCSeq: 5\r\n\r\n",
        )
        .await;
        assert!(
            r5.is_empty(),
            "connection must be closed after the third strike, got: {r5}"
        );

        drop(client);
        let _ = server_handle.await;
    }

    /// PAUSE replaces `peer_cancel` with a fresh token, so
    /// Drop must cancel whichever token is CURRENT and abort the fanout.
    #[tokio::test]
    async fn dropping_a_session_cancels_its_peer_token_and_aborts_the_fanout() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let aborted = Arc::new(AtomicBool::new(false));
        let flag = Flag(Arc::clone(&aborted));
        let mut session = ServerSessionState::new();
        let first = session.peer_cancel.clone();
        session.install_test_fanout(tokio::spawn(async move {
            let _flag = flag;
            std::future::pending::<()>().await;
        }));
        // What PAUSE does: cancel, then replace.
        session.peer_cancel.cancel();
        session.peer_cancel = tokio_util::sync::CancellationToken::new();
        let current = session.peer_cancel.clone();
        drop(session);
        assert!(first.is_cancelled());
        assert!(
            current.is_cancelled(),
            "Drop must cancel the replaced token"
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !aborted.load(Ordering::Acquire) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "fanout task was not aborted"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    // --- Publisher-side idle-bound tests (paused tokio time) ----------
    //
    // These drive `handle_tcp_connection` over a real loopback TCP connection
    // on a paused runtime, which only an in-process test can do. The
    // `$`-frame routing tests, which need no virtual clock, live in
    // `tests/rtsp_server/publish/interleaved_framing.rs` on the raw
    // publisher fixture.

    /// SDP for the one shape the MP2T publish adapter accepts — same text
    /// as `publish::handlers::tests::SDP_MP2T`, duplicated here because
    /// that one is private to its own test module.
    const SDP_MP2T: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=control:streamid=0\r\n";

    /// Bound port of a test listener driving `handle_tcp_connection` on its
    /// one accepted connection, built the same way as
    /// `session_responds_to_options`'s inline setup.
    struct PublisherTestServer {
        port: u16,
    }

    /// `test_state()` + one `/pub` publish mount + a loopback listener
    /// that runs `handle_tcp_connection` on the first connection it accepts
    /// (mirrors `session_responds_to_options`'s inline server task).
    /// Returns the listener's port (for `connect`) and the mount's
    /// `Arc` (for building the application-side transport and reading
    /// stats).
    async fn state_with_publish_mount_and_listener()
    -> (PublisherTestServer, Arc<publish::mount::PublishMountState>) {
        use crate::rtsp::server::mount::MountEntry;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = crate::rtsp::server::test_state();
        let mount = publish::mount::PublishMountState::new("/pub", 8, Default::default());
        state
            .mounts
            .lock()
            .unwrap()
            .insert("/pub".into(), MountEntry::Publish(mount.clone()));

        tokio::spawn(async move {
            let (tcp, peer) = listener.accept().await.unwrap();
            state
                .active_sessions
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let slot = SessionSlot::new(state.clone());
            let _ = handle_tcp_connection(state, tcp, peer, slot).await;
        });

        (PublisherTestServer { port }, mount)
    }

    async fn connect(server: &PublisherTestServer) -> TcpStream {
        tokio::net::TcpStream::connect(("127.0.0.1", server.port))
            .await
            .unwrap()
    }

    fn announce_request(path: &str, sdp: &str) -> String {
        format!(
            "ANNOUNCE rtsp://h{path} RTSP/1.0\r\nCSeq: 1\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
            sdp.len()
        )
    }

    /// One RTP packet (PT 33, the MP2T adapter's expected PT for
    /// `SDP_MP2T`'s `m=video 0 RTP/AVP 33`) carrying `n` TS packets as
    /// its payload. Same shape as `publish::mount::tests::rtp_mp2t`
    /// (private to that module, so re-declared here).
    fn rtp_mp2t_packet(n: usize) -> Vec<u8> {
        let mut v = vec![0x80u8, 33, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1];
        for _ in 0..n {
            v.push(0x47);
            v.extend(std::iter::repeat_n(0u8, 187));
        }
        v
    }

    /// One byte every 5 s re-arms the per-read idle bound forever; the
    /// per-message deadline must close the connection within the idle
    /// bound (30 s pre-SETUP) of the first byte. Paused tokio time: the
    /// test advances the clock, nothing sleeps for real.
    ///
    /// Each 5 s gap is walked in 1 ms read probes (see
    /// [`read_response_in_paused_steps`] for why a single long wait would
    /// let the clock jump past the server's timers), and closure is
    /// detected by those probes, never by write errors. The fixed server
    /// closes 30 s after the first byte; the window 25..=40 s tolerates a
    /// byte the server reads a whole step late. A server without the
    /// deadline closes only 30 s after the LAST byte (90 s or later) and
    /// fails the "still open" check at 65 s.
    #[tokio::test(start_paused = true)]
    async fn a_request_trickled_past_the_idle_bound_closes_the_session() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        let (state, _mount) = state_with_publish_mount_and_listener().await;
        let mut c = connect(&state).await;
        let t0 = tokio::time::Instant::now();
        let mut closed_at = None;
        // Thirteen bytes, 5 s apart: 65 s of "request in progress".
        'trickle: for b in b"OPTIONS rtsp:".iter() {
            if c.write_all(&[*b]).await.is_err() {
                // A write to a peer that already closed: closure observed.
                closed_at = Some(t0.elapsed());
                break;
            }
            for _ in 0..5_000 {
                let mut probe = [0u8; 1];
                match tokio::time::timeout(Duration::from_millis(1), c.read(&mut probe)).await {
                    Ok(Ok(0)) | Ok(Err(_)) => {
                        closed_at = Some(t0.elapsed());
                        break 'trickle;
                    }
                    Ok(Ok(n)) => panic!("the server answered a partial request with {n} bytes"),
                    Err(_) => {} // still open: one more 1 ms step
                }
            }
        }
        let closed_at = closed_at.expect("connection still open 65 s after the first byte");
        assert!(
            closed_at >= Duration::from_secs(25) && closed_at <= Duration::from_secs(40),
            "closure observed at {closed_at:?} after the first byte; the bound is 30 s"
        );
    }

    /// Before SETUP, requests alone do not keep a connection: OPTIONS every
    /// 10 s are each answered, the connection is closed 30 s after it
    /// opened, and its slot is released. A server whose only bound is the
    /// per-read idle timer keeps it open while the OPTIONS keep coming.
    ///
    /// Over an in-memory duplex, not loopback TCP: the paused clock jumps to
    /// the next timer whenever the runtime has nothing to run, and a
    /// loopback wakeup still in the kernel does not count, so a few
    /// milliseconds of scheduling delay on a loaded machine are seconds of
    /// virtual time. Duplex wakeups never leave the runtime.
    #[tokio::test(start_paused = true)]
    async fn options_alone_do_not_hold_a_connection_past_the_admission_deadline() {
        use std::time::Duration;
        let state = crate::rtsp::server::test_state();
        let (mut c, task) = duplex_session(state.clone());
        let t0 = tokio::time::Instant::now();
        for cseq in 1..=3u32 {
            if cseq > 1 {
                tokio::time::advance(Duration::from_secs(10)).await;
            }
            let req = format!("OPTIONS rtsp://h/pub RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n");
            let r = duplex_exchange(&mut c, &req).await;
            assert!(r.starts_with("RTSP/1.0 200"), "request {cseq}: {r}");
        }
        assert_eq!(
            t0.elapsed(),
            Duration::from_secs(20),
            "an exchange moved the paused clock"
        );
        // Nothing more is sent: the next read returns once the server closes,
        // the paused clock jumping straight to the server's next timer.
        let mut rest = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(15), c.read(&mut rest))
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "connection still open {:?} after it opened, with no SETUP",
                    t0.elapsed()
                )
            })
            .unwrap_or(0);
        assert_eq!(n, 0, "the server sent more after the last reply");
        let closed_at = t0.elapsed();
        assert!(
            closed_at >= Duration::from_secs(29) && closed_at <= Duration::from_secs(32),
            "closed {closed_at:?} after it opened; the admission deadline is 30 s"
        );
        task.await
            .expect("the session task panicked")
            .expect("the session ended with an error");
        assert_eq!(
            state
                .active_sessions
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the session slot was not released"
        );
    }

    /// Wait at most `limit` of virtual time for the server to close the duplex
    /// `c`, discarding whatever it sends meanwhile. Returns how long that
    /// took, or `None` if it was still open at `limit`. A duplex never leaves
    /// the runtime, so the paused clock jumps only to the server's own timers.
    async fn duplex_closed_within(
        c: &mut tokio::io::DuplexStream,
        limit: std::time::Duration,
    ) -> Option<std::time::Duration> {
        let start = tokio::time::Instant::now();
        let mut chunk = [0u8; 1024];
        tokio::time::timeout(limit, async {
            while matches!(c.read(&mut chunk).await, Ok(n) if n > 0) {}
        })
        .await
        .ok()
        .map(|()| start.elapsed())
    }

    /// Interleaved frames on a connection with no session are dropped and are
    /// not activity: one every 5 s does not keep the connection past 30 s.
    #[tokio::test(start_paused = true)]
    async fn interleaved_frames_do_not_hold_a_connection_before_setup() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        let (mut c, _task) = duplex_session(crate::rtsp::server::test_state());
        let t0 = tokio::time::Instant::now();
        let mut closed_at = None;
        for _ in 0..8 {
            if c.write_all(b"$\x00\x00\x04abcd").await.is_err()
                || duplex_closed_within(&mut c, Duration::from_secs(5))
                    .await
                    .is_some()
            {
                closed_at = Some(t0.elapsed());
                break;
            }
        }
        let closed_at = closed_at.expect("connection still open 40 s after it opened");
        assert!(
            closed_at >= Duration::from_secs(29) && closed_at <= Duration::from_secs(32),
            "closed {closed_at:?} after it opened; the admission deadline is 30 s"
        );
    }

    /// After a request that passed a credential check, interleaved frames on
    /// the still-`Idle` connection do not keep it: it is closed at the
    /// admission deadline, 30 s after it opened (a credential does not lift
    /// the deadline; frames are not a session).
    #[tokio::test(start_paused = true)]
    async fn interleaved_frames_do_not_keep_an_authenticated_idle_connection_past_the_admission_deadline()
     {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        let (mut c, _task) = duplex_session(make_state_with_basic_auth());
        // "user:secret" base64 = "dXNlcjpzZWNyZXQ="; no such mount, so 404
        // after the credential check passed.
        let r = duplex_exchange(
            &mut c,
            "DESCRIBE rtsp://127.0.0.1/none RTSP/1.0\r\nCSeq: 1\r\nAuthorization: Basic dXNlcjpzZWNyZXQ=\r\n\r\n",
        )
        .await;
        assert!(r.starts_with("RTSP/1.0 404"), "authenticated DESCRIBE: {r}");
        let t_req = tokio::time::Instant::now();
        let mut closed_at = None;
        for _ in 0..8 {
            if c.write_all(b"$\x00\x00\x04abcd").await.is_err()
                || duplex_closed_within(&mut c, Duration::from_secs(5))
                    .await
                    .is_some()
            {
                closed_at = Some(t_req.elapsed());
                break;
            }
        }
        let closed_at = closed_at.expect("connection still open 40 s after its last request");
        assert!(
            closed_at >= Duration::from_secs(28) && closed_at <= Duration::from_secs(32),
            "closed {closed_at:?} after its last request; the idle bound is 30 s"
        );
    }

    /// A credential does not lift the deadline: a connection whose
    /// requests pass a credential check but that sets up no session is
    /// closed 30 s after it opened, however many OPTIONS it sends.
    /// Otherwise a peer holding a read credential would keep a connection
    /// with no role for ever, never counted as a reader.
    #[tokio::test(start_paused = true)]
    async fn an_authenticated_connection_without_a_session_is_closed_at_the_admission_deadline() {
        use std::time::Duration;

        let (mut c, _task) = duplex_session(make_state_with_basic_auth());
        let t0 = tokio::time::Instant::now();
        let r = duplex_exchange(
            &mut c,
            "DESCRIBE rtsp://127.0.0.1/none RTSP/1.0\r\nCSeq: 1\r\nAuthorization: Basic dXNlcjpzZWNyZXQ=\r\n\r\n",
        )
        .await;
        assert!(r.starts_with("RTSP/1.0 404"), "authenticated DESCRIBE: {r}");
        // OPTIONS every 7 s, so no request falls on the 30 s mark itself.
        let mut closed_at = None;
        for cseq in 2..=7u32 {
            if duplex_closed_within(&mut c, Duration::from_secs(7))
                .await
                .is_some()
            {
                closed_at = Some(t0.elapsed());
                break;
            }
            let r = duplex_exchange(
                &mut c,
                &format!("OPTIONS rtsp://h/ RTSP/1.0\r\nCSeq: {cseq}\r\nAuthorization: Basic dXNlcjpzZWNyZXQ=\r\n\r\n"),
            )
            .await;
            assert!(r.starts_with("RTSP/1.0 200"), "OPTIONS {cseq}: {r}");
        }
        let closed_at =
            closed_at.expect("an authenticated connection with no session outlived 42 s");
        assert!(
            closed_at >= Duration::from_secs(29) && closed_at <= Duration::from_secs(32),
            "closed {closed_at:?} after it opened; the admission deadline is 30 s"
        );
    }

    /// A `551` or a `454` is no session: a connection that collects only
    /// those, one every 7 s, is closed at the admission deadline, 30 s after
    /// it opened.
    #[tokio::test(start_paused = true)]
    async fn refused_requires_and_sessions_do_not_hold_a_connection_past_the_admission_deadline() {
        use std::time::Duration;

        let (mut c, _task) = duplex_session(crate::rtsp::server::test_state());
        let t0 = tokio::time::Instant::now();
        let mut closed_at = None;
        for cseq in 1..=7u32 {
            if cseq > 1
                && duplex_closed_within(&mut c, Duration::from_secs(7))
                    .await
                    .is_some()
            {
                closed_at = Some(t0.elapsed());
                break;
            }
            let (req, want) = if cseq % 2 == 1 {
                (
                    format!("OPTIONS rtsp://h/live RTSP/1.0\r\nCSeq: {cseq}\r\nRequire: x\r\n\r\n"),
                    "RTSP/1.0 551",
                )
            } else {
                (
                    format!(
                        "GET_PARAMETER rtsp://h/live RTSP/1.0\r\nCSeq: {cseq}\r\nSession: x\r\n\r\n"
                    ),
                    "RTSP/1.0 454",
                )
            };
            let r = duplex_exchange(&mut c, &req).await;
            assert!(r.starts_with(want), "request {cseq}: {r}");
        }
        let closed_at = closed_at.expect("a connection with no session outlived 42 s");
        assert!(
            closed_at >= Duration::from_secs(29) && closed_at <= Duration::from_secs(32),
            "closed {closed_at:?} after it opened; the admission deadline is 30 s"
        );
    }

    /// A request refused with `454` or `551` changes nothing on the session:
    /// a wrong-id PAUSE leaves the reader playing, a wrong-id TEARDOWN keeps
    /// its session, a `Require` on a right-id TEARDOWN neither. A request
    /// with a `Require` and a wrong id reads `551`: the option is refused
    /// first.
    #[tokio::test]
    async fn a_refused_request_leaves_the_session_as_it_was() {
        let state = crate::rtsp::server::test_state();
        let mut session = ServerSessionState::new();
        session.set_role(Role::Reader(ReaderSession {
            session_id: "abc".into(),
            mount_path: "/live".into(),
            mount: crate::rtsp::server::mount::MountIdentity::none(),
            setup_uri: String::new(),
            transport: ReaderTransport::Multicast,
            playback: Playback::Ready,
            rtp: ReaderRtp::new(),
        }));
        session.install_test_fanout(tokio::spawn(std::future::pending::<()>()));
        let ask = |session: &mut ServerSessionState, method, sid: &str, extra: &[(&str, &str)]| {
            let mut req = RtspRequest::new(method, "rtsp://h/live", crate::url::RtspVersion::V1_0);
            req.headers.insert("cseq".into(), "1".into());
            if !sid.is_empty() {
                req.headers.insert("session".into(), sid.into());
            }
            for (k, v) in extra {
                req.headers.insert((*k).into(), (*v).into());
            }
            dispatch(&req, &state, session)
        };
        let r = ask(&mut session, RtspMethod::Pause, "abcd", &[]);
        assert_eq!((r.status, r.reason.as_str()), (454, "Session Not Found"));
        assert!(session.is_playing(), "a wrong-id PAUSE paused the reader");
        let r = ask(&mut session, RtspMethod::Teardown, "ab", &[]);
        assert_eq!(r.status, 454);
        let r = ask(&mut session, RtspMethod::Pause, "ab", &[("require", "x")]);
        assert_eq!(r.status, 551);
        let r = ask(
            &mut session,
            RtspMethod::Teardown,
            "abc",
            &[("require", "x")],
        );
        assert_eq!(r.status, 551);
        assert_eq!(r.headers.get("unsupported").map(String::as_str), Some("x"));
        assert_eq!(
            session.session_id(),
            Some("abc"),
            "a refused TEARDOWN ended it"
        );
        assert!(session.is_playing());
        assert!(!session.close_after_reply);
        // An empty `Require` names no option.
        let r = ask(
            &mut session,
            RtspMethod::Pause,
            "abc",
            &[("require", " , ")],
        );
        assert_eq!(r.status, 200);
        assert!(!session.is_playing());
    }

    /// The reply to a request that carries `Timestamp` carries it back
    /// unchanged, a refused credential's `401` too.
    #[test]
    fn a_challenge_echoes_the_timestamp() {
        let state = make_state_with_basic_auth();
        let mut session = ServerSessionState::new();
        let mut req = RtspRequest::new(
            RtspMethod::Describe,
            "rtsp://h/live",
            crate::url::RtspVersion::V1_0,
        );
        req.headers.insert("cseq".into(), "1".into());
        req.headers.insert("timestamp".into(), "77 .1".into());
        let r = dispatch(&req, &state, &mut session);
        assert_eq!(r.status, 401);
        assert_eq!(
            r.headers.get("timestamp").map(String::as_str),
            Some("77 .1")
        );
    }

    /// `Connection: close` is a token of a comma-separated list, matched in
    /// any case; the reply is answered and the connection closed after it.
    #[test]
    fn connection_close_is_a_token_of_the_list() {
        let state = crate::rtsp::server::test_state();
        for (value, close) in [
            ("close", true),
            ("Close", true),
            ("keep-alive, CLOSE ", true),
            (" close ,keep-alive", true),
            ("keep-alive", false),
            ("closed", false),
            ("x-close", false),
            ("", false),
        ] {
            let mut session = ServerSessionState::new();
            let mut req = RtspRequest::new(
                RtspMethod::Options,
                "rtsp://h/live",
                crate::url::RtspVersion::V1_0,
            );
            req.headers.insert("cseq".into(), "1".into());
            req.headers.insert("connection".into(), value.into());
            let r = dispatch(&req, &state, &mut session);
            assert_eq!(r.status, 200);
            assert_eq!(session.close_after_reply, close, "Connection: {value:?}");
        }
    }

    /// A 401 that answers a stale nonce is not a strike, and it does not
    /// hold a connection either: a peer that sends nothing but Digest
    /// answers under a nonce the server never issued, one every 7 s, is
    /// re-challenged each time (five times, past the three-401 close) and
    /// closed at the admission deadline, 30 s after the connection opened.
    #[tokio::test(start_paused = true)]
    async fn stale_nonce_answers_alone_do_not_hold_a_connection_past_the_admission_deadline() {
        use std::time::Duration;

        let mut builder =
            crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        builder.auth_digest_md5(
            "test",
            "user",
            secrecy::SecretString::from("secret".to_owned()),
        );
        let state = crate::rtsp::server::test_state_with(builder);
        let (mut c, task) = duplex_session(state.clone());
        let t0 = tokio::time::Instant::now();
        let mut rechallenged = 0;
        let mut closed_at = None;
        for cseq in 1..=7u32 {
            // Every 7 s, so no request falls on the 30 s mark itself.
            if cseq > 1
                && duplex_closed_within(&mut c, Duration::from_secs(7))
                    .await
                    .is_some()
            {
                closed_at = Some(t0.elapsed());
                break;
            }
            let r = duplex_exchange(
                &mut c,
                &format!(
                    "DESCRIBE rtsp://127.0.0.1/none RTSP/1.0\r\nCSeq: {cseq}\r\nAuthorization: \
                     Digest username=\"user\", realm=\"test\", nonce=\"never-issued\", \
                     uri=\"rtsp://127.0.0.1/none\", response=\"00\"\r\n\r\n"
                ),
            )
            .await;
            assert!(
                r.starts_with("RTSP/1.0 401") && r.contains(", stale=true\r\n"),
                "request {cseq}: {r}"
            );
            rechallenged += 1;
        }
        let closed_at = closed_at.expect("a connection of stale answers outlived 42 s");
        assert!(
            closed_at >= Duration::from_secs(29) && closed_at <= Duration::from_secs(32),
            "closed {closed_at:?} after it opened, after {rechallenged} stale answers; the \
             admission deadline is 30 s"
        );
        assert_eq!(rechallenged, 5, "one answer every 7 s until the deadline");
        task.await
            .expect("the session task panicked")
            .expect("the session ended with an error");
        assert_eq!(
            state
                .active_sessions
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the session slot was not released"
        );
    }

    /// An authenticated publisher that ANNOUNCEd and set nothing up holds no
    /// session yet (its id comes with its first SETUP), so it is closed at
    /// the admission deadline and its claim on the mount ends with it: a
    /// fresh ANNOUNCE of the path is then admitted. The same for a plain
    /// MPEG-TS and an elementary-stream ANNOUNCE.
    #[tokio::test(start_paused = true)]
    async fn an_announced_publisher_without_a_setup_is_closed_at_the_admission_deadline() {
        use crate::rtsp::server::mount::MountEntry;
        use std::time::Duration;
        const SDP_ES: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=control:streamid=0\r\n";
        // "user:secret" in base64.
        let announce = |sdp: &str| {
            format!(
                "ANNOUNCE rtsp://h/pub RTSP/1.0\r\nCSeq: 1\r\nAuthorization: Basic dXNlcjpzZWNyZXQ=\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                sdp.len()
            )
        };
        for sdp in [SDP_MP2T, SDP_ES] {
            let state = make_state_with_basic_auth();
            let mount = publish::mount::PublishMountState::new("/pub", 8, Default::default());
            state
                .mounts
                .lock()
                .unwrap()
                .insert("/pub".into(), MountEntry::Publish(mount));
            let (mut c, _task) = duplex_session(state.clone());
            let t0 = tokio::time::Instant::now();
            let r = duplex_exchange(&mut c, &announce(sdp)).await;
            assert!(r.starts_with("RTSP/1.0 200"), "authenticated ANNOUNCE: {r}");
            // OPTIONS every 7 s, so no request falls on the 30 s mark itself.
            let mut closed_at = None;
            for cseq in 2..=7u32 {
                if duplex_closed_within(&mut c, Duration::from_secs(7))
                    .await
                    .is_some()
                {
                    closed_at = Some(t0.elapsed());
                    break;
                }
                let r = duplex_exchange(
                    &mut c,
                    &format!("OPTIONS rtsp://h/pub RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n"),
                )
                .await;
                assert!(r.starts_with("RTSP/1.0 200"), "OPTIONS {cseq}: {r}");
            }
            let closed_at = closed_at.expect("an announced publisher with no SETUP outlived 42 s");
            assert!(
                closed_at >= Duration::from_secs(29) && closed_at <= Duration::from_secs(32),
                "closed {closed_at:?} after it opened; the admission deadline is 30 s"
            );
            let (mut c, _task) = duplex_session(state);
            let r = duplex_exchange(&mut c, &announce(sdp)).await;
            assert!(
                r.starts_with("RTSP/1.0 200"),
                "the closed publisher's claim ended: {r}"
            );
        }
    }

    /// A connection whose session ended while it stays open (a refusal on
    /// its own mount) is under the admission deadline again, 30 s from the
    /// end of its session; while the session lived it was not.
    #[tokio::test(start_paused = true)]
    async fn a_connection_whose_session_ended_gets_a_new_admission_deadline() {
        use crate::rtsp::server::mount::MountEntry;
        use crate::rtsp::server::mount_rules::{MountPolicy, MountRule, RefuseStatus};
        use std::time::Duration;

        let state = crate::rtsp::server::test_state();
        let mount = publish::mount::PublishMountState::new("/pub", 8, Default::default());
        state
            .mounts
            .lock()
            .unwrap()
            .insert("/pub".into(), MountEntry::Publish(mount));
        let (mut c, _task) = duplex_session(state.clone());
        let r = duplex_exchange(&mut c, &announce_request("/pub", SDP_MP2T)).await;
        assert!(r.starts_with("RTSP/1.0 200"), "ANNOUNCE: {r}");
        let r = duplex_exchange(
            &mut c,
            "SETUP rtsp://h/pub/streamid=0 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record\r\n\r\n",
        )
        .await;
        assert!(r.starts_with("RTSP/1.0 200"), "SETUP: {r}");
        let sid = session_header(&r);
        for cseq in 3..=4u32 {
            assert!(
                duplex_closed_within(&mut c, Duration::from_secs(20))
                    .await
                    .is_none(),
                "a set-up connection was closed before keepalive {cseq}"
            );
            let r = duplex_exchange(
                &mut c,
                &format!("OPTIONS rtsp://h/pub RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {sid}\r\n\r\n"),
            )
            .await;
            assert!(r.starts_with("RTSP/1.0 200"), "keepalive {cseq}: {r}");
        }
        // 40 s in: the rule turns to Refuse and the publisher's next gated
        // request ends its role; the connection stays.
        state
            .mount_rules
            .set(
                "/pub",
                MountRule::both(MountPolicy::Refuse(RefuseStatus::Forbidden)),
            )
            .unwrap();
        let r = duplex_exchange(
            &mut c,
            &format!("RECORD rtsp://h/pub RTSP/1.0\r\nCSeq: 5\r\nSession: {sid}\r\n\r\n"),
        )
        .await;
        assert!(
            r.starts_with("RTSP/1.0 403"),
            "RECORD after the refusal: {r}"
        );
        let t_end = tokio::time::Instant::now();
        // OPTIONS every 7 s, so no request falls on the 30 s mark itself.
        let mut closed_at = None;
        for cseq in 6..=11u32 {
            if duplex_closed_within(&mut c, Duration::from_secs(7))
                .await
                .is_some()
            {
                closed_at = Some(t_end.elapsed());
                break;
            }
            let r = duplex_exchange(
                &mut c,
                &format!("OPTIONS rtsp://h/pub RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n"),
            )
            .await;
            assert!(r.starts_with("RTSP/1.0 200"), "OPTIONS {cseq}: {r}");
        }
        let closed_at = closed_at.expect("a connection whose session ended outlived 42 s");
        assert!(
            closed_at >= Duration::from_secs(29) && closed_at <= Duration::from_secs(32),
            "closed {closed_at:?} after its session ended; the admission deadline is 30 s"
        );
    }

    /// Control: a connection that reaches SETUP well inside the deadline
    /// outlives it on keepalives (the post-SETUP bound is 90 s at the
    /// default timeout).
    #[tokio::test(start_paused = true)]
    async fn a_set_up_connection_outlives_the_admission_deadline() {
        use crate::rtsp::server::mount::MountEntry;
        use std::time::Duration;

        let state = crate::rtsp::server::test_state();
        let mount = publish::mount::PublishMountState::new("/pub", 8, Default::default());
        state
            .mounts
            .lock()
            .unwrap()
            .insert("/pub".into(), MountEntry::Publish(mount));
        let (mut c, _task) = duplex_session(state);
        let r = duplex_exchange(&mut c, &announce_request("/pub", SDP_MP2T)).await;
        assert!(r.starts_with("RTSP/1.0 200"), "ANNOUNCE: {r}");
        let r = duplex_exchange(
            &mut c,
            "SETUP rtsp://h/pub/streamid=0 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record\r\n\r\n",
        )
        .await;
        assert!(r.starts_with("RTSP/1.0 200"), "SETUP: {r}");
        let sid = session_header(&r);
        for cseq in 3..=4u32 {
            assert!(
                duplex_closed_within(&mut c, Duration::from_secs(25))
                    .await
                    .is_none(),
                "a set-up connection was closed before keepalive {cseq}"
            );
            let r = duplex_exchange(
                &mut c,
                &format!("OPTIONS rtsp://h/pub RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {sid}\r\n\r\n"),
            )
            .await;
            assert!(r.starts_with("RTSP/1.0 200"), "keepalive {cseq}: {r}");
        }
    }

    /// Read one response head under paused time, in 1 ms virtual steps, for
    /// at most `limit` of virtual time.
    ///
    /// A paused runtime that parks advances its clock to the NEXT pending
    /// timer, even while a loopback wakeup for the server task is in flight
    /// (measured on Linux: one `timeout(30 s, read)` let the clock jump
    /// ~29 s before the server read the request, far enough to fire the
    /// server's own idle bound). Polling in 1 ms steps keeps the nearest
    /// timer 1 ms away, so every jump is at most 1 ms and the server's
    /// timers only fire when the test means them to.
    async fn read_response_in_paused_steps(
        c: &mut TcpStream,
        limit: std::time::Duration,
    ) -> String {
        use std::time::Duration;
        let start = tokio::time::Instant::now();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            assert!(
                start.elapsed() < limit,
                "no response within {limit:?} of virtual time"
            );
            match tokio::time::timeout(Duration::from_millis(1), c.read(&mut chunk)).await {
                Ok(Ok(0)) => panic!("connection closed before a response"),
                Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
                Ok(Err(e)) => panic!("read failed: {e}"),
                Err(_) => {} // nothing yet: one more 1 ms step
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// A UDP publisher's media is liveness for an IDLE control connection,
    /// never for a half-sent request: with media flowing (one admitted RTP
    /// datagram stamps `last_media_ms`, a real-time clock the paused test
    /// clock never moves, so the media reads "recent" throughout), a
    /// request trickled onto the control connection is still closed at the
    /// post-SETUP idle bound of its first byte. Without the message
    /// deadline's close, `media_recent` re-arms the sleep and the
    /// connection stays open as long as bytes and media keep coming.
    #[tokio::test(start_paused = true)]
    async fn a_trickled_request_is_closed_even_while_udp_media_keeps_the_publisher_live() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        let (server, mount) = state_with_publish_mount_and_listener().await;
        let mut c = connect(&server).await;
        // The listener helper serves `test_state()`, so its bound after
        // SETUP is the default session timeout's.
        let bound =
            post_setup_idle_bound(crate::rtsp::server::test_state().builder.session_timeout);

        async fn exchange(c: &mut TcpStream, req: &str) -> String {
            c.write_all(req.as_bytes()).await.unwrap();
            read_response_in_paused_steps(c, Duration::from_secs(5)).await
        }
        let r = exchange(&mut c, &announce_request("/pub", SDP_MP2T)).await;
        assert!(r.starts_with("RTSP/1.0 200"), "ANNOUNCE: {r}");
        let media = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let p = media.local_addr().unwrap().port();
        let r = exchange(
            &mut c,
            &format!(
                "SETUP rtsp://h/pub/streamid=0 RTSP/1.0\r\nCSeq: 3\r\nTransport: RTP/AVP;unicast;client_port={p}-{};mode=record\r\n\r\n",
                p + 1
            ),
        )
        .await;
        assert!(r.starts_with("RTSP/1.0 200"), "SETUP: {r}");
        let server_rtp: u16 = r
            .split("server_port=")
            .nth(1)
            .and_then(|t| t.split('-').next())
            .and_then(|t| t.parse().ok())
            .unwrap_or_else(|| panic!("server_port in the SETUP answer: {r}"));
        let session_id = r
            .lines()
            .find_map(|l| l.strip_prefix("Session: "))
            .map(|v| v.split(';').next().unwrap().trim().to_owned())
            .unwrap_or_else(|| panic!("Session header in the SETUP answer: {r}"));
        let r = exchange(
            &mut c,
            &format!("RECORD rtsp://h/pub RTSP/1.0\r\nCSeq: 4\r\nSession: {session_id}\r\n\r\n"),
        )
        .await;
        assert!(r.starts_with("RTSP/1.0 200"), "RECORD: {r}");

        // One admitted datagram: media is now "recent" for the whole test.
        // The ingest stamps `PublishSession::now_ms()`, milliseconds since a
        // lazily created real-time epoch, and 0 means "no media yet". Run
        // alone, this datagram's stamp would be the epoch's first use and
        // land in its first millisecond, reading as "never". So start the
        // epoch and spin, in real time, until it is at least 1 ms old.
        while PublishSession::now_ms() == 0 {
            std::hint::spin_loop();
        }
        media
            .send_to(&rtp_mp2t_packet(1), ("127.0.0.1", server_rtp))
            .await
            .unwrap();
        let mut steps = 0;
        while mount.stats_snapshot().rtp_packets_received == 0 {
            steps += 1;
            assert!(steps <= 5_000, "the UDP ingest never admitted the datagram");
            let _ =
                tokio::time::timeout(Duration::from_millis(1), std::future::pending::<()>()).await;
        }

        // Trickle one byte per 5 s for the bound plus 30 s. Unlike the
        // trickle test above, the clock moves by explicit 1 ms `advance`s
        // and closure is probed with `try_read`, so this task never waits
        // on a timer. A server that lets media liveness pre-empt the
        // message deadline does not park: its read bound is spent, so it
        // re-enters `sleep(0)` in a loop, and auto-advance (which only
        // happens on a park) would freeze the clock until the real-time
        // media stamp aged out, hiding the failure. Explicit steps keep
        // the clock moving either way.
        let n_bytes = ((bound + Duration::from_secs(30)).as_secs() / 5) as usize;
        let request: Vec<u8> = b"OPTIONS rtsp://h/"
            .iter()
            .copied()
            .chain(std::iter::repeat(b'a'))
            .take(n_bytes)
            .collect();
        let t0 = tokio::time::Instant::now();
        let mut closed_at = None;
        'trickle: for b in &request {
            if c.write_all(&[*b]).await.is_err() {
                closed_at = Some(t0.elapsed());
                break;
            }
            for _ in 0..5_000 {
                tokio::time::advance(Duration::from_millis(1)).await;
                let mut probe = [0u8; 1];
                match c.try_read(&mut probe) {
                    Ok(0) => {
                        closed_at = Some(t0.elapsed());
                        break 'trickle;
                    }
                    Ok(n) => panic!("the server answered a partial request with {n} bytes"),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {} // still open
                    Err(_) => {
                        closed_at = Some(t0.elapsed()); // reset: closed
                        break 'trickle;
                    }
                }
            }
        }
        let closed_at = closed_at.unwrap_or_else(|| {
            panic!(
                "connection still open {:?} after the first byte (bound {bound:?})",
                t0.elapsed()
            )
        });
        assert!(
            closed_at >= bound - Duration::from_secs(5)
                && closed_at <= bound + Duration::from_secs(10),
            "closure observed at {closed_at:?} after the first byte; the bound is {bound:?}"
        );
    }

    // --- Reply writes against the publish idle timeout (real time) ----
    //
    // `last_media_ms` is a real-time clock, so these run unpaused with a
    // short publish idle timeout. The session runs over an in-memory duplex
    // whose 1 KiB buffer fills once the test stops reading replies, which
    // parks the server's reply write.

    /// `test_state()` with `publish_idle_timeout(timeout)`, one `/pub`
    /// publish mount, and a session task serving one duplex connection.
    async fn publish_idle_session(
        timeout: std::time::Duration,
    ) -> (
        Arc<ServerState>,
        Arc<publish::mount::PublishMountState>,
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<Result<(), RtspServerError>>,
    ) {
        use crate::rtsp::server::mount::MountEntry;
        let mut builder =
            crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        builder.publish_idle_timeout(timeout);
        let state = crate::rtsp::server::test_state_with(builder);
        let mount = publish::mount::PublishMountState::new("/pub", 8, Default::default());
        state
            .mounts
            .lock()
            .unwrap()
            .insert("/pub".into(), MountEntry::Publish(mount.clone()));
        let (client, task) = duplex_session(state.clone());
        (state, mount, client, task)
    }

    /// A session task serving one in-memory duplex connection against
    /// `state`, its 1 KiB buffers filling as soon as the test stops reading.
    fn duplex_session(
        state: Arc<ServerState>,
    ) -> (
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<Result<(), RtspServerError>>,
    ) {
        let (client, server_end) = tokio::io::duplex(1024);
        let (read_half, write_half) = tokio::io::split(server_end);
        (client, spawn_session(state, read_half, write_half))
    }

    /// A session task serving one connection made of `read_half` and
    /// `write_half` against `state`.
    fn spawn_session<R, W>(
        state: Arc<ServerState>,
        read_half: R,
        write_half: W,
    ) -> tokio::task::JoinHandle<Result<(), RtspServerError>>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        state
            .active_sessions
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let slot = SessionSlot::new(state.clone());
        tokio::spawn(serve_connection(
            state,
            read_half,
            session_writer(write_half),
            "127.0.0.1:40000".parse().unwrap(),
            None,
            slot,
            "test session opened",
        ))
    }

    /// Write one request on the duplex and read its response head.
    async fn duplex_exchange(c: &mut tokio::io::DuplexStream, req: &str) -> String {
        use tokio::io::AsyncWriteExt;
        c.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = c.read(&mut chunk).await.unwrap();
            assert!(n > 0, "the session closed before a response");
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Write `bytes` one byte per write, the session task taking each
    /// before the next is written.
    async fn dribble(c: &mut tokio::io::DuplexStream, bytes: &[u8]) {
        use tokio::io::AsyncWriteExt;
        for b in bytes {
            c.write_all(std::slice::from_ref(b)).await.unwrap();
            tokio::task::yield_now().await;
        }
    }

    /// Read `n` responses, none with a body, as text.
    async fn read_responses(c: &mut tokio::io::DuplexStream, n: usize) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while buf.windows(4).filter(|w| w == b"\r\n\r\n").count() < n {
            let got = c.read(&mut chunk).await.unwrap();
            assert!(
                got > 0,
                "the session closed after {:?}",
                String::from_utf8_lossy(&buf)
            );
            buf.extend_from_slice(&chunk[..got]);
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// `test_state()` with one reader slot and a `/live` mount.
    fn one_reader_slot_state() -> Arc<ServerState> {
        use crate::rtsp::server::mount::{MountEntry, MountKind, MountState};
        let mut builder =
            crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        builder.max_readers(1);
        let state = crate::rtsp::server::test_state_with(builder);
        let live = MountState::new(
            "/live",
            MountKind::Unicast,
            crate::rtsp::server::test_muxer_cfg(),
            8,
            state.ended(),
        )
        .unwrap();
        state
            .mounts
            .lock()
            .unwrap()
            .insert("/live".into(), MountEntry::Local(live));
        state
    }

    const LIVE_SETUP: &str = "SETUP rtsp://127.0.0.1:8554/live/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
                              Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n";

    /// Read the duplex to the server's end, then check, without letting the
    /// runtime idle (the paused clock then stands still, so a linger's bound
    /// cannot pass), that no reader slot is held once the server has had
    /// its turns while the connection still lingers: it holds its
    /// `active_sessions` place and takes what the peer sends.
    async fn assert_lingering_without_a_reader_slot(
        state: &Arc<ServerState>,
        c: &mut tokio::io::DuplexStream,
        lingering: usize,
    ) {
        use tokio::io::AsyncWriteExt;
        let mut chunk = [0u8; 1024];
        while c.read(&mut chunk).await.unwrap() > 0 {}
        let t0 = tokio::time::Instant::now();
        for _ in 0..1_000 {
            if state.active_readers.load(Ordering::Relaxed) == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(state.active_readers.load(Ordering::Relaxed), 0);
        c.write_all(&[0u8; 512]).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(state.active_sessions.load(Ordering::Relaxed), lingering);
        assert_eq!(t0.elapsed(), std::time::Duration::ZERO);
    }

    /// A reader that asked to close after its SETUP has given its reader
    /// slot back while its connection lingers.
    #[tokio::test(start_paused = true)]
    async fn a_lingering_reader_has_given_its_slot_back() {
        let state = one_reader_slot_state();
        let (mut c, task) = duplex_session(state.clone());
        let reply =
            duplex_exchange(&mut c, &format!("{LIVE_SETUP}Connection: close\r\n\r\n")).await;
        assert!(reply.contains(" 200 "), "{reply}");
        assert_lingering_without_a_reader_slot(&state, &mut c, 1).await;
        let t = tokio::time::Instant::now();
        drop(c);
        task.await.unwrap().unwrap();
        assert_eq!(t.elapsed(), std::time::Duration::ZERO);
        assert_eq!(state.active_sessions.load(Ordering::Relaxed), 0);
    }

    /// A removal of a reader's old mount must not end it once it has been
    /// told of its new one, so the registry has the new one first: here the
    /// reply waits for the writer and is not on the wire yet.
    #[tokio::test(start_paused = true)]
    async fn the_registry_has_a_readers_new_mount_before_the_reply_names_it() {
        use crate::rtsp::server::mount::{MountEntry, MountKind, MountState};
        use tokio::io::AsyncWriteExt;
        let state = crate::rtsp::server::test_state();
        let [old, new] = ["/old", "/new"].map(|path| {
            let cfg = crate::rtsp::server::test_muxer_cfg();
            let mount = MountState::new(path, MountKind::Unicast, cfg, 8, state.ended()).unwrap();
            let entry = MountEntry::Local(mount);
            let mut mounts = state.mounts.lock().unwrap();
            mounts.insert(path.into(), entry.clone());
            entry
        });
        let setup = |path: &str, cseq: u32| {
            format!(
                "SETUP rtsp://127.0.0.1:8554{path}/trackID=0 RTSP/1.0\r\nCSeq: {cseq}\r\n\
                 Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
            )
        };
        let (mut c, _task) = duplex_session(state.clone());
        let reply = duplex_exchange(&mut c, &setup("/old", 1)).await;
        assert!(reply.starts_with("RTSP/1.0 200"), "{reply}");
        let entry = state.sessions.lock().unwrap()[0].clone();
        let is_on = |mount: &MountEntry| entry.set_up().as_ref().is_some_and(|s| s.is_on(mount));
        assert!(is_on(&old));

        let held = entry.writer.lock().await;
        c.write_all(setup("/new", 2).as_bytes()).await.unwrap();
        // The session's turns: the clock stands still, so no bound of its
        // reply can pass.
        for _ in 0..1_000 {
            if is_on(&new) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(is_on(&new), "the reply is waited for first");
        drop(held);
        let reply = read_responses(&mut c, 1).await;
        assert!(reply.starts_with("RTSP/1.0 200"), "{reply}");
        assert!(reply.contains("Cseq: 2\r\n"), "{reply}");
    }

    /// A reader refused at the cap (`453`) lingers like every closing reply;
    /// it never took a reader slot.
    #[tokio::test(start_paused = true)]
    async fn a_reader_refused_at_the_cap_lingers() {
        let state = one_reader_slot_state();
        let (mut holder, holder_task) = duplex_session(state.clone());
        let reply = duplex_exchange(&mut holder, &format!("{LIVE_SETUP}\r\n")).await;
        assert!(reply.contains(" 200 "), "{reply}");
        let (mut c, task) = duplex_session(state.clone());
        let reply = duplex_exchange(&mut c, &format!("{LIVE_SETUP}\r\n")).await;
        assert!(reply.contains(" 453 "), "{reply}");
        drop(holder);
        holder_task.await.unwrap().unwrap();
        assert_lingering_without_a_reader_slot(&state, &mut c, 1).await;
        drop(c);
        task.await.unwrap().unwrap();
        assert_eq!(state.active_sessions.load(Ordering::Relaxed), 0);
    }

    /// After the session's own cancel (`stop()`, `remove_mount`) a peer that
    /// never closes is read for `LINGER_BOUND` held to
    /// `graceful_shutdown_drain`: with the clock paused the session task
    /// ends that long after the cancel, the only timer it waits on.
    #[tokio::test(start_paused = true)]
    async fn the_cancel_exit_lingers_no_longer_than_the_drain() {
        use std::time::Duration;
        for (drain, lingers) in [
            (Duration::ZERO, Duration::ZERO),
            (Duration::from_millis(100), Duration::from_millis(100)),
            (Duration::from_secs(5), Duration::from_millis(250)),
        ] {
            let mut builder =
                crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
            builder.graceful_shutdown_drain(drain);
            let state = crate::rtsp::server::test_state_with(builder);
            let (c, task) = duplex_session(state.clone());
            let entry = registered_session(&state).await;
            let t0 = tokio::time::Instant::now();
            entry.cancel.cancel();
            task.await.unwrap().unwrap();
            let took = t0.elapsed();
            assert!(
                took >= lingers && took < lingers + Duration::from_millis(5),
                "drain {drain:?}: the session ended {took:?} after its cancel"
            );
            drop(c);
        }
    }

    /// The first session of `state` once its task has registered it.
    async fn registered_session(
        state: &Arc<ServerState>,
    ) -> Arc<crate::rtsp::server::ActiveSession> {
        for _ in 0..1_000 {
            if let Some(entry) = state.sessions.lock().unwrap().first().cloned() {
                return entry;
            }
            tokio::task::yield_now().await;
        }
        panic!("the session never registered");
    }

    /// Fire the hard cancel 30 ms into a linger that starts now, then check
    /// that the session task, still lingering when the cancel fired, ends
    /// within one hard-cancel poll of it and before the linger's bound.
    async fn assert_a_hard_cancel_ends_the_linger(
        state: &Arc<ServerState>,
        task: tokio::task::JoinHandle<Result<(), RtspServerError>>,
    ) {
        let lingering_since = tokio::time::Instant::now();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!task.is_finished(), "the connection did not linger");
        state.hard_cancel.cancel();
        let fired = tokio::time::Instant::now();
        task.await.unwrap().unwrap();
        assert!(
            fired.elapsed() <= crate::rtsp::server::HARD_CANCEL_POLL,
            "the linger ended {:?} after the hard cancel",
            fired.elapsed()
        );
        assert!(lingering_since.elapsed() < LINGER_BOUND);
    }

    /// A hard cancel fired while a connection lingers after a closing reply
    /// ends the linger within one poll.
    #[tokio::test(start_paused = true)]
    async fn a_hard_cancel_ends_a_closing_replys_linger_within_one_poll() {
        let state = crate::rtsp::server::test_state();
        let (mut c, task) = duplex_session(state.clone());
        let reply = duplex_exchange(
            &mut c,
            "OPTIONS rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(reply.contains(" 200 "), "{reply}");
        let mut chunk = [0u8; 1024];
        while c.read(&mut chunk).await.unwrap() > 0 {}
        assert_a_hard_cancel_ends_the_linger(&state, task).await;
        drop(c);
    }

    /// The same on the exit of the session's own cancel (`stop()`,
    /// `remove_mount`), with a drain longer than the linger's bound.
    #[tokio::test(start_paused = true)]
    async fn a_hard_cancel_ends_the_cancel_exits_linger_within_one_poll() {
        let mut builder =
            crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        builder.graceful_shutdown_drain(std::time::Duration::from_secs(5));
        let state = crate::rtsp::server::test_state_with(builder);
        let (c, task) = duplex_session(state.clone());
        registered_session(&state).await.cancel.cancel();
        assert_a_hard_cancel_ends_the_linger(&state, task).await;
        drop(c);
    }

    /// How a [`FailingWrite`] fails.
    #[derive(Clone, Copy, Debug)]
    enum WriteEnd {
        /// Every flush after the first `n` fails.
        FlushFailsAfter(usize),
        /// The shutdown fails.
        ShutdownFails,
        /// The shutdown never completes.
        ShutdownNeverCompletes,
    }

    /// What a [`FailingWrite`] was given.
    type Written = Arc<std::sync::Mutex<Vec<u8>>>;

    /// A session's write half that keeps every byte it is given and fails
    /// as its [`WriteEnd`] says.
    struct FailingWrite {
        end: WriteEnd,
        flushes: usize,
        written: Written,
    }

    impl AsyncWrite for FailingWrite {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.written.lock().unwrap().extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if let WriteEnd::FlushFailsAfter(n) = self.end
                && self.flushes >= n
            {
                return std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
            }
            self.flushes += 1;
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            match self.end {
                WriteEnd::FlushFailsAfter(_) => std::task::Poll::Ready(Ok(())),
                WriteEnd::ShutdownFails => {
                    std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
                }
                WriteEnd::ShutdownNeverCompletes => std::task::Poll::Pending,
            }
        }
    }

    /// A session task over a connection that reads from the returned duplex
    /// end and writes into a [`FailingWrite`]; the bytes it was given.
    fn failing_write_session(
        state: Arc<ServerState>,
        end: WriteEnd,
    ) -> (
        tokio::io::DuplexStream,
        Written,
        tokio::task::JoinHandle<Result<(), RtspServerError>>,
    ) {
        let (client, server_end) = tokio::io::duplex(1024);
        let written = Written::default();
        let write_half = FailingWrite {
            end,
            flushes: 0,
            written: written.clone(),
        };
        (
            client,
            written,
            spawn_session(state, server_end, write_half),
        )
    }

    /// Send `request`, whose reply ends the connection, over a write half
    /// that fails as `end` says, the peer's side staying open and silent:
    /// the session writes `status` and ends at once, without a linger.
    async fn assert_a_failed_close_does_not_linger(request: &str, end: WriteEnd, status: &str) {
        use tokio::io::AsyncWriteExt;
        let state = crate::rtsp::server::test_state();
        let (mut c, written, task) = failing_write_session(state.clone(), end);
        let t0 = tokio::time::Instant::now();
        c.write_all(request.as_bytes()).await.unwrap();
        task.await.unwrap().unwrap();
        assert_eq!(
            t0.elapsed(),
            std::time::Duration::ZERO,
            "{end:?}: the session ended {:?} after the request",
            t0.elapsed()
        );
        let written = String::from_utf8_lossy(&written.lock().unwrap()).into_owned();
        assert!(written.starts_with(status), "{end:?}: {written:?}");
        assert_eq!(state.active_sessions.load(Ordering::Relaxed), 0);
        drop(c);
    }

    /// A closing reply whose flush or shutdown fails is not lingered on.
    #[tokio::test(start_paused = true)]
    async fn a_closing_reply_that_fails_to_shut_does_not_linger() {
        for end in [WriteEnd::FlushFailsAfter(1), WriteEnd::ShutdownFails] {
            assert_a_failed_close_does_not_linger(
                "OPTIONS rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 1\r\nConnection: close\r\n\r\n",
                end,
                "RTSP/1.0 200 ",
            )
            .await;
        }
    }

    /// The same for the reply to an unparseable request with
    /// `Connection: close`.
    #[tokio::test(start_paused = true)]
    async fn an_unparseable_requests_close_that_fails_does_not_linger() {
        for end in [WriteEnd::FlushFailsAfter(1), WriteEnd::ShutdownFails] {
            assert_a_failed_close_does_not_linger(
                "FROB rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 1\r\nConnection: close\r\n\r\n",
                end,
                "RTSP/1.0 501 ",
            )
            .await;
        }
    }

    /// The same for a `413` whose write or shutdown fails.
    #[tokio::test(start_paused = true)]
    async fn a_413_that_fails_does_not_linger() {
        for end in [WriteEnd::FlushFailsAfter(0), WriteEnd::ShutdownFails] {
            assert_a_failed_close_does_not_linger(
                "OPTIONS rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 1\r\n\
                 Content-Length: 0\r\nContent-Length: 0\r\n\r\n",
                end,
                "RTSP/1.0 413 ",
            )
            .await;
        }
    }

    /// After the session's own cancel a shutdown that fails ends the session
    /// at once, and one that does not complete ends it at its bound: neither
    /// is followed by a linger.
    #[tokio::test(start_paused = true)]
    async fn the_cancel_exit_does_not_linger_after_a_failed_shutdown() {
        use std::time::Duration;
        for (end, ends_after) in [
            (WriteEnd::ShutdownFails, Duration::ZERO),
            (WriteEnd::ShutdownNeverCompletes, EXIT_SHUTDOWN_BOUND),
        ] {
            let mut builder =
                crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
            builder.graceful_shutdown_drain(Duration::from_secs(5));
            let state = crate::rtsp::server::test_state_with(builder);
            let (c, _, task) = failing_write_session(state.clone(), end);
            let entry = registered_session(&state).await;
            let t0 = tokio::time::Instant::now();
            entry.cancel.cancel();
            task.await.unwrap().unwrap();
            assert_eq!(
                t0.elapsed(),
                ends_after,
                "{end:?}: the session ended {:?} after its cancel",
                t0.elapsed()
            );
            drop(c);
        }
    }

    /// A request whose 60 KiB header and 300-byte body arrive one byte per
    /// read costs the session one search of the header and one reading of
    /// it for the body's length, not one of each per read.
    #[tokio::test(start_paused = true)]
    async fn a_dribbled_header_on_the_server_is_searched_linearly() {
        use crate::rtsp::message::scanned;
        let (mut c, _task) = duplex_session(crate::rtsp::server::test_state());
        let mut req =
            b"GET_PARAMETER rtsp://h/x RTSP/1.0\r\nCSeq: 7\r\nContent-Length: 300\r\nX-Pad: "
                .to_vec();
        req.resize(60 * 1024, b'v');
        req.extend_from_slice(b"\r\n\r\n");
        req.extend(std::iter::repeat_n(b'b', 300));
        let before = scanned::bytes();
        dribble(&mut c, &req).await;
        let r = read_responses(&mut c, 1).await;
        assert!(
            r.starts_with("RTSP/1.0 200") && r.contains("Cseq: 7\r\n"),
            "{r}"
        );
        let scanned = scanned::bytes() - before;
        assert!(
            scanned <= 2 * req.len() as u64,
            "{scanned} for {} bytes",
            req.len()
        );
    }

    /// RFC 7826 section 20.1: a header value may be continued on a line that
    /// begins with a space or a tab. The session reads a folded `CSeq` and
    /// a folded `Content-Length` as the unfolded ones, and frames the
    /// request behind by that length.
    #[tokio::test(start_paused = true)]
    async fn a_folded_request_header_is_read_by_the_server() {
        use tokio::io::AsyncWriteExt;
        let (mut c, _task) = duplex_session(crate::rtsp::server::test_state());
        c.write_all(
            b"GET_PARAMETER rtsp://h/x RTSP/1.0\r\nCSeq:\r\n 5\r\nContent-Length:\r\n\t4\r\n\r\nping\
              OPTIONS rtsp://h/x RTSP/1.0\r\nCSeq: 6\r\n\r\n",
        )
        .await
        .unwrap();
        let r = read_responses(&mut c, 2).await;
        let (a, b) = r.split_once("\r\n\r\n").unwrap();
        assert!(
            a.starts_with("RTSP/1.0 200") && a.contains("Cseq: 5"),
            "{r}"
        );
        assert!(
            b.starts_with("RTSP/1.0 200") && b.contains("Cseq: 6"),
            "{r}"
        );
    }

    /// What the session knows of a request that came in byte by byte ends
    /// with that request: the one behind it is framed from its own first
    /// byte and by its own length, whether it follows at once, behind an
    /// interleaved frame, or behind a request that was answered unparsed.
    #[tokio::test(start_paused = true)]
    async fn a_request_behind_a_dribbled_one_is_framed_from_its_own_start() {
        use tokio::io::AsyncWriteExt;
        let first: &[u8] =
            b"OPTIONS rtsp://h/x RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 40\r\n\r\n0123456789012345678901234567890123456789";
        let unparsed: &[u8] =
            b"SET_PARAMETER rtsp://h/x RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 40\r\n\r\n0123456789012345678901234567890123456789";
        let second: &[u8] = b"OPTIONS rtsp://h/x RTSP/1.0\r\nCSeq: 2\r\n\r\n";
        let frame: &[u8] = b"$\x00\x00\x08\r\n\r\n\r\n\r\n";
        for (row, head, between, status) in [
            ("at once", first, &b""[..], "200"),
            ("behind an interleaved frame", first, frame, "200"),
            ("behind an unparsed request", unparsed, &b""[..], "501"),
        ] {
            // The second request in the read that completes the first, and
            // in reads of its own.
            for together in [true, false] {
                let (mut c, _task) = duplex_session(crate::rtsp::server::test_state());
                let (last, rest) = head.split_last().unwrap();
                dribble(&mut c, rest).await;
                let mut tail = vec![*last];
                tail.extend_from_slice(between);
                tail.extend_from_slice(second);
                if together {
                    c.write_all(&tail).await.unwrap();
                } else {
                    dribble(&mut c, &tail).await;
                }
                let r = read_responses(&mut c, 2).await;
                let (a, b) = r.split_once("\r\n\r\n").unwrap();
                assert!(
                    a.starts_with(&format!("RTSP/1.0 {status}")) && a.contains("Cseq: 1"),
                    "{row}, together {together}: {r}"
                );
                assert!(
                    b.starts_with("RTSP/1.0 200") && b.contains("Cseq: 2"),
                    "{row}, together {together}: {r}"
                );
            }
        }
    }

    /// A read half that notes the room of each read it is offered.
    struct NotesRoom<R> {
        inner: R,
        offered: Arc<std::sync::Mutex<Vec<usize>>>,
    }

    impl<R: AsyncRead + Unpin> AsyncRead for NotesRoom<R> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.offered.lock().unwrap().push(buf.remaining());
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    /// A client of a session whose reads are noted.
    struct NotedSession {
        state: Arc<ServerState>,
        client: tokio::io::DuplexStream,
        offered: Arc<std::sync::Mutex<Vec<usize>>>,
    }

    impl NotedSession {
        /// On a server with a `/live` mount and a publish mount `/pub`.
        fn new() -> Self {
            use crate::rtsp::server::mount::MountEntry;
            let state = one_reader_slot_state();
            let mount = publish::mount::PublishMountState::new("/pub", 8, Default::default());
            let entry = MountEntry::Publish(mount);
            state.mounts.lock().unwrap().insert("/pub".into(), entry);
            let (client, server_end) = tokio::io::duplex(256 * 1024);
            let (inner, write_half) = tokio::io::split(server_end);
            let offered = Arc::default();
            let read_half = NotesRoom {
                inner,
                offered: Arc::clone(&offered),
            };
            spawn_session(state.clone(), read_half, write_half);
            Self {
                state,
                client,
                offered,
            }
        }

        async fn ask(&mut self, req: &str, status: &str) -> String {
            let r = duplex_exchange(&mut self.client, req).await;
            assert!(r.starts_with(&format!("RTSP/1.0 {status}")), "{req}: {r}");
            r
        }

        /// ANNOUNCE and SETUP on `/pub`, the media over `transport`; the
        /// session's id.
        async fn announce(&mut self, transport: &str) -> String {
            self.ask(&announce_request("/pub", SDP_MP2T), "200").await;
            let setup = format!(
                "SETUP rtsp://h/pub/streamid=0 RTSP/1.0\r\nCSeq: 2\r\n\
                 Transport: {transport};mode=record\r\n\r\n"
            );
            session_header(&self.ask(&setup, "200").await)
        }

        async fn in_session(&mut self, method: &str, path: &str, sid: &str, status: &str) {
            let req =
                format!("{method} rtsp://h{path} RTSP/1.0\r\nCSeq: 3\r\nSession: {sid}\r\n\r\n");
            self.ask(&req, status).await;
        }

        fn rule(&self, policy: crate::rtsp::server::mount_rules::MountPolicy) {
            let rule = crate::rtsp::server::mount_rules::MountRule::both(policy);
            self.state.mount_rules.set("/pub", rule).unwrap();
        }

        /// The room of every read the session makes from here on while it
        /// takes `bytes` and waits for more.
        async fn room_while_it_takes(&mut self, bytes: &[u8]) -> Vec<usize> {
            use tokio::io::AsyncWriteExt;
            self.offered.lock().unwrap().clear();
            self.client.write_all(bytes).await.unwrap();
            // The paused clock moves once the session waits.
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            std::mem::take(&mut self.offered.lock().unwrap())
        }

        async fn assert_reads_of(&mut self, room: usize, when: &str) {
            let frames = [&b"$\x00\x03\xe4"[..], &[0; 996]].concat().repeat(300);
            let offered = self.room_while_it_takes(&frames).await;
            assert!(offered.len() > 1, "{when}: {offered:?}");
            assert_eq!(offered.iter().max(), Some(&room), "{when}");
        }
    }

    const OVER_THE_CONNECTION: &str = "RTP/AVP/TCP;unicast;interleaved=0-1";

    /// More room a read is for the media of a publisher that sends it over
    /// the connection, and for nobody else.
    #[tokio::test(start_paused = true)]
    async fn only_media_over_the_connection_is_read_in_large_pieces() {
        let mut stranger = NotedSession::new();
        stranger.assert_reads_of(4096, "without a session").await;

        let mut reader = NotedSession::new();
        let setup = reader.ask(&format!("{LIVE_SETUP}\r\n"), "200").await;
        reader.assert_reads_of(4096, "a reader set up").await;
        let sid = session_header(&setup);
        reader.in_session("PLAY", "/live", &sid, "200").await;
        reader.assert_reads_of(4096, "a reader that plays").await;

        let mut udp = NotedSession::new();
        let sid = udp
            .announce("RTP/AVP;unicast;client_port=50000-50001")
            .await;
        udp.in_session("RECORD", "/pub", &sid, "200").await;
        udp.assert_reads_of(4096, "a publisher over UDP").await;

        let mut publisher = NotedSession::new();
        let sid = publisher.announce(OVER_THE_CONNECTION).await;
        publisher.assert_reads_of(4096, "before the RECORD").await;
        publisher.in_session("RECORD", "/pub", &sid, "200").await;
        publisher.assert_reads_of(65_536, "a publisher").await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_reads_are_small_again_once_the_publisher_has_ended() {
        use crate::rtsp::server::mount_rules::{MountPolicy, RefuseStatus};
        let mut c = NotedSession::new();
        for round in 0..2 {
            let sid = c.announce(OVER_THE_CONNECTION).await;
            c.in_session("RECORD", "/pub", &sid, "200").await;
            c.assert_reads_of(65_536, "recording").await;
            if round == 0 {
                c.rule(MountPolicy::Refuse(RefuseStatus::Forbidden));
                c.in_session("RECORD", "/pub", &sid, "403").await;
                c.assert_reads_of(4096, "refused on its own mount").await;
                c.rule(MountPolicy::Open);
            } else {
                // The connection ends too: what still comes is discarded.
                c.in_session("TEARDOWN", "/pub", &sid, "200").await;
                c.assert_reads_of(4096, "after the TEARDOWN").await;
            }
        }
    }

    /// The part of a frame that waits in front takes its share of the room:
    /// the buffer does not grow for a whole read behind it.
    #[tokio::test(start_paused = true)]
    async fn a_partial_frame_shares_the_room_of_a_read() {
        let mut c = NotedSession::new();
        let sid = c.announce(OVER_THE_CONNECTION).await;
        c.in_session("RECORD", "/pub", &sid, "200").await;
        let partial = [&b"$\x00\x03\xe4"[..], &[0; 496]].concat();
        let offered = c.room_while_it_takes(&partial).await;
        assert_eq!(offered.last(), Some(&(65_536 - 500)), "{offered:?}");
    }

    /// However full the buffer is, a read is offered the room of a small
    /// read: with less, a request would be taken in slivers.
    #[tokio::test(start_paused = true)]
    async fn a_nearly_full_buffer_is_still_offered_a_small_reads_room() {
        let mut c = NotedSession::new();
        let start = "OPTIONS rtsp://h/live RTSP/1.0\r\nCSeq: 1\r\nX: ";
        // One byte more than leaves a small read's room in 64 KiB.
        let head = format!("{start}{}", "a".repeat(61_441 - start.len()));
        let offered = c.room_while_it_takes(head.as_bytes()).await;
        assert!(offered.iter().all(|room| *room == 4096), "{offered:?}");
        c.ask("\r\n\r\n", "200").await;

        let mut p = NotedSession::new();
        let sid = p.announce(OVER_THE_CONNECTION).await;
        p.in_session("RECORD", "/pub", &sid, "200").await;
        let frame = [&b"$\x00\xff\xff"[..], &[0; 61_437]].concat();
        let offered = p.room_while_it_takes(&frame).await;
        assert!(offered.iter().all(|room| *room >= 4096), "{offered:?}");
    }

    fn session_header(r: &str) -> String {
        r.lines()
            .find_map(|l| l.strip_prefix("Session: "))
            .map(|v| v.split(';').next().unwrap().trim().to_owned())
            .unwrap_or_else(|| panic!("Session header in: {r}"))
    }

    /// Stop reading replies and pipeline GET_PARAMETERs until the server's
    /// reply write parks on the full duplex. Returns the feeder task (abort
    /// it at the end) and the read half the test keeps but never reads.
    fn park_reply_writes(
        client: tokio::io::DuplexStream,
        sid: String,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
    ) {
        use tokio::io::AsyncWriteExt;
        let (unread, mut w) = tokio::io::split(client);
        let feeder = tokio::spawn(async move {
            for cseq in 10..2_000u32 {
                let req = format!(
                    "GET_PARAMETER rtsp://h/pub RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {sid}\r\n\r\n"
                );
                if w.write_all(req.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        (feeder, unread)
    }

    /// A recording publisher that sends no media and stops reading replies
    /// loses its session at the publish idle timeout, not when the parked
    /// reply write reaches the post-SETUP bound (90 s at the default).
    #[tokio::test]
    async fn a_parked_reply_write_does_not_outlast_the_publish_idle_timeout() {
        use std::time::Duration;
        let timeout = Duration::from_millis(500);
        let (state, mount, mut c, task) = publish_idle_session(timeout).await;
        let r = duplex_exchange(&mut c, &announce_request("/pub", SDP_MP2T)).await;
        assert!(r.starts_with("RTSP/1.0 200"), "ANNOUNCE: {r}");
        let r = duplex_exchange(
            &mut c,
            "SETUP rtsp://h/pub/streamid=0 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record\r\n\r\n",
        )
        .await;
        assert!(r.starts_with("RTSP/1.0 200"), "SETUP: {r}");
        let sid = session_header(&r);
        let r = duplex_exchange(
            &mut c,
            &format!("RECORD rtsp://h/pub RTSP/1.0\r\nCSeq: 3\r\nSession: {sid}\r\n\r\n"),
        )
        .await;
        assert!(r.starts_with("RTSP/1.0 200"), "RECORD: {r}");

        let (feeder, _unread) = park_reply_writes(c, sid);
        let ended = tokio::time::timeout(
            tst_test_helpers::timing::scaled(Duration::from_secs(10)),
            task,
        )
        .await;
        feeder.abort();
        assert!(
            ended.is_ok(),
            "a parked reply write kept a media-less publisher past the publish idle timeout ({timeout:?})"
        );
        assert!(
            mount.publisher.lock().unwrap().info.is_none(),
            "the publisher slot was not released"
        );
        assert_eq!(
            state
                .active_sessions
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }

    /// Control: with UDP media arriving on its own sockets, a parked reply
    /// write does not end the publisher at the publish idle timeout; it keeps
    /// waiting, and the server cancel still ends it.
    #[tokio::test]
    async fn a_parked_reply_write_does_not_end_a_publisher_whose_media_flows() {
        use std::time::Duration;
        let timeout = tst_test_helpers::timing::scaled(Duration::from_millis(500));
        let (state, _mount, mut c, task) = publish_idle_session(timeout).await;
        let r = duplex_exchange(&mut c, &announce_request("/pub", SDP_MP2T)).await;
        assert!(r.starts_with("RTSP/1.0 200"), "ANNOUNCE: {r}");
        let media = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let p = media.local_addr().unwrap().port();
        let r = duplex_exchange(
            &mut c,
            &format!(
                "SETUP rtsp://h/pub/streamid=0 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP;unicast;client_port={p}-{};mode=record\r\n\r\n",
                p + 1
            ),
        )
        .await;
        assert!(r.starts_with("RTSP/1.0 200"), "SETUP: {r}");
        let server_rtp: u16 = r
            .split("server_port=")
            .nth(1)
            .and_then(|t| t.split('-').next())
            .and_then(|t| t.parse().ok())
            .unwrap_or_else(|| panic!("server_port in the SETUP answer: {r}"));
        let sid = session_header(&r);
        let r = duplex_exchange(
            &mut c,
            &format!("RECORD rtsp://h/pub RTSP/1.0\r\nCSeq: 3\r\nSession: {sid}\r\n\r\n"),
        )
        .await;
        assert!(r.starts_with("RTSP/1.0 200"), "RECORD: {r}");

        // Start the real-time media epoch (see the paused UDP test above).
        while PublishSession::now_ms() == 0 {
            std::hint::spin_loop();
        }
        let sender = {
            let media = media.clone();
            tokio::spawn(async move {
                for seq in 1..=u16::MAX {
                    let mut pkt = rtp_mp2t_packet(1);
                    pkt[2..4].copy_from_slice(&seq.to_be_bytes());
                    let _ = media.send_to(&pkt, ("127.0.0.1", server_rtp)).await;
                    tokio::time::sleep(timeout / 10).await;
                }
            })
        };

        let (feeder, _unread) = park_reply_writes(c, sid);
        tokio::time::sleep(timeout * 4).await;
        assert!(
            !task.is_finished(),
            "a parked reply write ended a publisher whose media kept flowing"
        );
        state.cancel_token.cancel();
        let ended = tokio::time::timeout(
            tst_test_helpers::timing::scaled(Duration::from_secs(5)),
            task,
        )
        .await;
        sender.abort();
        feeder.abort();
        assert!(ended.is_ok(), "the session ignored the server cancel");
    }

    /// Before SETUP, pipeline OPTIONS without pause on a duplex session and
    /// read the replies back 16 bytes every 100 ms until `stop_reading_at`
    /// (never stop when `None`). Returns how long after it opened the
    /// session ended, or panics if it was still open at 60 s. The next
    /// requests are always buffered when a reply write finishes, so the read
    /// is ready at every turn of the loop.
    async fn pipelined_options_closed_after(
        stop_reading_at: Option<std::time::Duration>,
    ) -> std::time::Duration {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        let state = crate::rtsp::server::test_state();
        let (client, task) = duplex_session(state.clone());
        let t0 = tokio::time::Instant::now();
        let (mut r, mut w) = tokio::io::split(client);
        let feeder = tokio::spawn(async move {
            for cseq in 1u32.. {
                let req = format!("OPTIONS rtsp://h/pub RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n");
                if w.write_all(req.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let mut replied = 0usize;
        while !task.is_finished() && t0.elapsed() < Duration::from_secs(60) {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if stop_reading_at.is_some_and(|t| t0.elapsed() >= t) {
                continue;
            }
            let mut few = [0u8; 16];
            if let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_millis(1), r.read(&mut few)).await
            {
                replied += n;
            }
        }
        let closed_at = t0.elapsed();
        feeder.abort();
        assert!(replied > 0, "the server never answered");
        assert!(
            task.is_finished(),
            "connection still open {closed_at:?} after it opened, with no SETUP"
        );
        assert_eq!(
            state
                .active_sessions
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the session slot was not released"
        );
        closed_at
    }

    /// A pre-SETUP peer that pipelines OPTIONS and keeps reading the replies
    /// slowly is closed at the admission deadline: the deadline holds
    /// without a timer having to win against a ready read.
    #[tokio::test(start_paused = true)]
    async fn pipelined_options_read_back_slowly_do_not_outlast_the_admission_deadline() {
        use std::time::Duration;
        let closed_at = pipelined_options_closed_after(None).await;
        assert!(
            closed_at >= Duration::from_secs(29) && closed_at <= Duration::from_secs(32),
            "closed {closed_at:?} after it opened; the admission deadline is 30 s"
        );
    }

    /// A pre-SETUP reply write parked when the peer stops reading ends at
    /// the admission deadline, not a full idle bound after it started.
    #[tokio::test(start_paused = true)]
    async fn a_reply_write_parked_before_setup_does_not_outlast_the_admission_deadline() {
        use std::time::Duration;
        let closed_at = pipelined_options_closed_after(Some(Duration::from_secs(25))).await;
        assert!(
            closed_at >= Duration::from_secs(29) && closed_at <= Duration::from_secs(32),
            "closed {closed_at:?} after it opened; the admission deadline is 30 s"
        );
    }

    /// A pre-SETUP peer that pipelines OPTIONS and reads every reply at once
    /// is closed once the admission deadline has passed, by the check before
    /// each request: its reads and its reply writes are ready at every turn,
    /// so no timer may be needed to end it. The clock jumps half a
    /// millisecond past the deadline, off a timer tick, so even a
    /// zero-length sleep (rounded up to the next tick) stays pending, and
    /// the test keeps the runtime busy so the paused clock never moves
    /// again. A sleep already armed when the clock jumps can still win its
    /// race and close a session, so several sessions run at once: each must
    /// end without any timer firing after the jump.
    #[tokio::test(start_paused = true)]
    async fn eagerly_read_pipelined_options_do_not_outlast_the_admission_deadline() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        const SESSIONS: usize = 16;
        let t0 = tokio::time::Instant::now();
        let mut peers = Vec::new();
        for _ in 0..SESSIONS {
            let state = crate::rtsp::server::test_state();
            let (client, task) = duplex_session(state.clone());
            let (mut r, mut w) = tokio::io::split(client);
            let feeder = tokio::spawn(async move {
                for cseq in 1u32.. {
                    let req = format!("OPTIONS rtsp://h/pub RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n");
                    if w.write_all(req.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
            let replied = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let reader = {
                let replied = replied.clone();
                tokio::spawn(async move {
                    let mut chunk = [0u8; 1024];
                    while let Ok(n @ 1..) = r.read(&mut chunk).await {
                        replied.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                    }
                })
            };
            peers.push((state, task, feeder, reader, replied));
        }
        // Let every session get going, then jump past the deadline.
        for _ in 0..1_000 {
            tokio::task::yield_now().await;
        }
        for (_, task, _, _, replied) in &peers {
            assert!(!task.is_finished(), "a session ended before the deadline");
            assert!(
                replied.load(std::sync::atomic::Ordering::Relaxed) > 0,
                "a session never answered"
            );
        }
        tokio::time::advance(READ_IDLE_TIMEOUT + Duration::from_micros(500)).await;
        let jumped_to = t0.elapsed();
        let start = std::time::Instant::now();
        let limit = tst_test_helpers::timing::scaled(Duration::from_secs(5));
        while !peers.iter().all(|p| p.1.is_finished()) && start.elapsed() < limit {
            tokio::task::yield_now().await;
        }
        let open = peers.iter().filter(|p| !p.1.is_finished()).count();
        assert_eq!(
            t0.elapsed(),
            jumped_to,
            "the paused clock moved after the jump"
        );
        for (_, _, feeder, reader, _) in &peers {
            feeder.abort();
            reader.abort();
        }
        assert_eq!(
            open, 0,
            "{open} of {SESSIONS} eagerly read pipelining sessions still open past the admission deadline"
        );
        for (state, ..) in &peers {
            assert_eq!(
                state
                    .active_sessions
                    .load(std::sync::atomic::Ordering::Relaxed),
                0,
                "a session slot was not released"
            );
        }
    }

    /// A recording publisher that sends no media but pipelines GET_PARAMETER
    /// keepalives and reads every reply loses its session at the publish
    /// idle timeout: requests never re-arm the window, and the window holds
    /// even when no timer gets to fire. The test keeps the runtime busy, so
    /// the paused clock never auto-advances, and it first moves the clock
    /// half a millisecond off a timer tick, so even a zero-length sleep
    /// (rounded up to the next tick) stays pending.
    #[tokio::test(start_paused = true)]
    async fn pipelined_keepalives_do_not_outlast_the_publish_idle_timeout() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        let timeout = Duration::from_millis(300);
        let (state, mount, mut c, task) = publish_idle_session(timeout).await;
        let r = duplex_exchange(&mut c, &announce_request("/pub", SDP_MP2T)).await;
        assert!(r.starts_with("RTSP/1.0 200"), "ANNOUNCE: {r}");
        let r = duplex_exchange(
            &mut c,
            "SETUP rtsp://h/pub/streamid=0 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record\r\n\r\n",
        )
        .await;
        assert!(r.starts_with("RTSP/1.0 200"), "SETUP: {r}");
        let sid = session_header(&r);
        let r = duplex_exchange(
            &mut c,
            &format!("RECORD rtsp://h/pub RTSP/1.0\r\nCSeq: 3\r\nSession: {sid}\r\n\r\n"),
        )
        .await;
        assert!(r.starts_with("RTSP/1.0 200"), "RECORD: {r}");
        tokio::time::advance(Duration::from_micros(500)).await;

        let (mut r, mut w) = tokio::io::split(c);
        let feeder = tokio::spawn(async move {
            for cseq in 10u32.. {
                let req = format!(
                    "GET_PARAMETER rtsp://h/pub RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {sid}\r\n\r\n"
                );
                if w.write_all(req.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let reader = tokio::spawn(async move {
            let mut chunk = [0u8; 1024];
            while matches!(r.read(&mut chunk).await, Ok(n) if n > 0) {}
        });
        // `idle_for` reads a real-time clock: wait in real time, yielding so
        // the paused tokio clock stays where it is.
        let start = std::time::Instant::now();
        let limit = tst_test_helpers::timing::scaled(Duration::from_secs(5));
        while !task.is_finished() && start.elapsed() < limit {
            tokio::task::yield_now().await;
        }
        feeder.abort();
        reader.abort();
        assert!(
            task.is_finished(),
            "pipelined keepalives kept a media-less publisher past the publish idle timeout ({timeout:?})"
        );
        assert!(
            mount.publisher.lock().unwrap().info.is_none(),
            "the publisher slot was not released"
        );
        assert_eq!(
            state
                .active_sessions
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }

    /// A UDP reader's session with nothing playing, served over an in-memory
    /// connection, and a second handle on its RTCP socket: what a test
    /// reads there is what the session loop has not taken.
    struct UdpReader {
        state: Arc<ServerState>,
        client: tokio::io::DuplexStream,
        rtcp: std::net::UdpSocket,
        ssrc: u32,
        /// Set to make the session's read half a [`Trickle`].
        trickle: Arc<std::sync::atomic::AtomicBool>,
        /// The bytes the trickle has handed out.
        trickled: Arc<std::sync::atomic::AtomicUsize>,
        task: tokio::task::JoinHandle<Result<Option<std::time::Duration>, RtspServerError>>,
    }

    /// The connection's read half until `on` is set; from then a reader
    /// that is ready at every poll and hands out one byte a read, the next
    /// byte of a header value that never ends.
    struct Trickle<R> {
        inner: R,
        on: Arc<std::sync::atomic::AtomicBool>,
        handed_out: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl<R: AsyncRead + Unpin> AsyncRead for Trickle<R> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            use std::sync::atomic::Ordering::Relaxed;
            if self.on.load(Relaxed) {
                buf.put_slice(b"a");
                self.handed_out.fetch_add(1, Relaxed);
                return std::task::Poll::Ready(Ok(()));
            }
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl UdpReader {
        /// The session has answered one request when this returns, so it
        /// waits in its loop with a whole idle bound ahead.
        async fn start() -> Self {
            use crate::rtsp::transport_negotiation::RtspTransportKind;
            let state = crate::rtsp::server::test_state();
            let peer: SocketAddr = "127.0.0.1:40000".parse().unwrap();
            let bind = || {
                let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                socket.set_nonblocking(true).unwrap();
                socket
            };
            let rtcp = bind();
            let taken_by_the_session = rtcp.try_clone().unwrap();
            let rtp = ReaderRtp::new();
            let ssrc = rtp.ssrc;
            let mut session = ServerSessionState::new();
            session.peer_addr = peer;
            session.set_role(Role::Reader(ReaderSession {
                session_id: "s".into(),
                mount_path: "/live".into(),
                mount: MountIdentity::none(),
                setup_uri: "rtsp://h/live".into(),
                transport: ReaderTransport::Udp {
                    sockets: (
                        Arc::new(tokio::net::UdpSocket::from_std(bind()).unwrap()),
                        Arc::new(tokio::net::UdpSocket::from_std(taken_by_the_session).unwrap()),
                    ),
                    negotiated: TransportResponse {
                        kind: RtspTransportKind::Udp,
                        client_port: Some((5000, 5001)),
                        interleaved: None,
                        mode: None,
                        rtp_avp: true,
                        multicast: false,
                    },
                },
                playback: Playback::Ready,
                rtp,
            }));
            let (mut client, server_end) = tokio::io::duplex(1024);
            let (read_half, write_half) = tokio::io::split(server_end);
            let trickle = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let trickled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut read_half = Trickle {
                inner: read_half,
                on: trickle.clone(),
                handed_out: trickled.clone(),
            };
            let writer = session_writer(write_half);
            let entry = crate::rtsp::server::register_session(&state, peer, writer.clone());
            let task = tokio::spawn({
                let state = state.clone();
                async move {
                    serve_requests(state, peer, entry, session, &mut read_half, writer, None).await
                }
            });
            let r = duplex_exchange(
                &mut client,
                "OPTIONS rtsp://h/live RTSP/1.0\r\nCSeq: 1\r\n\r\n",
            )
            .await;
            assert!(r.starts_with("RTSP/1.0 200"), "OPTIONS: {r}");
            Self {
                state,
                client,
                rtcp,
                ssrc,
                trickle,
                trickled,
                task,
            }
        }

        fn idle_bound(&self) -> std::time::Duration {
            post_setup_idle_bound(self.state.builder.session_timeout)
        }

        /// Send `datagram` to the session's RTCP socket from this host.
        fn send(&self, datagram: &[u8]) {
            let from = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            from.send_to(datagram, self.rtcp.local_addr().unwrap())
                .unwrap();
        }

        /// How many datagrams still wait on the RTCP socket, given up to a
        /// second of real time for `expected` of them to have arrived.
        fn waiting(&self, expected: usize) -> usize {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            let mut waiting = 0;
            let mut datagram = [0u8; 256];
            loop {
                while self.rtcp.recv_from(&mut datagram).is_ok() {
                    waiting += 1;
                }
                if waiting >= expected || std::time::Instant::now() >= deadline {
                    return waiting;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }

    /// Not RTCP at all.
    const NOT_LIVENESS: [u8; 64] = [0xFF; 64];

    /// How often a test below plays its case, each time on a session of its
    /// own. A session that left the datagram arm or the read arm of its
    /// loop on once its wait is over would still end, when the timer arm is
    /// drawn among the ready ones, and so would pass a round by lot: 11
    /// times in 36 where one datagram is allowed for, once in 3 for the
    /// read arm. This many rounds leave that less than one chance in a
    /// hundred billion.
    const ROUNDS: usize = 24;

    /// Move the paused clock on by `by` without a turn of the runtime: a
    /// task that was already woken runs next and finds the time gone while
    /// none of its timers has fired, as on a worker thread that was busy.
    /// Half a millisecond off a timer tick, so that a zero-length sleep
    /// made afterwards would not be ready at once either.
    async fn time_passes_before_the_next_task_runs(by: std::time::Duration) {
        let by = by + std::time::Duration::from_micros(500);
        // `advance` moves the clock at its first poll and then only yields.
        let mut advance = std::pin::pin!(tokio::time::advance(by));
        std::future::poll_fn(|cx| {
            let _ = advance.as_mut().poll(cx);
            std::task::Poll::Ready(())
        })
        .await
    }

    /// Datagrams on a UDP reader's RTCP socket that are not liveness
    /// postpone nothing: with the idle bound passed and such datagrams
    /// waiting, the session takes at most one of them and ends. Before, it
    /// took every one of them first, each making it wait anew, so whoever
    /// kept one waiting kept the session.
    #[tokio::test(start_paused = true)]
    async fn datagrams_that_are_not_liveness_do_not_postpone_the_idle_close() {
        const WAITING: usize = 32;
        for _ in 0..ROUNDS {
            let mut r = UdpReader::start().await;
            // One wakes the session's task. This task runs first: the others
            // are sent and the bound passes before the session takes any.
            r.send(&NOT_LIVENESS);
            tokio::task::yield_now().await;
            for _ in 0..WAITING {
                r.send(&NOT_LIVENESS);
            }
            time_passes_before_the_next_task_runs(r.idle_bound()).await;
            tokio::time::timeout(std::time::Duration::from_secs(1), &mut r.task)
                .await
                .expect("the session outlived its idle bound")
                .unwrap()
                .unwrap();
            let waiting = r.waiting(WAITING);
            assert!(
                waiting + 1 >= WAITING,
                "of {WAITING} datagrams that waited when the idle bound had passed the session took all but {waiting}"
            );
        }
    }

    /// Nor do they postpone the deadline of a request in progress, which
    /// runs from the request's first byte: a later byte of it has moved the
    /// idle bound here, so only that deadline has passed.
    #[tokio::test(start_paused = true)]
    async fn datagrams_that_are_not_liveness_do_not_postpone_a_requests_deadline() {
        const WAITING: usize = 32;
        for _ in 0..ROUNDS {
            let mut r = UdpReader::start().await;
            let bound = r.idle_bound();
            r.client
                .write_all(b"OPTIONS rtsp://h/live RTSP/1.0\r\n")
                .await
                .unwrap();
            tokio::task::yield_now().await;
            tokio::time::advance(bound / 2).await;
            r.client.write_all(b"CSeq: 2\r\n").await.unwrap();
            tokio::task::yield_now().await;
            r.send(&NOT_LIVENESS);
            tokio::task::yield_now().await;
            for _ in 0..WAITING {
                r.send(&NOT_LIVENESS);
            }
            time_passes_before_the_next_task_runs(bound / 2).await;
            tokio::time::timeout(bound / 4, &mut r.task)
                .await
                .expect("the session outlived its request's deadline")
                .unwrap()
                .unwrap();
            let waiting = r.waiting(WAITING);
            assert!(
                waiting + 1 >= WAITING,
                "of {WAITING} datagrams that waited when the request's deadline had passed the session took all but {waiting}"
            );
        }
    }

    /// Before the idle bound such datagrams are taken and end nothing.
    #[tokio::test(start_paused = true)]
    async fn datagrams_that_are_not_liveness_end_no_session_before_its_idle_bound() {
        let mut r = UdpReader::start().await;
        for _ in 0..8 {
            r.send(&NOT_LIVENESS);
        }
        tokio::time::advance(r.idle_bound() / 2).await;
        let reply = duplex_exchange(
            &mut r.client,
            "OPTIONS rtsp://h/live RTSP/1.0\r\nCSeq: 2\r\n\r\n",
        )
        .await;
        assert!(reply.starts_with("RTSP/1.0 200"), "OPTIONS: {reply}");
        assert!(!r.task.is_finished());
    }

    /// A receiver report on `ssrc`: liveness for the session that sends as it.
    fn report_on(ssrc: u32) -> Vec<u8> {
        crate::rtcp::ReceiverReport {
            ssrc: 7,
            report_blocks: vec![crate::rtcp::ReportBlock {
                ssrc,
                fraction_lost: 0,
                cumulative_lost: 0,
                extended_highest_seq: 1,
                jitter: 0,
                last_sr: 0,
                delay_since_last_sr: 0,
            }],
        }
        .encode()
        .unwrap()
    }

    /// A report on the session's stream that the session takes only once
    /// its wait has run out still keeps the session, for a whole bound from
    /// then: it came before the session was ended. Linux only: the test
    /// needs the report's arrival to have woken the session's task by the
    /// runtime's next turn.
    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn a_report_taken_once_the_wait_has_run_out_still_keeps_the_session() {
        let mut r = UdpReader::start().await;
        // When the session last heard its client on the connection.
        let heard = tokio::time::Instant::now();
        let bound = r.idle_bound();
        tokio::time::advance(bound / 2).await;
        r.send(&report_on(r.ssrc));
        tokio::task::yield_now().await;
        time_passes_before_the_next_task_runs(bound / 2).await;
        assert!(
            tokio::time::timeout(bound / 4, &mut r.task).await.is_err(),
            "a report that waited when the idle bound had passed did not keep the session"
        );
        r.task.await.unwrap().unwrap();
        assert!(
            heard.elapsed() >= 2 * bound,
            "the session ended {:?} after it was last heard on its connection: the report \
             was taken before the wait had run out, so this test did not make its case",
            heard.elapsed()
        );
    }

    /// A report is liveness for an idle connection only: with a request in
    /// progress whose deadline has passed, reports that wait postpone
    /// nothing either.
    #[tokio::test(start_paused = true)]
    async fn reports_do_not_postpone_a_requests_deadline() {
        const WAITING: usize = 32;
        for _ in 0..ROUNDS {
            let mut r = UdpReader::start().await;
            let bound = r.idle_bound();
            let report = report_on(r.ssrc);
            r.client
                .write_all(b"OPTIONS rtsp://h/live RTSP/1.0\r\n")
                .await
                .unwrap();
            tokio::task::yield_now().await;
            r.send(&report);
            tokio::task::yield_now().await;
            for _ in 0..WAITING {
                r.send(&report);
            }
            time_passes_before_the_next_task_runs(bound).await;
            tokio::time::timeout(bound / 4, &mut r.task)
                .await
                .expect("the session outlived its request's deadline")
                .unwrap()
                .unwrap();
            let waiting = r.waiting(WAITING);
            assert!(
                waiting + 1 >= WAITING,
                "of {WAITING} reports that waited when the request's deadline had passed the session took all but {waiting}"
            );
        }
    }

    /// Bytes that complete no request do not postpone its deadline: the
    /// session reads once more at most after the deadline has passed.
    #[tokio::test(start_paused = true)]
    async fn bytes_that_complete_no_request_do_not_postpone_its_deadline() {
        let mut r = UdpReader::start().await;
        r.client
            .write_all(b"OPTIONS rtsp://h/live RTSP/1.0\r\n")
            .await
            .unwrap();
        tokio::task::yield_now().await;
        time_passes_before_the_next_task_runs(r.idle_bound()).await;
        let mut taken = 0;
        while taken < 8 && r.client.write_all(b"X").await.is_ok() {
            taken += 1;
            tokio::task::yield_now().await;
        }
        assert!(
            r.task.is_finished(),
            "the session read {taken} times after its request's deadline had passed and goes on"
        );
    }

    /// Nor is a byte read by a pass that begins after the deadline, with
    /// the connection ready at every poll: the pass that was waiting when
    /// the deadline passed takes one byte, the next one ends the session.
    #[tokio::test(start_paused = true)]
    async fn no_pass_that_begins_after_a_requests_deadline_reads_a_byte() {
        use std::sync::atomic::Ordering::Relaxed;
        for _ in 0..ROUNDS {
            let mut r = UdpReader::start().await;
            let bound = r.idle_bound();
            r.client
                .write_all(b"OPTIONS rtsp://h/live RTSP/1.0\r\nX-A: ")
                .await
                .unwrap();
            tokio::task::yield_now().await;
            // From here the read half is always ready; the byte written
            // wakes the session's task, which runs after this one.
            r.trickle.store(true, Relaxed);
            r.client.write_all(b"a").await.unwrap();
            time_passes_before_the_next_task_runs(bound).await;
            tokio::time::timeout(bound / 4, &mut r.task)
                .await
                .expect("the session outlived its request's deadline")
                .unwrap()
                .unwrap();
            let read = r.trickled.load(Relaxed);
            assert!(
                read <= 1,
                "the session read {read} bytes after its request's deadline had passed"
            );
        }
    }

    /// A reference model of the session lifecycle, written from what the
    /// handlers do today, and a property test that drives random request
    /// sequences through `dispatch` and compares every response status and
    /// the session's observable fields against it.
    mod lifecycle_model {
        use super::*;
        use crate::rtsp::server::mount::{MountEntry, MountKind, MountState};
        use crate::rtsp::server::publish::mount::PublishMountState;
        use crate::rtsp::server::{test_muxer_cfg, test_state};
        use proptest::prelude::*;

        const SDP_MP2T: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=control:streamid=0\r\n";

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Mount {
            /// A muxer-backed mount that only readers use.
            Live,
            /// A publish mount: one publisher, and readers of the re-served bytes.
            Pub,
        }

        impl Mount {
            fn path(self) -> &'static str {
                match self {
                    Mount::Live => "/live",
                    Mount::Pub => "/pub",
                }
            }
        }

        #[derive(Clone, Copy, Debug)]
        enum Call {
            Options,
            Describe,
            SetupReader,
            SetupRecord,
            Play,
            Pause,
            Teardown,
            Announce,
            Record,
            GetParameter,
        }

        /// What the request's `Session:` header carries.
        #[derive(Clone, Copy, Debug)]
        enum Sess {
            Absent,
            /// The id this session was given, when it has one.
            Echo,
            Wrong,
        }

        /// The session's lifecycle position. `mount` is the mount the
        /// session's `mount_path` names.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Model {
            Init,
            Described,
            ReaderSetup {
                mount: Mount,
            },
            Playing {
                mount: Mount,
            },
            Paused {
                mount: Mount,
            },
            Announced {
                mount: Mount,
            },
            PublisherSetup {
                mount: Mount,
            },
            Recording {
                mount: Mount,
            },
            /// After a TEARDOWN: the connection closes, so no request follows.
            Closed,
        }

        /// The status `call` draws in `model`, and the position it leaves.
        fn expect(model: Model, call: Call, at: Mount, wrong_sid: bool) -> (u16, Model) {
            use Model::*;
            let publisher = matches!(
                model,
                Announced { .. } | PublisherSetup { .. } | Recording { .. }
            );
            let has_session = matches!(model, ReaderSetup { .. } | Playing { .. } | Paused { .. });
            // A `Session` header that names another session than the
            // connection's (or any, on a connection without one) is refused
            // before the method's handler runs, and changes nothing.
            if wrong_sid
                && matches!(
                    call,
                    Call::Play | Call::Pause | Call::Record | Call::Teardown | Call::GetParameter
                )
            {
                return (454, model);
            }
            // A publisher's SETUP naming another mount answers like a
            // missing mount.
            if let (
                Call::SetupReader | Call::SetupRecord,
                Announced { mount: m } | PublisherSetup { mount: m } | Recording { mount: m },
            ) = (call, model)
                && m != at
            {
                return (404, model);
            }
            match call {
                Call::Options | Call::GetParameter => (200, model),
                Call::Describe => (200, if model == Init { Described } else { model }),
                Call::Teardown => (200, Closed),
                Call::Announce => {
                    if publisher || has_session {
                        (455, model)
                    } else if at == Mount::Live {
                        (461, model)
                    } else {
                        (200, Announced { mount: at })
                    }
                }
                Call::SetupReader => {
                    if publisher {
                        (455, model)
                    } else if matches!(model, Playing { .. } | Paused { .. }) {
                        // A SETUP cannot re-point a reader that is playing
                        // or paused: the running fanout would keep serving
                        // the old mount.
                        (455, model)
                    } else {
                        (200, ReaderSetup { mount: at })
                    }
                }
                Call::SetupRecord => {
                    if at == Mount::Live {
                        (461, model)
                    } else {
                        match model {
                            Announced { .. } => (200, PublisherSetup { mount: at }),
                            PublisherSetup { .. } | Recording { .. } => {
                                (if wrong_sid { 454 } else { 455 }, model)
                            }
                            _ => (455, model),
                        }
                    }
                }
                Call::Play => {
                    if publisher {
                        (455, model)
                    } else {
                        match model {
                            ReaderSetup { mount } | Playing { mount } | Paused { mount } => {
                                (200, Playing { mount })
                            }
                            _ => (454, model),
                        }
                    }
                }
                Call::Pause => match model {
                    ReaderSetup { mount } | Playing { mount } | Paused { mount } => {
                        (200, Paused { mount })
                    }
                    PublisherSetup { .. } | Recording { .. } => (200, model),
                    _ => (454, model),
                },
                Call::Record => match model {
                    PublisherSetup { mount } | Recording { mount } => (200, Recording { mount }),
                    _ => (455, model),
                },
            }
        }

        fn request(call: Call, at: Mount, sess: Sess, session: &ServerSessionState) -> RtspRequest {
            use crate::rtsp::message::RtspMethod as M;
            let (method, uri) = match call {
                Call::Options => (M::Options, format!("rtsp://h{}", at.path())),
                Call::Describe => (M::Describe, format!("rtsp://h{}", at.path())),
                Call::SetupReader | Call::SetupRecord => {
                    (M::Setup, format!("rtsp://h{}/streamid=0", at.path()))
                }
                Call::Play => (M::Play, format!("rtsp://h{}", at.path())),
                Call::Pause => (M::Pause, format!("rtsp://h{}", at.path())),
                Call::Teardown => (M::Teardown, format!("rtsp://h{}", at.path())),
                Call::Announce => (M::Announce, format!("rtsp://h{}", at.path())),
                Call::Record => (M::Record, format!("rtsp://h{}", at.path())),
                Call::GetParameter => (M::GetParameter, format!("rtsp://h{}", at.path())),
            };
            let mut r = RtspRequest::new(method, uri, crate::url::RtspVersion::V1_0);
            r.headers.insert("cseq".into(), "1".into());
            match call {
                Call::SetupReader => {
                    r.headers.insert(
                        "transport".into(),
                        "RTP/AVP/TCP;unicast;interleaved=0-1".into(),
                    );
                }
                Call::SetupRecord => {
                    r.headers.insert(
                        "transport".into(),
                        "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".into(),
                    );
                }
                Call::Announce => {
                    r.headers
                        .insert("content-type".into(), "application/sdp".into());
                    r.body = bytes::Bytes::from(SDP_MP2T);
                }
                _ => {}
            }
            match sess {
                Sess::Absent => {}
                Sess::Echo => {
                    if let Some(id) = session.session_id() {
                        r.headers.insert("session".into(), id.to_owned());
                    }
                }
                Sess::Wrong => {
                    r.headers.insert("session".into(), "not-the-id".into());
                }
            }
            r
        }

        /// The session fields `model` implies.
        fn check_fields(model: Model, s: &ServerSessionState) -> Result<(), TestCaseError> {
            use Model::*;
            let (id, path, fanout, publish, recording) = match model {
                Init | Described | Closed => (false, None, false, false, false),
                ReaderSetup { mount } | Paused { mount } => {
                    (true, Some(mount.path()), false, false, false)
                }
                Playing { mount } => (true, Some(mount.path()), true, false, false),
                Announced { .. } => (false, None, false, true, false),
                PublisherSetup { mount } => (true, Some(mount.path()), false, true, false),
                Recording { mount } => (true, Some(mount.path()), false, true, true),
            };
            prop_assert_eq!(s.session_id().is_some(), id, "session_id in {:?}", model);
            prop_assert_eq!(s.mount_path(), path, "mount_path in {:?}", model);
            prop_assert_eq!(s.is_playing(), fanout, "fanout in {:?}", model);
            prop_assert_eq!(s.publisher().is_some(), publish, "publish in {:?}", model);
            if let Some(p) = s.publisher() {
                prop_assert_eq!(p.recording, recording, "recording in {:?}", model);
            }
            Ok(())
        }

        fn run(calls: &[(Call, Mount, Sess)]) -> Result<(), TestCaseError> {
            let state = test_state();
            {
                let mut mounts = state.mounts.lock().unwrap();
                let live = MountState::new(
                    "/live",
                    MountKind::Unicast,
                    test_muxer_cfg(),
                    8,
                    state.ended(),
                )
                .unwrap();
                mounts.insert("/live".into(), MountEntry::Local(live));
                let publish = PublishMountState::new("/pub", 8, Default::default());
                mounts.insert("/pub".into(), MountEntry::Publish(publish));
            }
            let mut session = ServerSessionState::new();
            session.writer = Some(session_writer(tokio::io::sink()));
            let mut model = Model::Init;
            let mut trail = Vec::new();
            for &(call, at, sess) in calls {
                trail.push((call, at, sess));
                let req = request(call, at, sess, &session);
                let wrong_sid = matches!(sess, Sess::Wrong);
                let (want, next) = expect(model, call, at, wrong_sid);
                let got = dispatch(&req, &state, &mut session).status;
                prop_assert_eq!(
                    got,
                    want,
                    "status of {:?} in {:?}; sequence so far {:?}",
                    (call, at, sess),
                    model,
                    trail
                );
                model = next;
                if model == Model::Closed {
                    // The connection closes after a TEARDOWN: every field is clear.
                    check_fields(model, &session)?;
                    break;
                }
                check_fields(model, &session)?;
            }
            Ok(())
        }

        fn call() -> impl Strategy<Value = Call> {
            prop_oneof![
                2 => Just(Call::Options),
                2 => Just(Call::Describe),
                4 => Just(Call::SetupReader),
                3 => Just(Call::SetupRecord),
                4 => Just(Call::Play),
                3 => Just(Call::Pause),
                1 => Just(Call::Teardown),
                3 => Just(Call::Announce),
                3 => Just(Call::Record),
                2 => Just(Call::GetParameter),
            ]
        }

        fn at() -> impl Strategy<Value = Mount> {
            prop_oneof![Just(Mount::Live), Just(Mount::Pub)]
        }

        fn sess() -> impl Strategy<Value = Sess> {
            prop_oneof![
                3 => Just(Sess::Absent),
                3 => Just(Sess::Echo),
                1 => Just(Sess::Wrong),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(2048))]

            #[test]
            fn requests_follow_the_lifecycle_model(
                calls in proptest::collection::vec((call(), at(), sess()), 1..=12),
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async { run(&calls) })?;
            }
        }
    }
}
