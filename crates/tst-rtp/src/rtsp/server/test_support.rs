//! What the tests of the server's connections share: servers, clients that
//! stop reading, and what each system tells of the server's side of a
//! connection.

#[path = "../../../tests/fixtures/mod.rs"]
pub(super) mod fixtures;

use std::cell::Cell;
use std::io::{ErrorKind, Write};
use std::net::TcpStream;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use socket2::SockRef;
use tst_core::mpegts::common::Pts90khz;

use super::builder::RtspServerBuilder;
use super::listener::run_listener;
use super::mount::MountHandle;
use super::socket::tests::{Lines, SEND_MEMORY};
use super::socket::{SEND_MEMORY_MARGIN, SendMemory, Side};
use super::{RtspServer, ServerState};
use fixtures::own_socket::on_servers_side;
#[cfg(unix)]
use fixtures::own_socket::on_servers_side_now;
use fixtures::raw_rtsp::{make_muxer_cfg, scaled};
use fixtures::wait_for;

/// Less than the 20 s after which nextest kills a test: a failure says what
/// it waited for.
pub(super) const WAIT: Duration = Duration::from_secs(10);
/// The same for the reset of a peer that has stopped taking. On macOS what
/// such a peer has not acknowledged falls for about 5 s more, and each fall
/// starts the write timeout anew.
pub(super) const RESET_WITHIN: Duration = if cfg!(target_os = "macos") {
    Duration::from_secs(15)
} else {
    WAIT
};
/// How a blocking read or write ends whose time is up.
pub(super) const TIMED_OUT: ErrorKind = if cfg!(windows) {
    ErrorKind::TimedOut
} else {
    ErrorKind::WouldBlock
};

const MIB: usize = 1024 * 1024;

/// The start size of a connection's sides, as the system reads it back.
pub(super) const START: usize = reads(64 * 1024);
/// The least an opened side has where the server sets its size.
#[cfg(not(target_os = "linux"))]
const OPENED: usize = 2 * MIB;
/// More than macOS lets a receive side grow by itself that was set to a size
/// far below this: 0.6 MB as measured. It is less than an opened side has.
const GROWS_TO: usize = MIB;

/// `SO_BUF_LOCK`'s bit for a send side whose size is set.
#[cfg(target_os = "linux")]
pub(super) const SEND: i32 = 1;
/// The same for the receive side.
#[cfg(target_os = "linux")]
pub(super) const RECEIVE: i32 = 2;

/// What the system reports for a side it gives `size`.
pub(super) const fn reads(size: usize) -> usize {
    if cfg!(any(target_os = "linux", target_os = "android")) {
        2 * size
    } else {
        size
    }
}

/// What the system says of the buffers of the server's side of a connection.
#[derive(Clone, Copy, Debug)]
pub(super) struct Sizes {
    pub(super) receive: usize,
    pub(super) send: usize,
    /// Which sides have a set size, as `SO_BUF_LOCK` says.
    #[cfg(target_os = "linux")]
    pub(super) set: i32,
}

pub(super) const AT_THE_START: Sizes = Sizes {
    receive: START,
    send: START,
    #[cfg(target_os = "linux")]
    set: SEND | RECEIVE,
};

pub(super) fn sizes(client: &TcpStream) -> Sizes {
    on_servers_side(client, |s| Sizes::of(&s))
}

impl Sizes {
    fn of(s: &SockRef<'_>) -> Self {
        Self {
            receive: s.recv_buffer_size().unwrap(),
            send: s.send_buffer_size().unwrap(),
            #[cfg(target_os = "linux")]
            set: option(s, libc::SOL_SOCKET, libc::SO_BUF_LOCK),
        }
    }

    /// What the system gives for a size, which its own limit may cut.
    pub(super) fn granted(size: usize) -> Self {
        let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        s.set_recv_buffer_size(size).unwrap();
        s.set_send_buffer_size(size).unwrap();
        Self::of(&SockRef::from(&s))
    }

