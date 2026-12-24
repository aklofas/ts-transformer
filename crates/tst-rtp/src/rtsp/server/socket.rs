//! One connection's TCP socket: a handle its reader and its writers share,
//! whose buffers are small but for the side that carries media, which ends a
//! connection whose peer has stalled, and the guard that at the connection's
//! end resets it, or hands it over when the peer has not acknowledged
//! everything.

use std::future::Future;
use std::io::{self, ErrorKind, IoSlice};
use std::net::{Shutdown, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, Once, OnceLock, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{Instant, Sleep};
use tokio_util::sync::CancellationToken;
use tst_core::net::ended::{Cut, CutCause, EndedConnections};

/// Whether a peer that stalls is reset. Not yet where
/// [`tst_core::net::unacknowledged_bytes`] has no count.
const RESETS_STALLED: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// The longest time between two looks at a peer a write waits for.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// Whether a connection's buffer sizes are set. Not yet elsewhere: no other
/// system takes a side back into its own sizing.
const SIZES_SET: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// The size of each side of an accepted connection, in bytes: enough for
/// requests and replies.
const START_BUFFER: usize = 64 * 1024;

/// The size of an opened side where the kernel does not take it back into
/// its own sizing (Linux before 5.15), in bytes; the kernel may grant less.
const OPENED_BUFFER: usize = 1024 * 1024;

/// One direction of a connection, as the server sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Receive,
    Send,
}

/// A connection's socket. TLS runs over it as over a [`TcpStream`]; its
/// clones share the one descriptor.
#[derive(Clone, Debug)]
pub(crate) struct SharedTcp(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    tcp: TcpStream,
    write_timeout: Duration,
    /// `None` once a write was taken.
    stall: Mutex<Option<Stall>>,
    /// Why the server gave the connection up; set before `given_up` fires.
    ended_for: OnceLock<EndedFor>,
    /// Ends the session's read loop and every later write.
    given_up: CancellationToken,
    /// Whether a side is open. A connection has one role at a time, so it is
    /// one side at most.
    open: AtomicBool,
}

/// Why the server resets a live connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EndedFor {
    /// A write waited and the peer acknowledged nothing for the write
    /// timeout.
    Stalled,
}

/// A write that waits, or one that was dropped while it waited and that no
/// taken write has followed.
#[derive(Debug)]
struct Stall {
    /// When the peer last acknowledged something, as far as is known.
    since: Instant,
    /// The last poll of a write that waited.
    seen: Instant,
    /// What the peer had not acknowledged at the last look; `None` when the
    /// system does not say.
    lacking: Option<usize>,
    look: Pin<Box<Sleep>>,
}

/// The inner error of a write on a connection the server has given up. The
/// kernel's own `TimedOut` has none.
#[derive(Debug)]
struct WriteStalled;

impl std::fmt::Display for WriteStalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the peer has stalled; the connection is reset")
    }
}

impl std::error::Error for WriteStalled {}

/// Whether a write failed because the server has given the connection up.
/// [`EndGuard`] warns of that, once a connection; whoever wrote does not.
pub(crate) fn is_write_stalled(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<WriteStalled>())
}

fn write_stalled() -> io::Error {
    io::Error::new(ErrorKind::TimedOut, WriteStalled)
}

/// The bytes the peer has not acknowledged.
fn lacking(tcp: &TcpStream) -> Option<usize> {
    #[cfg(test)]
    if let Some(answer) = tests::LACKING.get() {
        tests::looked();
        return answer;
    }
    #[cfg(unix)]
    let s = std::os::fd::AsFd::as_fd(tcp);
    #[cfg(windows)]
    let s = std::os::windows::io::AsSocket::as_socket(tcp);
    // The bytes written are not needed where `RESETS_STALLED` is true.
    tst_core::net::unacknowledged_bytes(s, 0)
}

