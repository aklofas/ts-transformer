//! One connection's TCP socket: a handle its reader and its writers share,
//! whose buffers are small but for the side that carries media, which ends a
//! connection whose peer has stalled, and the guard that ends one that holds
//! too much send memory and at the connection's end resets it, or hands it
//! over when the peer has not acknowledged everything.

use std::future::Future;
use std::io::{self, ErrorKind, IoSlice};
use std::net::{Shutdown, SocketAddr};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{Instant, Sleep};
use tokio_util::sync::CancellationToken;
use tst_core::net::ended::{Cut, CutCause, EndedConnections};

/// The longest time between two looks at a peer a write waits for, and the
/// time between two looks at a connection's send memory.
pub(super) const LOOK_EVERY: Duration = Duration::from_secs(1);

/// Whether a connection that holds too much send memory is reset. Not yet
/// elsewhere: the figures are Linux's.
const BOUNDS_SEND_MEMORY: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// What a connection's send queue may take over the size of its send side, in
/// bytes of the kernel's memory: the kernel checks the size before it queues,
/// and splitting what is queued adds to it.
pub(super) const SEND_MEMORY_MARGIN: usize = 256 * 1024;

/// How many looks in a row must find a connection over its limit before it is
/// ended: a peer that reads again after a pause can be over it until its
/// first acknowledgement arrives.
pub(super) const LOOKS_OVER_LIMIT: u32 = 3;

/// The size of each side of an accepted connection, in bytes: enough for
/// requests and replies.
const START_BUFFER: usize = 64 * 1024;

/// The size of an opened side where the kernel does not take it back into
/// its own sizing (Linux and Android before kernel 5.15, every other system)
/// or refuses the size that was set, in bytes; the kernel may grant less.
/// Linux holds twice the size.
const OPENED_BUFFER: usize = if cfg!(any(target_os = "linux", target_os = "android")) {
    1024 * 1024
} else {
    2 * 1024 * 1024
};

/// The largest size the server sets, in bytes. Windows accepts a larger one
/// and reports it back, but may not apply it: at 256 MiB a receive side kept
/// the size it had.
const LARGEST_SET: usize = if cfg!(windows) {
    8 * 1024 * 1024
} else {
    usize::MAX
};

/// The warning of a side that has less than was set.
const LESS_GIVEN: &str = if cfg!(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos"
)) {
    "the system gives a connection's buffer less than the size set; \
     raise the system's limit for more"
} else if cfg!(windows) {
    "a connection's buffer gets less than the size set; \
     on Windows the server sets at most 8388608 bytes"
} else {
    "the system gives a connection's buffer less than the size set"
};

/// One direction of a connection, as the server sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Receive,
    Send,
}

impl Side {
    /// The setting of the size it is opened to.
    fn setting(self) -> &'static str {
        match self {
            Side::Receive => "publisher_recv_buffer",
            Side::Send => "reader_send_buffer",
        }
    }

    /// The system's limit that cuts that size, where it has a known name.
    fn limit(self) -> Option<&'static str> {
        if cfg!(any(target_os = "linux", target_os = "android")) {
            Some(match self {
                Side::Receive => "net.core.rmem_max",
                Side::Send => "net.core.wmem_max",
            })
        } else if cfg!(target_os = "macos") {
            Some("kern.ipc.maxsockbuf")
        } else {
            None
        }
    }
}

/// What a server logs once, not once a connection, about the sizes of its
/// connections' buffers.
#[derive(Debug, Default)]
pub(crate) struct SizeLogs {
    /// The kernel does not take a side back into its own sizing.
    own_sizing_refused: OnceLock<()>,
    /// A side has less than was set, by [`Side`].
    cut: [OnceLock<()>; 2],
    /// The system refused what was set, by [`Side`].
    refused: [OnceLock<()>; 2],
}

impl SizeLogs {
    /// `asked` bytes were set for `side`, which has `given` now; `refused`
    /// when the system did not take the size.
    fn log_set_size(
        &self,
        side: Side,
        asked: usize,
        given: Option<usize>,
        refused: Option<io::Error>,
    ) {
        let setting = side.setting();
        if let Some(e) = refused {
            if self.refused[side as usize].set(()).is_ok() {
                tracing::warn!(
                    target: "tst_rtp::server",
                    setting,
                    asked,
                    given,
                    error = %e,
                    "the system refused a connection's buffer size"
                );
            }
        } else if given.is_some_and(|given| given < asked)
            && self.cut[side as usize].set(()).is_ok()
        {
            tracing::warn!(
                target: "tst_rtp::server",
                setting,
                asked,
                given,
                limit = side.limit(),
                "{LESS_GIVEN}"
            );
        }
    }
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
    /// No write takes it.
    send_limit: Mutex<SendLimit>,
}

/// What the kernel holds for a connection's send side, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SendMemory {
    /// The memory of the queue, overhead included.
    pub(crate) queued: usize,
    /// The side's size, as `SO_SNDBUF` reads it back.
    pub(crate) size: usize,
}

/// How much send memory a connection may hold: [`SEND_MEMORY_MARGIN`] over
/// the largest size of its send side. The size of the moment would not do:
/// the kernel lowers it below the queue when it is short of memory.
#[derive(Debug, Default)]
struct SendLimit {
    /// The largest size seen since the server last set or opened the side.
    size: usize,
    /// The largest before that. It counts until the queue has been seen
    /// under the new limit: what a role has queued outlives the role.
    before: usize,
    /// How many looks in a row have found the queue over the limit.
    looks_over: u32,
}

impl SendLimit {
    /// The server sets or opens the side.
    fn side_changes(&mut self) {
        self.before = self.before.max(self.size);
        self.size = 0;
    }

    /// The queue, with the size that limits it, when it is over the limit.
    fn look(&mut self, now: SendMemory) -> Option<SendMemory> {
        let SendMemory { queued, size } = now;
        self.size = self.size.max(size);
        if queued <= self.size + SEND_MEMORY_MARGIN {
            self.before = 0;
        }
        let size = self.size.max(self.before);
        if queued <= size + SEND_MEMORY_MARGIN {
            self.looks_over = 0;
            return None;
        }
        self.looks_over += 1;
        Some(SendMemory { queued, size })
    }
}

/// Why the server resets a live connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EndedFor {
    /// A write waited and the peer acknowledged nothing for the write
    /// timeout, or without a count no write was taken for that long.
    Stalled,
    /// The send queue was over its limit; the size is the one that limits it.
    SendMemory(SendMemory),
}

/// A write that waits, or one that was dropped while it waited and that no
/// taken write has followed.
#[derive(Debug)]
struct Stall {
    /// When the write began to wait, or the last look since that found the
    /// peer had acknowledged something.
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
struct GivenUp;

impl std::fmt::Display for GivenUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server has given the connection up")
    }
}

impl std::error::Error for GivenUp {}

/// Whether a write failed because the server has given the connection up.
/// [`EndGuard`] warns of that, once a connection; whoever wrote does not.
pub(crate) fn is_given_up(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<GivenUp>())
}

fn given_up_error() -> io::Error {
    io::Error::new(ErrorKind::TimedOut, GivenUp)
}