    /// Whether these are the sizes the server set.
    pub(super) fn are(self, set: Sizes) -> bool {
        #[cfg(target_os = "linux")]
        if self.set != set.set {
            return false;
        }
        is_receive_size(self.receive, set.receive) && self.send == set.send
    }

    /// Whether a role has opened `side` and left the other as it was.
    fn has_open(self, side: Side) -> bool {
        // The kernel sizes an opened side: it may not have grown yet.
        #[cfg(target_os = "linux")]
        let open = match side {
            Side::Receive => self.set == SEND,
            Side::Send => self.set == RECEIVE,
        };
        #[cfg(not(target_os = "linux"))]
        let open = match side {
            Side::Receive => self.receive >= OPENED,
            Side::Send => self.send >= OPENED,
        };
        open && match side {
            Side::Receive => self.send == START,
            Side::Send => is_receive_size(self.receive, START),
        }
    }
}

/// Whether a receive side that was set to `set` may read `now`. On macOS it
/// grows from there after a few small messages.
fn is_receive_size(now: usize, set: usize) -> bool {
    if cfg!(target_os = "macos") {
        (set..GROWS_TO).contains(&now)
    } else {
        now == set
    }
}

#[track_caller]
pub(super) fn assert_sizes(client: &TcpStream, set: Sizes, what: &str) {
    let now = sizes(client);
    assert!(now.are(set), "{what}: {now:?}, not {set:?}");
}

#[track_caller]
pub(super) fn assert_open(client: &TcpStream, side: Side, what: &str) {
    let now = sizes(client);
    println!("{what}: {now:?}");
    assert!(
        now.has_open(side),
        "{what}: not {side:?} alone is open: {now:?}"
    );
    // A start size set on the listener would show here alone: TCP does not
    // raise the receive side of a connection such a listener accepts.
    #[cfg(windows)]
    if side == Side::Receive {
        let used = on_servers_side(client, |s| tcp_receive_buffer(&s));
        assert!(used >= OPENED, "{what}: TCP uses {used} bytes");
    }
}

/// The bytes the server's side of `client`'s connection has received and not
/// read, and those `client` has not acknowledged.
#[cfg(target_os = "linux")]
pub(super) fn queues(client: &TcpStream) -> (usize, usize) {
    let port = client.peer_addr().unwrap().port();
    fixtures::tcp_reader::queues(port, client).expect("the connection is open")
}

/// As on Linux, asked of the server's own socket.
#[cfg(target_os = "macos")]
pub(super) fn queues(client: &TcpStream) -> (usize, usize) {
    on_servers_side(client, |s| {
        let unacknowledged = option(&s, libc::SOL_SOCKET, libc::SO_NWRITE);
        (unread(&s), unacknowledged as usize)
    })
}

