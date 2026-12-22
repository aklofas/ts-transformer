//! The RTSP client's one I/O thread. It owns the control socket and the
//! engine, and sleeps until the socket can be read or written, a command
//! arrives or the engine's next deadline, so a request is never queued
//! behind a blocked read or a stalled write.

use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use mio::{Events, Interest, Poll, Token, Waker};
use tst_core::cancel::FlagCancel;
use tst_core::transport::EndReason;
use tst_pipeline::ending::Ending;

use super::CONTROL_WRITE_TIMEOUT;
use super::engine::{
    ClientEngine, Cnonce, Event, MAX_ROUTES, PushPhase, ReplyOutcome, RequestSpec, RouteId,
    StreamEnd, TxnId,
};
use super::life::{LaterLife, SessionLife};
use super::media_queue::{MEDIA_WATERMARK, MediaQueue, MediaWaitEnd};
use super::stream::{ReadState, Stream};
use crate::error::RtspError;
use crate::rtcp::ingest::SrAnchor;
use crate::rtcp::reception::{
    PublishedReception, Reporter, next_report_in, receiver_report_compound,
};
use crate::rtcp::sender::random_cname;
use crate::rtcp::stats::RtcpStats;
use crate::rtsp::message::RtspMethod;
use crate::transport::{SourcePins, TakenSsrc, ingest_rtcp_packet};

const SOCKET: Token = Token(0);
const WAKE: Token = Token(1);
/// The UDP RTCP socket of a session's media `n` is watched under
/// `Token(UDP_RTCP + n)`.
const UDP_RTCP: usize = 2;

/// At most this many datagrams are read from one UDP session's RTCP socket
/// in one pass of the loop, which then serves the control connection: a
/// flood on that port cannot hold a reply back.
const RTCP_DATAGRAMS_PER_PASS: usize = 64;

/// The largest UDP payload: a datagram is never cut short by the buffer.
const RTCP_DATAGRAM_MAX: usize = 65_535;

const COMMAND_QUEUE_BOUND: usize = 8;

/// Bounded depth of the media (RTP) queue the facade makes at every
/// SETUP of a receiving session: an interleaved reply puts it to use.
///
/// An interleaved frame body is capped at 65535 bytes by the
/// `$<ch><len_be16>` framing, but a normal TS bundle is `DEFAULT_PKT_SIZE`
/// (1316) bytes. A depth of 1024 gives a generous jitter buffer for a
/// live consumer while bounding retained memory to ~1.3 MiB in the normal
/// case (and capping the pathological all-max-frames case at ~64 MiB). On
/// overflow the thread drops the newest frame (live-stream convention) and
/// counts it in `media_dropped`: it never blocks, so a slow consumer
/// cannot wedge the control connection.
pub(crate) const DATA_QUEUE_BOUND: usize = 1024;

const THREAD_NAME: &str = "tst-rtsp-client";

const ROUTE_MISMATCH: &str = "a request's sinks and its SETUP name different routes";

/// Where RTCP reports from a route's interleaved RTCP channel are counted.
pub(crate) struct RtcpSink {
    pub stats: Arc<Mutex<RtcpStats>>,
    pub ssrc: u32,
    /// The SSRC the route's MPEG-TS receiver has taken, which the route's
    /// sender-report anchor follows; it stays empty on a route no such
    /// receiver reads.
    pub taken_ssrc: TakenSsrc,
}

/// Where the frames of the route a SETUP asks for go once its reply
/// installs the channel pair.
pub(crate) struct RouteSpec {
    pub id: RouteId,
    /// The queue for whole RTP packets; `None` for a route this side
    /// sends on.
    pub inbound_media: Option<mpsc::SyncSender<Bytes>>,
    pub inbound_rtcp: RtcpSink,
}

/// A UDP session's RTCP socket, handed to the thread once the session's
/// SETUP reply is accepted. The thread reads it until the session ends or
/// the client does, takes datagrams only from `pin`'s addresses (`None`:
/// from any; the port is not compared) and counts the rest into `rtcp`;
/// from it, it sends receiver reports made from `reception` to
/// `report_to`.
pub(crate) struct UdpRtcpSpec {
    /// The media's number in its session (the n-th SETUP URI is media n).
    pub media: usize,
    pub socket: std::net::UdpSocket,
    pub rtcp: RtcpSink,
    pub pin: Option<SourcePins>,
    /// Where the session's receiver publishes the reception statistics of
    /// the source it hands out.
    pub reception: Arc<PublishedReception>,
    /// The server's RTCP address; `None` when the SETUP reply names no
    /// `server_port`, and then the session sends no report.
    pub report_to: Option<SocketAddr>,
}

pub(crate) enum Command {
    /// A caller request. It replaces a request still waiting, whose
    /// `progress` is dropped without a `Done`.
    ///
    /// `route` goes with a SETUP whose spec names the same route: the
    /// thread holds it with the request, so it is in place before the reply
    /// can be read, and frames that arrive with the reply reach it. It
    /// replaces the route's earlier sinks when the reply installs a channel
    /// pair; a reply that installs none, an error and a replaced request
    /// drop it.
    Request {
        spec: RequestSpec,
        route: Option<RouteSpec>,
        reply_deadline: Option<Instant>,
        progress: mpsc::Sender<Progress>,
    },
    EnableKeepalive(Option<Duration>),
    /// A UDP session's RTCP socket. It takes the place of the one handed
    /// over for the same media, which is closed.
    UdpRtcp(UdpRtcpSpec),
    /// Sends back the media number and the report address of each UDP
    /// RTCP socket the thread holds.
    #[cfg(test)]
    UdpRtcpState(mpsc::Sender<Vec<(usize, Option<SocketAddr>)>>),
}

/// A caller request's progress. `Written` comes at most once and never
/// after `Done`; `Done` comes exactly once unless the request is replaced
/// by a later one or the client's thread ends first (a stop, or a request
/// still queued when it ends): the channel then closes without it, and the
/// waiting call returns `RtspError::Io(UnexpectedEof)`, or
/// `RtspError::LocalCancel` when the cancel is set. `Done` can come
/// with no `Written` before it: an early reply, on TLS a request handed to
/// rustls together with a ping, or a failure before the write. A caller
/// waiting for `Written` must treat `Done` as the end of that wait.
#[derive(Debug)]
pub(crate) enum Progress {
    /// Every byte of the request's first attempt is in the kernel.
    Written,
    Done(Result<ReplyOutcome, RtspError>),
}