/// The bytes the peer has not acknowledged; `None` where a stall is judged by
/// the write that waits alone.
fn lacking(tcp: &TcpStream) -> Option<usize> {
    #[cfg(test)]
    if let Some(answer) = tests::LACKING.get() {
        tests::looked();
        return answer;
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // The bytes written are not needed there.
        tst_core::net::unacknowledged_bytes(std::os::fd::AsFd::as_fd(tcp), 0)
    }
    #[cfg(target_os = "macos")]
    {
        send_queue(tcp)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    {
        // Windows' count falls now and then for over a minute although the
        // peer reads nothing, so a stalled peer would be kept that long. No
        // other system's has been measured.
        let _ = tcp;
        None
    }
}

/// The bytes in the socket's send buffer, which TCP drops only once they are
/// acknowledged. `None` when the call fails.
#[cfg(target_os = "macos")]
fn send_queue(tcp: &TcpStream) -> Option<usize> {
    let mut n: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: the descriptor is open while `tcp` is borrowed, and the option
    // writes at most `len` bytes through the valid pointer.
    let rc = unsafe {
        libc::getsockopt(
            std::os::fd::AsRawFd::as_raw_fd(tcp),
            libc::SOL_SOCKET,
            libc::SO_NWRITE,
            (&raw mut n).cast(),
            &raw mut len,
        )
    };
    if rc == 0 {
        usize::try_from(n).ok()
    } else {
        None
    }
}

/// The kernel's figures for the send side, both of one moment.
fn send_memory(tcp: &TcpStream) -> io::Result<SendMemory> {
    #[cfg(test)]
    if let Some(answer) = tests::SEND_MEMORY.with_borrow_mut(|a| a.as_mut().map(|a| a())) {
        return answer;
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        #[cfg(target_os = "linux")]
        use libc::SO_MEMINFO;
        // `libc` does not name it there.
        #[cfg(target_os = "android")]
        const SO_MEMINFO: libc::c_int = 55;
        send_memory_by(tcp, SO_MEMINFO)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = tcp;
        Err(ErrorKind::Unsupported.into())
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn send_memory_by(tcp: &TcpStream, option: libc::c_int) -> io::Result<SendMemory> {
    // The places of the two figures in the answer, `SK_MEMINFO_SNDBUF` and
    // `SK_MEMINFO_WMEM_QUEUED`, which `libc` does not name on Android.
    const SIZE: usize = 3;
    const QUEUED: usize = 5;
    let mut figures = [0u32; QUEUED + 1];
    let mut len = size_of_val(&figures) as libc::socklen_t;
    // SAFETY: the descriptor is open while `tcp` is borrowed, and `figures`
    // has room for `len` bytes; the kernel cuts a longer answer to them.
    let rc = unsafe {
        libc::getsockopt(
            std::os::fd::AsRawFd::as_raw_fd(tcp),
            libc::SOL_SOCKET,
            option,
            figures.as_mut_ptr().cast(),
            &raw mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if (len as usize) < size_of_val(&figures) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("an answer of {len} bytes"),
        ));
    }
    Ok(SendMemory {
        queued: figures[QUEUED] as usize,
        size: figures[SIZE] as usize,
    })
}

/// Both sides at their start size.
fn set_start_sizes(tcp: &TcpStream) {
    let socket = SockRef::from(tcp);
    let receive = socket.set_recv_buffer_size(START_BUFFER);
    log_not_set(tcp, "the receive buffer's start size", receive);
    let send = socket.set_send_buffer_size(START_BUFFER);
    log_not_set(tcp, "the send buffer's start size", send);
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

fn set_size(tcp: &TcpStream, side: Side, size: usize) -> io::Result<()> {
    #[cfg(test)]
    let size = tests::TAKES_SIZE.get()(size)?;
    let socket = SockRef::from(tcp);
    match side {
        Side::Receive => socket.set_recv_buffer_size(size),
        Side::Send => socket.set_send_buffer_size(size),
    }
}

/// The size of `side` as the system reports it.
fn size_of_side(tcp: &TcpStream, side: Side) -> io::Result<usize> {
    let socket = SockRef::from(tcp);
    match side {
        Side::Receive => socket.recv_buffer_size(),
        Side::Send => socket.send_buffer_size(),
    }
}

/// The size the system gave a side for which it reports `size`.
fn given(size: usize) -> usize {
    if cfg!(any(target_os = "linux", target_os = "android")) {
        // Linux reports twice the size it gives.
        size / 2
    } else {
        size
    }
}

/// Let the peer fill a receive side of `size` bytes: the window has a limit
/// of its own, which the start size lowered and a larger size does not raise.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn open_window(tcp: &TcpStream, size: usize) -> io::Result<()> {
    let size = i32::try_from(size).unwrap_or(i32::MAX);
    set_int(tcp, libc::IPPROTO_TCP, libc::TCP_WINDOW_CLAMP, size)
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
            send_limit: Mutex::default(),
        }))
    }

    pub(crate) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.tcp.local_addr()
    }

    /// Let `side` hold more than its start size, for a role that carries its
    /// media over this connection: `size` bytes, or for 0 what the kernel
    /// finds right. `logs` is the server's.
    pub(crate) fn open(&self, side: Side, size: u64, logs: &SizeLogs) {
        if self.0.open.swap(true, Ordering::Relaxed) {
            return;
        }
        if side == Side::Send {
            self.send_limit().side_changes();
        }
        let tcp = &self.0.tcp;
        let asked = usize::try_from(size).unwrap_or(usize::MAX);
        let size = match asked {
            0 => match size_by_kernel(tcp, side) {
                Ok(()) => return,
                Err(e) => {
                    logs.own_sizing_refused.get_or_init(|| {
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
            size => size.min(LARGEST_SET),
        };
        let mut set = set_size(tcp, side, size);
        let mut refused = None;
        if asked > 0
            && let Err(e) = set
        {
            // The start size would slow a role that carries media.
            refused = Some(e);
            set = set_size(tcp, side, OPENED_BUFFER);
        }
        let taken = set.is_ok();
        if let Err(e) = set {
            tracing::debug!(
                target: "tst_rtp::server",
                peer = tcp.peer_addr().ok().map(tracing::field::display),
                setting = side.setting(),
                asked,
                error = %e,
                "the size of an opened buffer could not be set"
            );
        }
        let reported = size_of_side(tcp, side);
        // macOS refuses every size on a connection its peer has reset, which
        // says nothing about the setting. The price: a live connection that
        // takes neither size has only the debug line above, and so has one
        // that refuses a set size equal to the role's own, asked twice then.
        if asked > 0 && taken {
            let given = reported.as_ref().ok().map(|&size| given(size));
            logs.log_set_size(side, asked, given, refused);
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if side == Side::Receive {
            let set = reported.and_then(|size| open_window(tcp, size));
            log_not_set(tcp, "the receive window's limit", set);
        }
    }

    /// Both sides back at their start size, when a role has opened one.
    pub(crate) fn start_sizes(&self) {
        if self.0.open.swap(false, Ordering::Relaxed) {
            // It may have grown since the last look.
            let size = SockRef::from(&self.0.tcp).send_buffer_size();
            let mut limit = self.send_limit();
            limit.size = limit.size.max(size.unwrap_or(0));
            limit.side_changes();
            drop(limit);
            set_start_sizes(&self.0.tcp);
        }
    }

    fn send_limit(&self) -> MutexGuard<'_, SendLimit> {
        self.0
            .send_limit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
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
            return Err(given_up_error());
        }
        Ok(())
    }

    /// The socket takes nothing now: wait on, unless the peer has stalled.
    fn poll_stall(&self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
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
        // since; with one the next look tells. A runtime that polls more than
        // two looks after the last poll starts the clock again too: the reset
        // then comes a whole write timeout after that delay.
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
                return Poll::Ready(Err(given_up_error()));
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
            match self.0.tcp.try_read_buf(buf) {
                Ok(_) => return Poll::Ready(Ok(())),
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

/// How many live connections the server has reset, by the reason, and whether
/// it can bound their send memory. A clone counts on after its server has
/// gone.
#[derive(Clone, Default)]
pub(crate) struct ResetCounts {
    /// No write was taken for the write timeout.
    pub(crate) write_timeouts: Arc<AtomicU64>,
    /// The send queue was over its limit.
    pub(crate) send_memory: Arc<AtomicU64>,
    /// Set once the system has refused the figures: the server asks no more.
    no_send_memory: Arc<OnceLock<()>>,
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

    /// Run `connection`, all that the connection's task does, and look at the
    /// send memory once a second whatever it waits for. `None` when a look has
    /// given the connection up: the caller drops what is left of
    /// `connection`, a write that waits included.
    pub(crate) async fn watch<T>(
        &self,
        mut connection: Pin<&mut impl Future<Output = T>>,
    ) -> Option<T> {
        let mut next = pin!(tokio::time::sleep(LOOK_EVERY));
        while self.bounds_send_memory() {
            tokio::select! {
                // The clock first: a busy connection leaves nothing of what
                // the runtime lets a task do at once.
                biased;
                () = next.as_mut() => {
                    if let Some(over) = self.over_limit()
                        && self.tcp.send_limit().looks_over >= LOOKS_OVER_LIMIT
                    {
                        self.tcp.give_up(EndedFor::SendMemory(over));
                        return None;
                    }
                    // From the clock as it is by now: a late look is one
                    // look, and the next is a whole wait away.
                    next.as_mut().reset(Instant::now() + LOOK_EVERY);
                }
                r = connection.as_mut() => return Some(r),
            }
        }
        Some(connection.await)
    }

    fn bounds_send_memory(&self) -> bool {
        BOUNDS_SEND_MEMORY && self.resets.no_send_memory.get().is_none()
    }

    /// One look at the send memory: what is held when it is over the limit.
    fn over_limit(&self) -> Option<SendMemory> {
        if !self.bounds_send_memory() {
            return None;
        }
        match send_memory(&self.tcp.0.tcp) {
            Ok(now) => self.tcp.send_limit().look(now),
            Err(e) => {
                self.resets.no_send_memory.get_or_init(|| {
                    tracing::debug!(
                        target: "tst_rtp::server",
                        error = %e,
                        "the system does not say how much send memory a connection holds; \
                         it is not bounded"
                    );
                });
                None
            }
        }
    }
}

impl Drop for EndGuard {
    fn drop(&mut self) {
        // Nobody looks at the memory of a connection that is handed over.
        if self.tcp.0.ended_for.get().is_none()
            && let Some(over) = self.over_limit()
        {
            self.tcp.give_up(EndedFor::SendMemory(over));
        }
        let shared = &*self.tcp.0;
        let socket = SockRef::from(&shared.tcp);
        let Some(&reason) = shared.ended_for.get() else {
            self.ended.hold(socket, self.peer);
            return;
        };
        let lacking = lacking(&shared.tcp);
        // macOS refuses this too when the peer has reset the connection since
        // the server gave it up: it is gone then, but is not counted, and the
        // log line says that it is closed in order.
        let reset = socket.set_linger(Some(Duration::ZERO)).is_ok();
        if reset {
            let count = match reason {
                EndedFor::Stalled => &self.resets.write_timeouts,
                EndedFor::SendMemory(_) => &self.resets.send_memory,
            };
            count.fetch_add(1, Ordering::Relaxed);
        }
        warn_given_up(self.peer, reason, lacking, reset);
    }
}

/// The log line of a live connection that the server gave up.
fn warn_given_up(peer: SocketAddr, reason: EndedFor, lacking: Option<usize>, reset: bool) {
    let why = match (reason, lacking) {
        (EndedFor::Stalled, Some(_)) => {
            "the peer acknowledged nothing within the write timeout while a write waited"
        }
        // The peer may have read a little: too little for another write.
        (EndedFor::Stalled, None) => "no write was taken within the write timeout",
        (EndedFor::SendMemory(_), _) => {
            "the connection held more send memory than its send buffer allows"
        }
    };
    let end = if reset {
        "connection reset"
    } else {
        "the connection could not be reset and is closed in order"
    };
    let held = match reason {
        EndedFor::Stalled => None,
        EndedFor::SendMemory(held) => Some(held),
    };
    tracing::warn!(
        target: "tst_rtp::server",
        peer = %peer,
        unacknowledged_bytes = lacking,
        send_memory = held.map(|h| h.queued),
        send_buffer = held.map(|h| h.size),
        "{why}; {end}"
    );
}

/// The log line of an ended connection that was cut.
pub(crate) fn warn_cut(cut: &Cut) {
    warn_of_cut(cut.peer, cut.undelivered, cut.cause, cut.reset);
}

fn warn_of_cut(peer: SocketAddr, undelivered: u64, cause: CutCause, reset: bool) {
    let why = match (reset, cause) {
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
        (true, _) => {
            "an ended connection with undelivered bytes was not followed to its end; \
             connection reset"
        }
        (false, _) => {
            "an ended connection with undelivered bytes could not be reset; the system keeps them"
        }
    };
    tracing::warn!(
        target: "tst_rtp::server",
        peer = %peer,
        undelivered_bytes = undelivered,
        "{why}"
    );
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// `errno` 92 on Linux: before 5.15 the kernel has no `SO_BUF_LOCK`.
    pub(super) const ENOPROTOOPT: i32 = 92;

    /// The answers a test gives in place of the system.
    pub(in crate::rtsp::server) type Answers = Box<dyn FnMut() -> io::Result<SendMemory>>;

    thread_local! {
        /// Whether [`size_by_kernel`] is refused on this thread.
        pub(super) static NO_BUF_LOCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// What becomes of a size [`set_size`] is given on this thread: the
        /// one the system is asked for, or a refusal.
        pub(in crate::rtsp::server) static TAKES_SIZE: std::cell::Cell<fn(usize) -> io::Result<usize>> =
            const { std::cell::Cell::new(Ok) };
        /// What [`send_memory`] answers on this thread in place of the system.
        pub(in crate::rtsp::server) static SEND_MEMORY: std::cell::RefCell<Option<Answers>> =
            const { std::cell::RefCell::new(None) };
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
            advance_now(takes);
        }
    }

    /// Move the paused clock without a wait, which would let others run.
    fn advance_now(by: Duration) {
        // It moves at the first poll.
        let advance = std::pin::pin!(tokio::time::advance(by));
        let _ = advance.poll(&mut Context::from_waker(std::task::Waker::noop()));
    }

    /// The events logged while it is the subscriber, each as one line.
    #[derive(Clone, Default)]
    pub(in crate::rtsp::server) struct Lines(Arc<Mutex<Vec<String>>>);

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

    async fn accepted_by_a_server() -> (SharedTcp, std::net::TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (tcp, _) = listener.accept().await.unwrap();
        (SharedTcp::new(tcp, TIMEOUT), peer)
    }

    /// The caller's room may be large and is not the read's to prepare.
    #[tokio::test]
    async fn a_read_touches_only_the_room_it_fills_loopback() {
        use std::io::Write;
        let (mut tcp, mut peer) = accepted_by_a_server().await;
        peer.write_all(b"0123456789").unwrap();
        let mut room = vec![std::mem::MaybeUninit::uninit(); 64 * 1024];
        let mut buf = ReadBuf::uninit(&mut room);
        std::future::poll_fn(|cx| Pin::new(&mut tcp).poll_read(cx, &mut buf))
            .await
            .unwrap();
        assert_eq!(buf.filled(), b"0123456789");
        assert_eq!(buf.initialized().len(), 10);
    }

    #[tokio::test]
    async fn a_read_waits_for_bytes_and_ends_with_the_peer_loopback() {
        use std::io::Write;
        use tokio::io::AsyncReadExt;
        let (mut tcp, mut peer) = accepted_by_a_server().await;
        peer.write_all(b"x").unwrap();
        // More room than bytes: the socket still counts as readable after it.
        assert_eq!(tcp.read(&mut [0; 8]).await.unwrap(), 1);

        let mut room = [std::mem::MaybeUninit::uninit(); 8];
        let mut buf = ReadBuf::uninit(&mut room);
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let r = Pin::new(&mut tcp).poll_read(&mut cx, &mut buf);
        assert!(r.is_pending(), "{r:?}");
        assert!(buf.filled().is_empty());

        peer.shutdown(Shutdown::Write).unwrap();
        std::future::poll_fn(|cx| Pin::new(&mut tcp).poll_read(cx, &mut buf))
            .await
            .unwrap();
        assert!(buf.filled().is_empty());
    }

    /// One warning a cut: the peer's address, how much was not acknowledged
    /// and why.
    #[test]
    fn a_cut_is_warned_of_with_the_peers_address() {
        let warned = |cause, reset| {
            let lines = Lines::default();
            tracing::subscriber::with_default(lines.clone(), || {
                warn_of_cut("192.0.2.7:5004".parse().unwrap(), 4_711, cause, reset);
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
        assert!(line.contains("the peer acknowledged nothing"), "{line}");
        assert!(line.contains(" unacknowledged_bytes=4711"), "{line}");
        assert!(line.contains("connection reset"), "{line}");
        let line = warned(None, false);
        assert!(line.contains("no write was taken within"), "{line}");
        assert!(!line.contains("acknowledged"), "{line}");
        assert!(line.contains("could not be reset"), "{line}");
    }

    #[test]
    fn a_reset_for_send_memory_is_warned_of_with_what_was_held() {
        for reset in [true, false] {
            let lines = Lines::default();
            tracing::subscriber::with_default(lines.clone(), || {
                let held = SendMemory {
                    queued: 4_711,
                    size: 1_024,
                };
                let peer = "192.0.2.7:5004".parse().unwrap();
                warn_given_up(peer, EndedFor::SendMemory(held), Some(99), reset);
            });
            let lines = lines.0.lock().unwrap();
            let [line] = &lines[..] else {
                panic!("{lines:?}")
            };
            assert!(line.starts_with("WARN tst_rtp::server "), "{line}");
            assert!(line.contains(" peer=192.0.2.7:5004"), "{line}");
            assert!(line.contains(" send_memory=4711"), "{line}");
            assert!(line.contains(" send_buffer=1024"), "{line}");
            assert!(!line.contains("write timeout"), "{line}");
            assert_eq!(line.contains("connection reset"), reset, "{line}");
            assert_eq!(line.contains("could not be reset"), !reset, "{line}");
        }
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

    /// What a kernel before 5.15 gives an opened side. Linux only: no other
    /// system has the option.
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
        let logs = SizeLogs::default();

        let (_guard, publisher, _client) = accepted().await;
        let start = sizes(&publisher);
        publisher.open(Side::Receive, 0, &logs);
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
        reader.open(Side::Send, 0, &logs);
        assert_eq!(sizes(&reader), (start.0, granted.1));

        let lines = lines.0.lock().unwrap();
        let said = |l: &&String| l.contains("its own sizing");
        let said: Vec<_> = lines.iter().filter(said).collect();
        assert_eq!(said.len(), 1, "one line a server: {lines:?}");
        assert!(said[0].starts_with("DEBUG tst_rtp::server "), "{said:?}");
    }

    /// The sizes of an opened side, on a system whose limits are the test's or
    /// its own.
    mod set_sizes {
        use super::*;
        use crate::rtsp::server::test_support::reads;

        const MIB: usize = 1024 * 1024;
        const KIB: usize = 1024;
        /// Below the limit of any system.
        const CUT: usize = 128 * KIB;

        /// The most a set size gives `side`; `None` on a system where that
        /// has not been measured.
        fn most(side: Side) -> Option<usize> {
            if cfg!(target_os = "macos") {
                // As measured, with `kern.ipc.maxsockbuf` as it comes.
                return Some(6 * MIB);
            }
            if cfg!(windows) {
                return Some(LARGEST_SET);
            }
            let path = format!("/proc/sys/{}", side.limit()?.replace('.', "/"));
            // An older kernel may have no such file in a network namespace.
            let limit = std::fs::read_to_string(&path).unwrap_or_else(|e| {
                panic!("the row's precondition is not met: {path} cannot be read: {e}")
            });
            Some(limit.trim().parse().expect(&path))
        }

        /// The size of `side` that counts.
        fn size_in_use(tcp: &TcpStream, side: Side) -> usize {
            #[cfg(windows)]
            if side == Side::Receive {
                return crate::rtsp::server::test_support::tcp_receive_buffer(&SockRef::from(tcp));
            }
            size_of_side(tcp, side).unwrap()
        }

        fn refused() -> io::Error {
            ErrorKind::OutOfMemory.into()
        }

        /// The size of `side` once a new connection has opened it to `size`.
        async fn opened(side: Side, size: usize, logs: &SizeLogs) -> usize {
            let (tcp, _peer) = accepted_by_a_server().await;
            set_start_sizes(&tcp.0.tcp);
            tcp.open(side, size as u64, logs);
            size_in_use(&tcp.0.tcp, side)
        }

        /// Two connections open each side to its size, the receive side's
        /// first: the size each side has, and the server's warnings.
        async fn two_connections_open(asked: [usize; 2]) -> ([usize; 2], Vec<String>) {
            let lines = Lines::default();
            let _logs = tracing::subscriber::set_default(lines.clone());
            let logs = SizeLogs::default();
            let mut sizes = [0; 2];
            for side in [Side::Receive, Side::Send] {
                let size = asked[side as usize];
                sizes[side as usize] = opened(side, size, &logs).await;
                assert_eq!(opened(side, size, &logs).await, sizes[side as usize]);
            }
            (sizes, lines.warnings())
        }

        /// The two settings' warnings of a size that was not given whole.
        fn assert_cut(warnings: &[String], asked: [usize; 2], given: [usize; 2]) {
            assert_eq!(warnings.len(), 2, "one a setting: {warnings:#?}");
            for (side, setting, linux) in [
                (Side::Receive, "publisher_recv_buffer", "net.core.rmem_max"),
                (Side::Send, "reader_send_buffer", "net.core.wmem_max"),
            ] {
                // A space behind the last field too.
                let line = &format!("{} ", warnings[side as usize]);
                let (asked, given) = (asked[side as usize], given[side as usize]);
                assert!(line.contains(&format!(" setting=\"{setting}\"")), "{line}");
                assert!(
                    line.contains(&format!(" asked={asked} given={given} ")),
                    "{line}"
                );
                let limit = if cfg!(any(target_os = "linux", target_os = "android")) {
                    Some(linux)
                } else if cfg!(target_os = "macos") {
                    Some("kern.ipc.maxsockbuf")
                } else {
                    None
                };
                match limit {
                    Some(limit) => {
                        assert!(line.contains(&format!(" limit=\"{limit}\"")), "{line}");
                        assert!(line.contains("raise the system's limit"), "{line}");
                    }
                    None => assert!(!line.contains("limit"), "{line}"),
                }
                let most = line.contains(&format!("at most {LARGEST_SET} bytes"));
                assert_eq!(most, cfg!(windows), "{line}");
            }
        }

        #[tokio::test]
        async fn a_size_the_system_cuts_is_kept_and_warned_of_once_a_setting_loopback() {
            TAKES_SIZE.set(|size| Ok(size.min(CUT)));
            let (sizes, warnings) = two_connections_open([MIB; 2]).await;
            assert_eq!(sizes, [reads(CUT); 2]);
            assert_cut(&warnings, [MIB; 2], [CUT; 2]);
        }

        /// Under the system's own limit, not the test's: once far more is
        /// asked, and once so little more that twice the limit, which Linux
        /// reports, is above it.
        #[tokio::test]
        async fn a_size_the_system_does_not_apply_is_warned_of_loopback() {
            let (Some(receive), Some(send)) = (most(Side::Receive), most(Side::Send)) else {
                eprintln!("skipped: how much this system gives has not been measured");
                return;
            };
            let most = [receive, send];
            let far = 256 * MIB;
            assert!(
                receive < far && send < far,
                "the row's precondition is not met: it asks for {far} bytes, \
                 and this host gives up to {most:?}"
            );
            for asked in [[far; 2], most.map(|most| most + MIB)] {
                let (sizes, warnings) = two_connections_open(asked).await;
                assert_eq!(sizes, most.map(reads), "{asked:?} asked");
                assert_cut(&warnings, asked, most);
            }
        }

        #[tokio::test]
        async fn a_size_given_whole_is_not_warned_of_loopback() {
            let (sizes, warnings) = two_connections_open([CUT; 2]).await;
            assert_eq!(sizes, [reads(CUT); 2]);
            assert!(warnings.is_empty(), "{warnings:#?}");
            // More than the size set is not less.
            const MORE: usize = CUT + 64 * KIB;
            TAKES_SIZE.set(|_| Ok(MORE));
            let (sizes, warnings) = two_connections_open([CUT; 2]).await;
            assert_eq!(sizes, [reads(MORE); 2]);
            assert!(warnings.is_empty(), "{warnings:#?}");
        }

        #[tokio::test]
        async fn a_refused_size_gives_way_to_another_and_is_warned_of_once_a_setting_loopback() {
            TAKES_SIZE.set(|size| match size {
                OPENED_BUFFER => Ok(CUT),
                _ => Err(refused()),
            });
            let (sizes, warnings) = two_connections_open([8 * MIB; 2]).await;
            assert_eq!(sizes, [reads(CUT); 2], "not left at the start size");
            let [receive, send] = &warnings[..] else {
                panic!("{warnings:#?}")
            };
            for (line, setting) in [
                (receive, "publisher_recv_buffer"),
                (send, "reader_send_buffer"),
            ] {
                assert!(line.contains(&format!(" setting=\"{setting}\"")), "{line}");
                assert!(
                    line.contains(" asked=8388608 given=131072 error="),
                    "{line}"
                );
                assert!(line.contains("refused"), "{line}");
            }
        }

        /// As macOS answers on a connection the peer has reset.
        #[tokio::test]
        async fn a_connection_that_takes_no_size_is_not_warned_of_loopback() {
            TAKES_SIZE.set(|_| Err(refused()));
            let (sizes, warnings) = two_connections_open([MIB; 2]).await;
            assert_eq!(sizes, [reads(START_BUFFER); 2]);
            assert!(warnings.is_empty(), "{warnings:#?}");
        }

        /// The one warning of a setting is left for a connection that shows
        /// what the system does with the size.
        #[tokio::test]
        async fn a_connection_that_takes_no_size_does_not_use_up_the_warning_loopback() {
            let lines = Lines::default();
            let _logs = tracing::subscriber::set_default(lines.clone());
            let logs = SizeLogs::default();
            for side in [Side::Receive, Side::Send] {
                TAKES_SIZE.set(|_| Err(refused()));
                opened(side, 8 * MIB, &logs).await;
                TAKES_SIZE.set(|size| match size {
                    OPENED_BUFFER => Ok(CUT),
                    _ => Err(refused()),
                });
                opened(side, 8 * MIB, &logs).await;
            }
            let warnings = lines.warnings();
            assert_eq!(warnings.len(), 2, "one a setting: {warnings:#?}");
            for line in &warnings {
                assert!(
                    line.contains(" asked=8388608 given=131072 error="),
                    "{line}"
                );
            }
        }

        /// Were 0 itself set, Windows would take it as "no buffer", and a
        /// write would wait for the peer; Linux would give its smallest.
        #[tokio::test]
        async fn a_size_of_zero_leaves_the_roles_size_loopback() {
            let (Some(receive), Some(send)) = (most(Side::Receive), most(Side::Send)) else {
                eprintln!("skipped: whether this system gives the role's size is not known");
                return;
            };
            // As on a system that has no sizing of its own to give back.
            NO_BUF_LOCK.set(true);
            let (sizes, _) = two_connections_open([0; 2]).await;
            let role = if cfg!(any(target_os = "linux", target_os = "android")) {
                MIB
            } else {
                2 * MIB
            };
            assert_eq!(sizes, [receive, send].map(|most| reads(role.min(most))));
        }

        /// The operator has set none: a debug line says what there is to say.
        #[tokio::test]
        async fn without_a_set_size_nothing_is_warned_of_loopback() {
            let (_, warnings) = two_connections_open([0; 2]).await;
            assert!(warnings.is_empty(), "{warnings:#?}");
            NO_BUF_LOCK.set(true);
            TAKES_SIZE.set(|size| Ok(size.min(CUT)));
            let (sizes, warnings) = two_connections_open([0; 2]).await;
            assert_eq!(sizes, [reads(CUT); 2]);
            assert!(warnings.is_empty(), "{warnings:#?}");
            TAKES_SIZE.set(|_| Err(refused()));
            let (sizes, warnings) = two_connections_open([0; 2]).await;
            assert_eq!(sizes, [reads(START_BUFFER); 2]);
            assert!(warnings.is_empty(), "{warnings:#?}");
        }
    }

    /// When a peer has stalled. The clock is paused and the system's count
    /// is the test's where a row does not say otherwise; the socket is a real
    /// one that is full.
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
            assert!(is_given_up(&e));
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
            // The kernel makes the room in real time: a write that waited for
            // it would do so on the paused clock.
            let began = std::time::Instant::now();
            while tcp.0.tcp.try_write(b"x").is_err() {
                assert!(began.elapsed() < secs(5), "no write is taken");
                tokio::task::yield_now().await;
                while let Ok(1..) = peer.read(&mut buf) {}
            }
            tcp.clone().write_all(b"x").await.unwrap();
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

        /// A peer that takes nothing ends in a reset, counted and warned of
        /// once: the warning.
        async fn stalls_and_is_reset() -> String {
            let lines = Lines::default();
            let _logs = tracing::subscriber::set_default(lines.clone());
            let resets = ResetCounts::default();
            let (tcp, mut peer) = full().await;
            // macOS refuses an option on a connection that was reset.
            peer.set_read_timeout(Some(secs(5))).unwrap();
            let guard = EndGuard {
                tcp: tcp.clone(),
                peer: "192.0.2.7:5004".parse().unwrap(),
                ended: EndedConnections::new(TIMEOUT, 1, warn_cut),
                resets: resets.clone(),
            };
            let took = stalls(&tcp, Instant::now()).await;
            assert!(took >= TIMEOUT, "{took:?}");
            drop(tcp);
            drop(guard);
            assert_eq!(resets.write_timeouts.load(Ordering::Relaxed), 1);
            let end = peer.read_to_end(&mut Vec::new());
            assert_eq!(
                end.map_err(|e| e.kind()),
                Err(ErrorKind::ConnectionReset),
                "how the connection ended"
            );
            let warnings = lines.warnings();
            let [line] = &warnings[..] else {
                panic!("{warnings:#?}")
            };
            assert!(line.contains("connection reset"), "{line}");
            line.clone()
        }

        #[tokio::test(start_paused = true)]
        async fn a_peer_that_stalls_is_reset_without_a_count_loopback() {
            LACKING.set(Some(None));
            let line = stalls_and_is_reset().await;
            assert!(line.contains("no write was taken within"), "{line}");
            assert!(!line.contains("acknowledged"), "{line}");
        }

        /// Whether the system counts what a peer has not acknowledged.
        const COUNTS: bool = cfg!(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos"
        ));

        /// By the system's own answers, not the test's.
        #[tokio::test(start_paused = true)]
        async fn a_peer_that_stalls_is_reset_on_every_system_loopback() {
            let line = stalls_and_is_reset().await;
            assert_eq!(line.contains(" unacknowledged_bytes="), COUNTS, "{line}");
            assert_eq!(line.contains("acknowledged nothing"), COUNTS, "{line}");
        }

        #[tokio::test]
        async fn a_full_socket_has_a_count_where_the_system_gives_one_loopback() {
            let (tcp, _peer) = full().await;
            let count = lacking(&tcp.0.tcp);
            assert_eq!(count.is_some(), COUNTS, "{count:?}");
            assert_ne!(count, Some(0));
        }

        /// It would end in order on Windows, and over TLS wait for the peer.
        #[tokio::test(start_paused = true)]
        async fn a_connection_given_up_is_not_shut_loopback() {
            let (tcp, mut peer) = full().await;
            peer.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            tcp.give_up(EndedFor::Stalled);
            timeout(secs(1), tcp.given_up()).await.unwrap();
            let e = tcp.clone().shutdown().await.unwrap_err();
            assert!(is_given_up(&e));
            let end = peer.read_to_end(&mut Vec::new());
            let end = end.map_err(|e| e.kind());
            // Windows says `TimedOut`.
            assert!(
                matches!(end, Err(ErrorKind::WouldBlock | ErrorKind::TimedOut)),
                "the peer read the end of the stream: {end:?}"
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

    /// When a connection holds too much send memory. The clock is paused and
    /// the system's figures are the test's.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod memory {
        use super::*;
        use std::cell::Cell;
        use std::future::pending;
        use std::io::Read;
        use std::pin::pin;
        use std::rc::Rc;
        use tokio::io::AsyncWriteExt;
        use tokio::time::timeout;

        /// Larger than any size the kernel gives a socket of these tests.
        const SIZE: usize = 1 << 30;

        /// The most a side of `size` bytes may hold.
        fn at_the_limit(size: usize) -> SendMemory {
            SendMemory {
                queued: size + SEND_MEMORY_MARGIN,
                size,
            }
        }

        fn over(size: usize) -> SendMemory {
            SendMemory {
                queued: size + SEND_MEMORY_MARGIN + 1,
                size,
            }
        }

        /// The system answers `answer` from now on; how often it has.
        fn answers(answer: impl Fn() -> io::Result<SendMemory> + 'static) -> Rc<Cell<u32>> {
            let asked = Rc::new(Cell::new(0));
            let count = asked.clone();
            SEND_MEMORY.set(Some(Box::new(move || {
                count.set(count.get() + 1);
                answer()
            })));
            asked
        }

        async fn accepted(resets: &ResetCounts) -> (EndGuard, SharedTcp, std::net::TcpStream) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (tcp, peer) = listener.accept().await.unwrap();
            let ended = EndedConnections::new(TIMEOUT, 1, warn_cut);
            let (guard, tcp) = EndGuard::new(tcp, peer, TIMEOUT, ended, resets.clone());
            (guard, tcp, client)
        }

        /// `looks` looks at an idle connection, which all find `now`: the one
        /// that ended the connection, if one did.
        async fn ended_at(guard: &EndGuard, looks: u32, now: SendMemory) -> Option<u32> {
            let asked = answers(move || Ok(now));
            let idle = pin!(pending::<()>());
            let watched = guard.watch(idle);
            let r = timeout(LOOK_EVERY * looks + LOOK_EVERY / 2, watched).await;
            assert!(!matches!(r, Ok(Some(()))));
            assert_eq!(r.is_ok(), guard.tcp.0.given_up.is_cancelled());
            if r.is_err() {
                assert_eq!(asked.get(), looks, "one look each time");
            }
            r.is_ok().then(|| asked.get())
        }

        /// Write until the socket takes nothing and has nothing on its way.
        /// An acknowledgement that is still to come can free enough of a
        /// small side for one more write, however long that takes.
        async fn fill_for_good(tcp: &SharedTcp) {
            use std::os::fd::AsFd;
            use tst_core::net::{unacknowledged_bytes, unsent_bytes};
            let tcp = &tcp.0.tcp;
            let began = std::time::Instant::now();
            loop {
                // In this order: what is sent in between is not missed.
                let unacknowledged = unacknowledged_bytes(tcp.as_fd(), 0).unwrap();
                let settled = unacknowledged == unsent_bytes(tcp.as_fd()).unwrap();
                // Asks the kernel; `try_write` can answer from what it knew.
                let refused = SockRef::from(tcp).send(&[0; 64 * 1024]).is_err();
                if settled && refused {
                    return;
                }
                assert!(began.elapsed() < Duration::from_secs(20), "never full");
                tokio::task::yield_now().await;
            }
        }

        fn counts(resets: &ResetCounts) -> (u64, u64) {
            (
                resets.send_memory.load(Ordering::Relaxed),
                resets.write_timeouts.load(Ordering::Relaxed),
            )
        }

        #[tokio::test(start_paused = true)]
        async fn a_connection_above_its_send_memory_limit_is_reset_loopback() {
            for size in [SIZE, 2 * SIZE] {
                let resets = ResetCounts::default();
                let (guard, _tcp, mut client) = accepted(&resets).await;
                let looks = LOOKS_OVER_LIMIT + 2;
                assert_eq!(ended_at(&guard, looks, at_the_limit(size)).await, None);
                let ended = ended_at(&guard, looks, over(size)).await;
                assert_eq!(ended, Some(LOOKS_OVER_LIMIT));
                assert_eq!(
                    guard.tcp.0.ended_for.get(),
                    Some(&EndedFor::SendMemory(over(size)))
                );
                drop((guard, _tcp));
                let end = client.read_to_end(&mut Vec::new());
                assert_eq!(end.unwrap_err().kind(), ErrorKind::ConnectionReset);
                assert_eq!(counts(&resets), (1, 0));
            }
        }

        /// The rule in figures, which the other tests take from the code.
        #[tokio::test(start_paused = true)]
        async fn more_than_262144_bytes_over_the_size_at_three_looks_ends_it_loopback() {
            let above = |bytes| SendMemory {
                queued: SIZE + bytes,
                size: SIZE,
            };
            let (guard, _tcp, _client) = accepted(&ResetCounts::default()).await;
            assert_eq!(ended_at(&guard, 10, above(262_144)).await, None);
            assert_eq!(ended_at(&guard, 2, above(262_145)).await, None);
            assert_eq!(ended_at(&guard, 1, above(262_144)).await, None);
            assert_eq!(ended_at(&guard, 10, above(262_145)).await, Some(3));
        }

        #[tokio::test(start_paused = true)]
        async fn a_look_at_the_limit_starts_the_count_again_loopback() {
            let (guard, _tcp, _client) = accepted(&ResetCounts::default()).await;
            for _ in 0..3 {
                let ended = ended_at(&guard, LOOKS_OVER_LIMIT - 1, over(SIZE)).await;
                assert_eq!(ended, None);
                assert_eq!(ended_at(&guard, 1, at_the_limit(SIZE)).await, None);
            }
            let ended = ended_at(&guard, 2 * LOOKS_OVER_LIMIT, over(SIZE)).await;
            assert_eq!(ended, Some(LOOKS_OVER_LIMIT));
        }

        /// The kernel lets an opened side grow, and makes it smaller than its
        /// queue when it is short of memory.
        #[tokio::test(start_paused = true)]
        async fn the_limit_follows_the_largest_size_seen_loopback() {
            let (guard, _tcp, _client) = accepted(&ResetCounts::default()).await;
            let looks = LOOKS_OVER_LIMIT + 2;
            assert_eq!(ended_at(&guard, 1, at_the_limit(SIZE)).await, None);
            assert_eq!(ended_at(&guard, 1, at_the_limit(2 * SIZE)).await, None);
            let fell = |queued| SendMemory { queued, size: SIZE };
            let full = at_the_limit(2 * SIZE).queued;
            assert_eq!(ended_at(&guard, looks, fell(full)).await, None);
            let ended = ended_at(&guard, looks, fell(full + 1)).await;
            assert_eq!(ended, Some(LOOKS_OVER_LIMIT));
        }

        /// What a role has queued stays when the role ends.
        #[tokio::test(start_paused = true)]
        async fn the_old_limit_holds_until_the_queue_was_under_the_new_one_loopback() {
            let looks = LOOKS_OVER_LIMIT + 2;
            let small = SIZE / 2;
            let with_queue = |queued| SendMemory {
                queued,
                size: small,
            };
            let old = at_the_limit(SIZE).queued;
            let new = at_the_limit(small).queued;
            for drains in [false, true] {
                let (guard, tcp, _client) = accepted(&ResetCounts::default()).await;
                tcp.open(Side::Send, 0, &SizeLogs::default());
                assert_eq!(ended_at(&guard, 1, at_the_limit(SIZE)).await, None);
                tcp.start_sizes();
                for queued in [old, new + 1] {
                    let ended = ended_at(&guard, looks, with_queue(queued)).await;
                    assert_eq!(ended, None, "{queued} queued");
                }
                // The side of a next role starts anew; the queue is the same.
                tcp.open(Side::Send, 0, &SizeLogs::default());
                assert_eq!(ended_at(&guard, looks, with_queue(old)).await, None);
                let mut over = old + 1;
                if drains {
                    assert_eq!(ended_at(&guard, 1, with_queue(new)).await, None);
                    over = new + 1;
                }
                let ended = ended_at(&guard, looks, with_queue(over)).await;
                assert_eq!(ended, Some(LOOKS_OVER_LIMIT));
            }
        }

        /// Also when no other role follows.
        #[tokio::test(start_paused = true)]
        async fn the_new_limit_holds_once_the_queue_was_under_it_loopback() {
            let small = SIZE / 2;
            let with_queue = |queued| SendMemory {
                queued,
                size: small,
            };
            let new = at_the_limit(small).queued;
            let (guard, tcp, _client) = accepted(&ResetCounts::default()).await;
            tcp.open(Side::Send, 0, &SizeLogs::default());
            assert_eq!(ended_at(&guard, 1, at_the_limit(SIZE)).await, None);
            tcp.start_sizes();
            assert_eq!(ended_at(&guard, 1, with_queue(new)).await, None);
            let ended = ended_at(&guard, LOOKS_OVER_LIMIT + 2, with_queue(new + 1)).await;
            assert_eq!(ended, Some(LOOKS_OVER_LIMIT));
        }

        /// The reason has the size the limit was taken from, not the one the
        /// side has by then.
        #[tokio::test(start_paused = true)]
        async fn the_end_of_a_role_does_not_start_the_count_again_loopback() {
            let (guard, tcp, _client) = accepted(&ResetCounts::default()).await;
            tcp.open(Side::Send, 0, &SizeLogs::default());
            assert_eq!(ended_at(&guard, 1, at_the_limit(SIZE)).await, None);
            let before = ended_at(&guard, LOOKS_OVER_LIMIT - 1, over(SIZE)).await;
            assert_eq!(before, None);
            tcp.start_sizes();
            let now = SendMemory {
                size: SIZE / 2,
                ..over(SIZE)
            };
            assert_eq!(ended_at(&guard, LOOKS_OVER_LIMIT, now).await, Some(1));
            assert_eq!(
                guard.tcp.0.ended_for.get(),
                Some(&EndedFor::SendMemory(over(SIZE)))
            );
        }

        /// It may be opened to less than it had.
        #[tokio::test(start_paused = true)]
        async fn an_opened_side_has_a_limit_of_its_own_loopback() {
            let (guard, tcp, _client) = accepted(&ResetCounts::default()).await;
            assert_eq!(ended_at(&guard, 1, at_the_limit(SIZE)).await, None);
            tcp.open(Side::Send, 0, &SizeLogs::default());
            assert_eq!(ended_at(&guard, 1, at_the_limit(SIZE / 2)).await, None);
            let ended = ended_at(&guard, LOOKS_OVER_LIMIT, over(SIZE / 2)).await;
            assert_eq!(ended, Some(LOOKS_OVER_LIMIT));
        }

        /// The side can grow, and be filled, after the last look.
        #[tokio::test(start_paused = true)]
        async fn the_size_at_the_end_of_a_role_counts_loopback() {
            let (guard, tcp, _client) = accepted(&ResetCounts::default()).await;
            tcp.open(Side::Send, 1024 * 1024, &SizeLogs::default());
            let opened = SockRef::from(&tcp.0.tcp).send_buffer_size().unwrap();
            tcp.start_sizes();
            let start = SockRef::from(&tcp.0.tcp).send_buffer_size().unwrap();
            assert!(start < opened);
            let now = SendMemory {
                queued: at_the_limit(opened).queued,
                size: start,
            };
            assert_eq!(ended_at(&guard, LOOKS_OVER_LIMIT + 2, now).await, None);
        }

        /// Nobody looks at the memory of an ended connection.
        #[tokio::test(start_paused = true)]
        async fn an_ended_connection_over_its_limit_is_reset_and_not_handed_over_loopback() {
            for (now, reset) in [(at_the_limit(SIZE), false), (over(SIZE), true)] {
                let lines = Lines::default();
                let _logs = tracing::subscriber::set_default(lines.clone());
                let resets = ResetCounts::default();
                let (guard, tcp, mut client) = accepted(&resets).await;
                answers(move || Ok(now));
                let ended = guard.ended.clone();
                assert_eq!(guard.watch(pin!(async { 7 })).await, Some(7));
                drop((guard, tcp));
                let end = client.read_to_end(&mut Vec::new()).map_err(|e| e.kind());
                let expected = if reset {
                    Err(ErrorKind::ConnectionReset)
                } else {
                    Ok(0)
                };
                assert_eq!(end, expected);
                assert_eq!(counts(&resets), (u64::from(reset), 0));
                assert_eq!(ended.resets(), 0);
                let lines = lines.0.lock().unwrap();
                let warned = lines.iter().filter(|l| l.starts_with("WARN")).count();
                assert_eq!(warned, usize::from(reset), "{lines:?}");
            }
        }

        /// The clock stands still while the thread does not have the
        /// processor: what was missed is not looked at in a burst.
        #[tokio::test(start_paused = true)]
        async fn a_late_look_is_one_look_loopback() {
            let (guard, _tcp, _client) = accepted(&ResetCounts::default()).await;
            let asked = answers(|| Ok(at_the_limit(SIZE)));
            let busy = async {
                tokio::time::advance(LOOK_EVERY * (LOOKS_OVER_LIMIT + 5)).await;
                // Time for the looks that were missed.
                timeout(LOOK_EVERY / 2, pending::<()>()).await.unwrap_err();
            };
            assert_eq!(guard.watch(pin!(busy)).await, Some(()));
            assert_eq!(asked.get(), 1);
        }

        /// A look can take longer than the time to the next one.
        #[tokio::test(start_paused = true)]
        async fn a_look_that_takes_long_is_one_look_loopback() {
            let (guard, _tcp, _client) = accepted(&ResetCounts::default()).await;
            let asked = answers(|| {
                LOOK_TAKES.set(5 * LOOK_EVERY);
                looked();
                Ok(at_the_limit(SIZE))
            });
            let idle = pin!(pending::<()>());
            let watched = guard.watch(idle);
            let r = timeout(5 * LOOK_EVERY + LOOK_EVERY * 3 / 2, watched).await;
            assert!(r.is_err());
            assert_eq!(asked.get(), 1);
        }

        /// A connection's task that is never done with what has arrived uses
        /// up what the runtime lets a task do at once.
        #[tokio::test(start_paused = true)]
        async fn a_busy_connection_is_looked_at_loopback() {
            let (guard, _tcp, _client) = accepted(&ResetCounts::default()).await;
            let asked = answers(|| Ok(over(SIZE)));
            let busy = async {
                loop {
                    advance_now(LOOK_EVERY / 10);
                    for _ in 0..200 {
                        tokio::task::consume_budget().await;
                    }
                }
            };
            let looks = LOOK_EVERY * (LOOKS_OVER_LIMIT + 1);
            let r = timeout(looks, guard.watch(pin!(busy))).await;
            assert_eq!(r.expect("not looked at"), None::<()>);
            assert_eq!(asked.get(), LOOKS_OVER_LIMIT);
        }

        /// The connection's own write ends with the look, that of another
        /// task at the write's next look.
        #[tokio::test(start_paused = true)]
        async fn writes_that_wait_end_when_the_connection_is_over_its_limit_loopback() {
            LACKING.set(Some(Some(1000)));
            let (guard, tcp, _client) = accepted(&ResetCounts::default()).await;
            fill_for_good(&tcp).await;
            answers(|| Ok(over(SIZE)));
            let began = Instant::now();
            let mut other = tcp.clone();
            let other = tokio::spawn(async move {
                let e = other.write(b"x").await.unwrap_err();
                assert!(is_given_up(&e));
                began.elapsed()
            });
            let mut own = tcp.clone();
            assert!(guard.watch(pin!(own.write(b"x"))).await.is_none());
            let looks = LOOK_EVERY * LOOKS_OVER_LIMIT;
            let grain = Duration::from_millis(20);
            let took = began.elapsed();
            assert!((looks..looks + grain).contains(&took), "{took:?}");
            let took = other.await.unwrap();
            assert!(
                (looks..=looks + LOOK_EVERY + grain).contains(&took),
                "{took:?}"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn a_system_without_the_figures_is_asked_once_and_the_stall_rule_stays_loopback() {
            let lines = Lines::default();
            let _logs = tracing::subscriber::set_default(lines.clone());
            LACKING.set(Some(Some(1000)));
            let asked = answers(|| Err(io::Error::from_raw_os_error(ENOPROTOOPT)));
            let resets = ResetCounts::default();
            for _ in 0..2 {
                let (guard, mut tcp, _client) = accepted(&resets).await;
                fill_for_good(&tcp).await;
                let r = guard.watch(pin!(tcp.write(b"x"))).await;
                assert!(is_given_up(&r.unwrap().unwrap_err()));
            }
            assert_eq!(counts(&resets), (0, 2));
            assert_eq!(asked.get(), 1);
            let lines = lines.0.lock().unwrap();
            let said = lines.iter().filter(|l| l.contains("send memory"));
            let said: Vec<_> = said.collect();
            assert_eq!(said.len(), 1, "one line a server: {lines:?}");
            assert!(said[0].starts_with("DEBUG tst_rtp::server "), "{said:?}");
        }

        #[tokio::test(start_paused = true)]
        async fn after_a_refusal_an_ended_connection_asks_no_more_loopback() {
            let asked = answers(|| Err(io::Error::from_raw_os_error(ENOPROTOOPT)));
            let resets = ResetCounts::default();
            let (guard, _tcp, _client) = accepted(&resets).await;
            let idle = pin!(pending::<()>());
            assert!(timeout(LOOK_EVERY * 3, guard.watch(idle)).await.is_err());
            drop(guard);
            assert_eq!(asked.get(), 1);
            let (guard, _tcp, _client) = accepted(&resets).await;
            drop(guard);
            assert_eq!(asked.get(), 1, "a later connection asked again");
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn the_memory_look_reads_the_kernels_figures_loopback() {
            let (_guard, tcp, _client) = accepted(&ResetCounts::default()).await;
            let size = SockRef::from(&tcp.0.tcp).send_buffer_size().unwrap();
            let empty = SendMemory { queued: 0, size };
            assert_eq!(send_memory(&tcp.0.tcp).unwrap(), empty);
            tcp.open(Side::Send, 1024 * 1024, &SizeLogs::default());
            fill(&tcp).await;
            let size = SockRef::from(&tcp.0.tcp).send_buffer_size().unwrap();
            let unread = lacking(&tcp.0.tcp).unwrap();
            let now = send_memory(&tcp.0.tcp).unwrap();
            println!("{now:?}, {unread} bytes not acknowledged");
            assert_eq!(now.size, size);
            assert!(unread > 0 && now.queued >= unread);
        }

        /// A number no option has, and one whose answer is an `int`.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn an_answer_without_the_figures_is_an_error_loopback() {
            let (_guard, tcp, _client) = accepted(&ResetCounts::default()).await;
            let refused = send_memory_by(&tcp.0.tcp, 9999).unwrap_err();
            assert_eq!(refused.raw_os_error(), Some(ENOPROTOOPT));
            assert!(send_memory_by(&tcp.0.tcp, libc::SO_SNDBUF).is_err());
        }
    }
}