/// Both sides at their start size.
fn set_start_sizes(tcp: &TcpStream) {
    if SIZES_SET {
        let socket = SockRef::from(tcp);
        let receive = socket.set_recv_buffer_size(START_BUFFER);
        log_not_set(tcp, "the receive buffer's start size", receive);
        let send = socket.set_send_buffer_size(START_BUFFER);
        log_not_set(tcp, "the send buffer's start size", send);
    }
}

/// The connection goes on with what the system gave it.
fn log_not_set(tcp: &TcpStream, what: &str, set: io::Result<()>) {
    if let Err(e) = set {
        tracing::debug!(
            target: "tst_rtp::server",
            peer = tcp.peer_addr().ok().map(tracing::field::display),
            error = %e,
            "{what} could not be set"
        );
    }
}

/// Hand `side` back to the kernel's own sizing.
fn size_by_kernel(tcp: &TcpStream, side: Side) -> io::Result<()> {
    #[cfg(test)]
    if tests::NO_BUF_LOCK.get() {
        return Err(io::Error::from_raw_os_error(tests::ENOPROTOOPT));
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        #[cfg(target_os = "linux")]
        use libc::SO_BUF_LOCK;
        // `libc` does not name it there.
        #[cfg(target_os = "android")]
        const SO_BUF_LOCK: libc::c_int = 72;
        // The option names the sides that STAY set: 1 is the send side's
        // bit, 2 the receive side's.
        let stays = match side {
            Side::Receive => 1,
            Side::Send => 2,
        };
        set_int(tcp, libc::SOL_SOCKET, SO_BUF_LOCK, stays)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (tcp, side);
        Err(ErrorKind::Unsupported.into())
    }
}