/// State the thread shares with the client and its receiver.
pub(crate) struct Shared {
    pub cancel: FlagCancel,
    /// The life of the client's current session: where the thread records
    /// its end. The client's first, until a session starts on a client
    /// whose last one is over: the thread then makes a new one, and puts
    /// it into `later` for the client.
    pub life: SessionLife,
    pub later: LaterLife,
    pub media_dropped: Arc<AtomicU64>,
    /// Frames the peer sent on the RTP channel of a route this side sends
    /// on.
    pub frames_dropped_inbound: Arc<AtomicU64>,
    /// Bytes the peer had not acknowledged when the thread reset the ended
    /// connection because of them (see [`TailRule`]).
    pub undelivered: Arc<AtomicU64>,
    /// How many PLAYs the client sent: a server may start a new source at
    /// each, so a new count lets the next sender report re-anchor a route.
    pub play_generation: Arc<AtomicU64>,
    /// Holds the thread once it has left its loop, before it closes the
    /// socket: it sends on the first and waits on the second.
    #[cfg(test)]
    pub exit_gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    /// Holds the thread between the choice of the ending and the close of
    /// the socket: it sends the choice (a reset or not) and waits.
    #[cfg(test)]
    pub drop_gate: Option<(mpsc::Sender<bool>, mpsc::Receiver<()>)>,
    /// Holds the thread after it has told a waiting `close()` that it is
    /// done: it sends on the first and waits on the second. Told `true`, it
    /// panics there, with the ended connection it was about to follow.
    #[cfg(test)]
    pub done_gate: Option<(mpsc::Sender<()>, mpsc::Receiver<bool>)>,
    /// Holds the thread at the top of its loop, before it takes commands:
    /// a test puts a pair here while the thread runs, and the thread sends
    /// on the first and waits on the second. Told `true`, it panics there.
    #[cfg(test)]
    pub pass_gate: PassGate,
    /// How many cnonces the thread has drawn from the OS.
    #[cfg(test)]
    pub cnonces_drawn: Arc<AtomicU64>,
}

/// Where a test puts the pair that holds the thread at the top of its loop
/// (see `Shared::pass_gate`).
#[cfg(test)]
pub(crate) type PassGate = Arc<Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<bool>)>>>;

#[derive(Debug)]
pub(crate) struct DriverHandle {
    commands: mpsc::SyncSender<Command>,
    waker: Arc<Waker>,
    stop: Arc<AtomicBool>,
    media: Arc<MediaQueue>,
    /// The ending a push's end fixed, read by the thread when it drops
    /// the stream (see [`Self::decide_ending`]).
    ending: Arc<AtomicU8>,
    /// The thread has left its loop. `true`: it goes on following the ended
    /// connection, up to its bound.
    done: mpsc::Receiver<bool>,
    thread: Option<JoinHandle<()>>,
}

/// No end of a push has begun: a pull client's for good.
const ENDING_UNSET: u8 = 0;
const ENDING_CLOSE: u8 = 1;
const ENDING_ABANDON: u8 = 2;

impl DriverHandle {
    /// Queue `cmd` for the thread. A full queue or an ended thread is
    /// `Io(UnexpectedEof)`.
    pub(crate) fn send(&self, cmd: Command) -> Result<(), RtspError> {
        self.commands
            .try_send(cmd)
            .map_err(|_| RtspError::Io(io::ErrorKind::UnexpectedEof))?;
        self.wake();
        Ok(())
    }

    /// Queue one whole `$` frame for the thread to write behind the frames
    /// queued before. Parks in 100 ms slices while the queue is full,
    /// re-checking, in this order, the cancel, the end of the session, and
    /// space. `Ended`: the thread closed the queue, and the client's
    /// end-reason slot names the cause when there is one.
    pub(crate) fn send_media(&self, frame: Bytes, cancel: &FlagCancel) -> Result<(), MediaWaitEnd> {
        // The 4-byte `$` header and what its 16-bit length can announce.
        debug_assert!(
            (4..=4 + 65_535).contains(&frame.len()),
            "a {}-byte buffer is not one interleaved frame",
            frame.len()
        );
        self.media.push(frame, cancel)?;
        self.wake();
        Ok(())
    }

    /// [`Self::send_media`] for two frames that go together: `a` and `b`
    /// behind it are queued, or neither is.
    pub(crate) fn send_media_pair(
        &self,
        a: Bytes,
        b: Bytes,
        cancel: &FlagCancel,
    ) -> Result<(), MediaWaitEnd> {
        for frame in [&a, &b] {
            debug_assert!(
                (4..=4 + 65_535).contains(&frame.len()),
                "a {}-byte buffer is not one interleaved frame",
                frame.len()
            );
        }
        self.media.push_pair(a, b, cancel)?;
        self.wake();
        Ok(())
    }

    /// Wait until the media queue is empty and the stream has no unsent
    /// byte, with the checks and the ends of [`Self::send_media`].
    pub(crate) fn drain_media(&self, cancel: &FlagCancel) -> Result<(), MediaWaitEnd> {
        self.media.wait_drained(cancel)
    }

    /// Frames that were still in the queue when it closed. Bytes of a frame
    /// the thread had already handed to the stream are not in this count,
    /// written or not.
    pub(crate) fn frames_dropped_at_close(&self) -> u64 {
        self.media.dropped_at_close()
    }

    /// The media queue itself, for a reader on a thread the handle is not
    /// on (a push's stats handle, a test that watches the queue).
    pub(crate) fn media_queue(&self) -> Arc<MediaQueue> {
        self.media.clone()
    }

    /// Fix how the connection ends, at the start of a push's end: with
    /// `Abandon` the thread resets it at the drop when the kernel still
    /// holds bytes it has not sent. The first end to begin decides; a
    /// later call changes nothing.
    pub(crate) fn decide_ending(&self, ending: Ending) {
        let code = match ending {
            Ending::Close => ENDING_CLOSE,
            Ending::Abandon => ENDING_ABANDON,
        };
        let _ =
            self.ending
                .compare_exchange(ENDING_UNSET, code, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Ask the thread to end the stream and return. Never blocks: the
    /// request is a flag, so a full command queue cannot lose it.
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.wake();
    }

    /// Wait up to `bound` for the thread to finish, then join it. A thread
    /// that is done with the session and only follows the ended connection
    /// (see [`TailRule`]) is not joined but left to its bound. `false`: the
    /// thread is still running and stays unjoined.
    pub(crate) fn join_within(&mut self, bound: Duration) -> bool {
        let Some(thread) = self.thread.take() else {
            return true;
        };
        match self.done.recv_timeout(bound) {
            Ok(true) => true,
            Ok(false) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = thread.join();
                true
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.thread = Some(thread);
                false
            }
        }
    }

    /// The thread's pthread id, for a test that signals it.
    #[cfg(all(test, unix))]
    pub(crate) fn pthread(&self) -> Option<std::os::unix::thread::RawPthread> {
        use std::os::unix::thread::JoinHandleExt;
        self.thread.as_ref().map(|t| t.as_pthread_t())
    }

    fn wake(&self) {
        if let Err(e) = self.waker.wake() {
            tracing::warn!(target: "tst_rtp::client::driver", error = %e, "waking the client thread failed");
        }
    }
}

// Without it a dropped handle would leave the thread waiting on its socket.
impl Drop for DriverHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How an ended connection is followed while its peer has not acknowledged
/// everything.
#[derive(Debug, Clone)]
pub(crate) struct TailRule {
    /// The longest it is followed; then it is reset.
    pub bound: Duration,
    pub places: TailPlaces,
}

/// How many ended connections may be followed past their first second at
/// once, and the count of those that are.
#[derive(Debug, Clone)]
pub(crate) struct TailPlaces {
    pub taken: Arc<AtomicUsize>,
    pub limit: usize,
}