/// The bytes `s` has received and not read.
#[cfg(target_os = "macos")]
pub(super) fn unread(s: &SockRef<'_>) -> usize {
    let mut unread: libc::c_int = 0;
    // SAFETY: the request writes one `c_int` through the valid pointer.
    let rc = unsafe { libc::ioctl(s.as_raw_fd(), libc::FIONREAD, &raw mut unread) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    unread as usize
}

/// The bytes `client` has not acknowledged; `None` once the server's side is
/// gone.
#[cfg(target_os = "macos")]
pub(super) fn unacknowledged(client: &TcpStream) -> Option<usize> {
    let held = on_servers_side_now(client, |s| {
        try_option(&s, libc::SOL_SOCKET, libc::SO_NWRITE)
    });
    held?.ok().map(|held| held as usize)
}

/// Whether the server's side of `client`'s connection is gone. Off Linux
/// that is a look among this process's descriptors, which also misses a
/// connection that has lost its addresses: read it with the count of resets.
#[cfg(unix)]
fn is_gone(port: u16, client: &TcpStream) -> bool {
    #[cfg(target_os = "linux")]
    return fixtures::tcp_reader::kernel(port, client).is_none();
    #[cfg(not(target_os = "linux"))]
    {
        let _ = port;
        on_servers_side_now(client, |_| ()).is_none()
    }
}

/// TCP's own figure for the receive buffer. The option reports the size that
/// was asked for, whether TCP took it or not.
#[cfg(windows)]
pub(super) fn tcp_receive_buffer(s: &SockRef<'_>) -> usize {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SIO_TCP_INFO, SOCKET, TCP_INFO_v0, WSAIoctl};
    let version: u32 = 0;
    let mut info = TCP_INFO_v0::default();
    let mut returned: u32 = 0;
    // SAFETY: `s` borrows the open socket for the call; the input and
    // output buffers are valid for the sizes given; with no overlapped
    // structure the call completes before it returns.
    let rc = unsafe {
        WSAIoctl(
            s.as_raw_socket() as SOCKET,
            SIO_TCP_INFO,
            (&raw const version).cast(),
            size_of::<u32>() as u32,
            (&raw mut info).cast(),
            size_of::<TCP_INFO_v0>() as u32,
            &raw mut returned,
            std::ptr::null_mut(),
            None,
        )
    };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    assert!(returned as usize >= size_of::<TCP_INFO_v0>());
    info.RcvBuf as usize
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn option(s: &SockRef<'_>, level: i32, name: i32) -> i32 {
    try_option(s, level, name).unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn try_option(s: &SockRef<'_>, level: i32, name: i32) -> std::io::Result<i32> {
    let (mut value, mut len) = (0i32, 4);
    // SAFETY: `value` and `len` are valid for the call.
    let rc = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            level,
            name,
            (&raw mut value).cast(),
            &raw mut len,
        )
    };
    if rc == 0 {
        Ok(value)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

pub(super) struct Rig {
    pub(super) server: RtspServer,
    mount: MountHandle,
}

pub(super) fn builder(url: &str, write_timeout: Duration) -> RtspServerBuilder {
    let mut b = RtspServerBuilder::new(url).unwrap();
    b.write_timeout(write_timeout);
    // An ended connection that is followed stays in the kernel's table.
    b.undelivered_timeout(Duration::from_secs(60));
    // No warning of dropped frames while a reader's socket is filled.
    b.fanout_capacity(4096);
    b
}

/// A server that is not started.
pub(super) fn built(b: RtspServerBuilder) -> Rig {
    let server = b.build().unwrap();
    let mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    Rig { server, mount }
}

pub(super) fn started(b: RtspServerBuilder) -> (Rig, u16) {
    let rig = built(b);
    rig.server.start().unwrap();
    let port = rig.server.local_addr().unwrap().port();
    (rig, port)
}

impl Rig {
    pub(super) fn state(&self) -> &std::sync::Arc<ServerState> {
        &self.server.state
    }

    pub(super) fn push(&self, frames: usize) {
        let mut nal = vec![0xBB; 32 * 1024];
        nal[..5].copy_from_slice(&[0, 0, 0, 1, 0x65]);
        for _ in 0..frames {
            // Several frames may share a time stamp: nobody decodes them.
            self.mount
                .push_video(&nal, Pts90khz::new(3600), true)
                .unwrap();
        }
    }

    /// Media until a write waits for `reader`, which plays; a time no later
    /// than the last write that was taken.
    ///
    /// On Linux an opened send side grows when a segment of the peer arrives
    /// after a write has found it full. Toward a reader that has stopped
    /// reading that is the answer to the first window probe, about 200 ms
    /// later: a write that waits until then is taken then.
    #[track_caller]
    pub(super) fn fill(&self, reader: &TcpStream) -> Instant {
        println!("pushing until a write waits");
        let mut last = self.server.interleaved_write_probe().1;
        let (mut before, mut looked) = (Instant::now(), Instant::now());
        let (mut since, mut grown) = (Instant::now(), false);
        wait_for(scaled(WAIT), || {
            if self.write_timeouts() > 0 {
                return Some(before);
            }
            let look = Instant::now();
            let (in_flight, written) = self.server.interleaved_write_probe();
            if written != last || in_flight == 0 {
                (last, before) = (written, looked);
                self.push(4);
                // Looked at here only: a write that waits when the side grows
                // is still to be taken.
                grown = has_its_size(reader);
                since = Instant::now();
            }
            looked = look;
            (grown && since.elapsed() >= Duration::from_millis(200)).then_some(before)
        })
    }

    pub(super) fn write_timeouts(&self) -> u64 {
        self.server.stats().write_timeouts
    }

    /// Whether the server has given up `client`'s connection, its only
    /// stalled one, and holds nothing of it. On Windows the count alone says
    /// so: a look for a socket that is closed asks every handle of the
    /// process, and may not end. What the peer reads shows the rest.
    pub(super) fn has_reset(&self, port: u16, client: &TcpStream) -> bool {
        #[cfg(unix)]
        let gone = is_gone(port, client);
        #[cfg(windows)]
        let gone = {
            let _ = (port, client);
            true
        };
        gone && self.write_timeouts() > 0
    }

    /// Until the server has reset `client`'s connection, its only stalled
    /// one, and `client` has read that.
    #[track_caller]
    pub(super) fn until_reset(&self, port: u16, client: &TcpStream) {
        println!("waiting for the reset");
        let began = Instant::now();
        wait_for(scaled(RESET_WITHIN), || {
            self.has_reset(port, client).then_some(())
        });
        println!("counted after {:?}; the peer reads on", began.elapsed());
        assert_eq!(self.write_timeouts(), 1);
        // On Windows a connection whose write side was shut first ends in
        // order.
        let end = fixtures::tcp_reader::read_out(client).1;
        assert_eq!(end, Some(ErrorKind::ConnectionReset));
    }
}

/// The looks at a reader that takes a little in each round and is to be kept,
/// for a failure message.
#[cfg(target_os = "linux")]
pub(super) struct Rounds {
    began: Instant,
    round: Instant,
    longest: Duration,
    held: usize,
    fell: Instant,
    /// The longest time in which the count of the bytes `reader` has not
    /// acknowledged did not fall.
    pub(super) longest_rest: Duration,
}

#[cfg(target_os = "linux")]
impl Rounds {
    /// A round sleeps 200 ms. One this long makes the reader another, slower
    /// one, which the server may give up.
    const TOO_LONG: Duration = Duration::from_secs(1);

    pub(super) fn begin(port: u16, reader: &TcpStream) -> Self {
        let held = fixtures::tcp_reader::kernel(port, reader).unwrap().1;
        let now = Instant::now();
        Self {
            began: now,
            round: now,
            longest: Duration::ZERO,
            held,
            fell: now,
            longest_rest: Duration::ZERO,
        }
    }

    /// The look at the end of a round: the bytes `reader` has not
    /// acknowledged.
    #[track_caller]
    pub(super) fn look(&mut self, rig: &Rig, port: u16, reader: &TcpStream) -> usize {
        let row = fixtures::tcp_reader::kernel(port, reader);
        let round = self.round.elapsed();
        self.round = Instant::now();
        self.longest = self.longest.max(round);
        self.longest_rest = self.longest_rest.max(self.fell.elapsed());
        let seen = format!(
            "{:?} after the start; the longest round {:?}, the longest rest of the \
             unacknowledged bytes {:?}; write timeouts {}, resets for send memory {}; {}",
            self.began.elapsed(),
            self.longest,
            self.longest_rest,
            rig.write_timeouts(),
            rig.server.stats().connections_reset_send_memory,
            fixtures::tcp_reader::table_reads()
        );
        let long = round >= Self::TOO_LONG;
        let Some((_, held)) = row else {
            let precondition = if long {
                format!("; the row's precondition is not met either: a round took {round:?}")
            } else {
                String::new()
            };
            panic!("the reader is not kept: its connection is gone {seen}{precondition}");
        };
        assert!(
            !long,
            "the row's precondition is not met: a round took {round:?}; the connection is still \
             there {seen}"
        );
        if held < self.held {
            self.fell = Instant::now();
        }
        self.held = held;
        held
    }
}

/// Whether an opened send side will not grow any more, or not for the first
/// time: it is above the start size, or it has a set size. The server can
/// reset the connection meanwhile: a socket that does not answer has not.
#[cfg(target_os = "linux")]
fn has_its_size(reader: &TcpStream) -> bool {
    on_servers_side_now(reader, |s| {
        s.send_buffer_size().is_ok_and(|size| size > START)
            || try_option(&s, libc::SOL_SOCKET, libc::SO_BUF_LOCK).is_ok_and(|set| set & SEND != 0)
    })
    .unwrap_or(false)
}

/// Every size is set here, and before the reply to the PLAY.
#[cfg(not(target_os = "linux"))]
fn has_its_size(_: &TcpStream) -> bool {
    true
}

/// Requests until the server reads no more: a write of the peer has been
/// blocked for 300 ms. Prints how long that took and how the last write ended.
pub(super) fn ask_until_blocked(tcp: &TcpStream, mut peer: impl Write, request: &str) {
    tcp.set_write_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let batch = request.repeat(64);
    let began = Instant::now();
    let deadline = began + scaled(WAIT);
    loop {
        let wrote = peer.write(batch.as_bytes());
        if wrote.is_err() || Instant::now() >= deadline {
            println!("requests for {:?}, then {wrote:?}", began.elapsed());
        }
        match wrote {
            // A cut request is completed by the next batch: one bad
            // request, answered like the others.
            Ok(_) => assert!(
                Instant::now() < deadline,
                "the row's precondition is not met: the server reads on"
            ),
            Err(e) if e.kind() == TIMED_OUT => return,
            Err(e) => panic!("the row's precondition is not met: {e}"),
        }
    }
}

/// A server on this thread, for whose connections the system says "over the
/// limit" while `over` is set. The clock is paused.
pub(super) struct Paused {
    pub(super) rig: Arc<Rig>,
    pub(super) port: u16,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) over: Rc<Cell<bool>>,
    pub(super) lines: Lines,
    _logs: tracing::subscriber::DefaultGuard,
}

impl Paused {
    async fn new(rig: Arc<Rig>) -> Self {
        let over = Rc::new(Cell::new(false));
        let says = over.clone();
        SEND_MEMORY.set(Some(Box::new(move || {
            Ok(SendMemory {
                queued: SEND_MEMORY_MARGIN + usize::from(says.get()),
                size: 0,
            })
        })));
        let lines = Lines::default();
        let logs = tracing::subscriber::set_default(lines.clone());
        let (started, address) = std::sync::mpsc::channel();
        *rig.state().startup_tx.lock().unwrap() = Some(started);
        tokio::spawn(run_listener(rig.state().clone()));
        let port = loop {
            match address.try_recv() {
                Ok(r) => break r.unwrap().port(),
                Err(_) => tokio::task::yield_now().await,
            }
        };
        Self {
            rig,
            port,
            over,
            lines,
            _logs: logs,
        }
    }
}

pub(super) fn paused(rig: Rig, row: impl AsyncFnOnce(Paused)) {
    // Outlives the runtime below: one cannot be dropped inside another, and
    // the rig's server has its own.
    let rig = Arc::new(rig);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async { row(Paused::new(rig.clone()).await).await });
}

/// What a client does; the paused clock stands still meanwhile.
pub(super) async fn busy<T: Send + 'static>(client: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(client).await.unwrap()
}