/// Set the receive buffer to `size` and let the peer fill it: the window has
/// a limit of its own, which the start size lowered and a larger size does
/// not raise.
fn set_receive_size(tcp: &TcpStream, size: usize) {
    let socket = SockRef::from(tcp);
    log_not_set(tcp, "the receive buffer", socket.set_recv_buffer_size(size));
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let set = socket.recv_buffer_size().and_then(|granted| {
            let granted = i32::try_from(granted).unwrap_or(i32::MAX);
            set_int(tcp, libc::IPPROTO_TCP, libc::TCP_WINDOW_CLAMP, granted)
        });
        log_not_set(tcp, "the receive window's limit", set);
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn set_int(
    tcp: &TcpStream,
    level: libc::c_int,
    name: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    // SAFETY: the descriptor is open while `tcp` is borrowed, and `value`
    // is an `int`, as both options take.
    let rc = unsafe {
        libc::setsockopt(
            std::os::fd::AsRawFd::as_raw_fd(tcp),
            level,
            name,
            (&raw const value).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl SharedTcp {
    fn new(tcp: TcpStream, write_timeout: Duration) -> Self {
        Self(Arc::new(Shared {
            tcp,
            write_timeout,
            stall: Mutex::new(None),
            ended_for: OnceLock::new(),
            given_up: CancellationToken::new(),
            open: AtomicBool::new(false),
        }))
    }

    pub(crate) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.tcp.local_addr()
    }

    /// Let `side` hold more than its start size, for a role that carries its
    /// media over this connection: `size` bytes, or for 0 what the kernel
    /// finds right. `logged` is the server's, for its one line about a
    /// kernel that does not take the side back.
    pub(crate) fn open(&self, side: Side, size: u64, logged: &Once) {
        if !SIZES_SET || self.0.open.swap(true, Ordering::Relaxed) {
            return;
        }
        let tcp = &self.0.tcp;
        let size = match usize::try_from(size).unwrap_or(usize::MAX) {
            0 => match size_by_kernel(tcp, side) {
                Ok(()) => return,
                Err(e) => {
                    logged.call_once(|| {
                        tracing::debug!(
                            target: "tst_rtp::server",
                            error = %e,
                            size = OPENED_BUFFER,
                            "the kernel does not take a buffer back into its own sizing; \
                             connections that carry media get a set size"
                        );
                    });
                    OPENED_BUFFER
                }
            },
            size => size,
        };
        match side {
            Side::Receive => set_receive_size(tcp, size),
            Side::Send => {
                let set = SockRef::from(tcp).set_send_buffer_size(size);
                log_not_set(tcp, "the send buffer", set);
            }
        }
    }

    /// Both sides back at their start size, when a role has opened one.
    pub(crate) fn start_sizes(&self) {
        if self.0.open.swap(false, Ordering::Relaxed) {
            set_start_sizes(&self.0.tcp);
        }
    }

    /// End the connection with a reset: the session's read loop ends, every
    /// later write fails, a write that waits fails at its next look, and
    /// [`EndGuard`] resets. The first reason stays.
    pub(crate) fn give_up(&self, reason: EndedFor) {
        if self.0.ended_for.set(reason).is_ok() {
            self.0.given_up.cancel();
        }
    }

    /// Resolves once the server has given the connection up.
    pub(crate) async fn given_up(&self) {
        self.0.given_up.cancelled().await;
    }

    fn check_given_up(&self) -> io::Result<()> {
        if self.0.given_up.is_cancelled() {
            return Err(write_stalled());
        }
        Ok(())
    }

    /// The socket takes nothing now: wait on, unless the peer has stalled.
    fn poll_stall(&self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        if !RESETS_STALLED {
            return Poll::Pending;
        }
        let timeout = self.0.write_timeout;
        let every = LOOK_EVERY.min(timeout / 10);
        let now = Instant::now();
        let mut stall = self.0.stall.lock().unwrap_or_else(PoisonError::into_inner);
        let stall = stall.get_or_insert_with(|| Stall {
            since: now,
            seen: now,
            lacking: lacking(&self.0.tcp),
            look: Box::pin(tokio::time::sleep(every)),
        });
        // A write that waits is polled at every look, so an older one was
        // dropped. Without a count nobody knows what the peer has taken
        // since; with one the next look tells.
        if stall.lacking.is_none() && now - stall.seen > 2 * every {
            stall.since = now;
        }
        stall.seen = now;
        while stall.look.as_mut().poll(cx).is_ready() {
            let lacks = lacking(&self.0.tcp);
            // Nothing is written while a write waits: the count only falls.
            if lacks
                .zip(stall.lacking)
                .is_some_and(|(lacks, last)| lacks < last)
            {
                stall.since = now;
            }
            stall.lacking = lacks;
            if now - stall.since >= timeout {
                self.give_up(EndedFor::Stalled);
                return Poll::Ready(Err(write_stalled()));
            }
            // From the clock as it is by now, or a look that took long would
            // be due again at once.
            stall.look.as_mut().reset(Instant::now() + every);
        }
        Poll::Pending
    }

    fn poll_write_with(
        &self,
        cx: &mut Context<'_>,
        write: impl Fn(&TcpStream) -> io::Result<usize>,
    ) -> Poll<io::Result<usize>> {
        self.check_given_up()?;
        let r = loop {
            match self.0.tcp.poll_write_ready(cx) {
                Poll::Pending => return self.poll_stall(cx),
                Poll::Ready(Err(e)) => break Err(e),
                Poll::Ready(Ok(())) => {}
            }
            match write(&self.0.tcp) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                r => break r,
            }
        };
        *self.0.stall.lock().unwrap_or_else(PoisonError::into_inner) = None;
        Poll::Ready(r)
    }
}

impl AsyncRead for SharedTcp {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            ready!(self.0.tcp.poll_read_ready(cx))?;
            match self.0.tcp.try_read(buf.initialize_unfilled()) {
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }
}

impl AsyncWrite for SharedTcp {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_with(cx, |tcp| tcp.try_write(bytes))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_with(cx, |tcp| tcp.try_write_vectored(bufs))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        // On Windows a connection with its write side shut is not reset.
        self.check_given_up()?;
        Poll::Ready(match SockRef::from(&self.0.tcp).shutdown(Shutdown::Write) {
            // As a `TcpStream`'s shutdown: a peer that has reset the
            // connection has ended this side too.
            Err(e) if e.kind() == ErrorKind::NotConnected => Ok(()),
            r => r,
        })
    }
}

/// How many live connections the server has reset, by the reason. A clone
/// counts on after its server has gone.
#[derive(Clone, Default)]
pub(crate) struct ResetCounts {
    /// The peer acknowledged nothing for the write timeout.
    pub(crate) write_timeouts: Arc<AtomicU64>,
}

/// Dropped when the connection's task ends, on every way out: a return, an
/// abort, a panic, the runtime's shutdown, a TLS handshake that fails. The
/// task declares it before everything else that uses the socket, so it is
/// dropped last.
pub(crate) struct EndGuard {
    tcp: SharedTcp,
    peer: SocketAddr,
    ended: EndedConnections,
    resets: ResetCounts,
}

impl EndGuard {
    /// Also sets the socket's options, before the first byte. The listener's
    /// own socket is left alone: a small buffer there would keep the window
    /// of every connection small for its whole life.
    pub(crate) fn new(
        tcp: TcpStream,
        peer: SocketAddr,
        write_timeout: Duration,
        ended: EndedConnections,
        resets: ResetCounts,
    ) -> (Self, SharedTcp) {
        log_not_set(&tcp, "TCP_NODELAY", tcp.set_nodelay(true));
        set_start_sizes(&tcp);
        let tcp = SharedTcp::new(tcp, write_timeout);
        let guard = Self {
            tcp: tcp.clone(),
            peer,
            ended,
            resets,
        };
        (guard, tcp)
    }
}

impl Drop for EndGuard {
    fn drop(&mut self) {
        let shared = &*self.tcp.0;
        let socket = SockRef::from(&shared.tcp);
        let Some(&reason) = shared.ended_for.get() else {
            self.ended.hold(socket, self.peer);
            return;
        };
        let lacking = lacking(&shared.tcp);
        let reset = socket.set_linger(Some(Duration::ZERO)).is_ok();
        if reset {
            let count = match reason {
                EndedFor::Stalled => &self.resets.write_timeouts,
            };
            count.fetch_add(1, Ordering::Relaxed);
        }
        warn_given_up(self.peer, reason, lacking, reset);
    }
}

/// The log line of a live connection that the server gave up.
fn warn_given_up(peer: SocketAddr, reason: EndedFor, lacking: Option<usize>, reset: bool) {
    let why = match (reset, reason) {
        (true, EndedFor::Stalled) => {
            "the peer acknowledged nothing within the write timeout while a write waited; \
             connection reset"
        }
        (false, EndedFor::Stalled) => {
            "the peer acknowledged nothing within the write timeout while a write waited; \
             the connection could not be reset and is closed in order"
        }
    };
    tracing::warn!(
        target: "tst_rtp::server",
        peer = %peer,
        unacknowledged_bytes = lacking,
        "{why}"
    );
}

/// The log line of an ended connection that was cut.
pub(crate) fn warn_cut(cut: &Cut) {
    let why = match (cut.reset, cut.cause) {
        (true, CutCause::Bound) => {
            "the peer did not acknowledge the last bytes within the undelivered timeout; \
             connection reset"
        }
        (true, CutCause::Cap) => {
            "as many ended connections with undelivered bytes are followed as there may be \
             sessions; connection reset to make room"
        }
        (true, CutCause::NotHeld) => {
            "no descriptor or thread left to follow an ended connection with undelivered \
             bytes; connection reset"
        }
        (false, _) => {
            "an ended connection with undelivered bytes could not be reset; the system keeps them"
        }
    };
    tracing::warn!(
        target: "tst_rtp::server",
        peer = %cut.peer,
        undelivered_bytes = cut.undelivered,
        "{why}"
    );
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// `errno` 92 on Linux: before 5.15 the kernel has no `SO_BUF_LOCK`.
    pub(super) const ENOPROTOOPT: i32 = 92;

    thread_local! {
        /// Whether [`size_by_kernel`] is refused on this thread.
        pub(super) static NO_BUF_LOCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// What [`lacking`] answers on this thread in place of the system.
        pub(super) static LACKING: std::cell::Cell<Option<Option<usize>>> =
            const { std::cell::Cell::new(None) };
        /// How often [`LACKING`] has answered.
        static LOOKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        /// How long the next answer takes, on the paused clock.
        static LOOK_TAKES: std::cell::Cell<Duration> =
            const { std::cell::Cell::new(Duration::ZERO) };
    }

    pub(super) fn looked() {
        LOOKS.set(LOOKS.get() + 1);
        let takes = LOOK_TAKES.take();
        if !takes.is_zero() {
            // The clock moves at the first poll.
            let mut advance = std::pin::pin!(tokio::time::advance(takes));
            let _ = advance
                .as_mut()
                .poll(&mut Context::from_waker(std::task::Waker::noop()));
        }
    }

    /// The events logged while it is the subscriber, each as one line.
    #[derive(Clone, Default)]
    pub(in crate::rtsp::server) struct Lines(Arc<Mutex<Vec<String>>>);

    #[cfg(target_os = "linux")]
    impl Lines {
        pub(in crate::rtsp::server) fn of(&self, level: &str) -> Vec<String> {
            let mut lines = self.0.lock().unwrap().clone();
            lines.retain(|l| l.starts_with(level) && l.contains(" tst_rtp::"));
            lines
        }

        pub(in crate::rtsp::server) fn warnings(&self) -> Vec<String> {
            self.of("WARN")
        }
    }

    impl tracing::field::Visit for Lines {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            let mut lines = self.0.lock().unwrap();
            let line = lines.last_mut().unwrap();
            line.push_str(&format!(" {}={value:?}", field.name()));
        }
    }

    impl tracing::Subscriber for Lines {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let m = event.metadata();
            let head = format!("{} {}", m.level(), m.target());
            self.0.lock().unwrap().push(head);
            event.record(&mut self.clone());
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Shutting a connection the peer has reset is no failure: the server
    /// reads on after a completed shutdown only.
    #[tokio::test]
    async fn a_shutdown_after_the_peers_reset_succeeds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (tcp, _) = listener.accept().await.unwrap();
        let mut tcp = SharedTcp::new(tcp, Duration::from_secs(30));
        SockRef::from(&client)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(client);
        assert!(tcp.read(&mut [0u8; 8]).await.is_err(), "no reset");
        tcp.shutdown().await.unwrap();
    }

    /// One warning a cut: the peer's address, how much was not acknowledged
    /// and why.
    #[test]
    fn a_cut_is_warned_of_with_the_peers_address() {
        let warned = |cause, reset| {
            let lines = Lines::default();
            tracing::subscriber::with_default(lines.clone(), || {
                warn_cut(&Cut {
                    peer: "192.0.2.7:5004".parse().unwrap(),
                    undelivered: 4_711,
                    cause,
                    reset,
                });
            });
            let lines = lines.0.lock().unwrap();
            let [line] = &lines[..] else {
                panic!("{lines:?}")
            };
            assert!(line.starts_with("WARN tst_rtp::server "), "{line}");
            assert!(line.contains(" peer=192.0.2.7:5004"), "{line}");
            assert!(line.contains(" undelivered_bytes=4711"), "{line}");
            line.clone()
        };
        let line = warned(CutCause::Bound, true);
        assert!(line.contains("within the undelivered timeout"), "{line}");
        assert!(line.contains("connection reset"), "{line}");
        let line = warned(CutCause::Cap, true);
        assert!(line.contains("to make room"), "{line}");
        let line = warned(CutCause::NotHeld, true);
        assert!(line.contains("no descriptor or thread"), "{line}");
        let line = warned(CutCause::Bound, false);
        assert!(line.contains("could not be reset"), "{line}");
    }

    /// Its count is left out where the system has none.
    #[test]
    fn a_given_up_connection_that_cannot_be_reset_is_warned_of_as_such() {
        let warned = |lacking, reset| {
            let lines = Lines::default();
            tracing::subscriber::with_default(lines.clone(), || {
                let peer = "192.0.2.7:5004".parse().unwrap();
                warn_given_up(peer, EndedFor::Stalled, lacking, reset);
            });
            let lines = lines.0.lock().unwrap();
            let [line] = &lines[..] else {
                panic!("{lines:?}")
            };
            assert!(line.starts_with("WARN tst_rtp::server "), "{line}");
            assert!(line.contains(" peer=192.0.2.7:5004"), "{line}");
            assert!(line.contains("within the write timeout"), "{line}");
            line.clone()
        };
        let line = warned(Some(4_711), true);
        assert!(line.contains(" unacknowledged_bytes=4711"), "{line}");
        assert!(line.contains("connection reset"), "{line}");
        let line = warned(None, false);
        assert!(!line.contains("unacknowledged_bytes"), "{line}");
        assert!(line.contains("could not be reset"), "{line}");
    }

    const TIMEOUT: Duration = Duration::from_secs(30);

    /// A connection whose next write waits.
    async fn full() -> (SharedTcp, std::net::TcpStream) {
        full_with(TIMEOUT).await
    }

    async fn full_with(write_timeout: Duration) -> (SharedTcp, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_nonblocking(true).unwrap();
        let tcp = SharedTcp::new(TcpStream::from_std(tcp).unwrap(), write_timeout);
        fill(&tcp).await;
        (tcp, peer)
    }

    /// Write until the socket has taken nothing for 50 ms of real time.
    async fn fill(tcp: &SharedTcp) {
        let mut taken = std::time::Instant::now();
        while taken.elapsed() < Duration::from_millis(50) {
            match tcp.0.tcp.try_write(&[0; 64 * 1024]) {
                Ok(_) => taken = std::time::Instant::now(),
                // Lets the driver see that there is room again.
                Err(_) => tokio::task::yield_now().await,
            }
        }
    }

    /// A write that waits for `limit` and is then dropped.
    async fn waits(tcp: &SharedTcp, limit: Duration) {
        use tokio::io::AsyncWriteExt;
        let r = tokio::time::timeout(limit, tcp.clone().write(b"x")).await;
        assert!(r.is_err(), "{r:?}");
    }

    /// The settings are there on every system, the rule is not yet.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[tokio::test(start_paused = true)]
    async fn a_peer_that_stalls_is_not_given_up_where_the_rule_is_off_loopback() {
        let lines = Lines::default();
        let _logs = tracing::subscriber::set_default(lines.clone());
        let resets = ResetCounts::default();
        let (tcp, _peer) = full().await;
        let guard = EndGuard {
            tcp: tcp.clone(),
            peer: "192.0.2.7:5004".parse().unwrap(),
            ended: EndedConnections::new(TIMEOUT, 1, warn_cut),
            resets: resets.clone(),
        };
        waits(&tcp, 3 * TIMEOUT).await;
        assert!(!tcp.0.given_up.is_cancelled());
        drop(guard);
        assert_eq!(resets.write_timeouts.load(Ordering::Relaxed), 0);
        let lines = lines.0.lock().unwrap();
        assert!(!lines.iter().any(|l| l.starts_with("WARN")), "{lines:?}");
    }

    /// What a kernel before 5.15 gives an opened side.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn without_the_lock_option_the_role_gets_a_size() {
        async fn accepted() -> (EndGuard, SharedTcp, std::net::TcpStream) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (tcp, peer) = listener.accept().await.unwrap();
            let ended = EndedConnections::new(TIMEOUT, 1, warn_cut);
            let (guard, tcp) = EndGuard::new(tcp, peer, TIMEOUT, ended, ResetCounts::default());
            (guard, tcp, client)
        }
        let sizes = |tcp: &SharedTcp| {
            let s = SockRef::from(&tcp.0.tcp);
            (s.recv_buffer_size().unwrap(), s.send_buffer_size().unwrap())
        };
        // The kernel's limit may cut a size.
        let granted = {
            let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None);
            let s = s.unwrap();
            s.set_recv_buffer_size(1024 * 1024).unwrap();
            s.set_send_buffer_size(1024 * 1024).unwrap();
            (s.recv_buffer_size().unwrap(), s.send_buffer_size().unwrap())
        };
        let lines = Lines::default();
        let _logs = tracing::subscriber::set_default(lines.clone());
        NO_BUF_LOCK.set(true);
        let logged = Once::new();

        let (_guard, publisher, _client) = accepted().await;
        let start = sizes(&publisher);
        publisher.open(Side::Receive, 0, &logged);
        assert_eq!(sizes(&publisher), (granted.0, start.1));
        let mut window: libc::c_int = 0;
        let mut len = size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `window` and `len` are valid for the call.
        let rc = unsafe {
            libc::getsockopt(
                std::os::fd::AsRawFd::as_raw_fd(&publisher.0.tcp),
                libc::IPPROTO_TCP,
                libc::TCP_WINDOW_CLAMP,
                (&raw mut window).cast(),
                &raw mut len,
            )
        };
        assert_eq!((rc, window as usize), (0, granted.0), "the window's limit");

        let (_guard, reader, _client) = accepted().await;
        reader.open(Side::Send, 0, &logged);
        assert_eq!(sizes(&reader), (start.0, granted.1));

        let lines = lines.0.lock().unwrap();
        let said = |l: &&String| l.contains("its own sizing");
        let said: Vec<_> = lines.iter().filter(said).collect();
        assert_eq!(said.len(), 1, "one line a server: {lines:?}");
        assert!(said[0].starts_with("DEBUG tst_rtp::server "), "{said:?}");
    }

    /// When a peer has stalled. The clock is paused and the system's count
    /// is the test's; the socket is a real one that is full.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod stall {
        use super::*;
        use std::io::Read;
        use tokio::io::AsyncWriteExt;
        use tokio::time::{advance, timeout};

        /// The time from `began` until a waiting write finds the peer
        /// stalled; the timer's granularity is 1 ms.
        async fn stalls(tcp: &SharedTcp, began: Instant) -> Duration {
            let r = timeout(10 * TIMEOUT, tcp.clone().write(b"x")).await;
            let e = r.expect("the peer is not found stalled").unwrap_err();
            assert_eq!(e.kind(), ErrorKind::TimedOut);
            assert!(is_write_stalled(&e));
            began.elapsed()
        }

        fn secs(n: u64) -> Duration {
            Duration::from_secs(n)
        }

        fn within_a_look(took: Duration, expected: Duration) {
            assert!(
                took >= expected && took <= expected + LOOK_EVERY + Duration::from_millis(100),
                "stalled after {took:?}, not {expected:?}"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn a_write_dropped_while_it_waits_does_not_restart_the_clock_loopback() {
            LACKING.set(Some(Some(1000)));
            let (tcp, _peer) = full().await;
            let began = Instant::now();
            waits(&tcp, secs(20)).await;
            advance(secs(5)).await;
            within_a_look(stalls(&tcp, began).await, TIMEOUT);
        }

        #[tokio::test(start_paused = true)]
        async fn a_write_that_is_taken_restarts_the_clock_loopback() {
            LACKING.set(Some(Some(1000)));
            let (tcp, mut peer) = full().await;
            waits(&tcp, secs(20)).await;
            peer.set_nonblocking(true).unwrap();
            let mut buf = vec![0; 1024 * 1024];
            while let Ok(1..) = peer.read(&mut buf) {}
            // The kernel makes the room in real time.
            let began = std::time::Instant::now();
            while timeout(Duration::from_millis(1), tcp.clone().write(b"x"))
                .await
                .is_err()
            {
                assert!(began.elapsed() < secs(5), "no write is taken");
                while let Ok(1..) = peer.read(&mut buf) {}
            }
            fill(&tcp).await;
            let began = Instant::now();
            within_a_look(stalls(&tcp, began).await, TIMEOUT);
        }

        #[tokio::test(start_paused = true)]
        async fn a_peer_that_acknowledges_something_restarts_the_clock_loopback() {
            LACKING.set(Some(Some(1000)));
            let (tcp, _peer) = full().await;
            waits(&tcp, secs(20)).await;
            LACKING.set(Some(Some(999)));
            let began = Instant::now();
            within_a_look(stalls(&tcp, began).await, TIMEOUT);
        }

        #[tokio::test(start_paused = true)]
        async fn a_short_timeout_is_late_by_a_tenth_at_most_loopback() {
            LACKING.set(Some(Some(1000)));
            let short = LOOK_EVERY * 3 / 2;
            let (tcp, _peer) = full_with(short).await;
            let took = stalls(&tcp, Instant::now()).await;
            let late = short / 10 + Duration::from_millis(20);
            assert!((short..short + late).contains(&took), "{took:?}");
        }

        /// The thread can lose the processor in the middle of a look for
        /// longer than the time to the next one.
        #[tokio::test(start_paused = true)]
        async fn a_look_that_takes_longer_than_the_next_is_away_is_one_look_loopback() {
            LACKING.set(Some(Some(1000)));
            let (tcp, _peer) = full().await;
            waits(&tcp, LOOK_EVERY / 2).await;
            LOOKS.set(0);
            LOOK_TAKES.set(5 * LOOK_EVERY);
            waits(&tcp, LOOK_EVERY).await;
            assert_eq!(LOOK_TAKES.get(), Duration::ZERO, "no look came");
            assert_eq!(LOOKS.get(), 1);
        }

        #[tokio::test(start_paused = true)]
        async fn without_a_count_a_write_that_waits_after_a_dropped_one_starts_the_clock_loopback()
        {
            LACKING.set(Some(None));
            let (tcp, _peer) = full().await;
            waits(&tcp, secs(1)).await;
            advance(secs(30)).await;
            let began = Instant::now();
            within_a_look(stalls(&tcp, began).await, TIMEOUT);
        }

        /// It would end in order on Windows, and over TLS wait for the peer.
        #[tokio::test(start_paused = true)]
        async fn a_connection_given_up_is_not_shut_loopback() {
            let (tcp, mut peer) = full().await;
            tcp.give_up(EndedFor::Stalled);
            timeout(secs(1), tcp.given_up()).await.unwrap();
            let e = tcp.clone().shutdown().await.unwrap_err();
            assert!(is_write_stalled(&e));
            peer.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let end = peer.read_to_end(&mut Vec::new());
            assert_eq!(
                end.map_err(|e| e.kind()),
                Err(ErrorKind::WouldBlock),
                "the peer read the end of the stream"
            );
        }

        /// Whoever gives the connection up need not be a write: one that
        /// waits ends at its next look.
        #[tokio::test(start_paused = true)]
        async fn a_waiting_write_ends_when_the_connection_is_given_up_loopback() {
            let (tcp, _peer) = full().await;
            let began = Instant::now();
            let giver = tcp.clone();
            tokio::spawn(async move {
                tokio::time::sleep(secs(3)).await;
                giver.give_up(EndedFor::Stalled);
            });
            within_a_look(stalls(&tcp, began).await, secs(3));
        }
    }
}