impl Default for TailPlaces {
    /// The process's own places, which all its clients share.
    fn default() -> Self {
        static TAKEN: LazyLock<Arc<AtomicUsize>> = LazyLock::new(Arc::default);
        Self {
            taken: Arc::clone(&TAKEN),
            limit: 64,
        }
    }
}

/// Start the thread with the write-stall time [`CONTROL_WRITE_TIMEOUT`].
pub(crate) fn spawn(
    stream: Stream,
    engine: ClientEngine,
    shared: Shared,
    tail_rule: TailRule,
) -> io::Result<DriverHandle> {
    spawn_with(stream, engine, shared, CONTROL_WRITE_TIMEOUT, tail_rule)
}

/// Start the thread. Queued bytes the kernel takes none of for
/// `write_stall` end the stream.
pub(crate) fn spawn_with(
    mut stream: Stream,
    engine: ClientEngine,
    shared: Shared,
    write_stall: Duration,
    tail_rule: TailRule,
) -> io::Result<DriverHandle> {
    let poll = Poll::new()?;
    // Both interests for good: readiness is edge-triggered, and a writable
    // edge with nothing queued costs one empty flush.
    poll.registry().register(
        stream.source(),
        SOCKET,
        Interest::READABLE | Interest::WRITABLE,
    )?;
    let waker = Arc::new(Waker::new(poll.registry(), WAKE)?);
    let (commands, command_rx) = mpsc::sync_channel(COMMAND_QUEUE_BOUND);
    let (done_tx, done) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let media = Arc::new(MediaQueue::default());
    let ending = Arc::new(AtomicU8::new(ENDING_UNSET));
    let driver = Driver {
        poll,
        events: Events::with_capacity(8),
        stream: Some(stream),
        engine,
        shared,
        commands: command_rx,
        stop: stop.clone(),
        media: media.clone(),
        ending: ending.clone(),
        _waker: waker.clone(),
        write_stall,
        tail_rule,
        caller: None,
        session_begun: false,
        segments: VecDeque::new(),
        pings_unwritten: 0,
        queued: 0,
        stall_from: None,
        routes: Default::default(),
        udp_rtcp: Default::default(),
        rtcp_buf: Vec::new(),
        cname: String::new(),
        read_more: false,
        media_more: false,
        inbuf: Vec::new(),
        tail: None,
    };
    #[cfg(test)]
    let mut driver = driver;
    #[cfg(test)]
    let done_gate = driver.shared.done_gate.take();
    let thread = std::thread::Builder::new()
        .name(THREAD_NAME.to_string())
        .spawn(move || {
            let tail = driver.run();
            // Whoever waits for the thread waits for the end of the session,
            // not for a peer that takes its time.
            let _ = done_tx.send(tail.is_some());
            #[cfg(test)]
            if let Some((held, release)) = done_gate {
                let _ = held.send(());
                assert_ne!(release.recv(), Ok(true), "the test's own panic");
            }
            if let Some(tail) = tail {
                tail.follow();
            }
        })?;
    Ok(DriverHandle {
        commands,
        waker,
        stop,
        media,
        ending,
        done,
        thread: Some(thread),
    })
}

/// What the kernel says of a connection.
trait Kernel {
    /// The connection is over: reset by the peer, given up by the kernel, or
    /// ended in order by both sides.
    fn gone(&self) -> bool;
    /// Bytes the peer has not acknowledged, sent or not; `None` where the
    /// system gives no such count. Our own end of the stream is one of them
    /// where the system counts it (see [`end_in_count`]).
    fn unacknowledged(&self) -> Option<usize>;
    /// Of those, the bytes not sent at all.
    fn unsent(&self) -> Option<usize>;
}

impl Kernel for Stream {
    fn gone(&self) -> bool {
        #[cfg(unix)]
        let socket = std::os::fd::AsFd::as_fd(self.socket());
        #[cfg(windows)]
        let socket = std::os::windows::io::AsSocket::as_socket(self.socket());
        tst_core::net::connection_gone(socket)
    }

    fn unacknowledged(&self) -> Option<usize> {
        #[cfg(unix)]
        let socket = std::os::fd::AsFd::as_fd(self.socket());
        #[cfg(windows)]
        let socket = std::os::windows::io::AsSocket::as_socket(self.socket());
        tst_core::net::unacknowledged_bytes(socket, self.wire_bytes())
    }

    fn unsent(&self) -> Option<usize> {
        #[cfg(unix)]
        let socket = std::os::fd::AsFd::as_fd(self.socket());
        #[cfg(windows)]
        let socket = std::os::windows::io::AsSocket::as_socket(self.socket());
        tst_core::net::unsent_bytes(socket)
    }
}

/// What our own end of the stream adds to a count once the write side is
/// shut: 1 where the system counts it, else 0.
fn end_in_count() -> usize {
    usize::from(tst_core::net::all_acknowledged(1, true))
}

/// Make the close of `stream` discard what the kernel still holds.
fn reset_at_close(stream: &Stream) -> io::Result<()> {
    socket2::SockRef::from(stream.socket()).set_linger(Some(Duration::ZERO))
}

/// What to do with an ended connection whose write side is shut.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Look again.
    Follow,
    /// Close it: nothing is held, or the kernel does not say.
    Close,
    /// The caller gave the push up: reset it.
    Abandon,
    /// Its time has passed with this many bytes not acknowledged: reset it.
    Cut(usize),
}

/// Judge an ended connection. Whether it is gone comes first: after a reset
/// the counts keep the values they had.
fn judge(kernel: &impl Kernel, abandoned: bool, expired: bool) -> Verdict {
    if kernel.gone() {
        return Verdict::Close;
    }
    let held = match kernel.unacknowledged() {
        Some(n) if !tst_core::net::all_acknowledged(n, true) => n,
        _ => return Verdict::Close,
    };
    // The end of the stream is the last thing sent: a count of it alone is
    // no unsent byte of the caller's.
    if abandoned && kernel.unsent().is_some_and(|n| n > end_in_count()) {
        Verdict::Abandon
    } else if expired {
        Verdict::Cut(held.saturating_sub(end_in_count()))
    } else {
        Verdict::Follow
    }
}

/// A place among the ended connections followed past their first second,
/// given back when it is dropped.
#[derive(Debug)]
struct Place(Arc<AtomicUsize>);

impl TailPlaces {
    /// `None` when all are taken.
    fn take(&self) -> Option<Place> {
        self.taken
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.limit).then_some(n + 1)
            })
            .ok()
            .map(|_| Place(Arc::clone(&self.taken)))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// When an ended connection is looked at, and for how long.
///
/// For its first second it is followed without a place: an ordinary end is
/// over within a round trip, and it must not depend on peers that read
/// nothing. No number caps those: each is a connection the caller itself
/// opened and held a descriptor for while it lived, so the caller's own rate
/// of ends bounds them. A connection still held after that takes a place or is cut.
struct Watch {
    /// When the bound passes; progress does not move it.
    until: Instant,
    /// When the first second is over.
    place_due: Instant,
    places: TailPlaces,
    place: Option<Place>,
    next_look: Instant,
    /// The wait after the next look.
    pause: Duration,
}

impl Watch {
    /// How long a connection is followed without a place.
    const WITHOUT_A_PLACE: Duration = Duration::from_secs(1);
    /// The first and the longest wait between two looks.
    const FIRST_PAUSE: Duration = Duration::from_millis(1);
    const LONGEST_PAUSE: Duration = Duration::from_millis(50);

    /// The watch of a connection that ended at `now`.
    fn new(rule: &TailRule, now: Instant) -> Self {
        Self {
            until: now + rule.bound,
            place_due: now + Self::WITHOUT_A_PLACE,
            places: rule.places.clone(),
            place: None,
            next_look: now + Self::FIRST_PAUSE,
            pause: Self::FIRST_PAUSE * 2,
        }
    }

    /// Look at the connection. A cut before the bound is one for lack of a
    /// place.
    fn look(&mut self, kernel: &impl Kernel, abandoned: bool, now: Instant) -> Verdict {
        let verdict = judge(kernel, abandoned, now >= self.until);
        if verdict != Verdict::Follow {
            return verdict;
        }
        if self.place.is_none() && now >= self.place_due {
            self.place = self.places.take();
            if self.place.is_none() {
                return judge(kernel, abandoned, true);
            }
        }
        self.next_look = (now + self.pause).min(self.until);
        if self.place.is_none() {
            self.next_look = self.next_look.min(self.place_due);
        }
        self.pause = (self.pause * 2).min(Self::LONGEST_PAUSE);
        verdict
    }
}

/// The socket of an ended connection. Should the thread panic while it
/// follows the connection, the unwinding close resets it and counts what it
/// held: closed in order, it would leave the kernel with bytes that nothing
/// bounds any more.
struct EndedStream {
    stream: Stream,
    undelivered: Arc<AtomicU64>,
}

impl Drop for EndedStream {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        // Not logged: a panic in the caller's subscriber may be what brought
        // the thread here, and a second one aborts.
        if let Verdict::Cut(held) = judge(&self.stream, false, true)
            && reset_at_close(&self.stream).is_ok()
        {
            self.undelivered.fetch_add(held as u64, Ordering::Relaxed);
        }
    }
}

/// A connection that ended in order while its peer had not acknowledged
/// everything. Once its socket is closed the kernel keeps those bytes for
/// minutes, or for as long as the peer takes a few of them now and then, so
/// the thread keeps the socket, its write side shut, until the peer has
/// everything, the connection is gone, the caller's cancel applies, or its
/// [`Watch`] cuts it.
struct Tail {
    ended: EndedStream,
    watch: Watch,
    /// [`DriverHandle::decide_ending`]'s.
    ending: Arc<AtomicU8>,
}

impl Tail {
    /// End `stream` in order. `None`: it is closed, because nothing is held,
    /// the system gives no count, or the connection is gone (the shutdown
    /// then fails).
    fn begin(
        stream: Stream,
        rule: &TailRule,
        ending: Arc<AtomicU8>,
        undelivered: Arc<AtomicU64>,
    ) -> Option<Self> {
        stream
            .unacknowledged()
            .filter(|n| !tst_core::net::all_acknowledged(*n, false))?;
        stream.socket().shutdown(std::net::Shutdown::Write).ok()?;
        Some(Self {
            ended: EndedStream {
                stream,
                undelivered,
            },
            watch: Watch::new(rule, Instant::now()),
            ending,
        })
    }

    /// Look at the connection: `None` once it is closed.
    fn look(mut self, now: Instant) -> Option<Self> {
        let abandoned = self.ending.load(Ordering::Acquire) == ENDING_ABANDON;
        match self.watch.look(&self.ended.stream, abandoned, now) {
            Verdict::Follow => return Some(self),
            Verdict::Close => {}
            Verdict::Abandon => {
                if let Err(e) = reset_at_close(&self.ended.stream) {
                    tracing::debug!(target: "tst_rtp::client::driver", error = %e, "setting linger 0 on the control connection failed");
                }
            }
            Verdict::Cut(held) => {
                let why = if now >= self.watch.until {
                    BOUND_PASSED
                } else {
                    ALL_PLACES_TAKEN
                };
                cut(self.ended, held, why);
            }
        }
        None
    }

    /// Follow the connection to its end.
    fn follow(self) {
        let mut tail = Some(self);
        while let Some(t) = tail {
            std::thread::sleep(t.watch.next_look.saturating_duration_since(Instant::now()));
            tail = t.look(Instant::now());
        }
    }
}

const BOUND_PASSED: &str =
    "the peer did not acknowledge the last bytes within the undelivered timeout";
const ALL_PLACES_TAKEN: &str =
    "too many ended connections already wait for their peers to acknowledge the last bytes";

/// Reset an ended connection whose peer has not acknowledged `held` bytes,
/// and count and report them.
fn cut(ended: EndedStream, held: usize, why: &str) {
    // The address alone, never the URL. A connection that went away since
    // the last look has none.
    let peer = ended
        .stream
        .socket()
        .peer_addr()
        .map_or_else(|_| "unknown".to_string(), |a| a.to_string());
    if let Err(e) = reset_at_close(&ended.stream) {
        tracing::warn!(target: "tst_rtp::client::driver", error = %e, "an ended connection with undelivered bytes could not be reset; the system keeps them");
        return;
    }
    ended.undelivered.fetch_add(held as u64, Ordering::Relaxed);
    drop(ended);
    tracing::warn!(target: "tst_rtp::client::driver", peer = %peer, undelivered_bytes = held, "{why}; connection reset");
}

struct Caller {
    txn: TxnId,
    progress: mpsc::Sender<Progress>,
    written: bool,
    /// The sinks of the route this request sets up.
    route: Option<RouteSpec>,
}

/// An installed route's sinks.
struct RouteSinks {
    /// `None` on a route this side sends on, and once the media has ended.
    media: Option<mpsc::SyncSender<Bytes>>,
    rtcp: RtcpSink,
    /// The sender whose reports move the route's anchor (see
    /// [`Self::follow_the_data`]); only its reports do.
    sr_source: Option<u32>,
    /// The client's PLAY count when `sr_source` was last emptied.
    plays: u64,
}

impl RouteSinks {
    /// Point the anchor at the source the application receives, before a
    /// report is read: the SSRC the route's receiver has taken, when it has
    /// taken one; else the first sender whose report is read after the
    /// sinks were installed or after the client's last PLAY (`plays` is
    /// the client's PLAY count now).
    fn follow_the_data(&mut self, plays: u64) {
        if plays != self.plays {
            self.plays = plays;
            self.sr_source = None;
        }
        if let Some(taken) = self.rtcp.taken_ssrc.get() {
            self.sr_source = Some(taken);
        }
    }
}

/// A UDP session's RTCP socket, as the thread reads it.
struct UdpRtcp {
    socket: mio::net::UdpSocket,
    pin: Option<SourcePins>,
    /// The session's sinks, without media: its anchor follows the data as
    /// an interleaved route's does.
    sinks: RouteSinks,
    /// The socket may hold datagrams: an event said so, or the last pass
    /// stopped at its bound.
    readable: bool,
    /// The last sender-report anchor the session's statistics took, with
    /// the SSRC of its sender.
    anchor: Option<(u32, SrAnchor)>,
    /// The session's receiver reports; `None` when it sends none.
    reports: Option<Reports>,
}

/// Where and when a UDP session's receiver reports go.
struct Reports {
    to: SocketAddr,
    reporter: Reporter,
    next: Instant,
}

impl UdpRtcp {
    /// Read at most [`RTCP_DATAGRAMS_PER_PASS`] datagrams into `buf`, one
    /// at a time, counting each; `plays` is the client's PLAY count now.
    /// `true`: it stopped at the bound, and datagrams may be left that no
    /// event will announce.
    fn read(&mut self, buf: &mut [u8], plays: u64) -> bool {
        for _ in 0..RTCP_DATAGRAMS_PER_PASS {
            match self.socket.recv_from(buf) {
                Ok((_, from))
                    if self
                        .pin
                        .is_some_and(|pin| !pin.admits(from.ip().to_canonical())) =>
                {
                    if let Ok(mut g) = self.sinks.rtcp.stats.lock() {
                        g.source_rejected = g.source_rejected.saturating_add(1);
                    }
                }
                Ok((n, _)) => {
                    self.sinks.follow_the_data(plays);
                    let rtcp = &self.sinks.rtcp;
                    ingest_rtcp_packet(
                        &rtcp.stats,
                        rtcp.ssrc,
                        &mut self.sinks.sr_source,
                        &buf[..n],
                    );
                    // Only a report of the latched sender moves the anchor,
                    // so a new one is that sender's.
                    let anchor = rtcp.stats.lock().ok().and_then(|g| g.last_sr_anchor);
                    if let (Some(sender), Some(anchor)) = (self.sinks.sr_source, anchor)
                        && self.anchor.is_none_or(|(_, seen)| {
                            (seen.received_at, seen.last_sr_ntp_mid)
                                != (anchor.received_at, anchor.last_sr_ntp_mid)
                        })
                    {
                        self.anchor = Some((sender, anchor));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return false,
                // A report sent to a port that is closed comes back as a
                // reset on some systems (Windows): the socket still works.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionReset
                    ) => {}
                Err(e) => {
                    tracing::debug!(target: "tst_rtp::client::driver", error = %e, "reading a session's RTCP socket failed");
                    return false;
                }
            }
        }
        true
    }

    /// Send the receiver report from this socket when it is due at `now`,
    /// and set when the next one is: RFC 3550 §6.2's 5 s, the first one
    /// half that, each randomised by half. Before the source the receiver
    /// hands out is valid there is nothing to report, and the next look is
    /// the first interval later.
    fn report_if_due(&mut self, now: Instant, cname: &str) {
        let Some(reports) = self.reports.as_mut() else {
            return;
        };
        if now < reports.next {
            return;
        }
        let report = reports.reporter.report();
        reports.next = now + next_report_in(report.is_none());
        let Some(report) = report else {
            return;
        };
        // RFC 3550 §6.4.1: LSR and DLSR are about the reported source's
        // last sender report, 0 when it sent none.
        let (last_sr, delay) = match self.anchor {
            Some((sender, anchor)) if sender == report.ssrc => {
                let since = SystemTime::now()
                    .duration_since(anchor.received_at)
                    .unwrap_or_default();
                let delay =
                    u32::try_from(since.as_nanos() * 65_536 / 1_000_000_000).unwrap_or(u32::MAX);
                (anchor.last_sr_ntp_mid, delay)
            }
            _ => (0, 0),
        };
        let packet = receiver_report_compound(self.sinks.rtcp.ssrc, report, last_sr, delay, cname);
        if let Err(e) = self.socket.send_to(&packet, reports.to) {
            tracing::debug!(target: "tst_rtp::client::driver", error = %e, "a receiver report was not sent");
        }
    }
}

/// One transmit's place in the write queue.
struct Segment {
    /// Queue offset just past its last byte.
    end: u64,
    txn: Option<TxnId>,
    is_ping: bool,
    /// A reply to a server's request: the engine counts the unwritten ones.
    is_reply: bool,
}

enum Flow {
    Go,
    Stop,
}

/// The 16 bytes `fill` draws, or `None` when it fails. A failed fill
/// leaves the buffer unspecified, and a cnonce an observer could guess
/// must not go out: nothing of the buffer is used then.
fn cnonce_from(fill: impl FnOnce(&mut [u8]) -> Result<(), getrandom::Error>) -> Option<Cnonce> {
    let mut bytes: Cnonce = [0; 16];
    fill(&mut bytes).ok().map(|()| bytes)
}

struct Driver {
    poll: Poll,
    events: Events,
    /// `None` once the stream has ended.
    stream: Option<Stream>,
    engine: ClientEngine,
    shared: Shared,
    commands: mpsc::Receiver<Command>,
    stop: Arc<AtomicBool>,
    /// Whole `$` frames a publishing caller queued, written behind the
    /// engine's own requests.
    media: Arc<MediaQueue>,
    /// [`DriverHandle::decide_ending`]'s.
    ending: Arc<AtomicU8>,
    /// Keeps the wake's eventfd open while the thread runs. Closing it
    /// discards a wake the thread has not read yet, such as the one
    /// `stop()` sends just before a dropped handle releases its copy.
    _waker: Arc<Waker>,
    write_stall: Duration,
    tail_rule: TailRule,
    caller: Option<Caller>,
    /// A session has started on `life`.
    session_begun: bool,
    /// Transmits not yet wholly in the kernel, oldest first.
    segments: VecDeque<Segment>,
    /// The pings among `segments`.
    pings_unwritten: usize,
    /// Bytes queued on the stream, counted from the start.
    queued: u64,
    /// Since when queued bytes have made no progress.
    stall_from: Option<Instant>,
    routes: [Option<RouteSinks>; MAX_ROUTES],
    /// The RTCP sockets of a UDP session's medias, with their media
    /// numbers.
    udp_rtcp: Vec<(usize, UdpRtcp)>,
    /// Where a UDP RTCP datagram is read; allocated with the first socket.
    rtcp_buf: Vec<u8>,
    /// The CNAME of this client's receiver reports (RFC 3550 §6.5.1), one
    /// for all its sessions; drawn with the first socket.
    cname: String,
    /// The last read stopped at its budget with bytes perhaps left.
    read_more: bool,
    /// The last write stopped moving media at the watermark and then
    /// wrote the stream below it again: frames may be waiting, and no
    /// event will say so.
    media_more: bool,
    inbuf: Vec<u8>,
    /// The ended connection, while its peer has not acknowledged everything.
    tail: Option<Tail>,
}

// However the thread ends, by any way out of `run` or by a panic, the
// session reads dead and no sender stays parked on the media queue.
impl Drop for Driver {
    fn drop(&mut self) {
        self.shared.life.session_dead.store(true, Ordering::Release);
        self.media.close();
    }
}

impl Driver {
    /// The ended connection, when it still has to be followed.
    fn run(mut self) -> Option<Tail> {
        // Bytes can be waiting before the first event: rustls may hold
        // plaintext it decrypted during the handshake.
        let mut readable = true;
        loop {
            #[cfg(test)]
            {
                let gate = self
                    .shared
                    .pass_gate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some((held, release)) = gate {
                    let _ = held.send(());
                    assert_ne!(release.recv(), Ok(true), "the test's own panic");
                }
            }
            // Commands are taken only here, after the round before has
            // delivered every event the engine had: no `Reply` is still
            // waiting when a new request takes the place of `caller`, so a
            // reply never misses its waiting caller or the sinks kept with
            // it.
            if matches!(self.drain_commands(), Flow::Stop) {
                break;
            }
            let now = Instant::now();
            if self.tail.as_ref().is_some_and(|t| t.watch.next_look <= now) {
                self.tail = self.tail.take().and_then(|t| t.look(now));
            }
            // One ping on the stream at a time: a peer that takes bytes
            // slowly, without ever stalling the write, would otherwise have
            // the pings pile up behind each other for as long as it likes.
            if self.pings_unwritten > 0 {
                self.engine.defer_ping(now);
            }
            let cancelled = self.shared.cancel.is_cancelled();
            if self.engine.timeout_wants_cnonce(now, cancelled) {
                self.hand_in_cnonce();
            }
            self.engine.handle_timeout(now, cancelled);
            if readable || self.read_more {
                self.read();
            }
            self.read_rtcp();
            self.send_reports();
            self.write();
            self.deliver();
            self.close_media_once_over();
            match self.wait() {
                Ok(r) => readable = r,
                Err(e) => {
                    tracing::warn!(target: "tst_rtp::client::driver", error = %e, "waiting on the control socket failed; the client thread ends");
                    self.end_stream(StreamEnd::ReadFailed(e));
                    break;
                }
            }
        }
        #[cfg(test)]
        if let Some((held, release)) = self.shared.exit_gate.take() {
            let _ = held.send(());
            let _ = release.recv();
        }
        self.engine.handle_closed(StreamEnd::Stopped);
        self.deliver();
        self.drop_stream(false);
        // A connection that ended before the push did is looked at now: the
        // caller's cancel resets it before its `close()` returns.
        self.tail.take().and_then(|t| t.look(Instant::now()))
        // `self` is dropped here, with the reason recorded: its `Drop`
        // closes the media queue.
    }

    /// Close the media queue once no frame can be written any more: the
    /// stream has ended, or the publish session has (it expired, a ping
    /// could not be built, a TEARDOWN was submitted).
    ///
    /// Called with the engine's events delivered, so an end the engine
    /// reports has its reason recorded before the queue closes: a sender
    /// that sees the close reads the reason at once. A TEARDOWN is the
    /// exception. The queue closes at once when one is submitted, whatever
    /// its reply and with no reply at all, and the thread records nothing
    /// for it then: the reason is whatever its submitter recorded before
    /// submitting, possibly none yet. Only a reply that accepts the
    /// TEARDOWN records the clean end.
    fn close_media_once_over(&mut self) {
        if self.engine.is_closed() || self.engine.push_phase() == Some(PushPhase::Ended) {
            self.media.close();
        }
    }

    fn drain_commands(&mut self) -> Flow {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Flow::Stop;
            }
            let cmd = match self.commands.try_recv() {
                Ok(cmd) => cmd,
                Err(mpsc::TryRecvError::Empty) => return Flow::Go,
                Err(mpsc::TryRecvError::Disconnected) => return Flow::Stop,
            };
            match cmd {
                Command::Request {
                    spec,
                    route,
                    reply_deadline,
                    progress,
                } => {
                    // The reply installs the engine's route under the
                    // spec's id and the sinks under their own: sinks that
                    // name another route would take that route's frames,
                    // and a route without sinks would lose its own. Such a
                    // request is refused with nothing changed, the request
                    // that is waiting included.
                    if spec.setup.map(|s| s.id) != route.as_ref().map(|r| r.id) {
                        let _ = progress.send(Progress::Done(Err(RtspError::NotAllowed {
                            detail: ROUTE_MISMATCH,
                        })));
                        continue;
                    }
                    // The engine forgets a replaced request: its caller
                    // sees the channel close.
                    self.caller = None;
                    if self.engine.submit_wants_cnonce(&spec) {
                        self.hand_in_cnonce();
                    }
                    // The session ends for the client with its TEARDOWN,
                    // whatever the answer, and its RTCP with it: no report
                    // goes out for a session the client no longer names.
                    let teardown = spec.method == RtspMethod::Teardown;
                    match self.engine.submit(spec, reply_deadline, Instant::now()) {
                        Ok(txn) => {
                            if teardown {
                                self.release_udp_rtcp(|_| true);
                            }
                            self.caller = Some(Caller {
                                txn,
                                progress,
                                written: false,
                                route,
                            });
                        }
                        // `route` is dropped: after the stream's end a
                        // receiver sees its queue close at once, with the
                        // reason already recorded.
                        Err(e) => {
                            let _ = progress.send(Progress::Done(Err(e)));
                        }
                    }
                }
                Command::EnableKeepalive(interval) => {
                    self.engine.enable_keepalive(interval, Instant::now());
                }
                Command::UdpRtcp(spec) => self.install_udp_rtcp(spec),
                #[cfg(test)]
                Command::UdpRtcpState(state) => {
                    let _ = state.send(
                        self.udp_rtcp
                            .iter()
                            .map(|(media, udp)| (*media, udp.reports.as_ref().map(|r| r.to)))
                            .collect(),
                    );
                }
            }
        }
    }

    /// Draw the cnonce the engine has asked for and hand it in: 16 bytes
    /// from the OS, or `None` when the random source fails, which fails
    /// the request the answer was for. Called only when the engine asks,
    /// so nothing is drawn for a read, a frame or a request that builds
    /// no Digest answer.
    fn hand_in_cnonce(&mut self) {
        let cnonce = cnonce_from(getrandom::fill);
        #[cfg(test)]
        self.shared.cnonces_drawn.fetch_add(1, Ordering::Relaxed);
        self.engine.handle_cnonce(cnonce);
    }

    fn read(&mut self) {
        self.read_more = false;
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        self.inbuf.clear();
        let r = stream.read_available(&mut self.inbuf);
        if !self.inbuf.is_empty() {
            self.engine.handle_input(&self.inbuf, Instant::now());
            if self.engine.wants_cnonce() {
                self.hand_in_cnonce();
            }
        }
        match r {
            Ok(ReadState::Open) => {}
            Ok(ReadState::More) => self.read_more = true,
            Ok(ReadState::Eof) => self.end_stream(StreamEnd::PeerClosed),
            Err(e) => {
                self.log_stream_failure("control stream read failed", Some(&e));
                self.end_stream(StreamEnd::ReadFailed(e));
            }
        }
        // A framing violation closed the engine: the socket goes with it.
        if self.engine.is_closed() {
            self.drop_stream(false);
        }
    }

    fn write(&mut self) {
        self.media_more = false;
        let Some(stream) = self.stream.as_mut() else {
            // A closed engine queues nothing; drained all the same.
            while self.engine.poll_transmit().is_some() {}
            return;
        };
        while let Some(t) = self.engine.poll_transmit() {
            stream.queue(&t.bytes);
            self.queued += t.bytes.len() as u64;
            self.pings_unwritten += usize::from(t.is_ping);
            self.segments.push_back(Segment {
                end: self.queued,
                txn: t.txn,
                is_ping: t.is_ping,
                is_reply: t.is_reply,
            });
        }
        // Media goes behind the engine's own bytes, one whole frame at a
        // time, and only while the stream holds little: a request or a
        // ping queued later waits behind the watermark and one frame at
        // most, however many frames wait in the queue.
        let mut at_watermark = false;
        if self.engine.media_allowed() {
            loop {
                if self.queued - stream.written() >= MEDIA_WATERMARK {
                    at_watermark = true;
                    break;
                }
                let Some(frame) = self.media.pop() else {
                    break;
                };
                stream.queue(&frame);
                self.queued += frame.len() as u64;
                // A segment of its own: the stall rule reads the oldest
                // unwritten one, and a ping queued behind media that stalls
                // is not what stalled.
                self.segments.push_back(Segment {
                    end: self.queued,
                    txn: None,
                    is_ping: false,
                    is_reply: false,
                });
            }
        }
        let wire_before = stream.wire_bytes();
        let flushed = stream.flush();
        let progressed = stream.wire_bytes() != wire_before;
        let written = stream.written();
        let unsent = self.queued - written;
        // After the flush, so a drain cannot end while bytes are unwritten.
        self.media.publish_unsent(unsent);
        // The kernel took enough to make room and will not report it again.
        self.media_more = at_watermark && unsent < MEDIA_WATERMARK;
        while self.segments.front().is_some_and(|s| s.end <= written) {
            let Some(segment) = self.segments.pop_front() else {
                break;
            };
            if segment.is_ping {
                self.pings_unwritten = self.pings_unwritten.saturating_sub(1);
            }
            if segment.is_reply {
                self.engine.handle_reply_written();
            }
            if let Some(txn) = segment.txn {
                self.mark_written(txn);
            }
        }
        let now = Instant::now();
        match flushed {
            Ok(true) => self.stall_from = None,
            Ok(false) => match self.stall_from {
                Some(since) if !progressed => {
                    if now.saturating_duration_since(since) >= self.write_stall {
                        let ping = self.segments.front().is_some_and(|s| s.is_ping);
                        self.log_stream_failure(
                            "control stream write made no progress for the write timeout",
                            None,
                        );
                        self.end_stream(StreamEnd::WriteStalled { ping });
                    }
                }
                _ => self.stall_from = Some(now),
            },
            Err(e) => {
                self.log_stream_failure("control stream write failed", Some(&e));
                self.end_stream(StreamEnd::WriteFailed(e));
            }
        }
    }

    /// Log a read or write that ends the stream. Once the server has ended
    /// the session (its teardown notice, a redirect) it may close without
    /// reading the reply, and a failure is then the expected end: it is
    /// not a warning.
    fn log_stream_failure(&self, what: &'static str, error: Option<&io::Error>) {
        let error = error.map(tracing::field::display);
        if self.engine.ended_by_server() {
            tracing::debug!(target: "tst_rtp::client::driver", error, "{what}, after the server ended the session");
        } else {
            tracing::warn!(target: "tst_rtp::client::driver", error, "{what}");
        }
    }

    fn mark_written(&mut self, txn: TxnId) {
        if let Some(c) = self.caller.as_mut()
            && c.txn == txn
            && !c.written
        {
            c.written = true;
            let _ = c.progress.send(Progress::Written);
        }
    }

    fn deliver(&mut self) {
        // The engine reports a dead session just ahead of the `Ended` that
        // names why. The flag is stored behind that reason: whoever reads
        // the session dead finds the reason recorded.
        let mut dead = false;
        while let Some(event) = self.engine.poll_event() {
            match event {
                Event::Reply { txn, result } => {
                    if self.caller.as_ref().is_some_and(|c| c.txn == txn)
                        && let Some(c) = self.caller.take()
                    {
                        if matches!(
                            &result,
                            Ok(ReplyOutcome {
                                session_started: true,
                                ..
                            })
                        ) {
                            self.begin_session();
                        }
                        // Before the events of the frames that followed the
                        // reply, which are next in the engine's queue.
                        if let (Ok(ReplyOutcome { setup: Some(_), .. }), Some(route)) =
                            (&result, c.route)
                        {
                            self.install_sinks(route);
                        }
                        let _ = c.progress.send(Progress::Done(result));
                    }
                }
                Event::Media { route, bytes } => {
                    if let Some(tx) = self.sinks(route).and_then(|s| s.media.as_ref())
                        && let Err(mpsc::TrySendError::Full(_)) = tx.try_send(bytes)
                    {
                        self.shared.media_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Event::Rtcp { route, bytes } => {
                    let plays = self.shared.play_generation.load(Ordering::Acquire);
                    if let Some(sinks) = self
                        .routes
                        .get_mut(usize::from(route.0))
                        .and_then(Option::as_mut)
                    {
                        sinks.follow_the_data(plays);
                        let rtcp = &sinks.rtcp;
                        ingest_rtcp_packet(&rtcp.stats, rtcp.ssrc, &mut sinks.sr_source, &bytes);
                    }
                }
                Event::InboundDropped => {
                    self.shared
                        .frames_dropped_inbound
                        .fetch_add(1, Ordering::Relaxed);
                }
                Event::SessionDead => dead = true,
                Event::Ended(reason) => {
                    // A `454` to a ping with the stream still open ends the
                    // session, not the media: the queue stays.
                    let close_media = matches!(
                        reason,
                        EndReason::CleanTeardown | EndReason::Redirected { .. }
                    ) || self.engine.is_closed();
                    let expired = reason == EndReason::SessionExpired;
                    if expired && let Some(phrase) = self.engine.take_expiry_reason() {
                        self.shared.life.set_expired(phrase);
                    }
                    // The reason first: a receiver that sees its queue
                    // close reads it at once.
                    self.shared.life.end(reason, std::mem::take(&mut dead));
                    if close_media {
                        for sinks in self.routes.iter_mut().flatten() {
                            sinks.media = None;
                        }
                    }
                    // The session's RTCP ends where the session does: with
                    // its media, and at an expiry too, which leaves the
                    // media alone.
                    if close_media || expired {
                        self.release_udp_rtcp(|_| true);
                    }
                }
            }
        }
        if dead {
            self.shared.life.session_dead.store(true, Ordering::Release);
        }
    }

    /// A SETUP's reply has started a session. When the life at hand is
    /// that of a session that was (it ended, or a session started on it
    /// before), the new session gets one of its own, and what the thread
    /// still holds of the old session goes: its receivers' queues close.
    /// An old session without a reason (its TEARDOWN was refused or never
    /// answered) is one the client gave up: it gets the cancel before its
    /// queues close, so its receivers read the cancel and not a broken
    /// queue. The client reads the new life when it reads the reply.
    ///
    /// The old session's RTCP sockets are closed by now. A session starts
    /// only on an engine that holds none, and each way the engine comes to
    /// hold none releases them: a TEARDOWN's submission, an expiry, and
    /// the server's end of the session.
    fn begin_session(&mut self) {
        if self.session_begun || self.shared.life.has_ended() {
            self.shared.life.record(EndReason::Cancelled);
            self.shared.life = SessionLife::default();
            self.shared.later.set(self.shared.life.clone());
            for sinks in self.routes.iter_mut().flatten() {
                sinks.media = None;
            }
        }
        self.session_begun = true;
    }

    fn sinks(&self, route: RouteId) -> Option<&RouteSinks> {
        self.routes.get(usize::from(route.0))?.as_ref()
    }

    /// `route`'s sinks take the place of the ones installed under its id.
    fn install_sinks(&mut self, route: RouteSpec) {
        let plays = self.shared.play_generation.load(Ordering::Acquire);
        if let Some(slot) = self.routes.get_mut(usize::from(route.id.0)) {
            *slot = Some(RouteSinks {
                media: route.inbound_media,
                rtcp: route.inbound_rtcp,
                sr_source: None,
                plays,
            });
        }
    }

    /// Watch `spec`'s socket for its media, in place of the one that media
    /// had.
    fn install_udp_rtcp(&mut self, spec: UdpRtcpSpec) {
        self.release_udp_rtcp(|media| media == spec.media);
        if let Err(e) = spec.socket.set_nonblocking(true) {
            tracing::warn!(target: "tst_rtp::client::driver", error = %e, "the session's RTCP socket cannot be read");
            return;
        }
        let mut socket = mio::net::UdpSocket::from_std(spec.socket);
        if let Err(e) = self.poll.registry().register(
            &mut socket,
            Token(UDP_RTCP + spec.media),
            Interest::READABLE,
        ) {
            tracing::warn!(target: "tst_rtp::client::driver", error = %e, "the session's RTCP socket cannot be read");
            return;
        }
        if self.rtcp_buf.is_empty() {
            self.rtcp_buf = vec![0; RTCP_DATAGRAM_MAX];
            self.cname = random_cname();
        }
        if spec.report_to.is_none() {
            tracing::debug!(target: "tst_rtp::client::driver", "the SETUP reply names no server_port: the session sends no receiver reports");
        }
        let now = Instant::now();
        self.udp_rtcp.push((
            spec.media,
            UdpRtcp {
                socket,
                pin: spec.pin,
                sinks: RouteSinks {
                    media: None,
                    rtcp: spec.rtcp,
                    sr_source: None,
                    plays: self.shared.play_generation.load(Ordering::Acquire),
                },
                // Datagrams that came before the reply are waiting.
                readable: true,
                anchor: None,
                reports: spec.report_to.map(|to| Reports {
                    to,
                    reporter: Reporter::new(spec.reception),
                    next: now + next_report_in(true),
                }),
            },
        ));
    }

    /// Stop reading the UDP RTCP sockets of the medias `which` takes, and
    /// close them.
    fn release_udp_rtcp(&mut self, which: impl Fn(usize) -> bool) {
        let registry = self.poll.registry();
        self.udp_rtcp.retain_mut(|(media, udp)| {
            let release = which(*media);
            if release {
                let _ = registry.deregister(&mut udp.socket);
            }
            !release
        });
    }

    /// Send each UDP session's receiver report that is due.
    fn send_reports(&mut self) {
        let now = Instant::now();
        for (_, udp) in &mut self.udp_rtcp {
            udp.report_if_due(now, &self.cname);
        }
    }

    /// Read each UDP RTCP socket that may hold datagrams, a bounded number
    /// from each.
    fn read_rtcp(&mut self) {
        let plays = self.shared.play_generation.load(Ordering::Acquire);
        for (_, udp) in &mut self.udp_rtcp {
            if udp.readable {
                udp.readable = udp.read(&mut self.rtcp_buf, plays);
            }
        }
    }

    fn end_stream(&mut self, end: StreamEnd) {
        let stalled = matches!(end, StreamEnd::WriteStalled { .. });
        self.engine.handle_closed(end);
        self.drop_stream(stalled);
    }

    /// Drop the stream. With `reset`, or when a push's end fixed
    /// `Abandon` and the kernel still holds bytes it has not sent, the close
    /// is a reset, which discards what the kernel still holds for the peer
    /// instead of retrying it. Any other close is in order, and while the
    /// peer has not acknowledged everything the connection becomes the
    /// thread's [`Tail`].
    fn drop_stream(&mut self, reset: bool) {
        if let Some(mut stream) = self.stream.take() {
            let _ = self.poll.registry().deregister(stream.source());
            // This machine's kernel took no byte for the write-stall bound,
            // or the caller cancelled the push: nobody waits for what the
            // kernel holds, so the connection is reset now and not after the
            // tail's bound.
            let reset = reset
                || (self.ending.load(Ordering::Acquire) == ENDING_ABANDON
                    && stream.unsent().is_some_and(|n| n > 0));
            #[cfg(test)]
            if let Some((held, release)) = self.shared.drop_gate.take() {
                let _ = held.send(reset);
                let _ = release.recv();
            }
            if !reset {
                self.tail = Tail::begin(
                    stream,
                    &self.tail_rule,
                    self.ending.clone(),
                    self.shared.undelivered.clone(),
                );
            } else if let Err(e) = reset_at_close(&stream) {
                tracing::debug!(target: "tst_rtp::client::driver", error = %e, "setting linger 0 on the control connection failed");
            }
        }
        self.segments.clear();
        self.pings_unwritten = 0;
        self.stall_from = None;
        self.read_more = false;
        self.media_more = false;
        self.inbuf = Vec::new();
    }

    /// Sleep until an event or the next deadline; `true` when the control
    /// socket had one. A UDP RTCP socket's event marks that socket readable.
    fn wait(&mut self) -> io::Result<bool> {
        loop {
            let rtcp_more = self.udp_rtcp.iter().any(|(_, u)| u.readable);
            let timeout = if self.read_more || self.media_more || rtcp_more {
                Some(Duration::ZERO)
            } else {
                let stall = self
                    .stall_from
                    .and_then(|since| since.checked_add(self.write_stall));
                let report = self
                    .udp_rtcp
                    .iter()
                    .filter_map(|(_, u)| u.reports.as_ref().map(|r| r.next))
                    .min();
                let tail = self.tail.as_ref().map(|t| t.watch.next_look);
                let deadline = [self.engine.poll_timeout(), stall, report, tail]
                    .into_iter()
                    .flatten()
                    .min();
                deadline.map(|d| d.saturating_duration_since(Instant::now()))
            };
            match self.poll.poll(&mut self.events, timeout) {
                Ok(()) => {
                    let mut socket = false;
                    for event in self.events.iter() {
                        match event.token() {
                            SOCKET => socket = true,
                            Token(t) => {
                                if let Some(media) = t.checked_sub(UDP_RTCP)
                                    && let Some((_, udp)) =
                                        self.udp_rtcp.iter_mut().find(|(m, _)| *m == media)
                                {
                                    udp.readable = true;
                                }
                            }
                        }
                    }
                    return Ok(socket);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests;
