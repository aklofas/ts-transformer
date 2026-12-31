//! Admission limits of the built-in HTTP server against clients nobody has
//! authenticated: the head and TLS handshake deadlines, the head's size, the
//! cap on connections, the write stall and its reset, and the linger of a
//! connection the server ends. Each test sets small limits through `hls://`
//! URL keys.
//!
//! Timing: lower bounds are asserted exactly; upper bounds leave the
//! deadline plus 5 s. Where a test waits for the server it waits on a
//! condition with a deadline.

#![cfg(feature = "serve")]

use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use tst_core::publisher::Publisher;
use tst_hls::{HlsPublisher, HlsPublisherBuilder, HlsServerStats, HttpLimits};

/// The room an upper bound leaves past the deadline it checks.
const SLACK: Duration = Duration::from_secs(5);

/// A fresh directory under the system's temp dir, removed on drop.
struct Dir(std::path::PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tmpdir(label: &str) -> Dir {
    let d = std::env::temp_dir().join(format!(
        "hls-admission-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&d);
    Dir(d)
}

/// A publisher serving `url` (its query sets the limits) with one committed
/// EVENT segment, `segment_00000.ts`, of `segment_bytes`, a multiple of 188.
fn publish(label: &str, url: &str, segment_bytes: usize) -> (HlsPublisher, SocketAddr, Dir) {
    let dir = tmpdir(label);
    let mut p = HlsPublisherBuilder::from_url(url)
        .unwrap()
        .output_dir(&dir.0)
        .build()
        .unwrap();
    let addr = p.local_addr().unwrap();
    let mut seg = vec![0u8; segment_bytes];
    for packet in seg.chunks_mut(188) {
        packet[0] = 0x47;
    }
    p.push_ts(&seg).unwrap();
    p.cut_segment().unwrap();
    (p, addr, dir)
}

fn start(label: &str, query: &str, segment_bytes: usize) -> (HlsPublisher, SocketAddr, Dir) {
    publish(
        label,
        &format!("hls://127.0.0.1:0?mode=event&{query}"),
        segment_bytes,
    )
}

/// A 32 MB segment: far more than a connection holds in flight (about
/// 0.6 MB on Linux loopback at the default send buffer, 2.6 MB with the
/// kernel's own sizing), so a client that reads nothing stalls the server's
/// writer.
const STALLING_SEGMENT: usize = 188 * 178_000;

/// The counters `read` gives once `done` holds of them, or the last ones
/// read when it does not within `SLACK`.
fn stats_when(
    read: impl Fn() -> HlsServerStats,
    done: impl Fn(&HlsServerStats) -> bool,
) -> HlsServerStats {
    let deadline = Instant::now() + SLACK;
    loop {
        let st = read();
        if done(&st) || Instant::now() >= deadline {
            return st;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The publisher's server counters once `done` holds of them.
fn server_stats_when(p: &HlsPublisher, done: impl Fn(&HlsServerStats) -> bool) -> HlsServerStats {
    stats_when(|| p.server_stats().unwrap(), done)
}

fn get(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: t\r\n\r\n")
}

/// How a connection ended.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum End {
    /// The peer closed it: `Ok(0)`, or a TLS stream cut without its
    /// close_notify.
    Eof,
    /// The peer reset it. Windows may report `ConnectionAborted`.
    Reset,
    /// Still open when the wait ran out.
    Open,
}

/// The `End` a read error stands for; any other error fails the test.
fn end_of(e: &std::io::Error) -> End {
    match e.kind() {
        ErrorKind::WouldBlock | ErrorKind::TimedOut => End::Open,
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => End::Reset,
        ErrorKind::UnexpectedEof => End::Eof,
        _ => panic!("unexpected read error: {e}"),
    }
}

/// Reads until the connection ends or `within` runs out; returns how it
/// ended, when (since `t0`), and the bytes read.
fn wait_end<S: Read>(
    s: &mut S,
    set: impl Fn(&S, Duration),
    t0: Instant,
    within: Duration,
) -> (End, Duration, usize) {
    let start = Instant::now();
    let mut got = 0usize;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let left = within.saturating_sub(start.elapsed());
        if left.is_zero() {
            return (End::Open, t0.elapsed(), got);
        }
        set(s, left);
        match s.read(&mut buf) {
            Ok(0) => return (End::Eof, t0.elapsed(), got),
            Ok(n) => got += n,
            Err(e) => return (end_of(&e), t0.elapsed(), got),
        }
    }
}

/// [`wait_end`] on a plain connection. The timeout is set on `s` itself:
/// on Windows one set through a clone did not bound a read of `s`.
fn wait_end_tcp(s: &mut TcpStream, t0: Instant, within: Duration) -> (End, Duration, usize) {
    wait_end(s, read_timeout, t0, within)
}

/// Sets `s`'s read timeout to `d`. macOS refuses every socket option
/// (`EINVAL`) once both directions of a socket are shut, as after a reset
/// or a FIN each way; a read there never waits, so it goes on without one.
fn read_timeout(s: &TcpStream, d: Duration) {
    match s.set_read_timeout(Some(d)) {
        Err(e) if cfg!(target_os = "macos") && e.kind() == ErrorKind::InvalidInput => {}
        set => set.unwrap(),
    }
}

/// Reads one response head and its `Content-Length` body; returns the
/// status.
fn read_response(s: &mut impl Read) -> u16 {
    let (status, len, mut have) = read_head(s);
    let mut b = [0u8; 4096];
    while have < len {
        let n = s.read(&mut b).expect("body");
        assert!(n > 0, "EOF inside a body");
        have += n;
    }
    status
}

/// Reads one response head; returns the status, the `Content-Length` and
/// the body bytes already read with the head.
fn read_head(s: &mut impl Read) -> (u16, usize, usize) {
    let mut buf = Vec::new();
    let mut b = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        let n = s.read(&mut b).expect("response head");
        assert!(n > 0, "EOF before a response head");
        buf.extend_from_slice(&b[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let status: u16 = head[9..12].parse().unwrap();
    let len = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse().unwrap())
        })
        .unwrap_or(0);
    (status, len, buf.len() - head_end)
}

fn connect(addr: SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s
}

/// A segment the server's last write hands the kernel at once while its
/// client takes nothing through a small window ([`connect_small_window`]),
/// so only the kernel holds what the client has not taken: more than that
/// window, and within it and the default send buffer (256 KiB). 244 KB; on
/// macOS, whose window there is about 327 KB and whose send buffer about
/// 278 KB, 470 KB.
#[cfg(not(target_os = "macos"))]
const KERNEL_SIZED_SEGMENT: usize = 188 * 1_300;
#[cfg(target_os = "macos")]
const KERNEL_SIZED_SEGMENT: usize = 188 * 2_500;

/// The send buffer asked and the segment for a lingering connection whose
/// client takes nothing, so that the server's kernel holds what the client
/// has not taken: [`KERNEL_SIZED_SEGMENT`] at the default send buffer. On
/// Windows the segment is 8.4 MB, far more than any client's window there,
/// and the send buffer 16 MiB, room for all of it in the server's kernel: a
/// client that reads it whole after the reset was due tells of a close in
/// order, not of a response its own kernel had taken.
#[cfg(not(windows))]
const KERNEL_SIZED: (&str, usize) = ("", KERNEL_SIZED_SEGMENT);
#[cfg(windows)]
const KERNEL_SIZED: (&str, usize) = ("&send_buffer=16M", 188 * 44_600);

/// The bytes `s`'s kernel holds that its reader has not taken, as one peek
/// sees them (at most what one read would return): a few KiB for a client
/// that takes nothing through a small window.
fn unread_in_kernel(s: &TcpStream) -> std::io::Result<usize> {
    s.set_nonblocking(true)?;
    let mut buf = vec![0u8; 16 * 1024 * 1024];
    let seen = match s.peek(&mut buf) {
        Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(0),
        seen => seen,
    };
    s.set_nonblocking(false)?;
    seen
}

/// What the client's kernel holds for `s` and the TCP state of the
/// server's socket of that connection, for a failure message: once the
/// server has shut its side its socket is in `FIN_WAIT1` or later (on
/// Windows its close is then one in order), before that `ESTABLISHED` or
/// `CLOSE_WAIT`. The client's own state does not tell: the server's FIN
/// waits behind the bytes its kernel holds. The connection may have ended
/// by the time this looks, which a look that fails then says.
fn kernels(s: &TcpStream) -> String {
    let unread =
        unread_in_kernel(s).map_or_else(|e| format!("not known ({e})"), |n| format!("{n}"));
    let server = server_state(s).unwrap_or_else(|e| format!("not known ({e})"));
    format!("{unread} unread in the client's kernel, the server's socket {server}")
}

/// The name of a TCP state among those a failure message here can meet,
/// from this system's numbers for `ESTABLISHED`, `FIN_WAIT1`, `FIN_WAIT2`,
/// `CLOSE_WAIT`, `CLOSING` and `LAST_ACK`.
#[cfg(any(target_os = "linux", windows))]
fn state_name(state: u32, numbers: [u32; 6]) -> String {
    const NAMES: [&str; 6] = [
        "ESTABLISHED",
        "FIN_WAIT1",
        "FIN_WAIT2",
        "CLOSE_WAIT",
        "CLOSING",
        "LAST_ACK",
    ];
    numbers
        .iter()
        .position(|&n| n == state)
        .map_or_else(|| format!("in state {state}"), |at| NAMES[at].into())
}

/// The TCP state of the server's socket of the connection `s` is the
/// client of (`st` in /proc/net/tcp; `include/net/tcp_states.h`).
#[cfg(target_os = "linux")]
fn server_state(s: &TcpStream) -> std::io::Result<String> {
    let (server, client) = (s.peer_addr()?.port(), s.local_addr()?.port());
    Ok(tcp_rows(server)?
        .iter()
        .find(|row| row.peer == client)
        .map_or_else(
            || "not found".into(),
            |row| state_name(row.state.into(), [0x01, 0x04, 0x05, 0x08, 0x0B, 0x09]),
        ))
}

/// The TCP state of the server's socket of the connection `s` is the
/// client of (`GetTcpTable`).
#[cfg(windows)]
fn server_state(s: &TcpStream) -> std::io::Result<String> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetTcpTable, MIB_TCP_STATE_CLOSE_WAIT, MIB_TCP_STATE_CLOSING, MIB_TCP_STATE_ESTAB,
        MIB_TCP_STATE_FIN_WAIT1, MIB_TCP_STATE_FIN_WAIT2, MIB_TCP_STATE_LAST_ACK, MIB_TCPTABLE,
    };
    let (server, client) = (s.peer_addr()?.port(), s.local_addr()?.port());
    let mut size: u32 = 0;
    // SAFETY: with no table and a size of zero the call only writes the
    // size it needs.
    unsafe { GetTcpTable(std::ptr::null_mut(), &mut size, 0) };
    // Room for connections that open between the two calls.
    let mut buf = vec![0u64; (size as usize + 64 * 1024) / 8];
    let mut size = (buf.len() * 8) as u32;
    let table = buf.as_mut_ptr().cast::<MIB_TCPTABLE>();
    // SAFETY: `buf` is valid for `size` bytes and aligned for the table.
    if unsafe { GetTcpTable(table, &mut size, 0) } != 0 {
        return Ok("unread".into());
    }
    // SAFETY: the call wrote `dwNumEntries` rows, inside `buf`.
    let rows = unsafe {
        std::slice::from_raw_parts((*table).table.as_ptr(), (*table).dwNumEntries as usize)
    };
    // The ports are in network byte order, in the low 16 bits.
    let port = |p: u32| u16::from_be((p & 0xFFFF) as u16);
    let numbers = [
        MIB_TCP_STATE_ESTAB,
        MIB_TCP_STATE_FIN_WAIT1,
        MIB_TCP_STATE_FIN_WAIT2,
        MIB_TCP_STATE_CLOSE_WAIT,
        MIB_TCP_STATE_CLOSING,
        MIB_TCP_STATE_LAST_ACK,
    ]
    .map(|n| n as u32);
    Ok(rows
        .iter()
        .find(|r| port(r.dwLocalPort) == server && port(r.dwRemotePort) == client)
        // SAFETY: both fields of the union are the state as a 32-bit integer.
        .map_or_else(
            || "not found".into(),
            |r| state_name(unsafe { r.Anonymous.dwState }, numbers),
        ))
}

#[cfg(not(any(target_os = "linux", windows)))]
fn server_state(_s: &TcpStream) -> std::io::Result<String> {
    Ok("unread".into())
}

/// What a [`timeline::Watch`] saw: its text for a failure message and, where
/// there is a timeline, the figures of [`Seen::assert_shape`].
struct Seen {
    shape: Option<Shape>,
    text: String,
}

/// How the server's kernel gave a response up to the client's.
struct Shape {
    /// The server's socket of the connection was found.
    found: bool,
    /// How long the server's kernel held bytes the client had not
    /// acknowledged once the server had shut its side.
    lingered: Duration,
    /// The longest time, while it held them, in which neither did the
    /// client's kernel receive a byte nor did the server's count move.
    standstill: Duration,
}

impl Seen {
    /// A slow reader of a lingering connection keeps it only while its
    /// reads move the server's count at least once each `write_timeout`;
    /// a reader that a write timeout can reset says nothing of the linger.
    /// So the connection must linger for longer than a write timeout, and on
    /// macOS the server's count stand still for less than three quarters of
    /// one, which leaves the reader at least a fifth of it once the linger's
    /// look every 50 ms is taken off. On Linux loopback at 512 KiB/s it stood
    /// still 0.15 to 0.30 s alone and up to 0.53 s on two busy cores, longer
    /// as the client's receive buffer grew. A macOS client that holds data
    /// opens its window by sixteen segments, 261 KB, at a time, seen 0.45 to
    /// 0.63 s apart at that rate. Where there is no timeline (Windows, musl)
    /// it checks nothing.
    fn assert_shape(&self, write_timeout: Duration) {
        let Some(shape) = &self.shape else { return };
        assert!(shape.found, "the server's socket was not found; {self}");
        assert!(
            shape.lingered > write_timeout,
            "the server's kernel held bytes for the client for only {:?} after the server had \
             shut its side, so this row does not try a linger that outlasts the write timeout; \
             {self}",
            shape.lingered
        );
        // macOS's window steps are what can carry a steady reader near the
        // write timeout; elsewhere, on a loaded machine, the bound would only
        // take from the row's margin. Every message prints the figures.
        if cfg!(target_os = "macos") {
            assert!(
                shape.standstill < write_timeout * 3 / 4,
                "for {:?}, three quarters of the write timeout or more, the client's kernel \
                 received no byte and the server's count did not move, while the server's kernel \
                 held bytes: too long for this row to mean what its name says, unless a stalled \
                 machine kept the reader or the looks from running; {self}",
                shape.standstill
            );
        }
    }
}

impl std::fmt::Display for Seen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// Each end's view of the connection a test reads, for a failure message:
/// looked at every 10 ms on a thread of its own, the TCP state of the
/// client's socket, the bytes its kernel has received (those the test has
/// read, as it tells [`timeline::Watch::read`], and those still unread: the
/// kernel's own count reads 0 on macOS unless its network statistics are on)
/// and its receive buffer, and the TCP state of the server's socket (in this process) with
/// what its kernel holds that the client has not acknowledged, the count
/// the server's linger reads. Between two arrivals at the client's kernel
/// that count does not fall; while the server still writes, it can fill
/// again between two looks and seem not to have moved.
#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
mod timeline {
    use std::net::TcpStream;
    use std::os::fd::{AsRawFd, RawFd};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
    use std::time::{Duration, Instant};

    use super::{Seen, Shape};

    pub struct Watch {
        stop: Arc<AtomicBool>,
        read: Arc<AtomicU64>,
        looks: std::thread::JoinHandle<Vec<Look>>,
    }

    #[derive(Clone, Copy)]
    struct Look {
        at: Duration,
        /// The bytes the test has read.
        read: u64,
        /// State, bytes received, receive buffer, the window it announces
        /// (macOS); `None` once the kernel no longer answers for the socket
        /// (macOS, once it is reset).
        client: Option<(u8, u64, usize, Option<u32>)>,
        /// State, bytes held; `None` once the socket is closed.
        server: Option<(u8, usize)>,
    }

    impl Watch {
        pub fn start(s: &TcpStream) -> Self {
            let client = s.try_clone().unwrap();
            // A connection that has ended already has no server's socket.
            let port = s.local_addr().ok().map(|a| a.port());
            let peer = s.peer_addr().ok().map(|a| a.port());
            let mut server = (0..4096)
                .filter(|_| port.is_some() && peer.is_some())
                .find(|&fd| port_of(fd, false) == peer && port_of(fd, true) == port);
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let read = Arc::new(AtomicU64::new(0));
            let total = read.clone();
            let looks = std::thread::spawn(move || {
                let t0 = Instant::now();
                let mut looks = Vec::new();
                let mut received = 0;
                while !stopped.load(Relaxed) {
                    // The number of a closed descriptor may be given again.
                    server = server.filter(|&fd| port_of(fd, true) == port);
                    let fd = client.as_raw_fd();
                    // A read between the two is told after the next look:
                    // the sum is then short, never too high.
                    let read = total.load(Relaxed);
                    received = received.max(read + unread(fd));
                    looks.push(Look {
                        at: t0.elapsed(),
                        read,
                        client: tcp_look(fd).map(|(st, w)| (st, received, receive_buffer(fd), w)),
                        server: server.and_then(|fd| Some((tcp_look(fd)?.0, held(fd)?))),
                    });
                    std::thread::sleep(Duration::from_millis(10));
                }
                looks
            });
            Self { stop, read, looks }
        }

        /// The test has read `total` bytes from the client's socket.
        pub fn read(&self, total: usize) {
            self.read.store(total as u64, Relaxed);
        }

        /// The looks since `start`: how long the server's kernel held bytes
        /// for the client, and how long of it the server had shut its side;
        /// the longest standstill in that time and how the client was then;
        /// for the client's arrivals, the falls of the server's count and
        /// the test's reads, the longest time between two and the last; the
        /// longest time between two looks (a stalled machine shows there);
        /// when the server's socket closed and how it was last seen; and a
        /// line for each look at which something changed.
        pub fn stop(self) -> Seen {
            self.stop.store(true, Relaxed);
            let looks = self.looks.join().unwrap();
            let received = |l: &Look| l.client.map(|c| c.1);
            let held = |l: &Look| l.server.map(|v| v.1);
            let states = |l: &Look| (l.client.map(|c| c.0), l.server.map(|v| v.0));
            let (mut arrivals, mut falls, mut reads) = (Vec::new(), Vec::new(), Vec::new());
            let mut lines = Vec::new();
            let (mut closed, mut last) = (None, None);
            for (i, l) in looks.iter().enumerate() {
                let Some(p) = i.checked_sub(1).map(|i| &looks[i]) else {
                    lines.push(line(l));
                    continue;
                };
                if received(l) > received(p) {
                    arrivals.push(l.at);
                }
                if matches!((held(p), held(l)), (Some(a), Some(b)) if b < a) {
                    falls.push(l.at);
                }
                if l.read > p.read {
                    reads.push(l.at);
                }
                if closed.is_none() && l.server.is_none() {
                    closed = Some(l.at);
                }
                if closed.is_none() {
                    last = Some(line(l));
                }
                if (received(l), held(l), states(l)) != (received(p), held(p), states(p)) {
                    lines.push(line(l));
                }
            }
            if lines.len() > 60 {
                lines.splice(10..lines.len() - 50, ["…".to_string()]);
            }
            // The server holds bytes until its count is down to what the
            // server reads as every byte taken (Linux counts its FIN as one)
            // or its socket closes. Each look at which the client received
            // more or the count moved ends a standstill; so does the end of
            // that time.
            let fin = usize::from(cfg!(target_os = "linux"));
            // A look can come before the body is in the server's kernel: the
            // time starts at the first look at which it holds bytes.
            let from = looks
                .iter()
                .position(|l| l.server.is_some_and(|(_, n)| n > fin))
                .unwrap_or(0);
            let holding = looks
                .iter()
                .skip(from)
                .position(|l| l.server.is_none_or(|(_, n)| n <= fin))
                .map_or(looks.len(), |i| from + i)
                .min(looks.len().saturating_sub(1));
            let mut marks = vec![from];
            marks.extend((from + 1..holding).filter(|&i| {
                received(&looks[i]) > received(&looks[i - 1])
                    || held(&looks[i]) != held(&looks[i - 1])
            }));
            marks.push(holding);
            let still = marks
                .windows(2)
                .map(|w| (looks[w[1]].at - looks[w[0]].at, w[0], w[1]))
                .max_by_key(|m| m.0);
            let shut = looks.iter().take(holding).find(|l| {
                l.server
                    .is_some_and(|(st, _)| !matches!(name(st), "ESTABLISHED" | "CLOSE_WAIT"))
            });
            let lingered = shut.map_or(Duration::ZERO, |l| looks[holding].at - l.at);
            let shape = still.map(|(standstill, _, _)| Shape {
                found: looks[0].server.is_some(),
                lingered,
                standstill,
            });
            let then = still.map_or_else(String::new, |(d, a, b)| {
                format!(
                    "the longest standstill {d:?}, from {} to {} ms, the client then {}; ",
                    looks[a].at.as_millis(),
                    looks[b].at.as_millis(),
                    line(&looks[b.saturating_sub(1)]),
                )
            });
            let longest = |at: &[Duration]| at.windows(2).map(|w| (w[1] - w[0], w[1])).max();
            let every: Vec<_> = looks.iter().map(|l| l.at).collect();
            let text = format!(
                "looks every 10 ms, longest time between two {:?} (its length, its end); the \
                 server held bytes for {:?}, {lingered:?} of it with its side shut; {then}the \
                 client's arrivals: longest time between two {:?}, the last {:?}; the server's \
                 count fell: longest time between two {:?}, the last {:?}; the test's reads: \
                 longest time between two {:?}, the last {:?}; the server's socket closed \
                 {closed:?}, last seen at {}; {}",
                longest(&every),
                looks.get(holding).map(|l| l.at),
                longest(&arrivals),
                arrivals.last(),
                longest(&falls),
                falls.last(),
                longest(&reads),
                reads.last(),
                last.unwrap_or_default(),
                lines.join("; ")
            );
            Seen { shape, text }
        }
    }

    fn line(l: &Look) -> String {
        let client = l.client.map_or_else(
            || "no answer".into(),
            |(st, rx, buf, window)| {
                let window = window.map_or_else(String::new, |w| format!(" window {w}"));
                format!("{} received {rx} buffer {buf}{window}", name(st))
            },
        );
        let server = l.server.map_or_else(
            || "closed".into(),
            |(st, n)| format!("{} holding {n}", name(st)),
        );
        format!("{} ms client {client}, server {server}", l.at.as_millis())
    }

    /// A look that comes before the body is in the server's kernel is not
    /// the end of the time the server holds bytes.
    #[test]
    fn the_time_bytes_are_held_starts_where_the_server_first_holds_some() {
        let look = |ms, held| Look {
            at: Duration::from_millis(ms),
            read: 0,
            client: None,
            server: Some((0, held)),
        };
        let looks = vec![
            look(0, 0),
            look(10, 5_000),
            look(20, 5_000),
            look(400, 3_000),
            look(410, 0),
        ];
        let watch = Watch {
            stop: Arc::default(),
            read: Arc::default(),
            looks: std::thread::spawn(move || looks),
        };
        let shape = watch.stop().shape.unwrap();
        assert!(shape.found);
        assert_eq!(shape.standstill, Duration::from_millis(390));
    }

    fn name(st: u8) -> &'static str {
        // `bsd/netinet/tcp_fsm.h`; `include/net/tcp_states.h`.
        #[cfg(target_os = "macos")]
        const NAMES: &[&str] = &[
            "CLOSED",
            "LISTEN",
            "SYN_SENT",
            "SYN_RECEIVED",
            "ESTABLISHED",
            "CLOSE_WAIT",
            "FIN_WAIT_1",
            "CLOSING",
            "LAST_ACK",
            "FIN_WAIT_2",
            "TIME_WAIT",
        ];
        #[cfg(target_os = "linux")]
        const NAMES: &[&str] = &[
            "?",
            "ESTABLISHED",
            "SYN_SENT",
            "SYN_RECV",
            "FIN_WAIT1",
            "FIN_WAIT2",
            "TIME_WAIT",
            "CLOSE",
            "CLOSE_WAIT",
            "LAST_ACK",
            "LISTEN",
            "CLOSING",
        ];
        NAMES.get(usize::from(st)).copied().unwrap_or("?")
    }

    /// The port of `fd`'s own address, or of its peer's.
    fn port_of(fd: RawFd, peer: bool) -> Option<u16> {
        // SAFETY: zero is a valid `sockaddr_storage`.
        let mut ss: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        let at = (&mut ss as *mut libc::sockaddr_storage).cast::<libc::sockaddr>();
        // SAFETY: the call writes at most `len` bytes through the valid
        // pointer; on a descriptor that is not an open socket it fails.
        let rc = unsafe {
            if peer {
                libc::getpeername(fd, at, &mut len)
            } else {
                libc::getsockname(fd, at, &mut len)
            }
        };
        // SAFETY: the family says which address the call wrote.
        match (rc, i32::from(ss.ss_family)) {
            (0, libc::AF_INET) => Some(u16::from_be(unsafe {
                (*at.cast::<libc::sockaddr_in>()).sin_port
            })),
            (0, libc::AF_INET6) => Some(u16::from_be(unsafe {
                (*at.cast::<libc::sockaddr_in6>()).sin6_port
            })),
            _ => None,
        }
    }

    fn receive_buffer(fd: RawFd) -> usize {
        let mut n: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: the option writes at most `len` bytes through the valid
        // pointer.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&mut n as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        if rc == 0 { n as usize } else { 0 }
    }

    /// The bytes the kernel has received that the test has not read; 0 where
    /// it does not answer.
    fn unread(fd: RawFd) -> u64 {
        let mut n: libc::c_int = 0;
        // SAFETY: the request writes one `c_int` through the valid pointer.
        let rc = unsafe { libc::ioctl(fd, libc::FIONREAD as _, &mut n) };
        if rc == 0 { n as u64 } else { 0 }
    }

    /// The TCP state and the window announced.
    #[cfg(target_os = "macos")]
    fn tcp_look(fd: RawFd) -> Option<(u8, Option<u32>)> {
        // SAFETY: plain integers, for which zero is valid.
        let mut info: libc::tcp_connection_info = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::tcp_connection_info>() as libc::socklen_t;
        // SAFETY: the option writes at most `len` bytes through the valid
        // pointer.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_CONNECTION_INFO,
                (&mut info as *mut libc::tcp_connection_info).cast(),
                &mut len,
            )
        };
        (rc == 0).then_some((info.tcpi_state, Some(info.tcpi_rcv_wnd)))
    }

    /// The TCP state.
    #[cfg(target_os = "linux")]
    fn tcp_look(fd: RawFd) -> Option<(u8, Option<u32>)> {
        // SAFETY: plain integers, for which zero is valid.
        let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
        // SAFETY: the option writes at most `len` bytes through the valid
        // pointer.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                (&mut info as *mut libc::tcp_info).cast(),
                &mut len,
            )
        };
        (rc == 0).then_some((info.tcpi_state, None))
    }

    /// What the kernel holds that the peer has not acknowledged, read as
    /// the server reads it (Linux counts a FIN as one).
    #[cfg(target_os = "macos")]
    fn held(fd: RawFd) -> Option<usize> {
        let mut n: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: the option writes at most `len` bytes through the valid
        // pointer.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NWRITE,
                (&mut n as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        (rc == 0).then_some(n as usize)
    }

    /// What the kernel holds that the peer has not acknowledged, read as
    /// the server reads it (Linux counts a FIN as one).
    #[cfg(target_os = "linux")]
    fn held(fd: RawFd) -> Option<usize> {
        let mut n: libc::c_int = 0;
        // SAFETY: the request writes one `c_int` through the valid pointer.
        let rc = unsafe { libc::ioctl(fd, libc::TIOCOUTQ as _, &mut n) };
        (rc == 0).then_some(n as usize)
    }
}

/// Elsewhere there is no timeline.
#[cfg(not(any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
mod timeline {
    pub struct Watch;

    impl Watch {
        pub fn start(_s: &std::net::TcpStream) -> Self {
            Watch
        }

        pub fn read(&self, _total: usize) {}

        pub fn stop(self) -> super::Seen {
            super::Seen {
                shape: None,
                text: "no timeline here".into(),
            }
        }
    }
}

/// A GET after which the server closes the connection.
fn get_closing(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
}

/// Reads `s` at about `rate` bytes a second until the connection ends or
/// `within` runs out; returns how it ended, when, and the bytes read.
fn read_at_rate(s: &mut TcpStream, rate: usize, within: Duration) -> (End, Duration, usize) {
    read_at_rate_hitting(s, rate, within, |_, _| {})
}

/// [`read_at_rate`], calling `between` after each read with the stream and
/// the bytes read so far.
fn read_at_rate_hitting(
    s: &mut TcpStream,
    rate: usize,
    within: Duration,
    mut between: impl FnMut(&TcpStream, usize),
) -> (End, Duration, usize) {
    read_at_rate_while(s, rate, within, |s, got| {
        between(s, got);
        true
    })
}

/// [`read_at_rate`] while `go_on`, asked after each read with the stream and
/// the bytes read so far, holds; `Open` once it does not.
fn read_at_rate_while(
    s: &mut TcpStream,
    rate: usize,
    within: Duration,
    mut go_on: impl FnMut(&TcpStream, usize) -> bool,
) -> (End, Duration, usize) {
    let t0 = Instant::now();
    let mut buf = vec![0u8; 64 * 1024];
    let step = (rate / 10).clamp(1, buf.len());
    let mut got = 0usize;
    loop {
        let left = within.saturating_sub(t0.elapsed());
        if left.is_zero() {
            return (End::Open, t0.elapsed(), got);
        }
        read_timeout(s, left);
        match s.read(&mut buf[..step]) {
            Ok(0) => return (End::Eof, t0.elapsed(), got),
            Ok(n) => got += n,
            Err(e) => return (end_of(&e), t0.elapsed(), got),
        }
        if !go_on(s, got) {
            return (End::Open, t0.elapsed(), got);
        }
        let due = Duration::from_secs_f64(got as f64 / rate as f64);
        if let Some(wait) = due.checked_sub(t0.elapsed()) {
            std::thread::sleep(wait);
        }
    }
}

/// A row of /proc/net/tcp.
#[cfg(target_os = "linux")]
struct TcpRow {
    /// The peer's port.
    peer: u16,
    /// `st`.
    state: u8,
    /// `tx_queue`: the bytes held that the peer has not acknowledged.
    held: u64,
    /// `rx_queue`: the bytes received that the application has not read.
    unread: u64,
}

/// The rows of /proc/net/tcp whose own port is `port`. The table can hold
/// tens of thousands of closed connections in `TIME_WAIT`, left by tests
/// that ran before: under a sanitizer, splitting each of its rows into
/// fields took longer than the write timeout of the connection looked for,
/// so only the rows of `port` are read, found by the place of the port in a
/// row of fixed length (`TMPSZ` in the kernel's `net/ipv4/tcp_ipv4.c`).
#[cfg(target_os = "linux")]
fn tcp_rows(port: u16) -> std::io::Result<Vec<TcpRow>> {
    const ROW: usize = 150;
    let table = std::fs::read("/proc/self/net/tcp")?;
    let port = format!("{port:04X}");
    let row = |row: &[u8]| -> Option<TcpRow> {
        // "   0: 0100007F:1F90 0100007F:C350 01 00000000:00000000 …"
        let at = row.iter().position(|&b| b == b':')? + 11;
        if row.get(at..at + 4)? != port.as_bytes() {
            return None;
        }
        let c: Vec<&str> = std::str::from_utf8(row).ok()?.split_whitespace().collect();
        let (held, unread) = c.get(4)?.split_once(':')?;
        Some(TcpRow {
            peer: u16::from_str_radix(c.get(2)?.rsplit_once(':')?.1, 16).ok()?,
            state: u8::from_str_radix(c.get(3)?, 16).ok()?,
            held: u64::from_str_radix(held, 16).ok()?,
            unread: u64::from_str_radix(unread, 16).ok()?,
        })
    };
    Ok(table.chunks(ROW).skip(1).filter_map(row).collect())
}

/// `st` of a listener.
#[cfg(target_os = "linux")]
const LISTEN: u8 = 0x0A;

/// The server's connections on `port`, its listener left out: each one's
/// TCP state and the bytes its kernel holds that the client has not
/// acknowledged.
#[cfg(target_os = "linux")]
fn server_sockets(port: u16) -> Vec<(u8, u64)> {
    let mut rows = tcp_rows(port).unwrap();
    rows.retain(|row| row.state != LISTEN);
    rows.iter().map(|row| (row.state, row.held)).collect()
}

/// Waits until no connection of the server on `port` holds a byte its
/// client has not acknowledged.
#[cfg(target_os = "linux")]
fn assert_nothing_held(port: u16) {
    let deadline = Instant::now() + SLACK;
    loop {
        let sockets = server_sockets(port);
        if sockets.iter().all(|&(_, held)| held == 0) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the server's sockets still hold bytes (state, bytes): {sockets:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits until the server has shut its side of a connection on `port`
/// whose kernel still holds bytes: the connection lingers. Off Linux it only
/// waits and checks nothing: a test whose assertions would also pass without
/// a linger there must check that the place is held.
fn wait_lingering(port: u16) {
    #[cfg(target_os = "linux")]
    {
        // FIN_WAIT1, LAST_ACK, CLOSING: the server's FIN is not yet taken.
        const SHUT: [u8; 3] = [0x04, 0x09, 0x0B];
        let deadline = Instant::now() + SLACK;
        while !server_sockets(port)
            .iter()
            .any(|&(state, held)| SHUT.contains(&state) && held > 0)
        {
            assert!(Instant::now() < deadline, "no connection lingers");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = port;
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Connects past the cap with a request and expects the server to end the
/// connection with nothing sent: a connection let in would be answered.
fn assert_refused_at_the_cap(addr: SocketAddr) {
    let mut over = connect(addr);
    let _ = over.write_all(get("/playlist.m3u8").as_bytes());
    let (end, took, got) = wait_end_tcp(&mut over, Instant::now(), SLACK);
    assert_eq!(
        (end != End::Open, got),
        (true, 0),
        "the connection over the cap was served or held {took:?}"
    );
}

#[test]
fn a_silent_client_is_closed_at_the_head_deadline() {
    let (p, addr, _dir) = start("silent", "request_timeout=500", 376);
    let t0 = Instant::now();
    let mut s = connect(addr);
    let deadline = Duration::from_millis(500);
    let (end, took, _) = wait_end_tcp(&mut s, t0, deadline + SLACK);
    // A deadline closes; only a stall or a stop resets.
    assert_eq!(end, End::Eof, "a silent client, after {took:?}");
    assert!(
        took >= deadline,
        "closed after {took:?}, before the deadline"
    );
    let st = server_stats_when(&p, |s| s.request_timeouts >= 1);
    assert_eq!(
        (st.connections_accepted, st.request_timeouts),
        (1, 1),
        "{st:?}"
    );
    p.finish().unwrap();
}

#[test]
fn an_idle_keep_alive_connection_is_closed_at_the_head_deadline() {
    let (p, addr, _dir) = start("idle", "request_timeout=500", 376);
    let mut s = connect(addr);
    let t0 = Instant::now();
    s.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
    assert_eq!(read_response(&mut s), 200);
    let deadline = Duration::from_millis(500);
    let (end, took, got) = wait_end_tcp(&mut s, t0, deadline + SLACK);
    assert_eq!(end, End::Eof, "after {took:?}");
    assert_eq!(got, 0);
    assert!(
        took >= deadline,
        "closed after {took:?}, before the deadline"
    );
    let st = server_stats_when(&p, |s| s.request_timeouts >= 1);
    assert_eq!(
        (st.connections_accepted, st.request_timeouts),
        (1, 1),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// Sends a CORS preflight and checks its 204, which has no body to read.
fn preflight(s: &mut TcpStream) {
    s.write_all(
        b"OPTIONS /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nOrigin: https://ui.example\r\n\
          Access-Control-Request-Method: GET\r\n\r\n",
    )
    .unwrap();
    let (status, len, have) = read_head(s);
    assert_eq!((status, len, have), (204, 0, 0));
}

/// A preflight needs no credential, and holds its connection to the same
/// idle bound as any request.
#[test]
fn a_connection_that_sent_a_preflight_is_closed_at_the_head_deadline() {
    let (p, addr, _dir) = start(
        "preflight-idle",
        "request_timeout=500&auth_user=a&auth_pass=b&cors_origin=https://ui.example",
        376,
    );
    let mut s = connect(addr);
    let t0 = Instant::now();
    preflight(&mut s);
    preflight(&mut s);
    let deadline = Duration::from_millis(500);
    let (end, took, got) = wait_end_tcp(&mut s, t0, deadline + SLACK);
    assert_eq!((end, got), (End::Eof, 0), "after {took:?}");
    assert!(
        took >= deadline,
        "closed after {took:?}, before the deadline"
    );
    let st = server_stats_when(&p, |s| s.request_timeouts >= 1);
    assert_eq!(
        (
            st.connections_accepted,
            st.request_timeouts,
            st.auth_rejected
        ),
        (1, 1, 0),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// A request for the playlist with `extra` header lines after `Host`.
fn request_with_headers(extra: usize) -> String {
    let mut r = String::from("GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\n");
    for i in 0..extra {
        r.push_str(&format!("X-H{i}: v\r\n"));
    }
    r.push_str("\r\n");
    r
}

#[test]
fn a_head_over_the_default_limits_is_answered_431_and_closed() {
    let (p, addr, _dir) = start("head-limits", "", 376);
    let big = format!(
        "GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nX-Pad: {}\r\n\r\n",
        "a".repeat(17 * 1024)
    );
    // 64 header lines (Host and 63 more) are within the default; 65 are not.
    let mut seen = Vec::new();
    // How each connection ended, when, and the bytes read after the response.
    let mut ends = Vec::new();
    for (what, req) in [
        ("a 17 KiB head", big),
        ("65 header lines", request_with_headers(64)),
        ("64 header lines", request_with_headers(63)),
    ] {
        let mut s = connect(addr);
        s.write_all(req.as_bytes()).unwrap();
        let status = read_response(&mut s);
        let (end, took, got) = wait_end_tcp(&mut s, Instant::now(), Duration::from_secs(1));
        seen.push((what, status, end != End::Open));
        ends.push((end, took, got));
    }
    // A 431 closes the connection; a 200 keeps it.
    assert_eq!(
        seen,
        [
            ("a 17 KiB head", 431, true),
            ("65 header lines", 431, true),
            ("64 header lines", 200, false),
        ],
        "{ends:?}; {:?}",
        p.server_stats().unwrap()
    );
    let st = server_stats_when(&p, |s| s.heads_too_large >= 2);
    assert_eq!(
        (
            st.connections_accepted,
            st.heads_too_large,
            st.request_timeouts
        ),
        (3, 2, 0),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// The largest head a server can be set to take is as large as the receive
/// buffer of its connections.
#[test]
fn a_request_head_of_exactly_64_kib_is_answered() {
    let (p, addr, _dir) = start("head-64k", "max_header_bytes=65536", 376);
    let (before, after) = (
        "GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nX-Pad: ",
        "\r\n\r\n",
    );
    let pad = "a".repeat(64 * 1024 - before.len() - after.len());
    let head = format!("{before}{pad}{after}");
    assert_eq!(head.len(), 64 * 1024);
    let mut s = connect(addr);
    s.write_all(head.as_bytes()).unwrap();
    assert_eq!(read_response(&mut s), 200, "{:?}", p.server_stats());
    p.finish().unwrap();
}

/// The status of a playlist GET on a fresh connection, or `None` when the
/// server ends the connection before answering.
fn playlist_status(addr: SocketAddr) -> Option<u16> {
    let mut s = connect(addr);
    s.write_all(get("/playlist.m3u8").as_bytes()).ok()?;
    let mut buf = Vec::new();
    let mut b = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut b) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&b[..n]),
            Err(e) if end_of(&e) == End::Reset => return None,
            Err(e) => panic!("{e}"),
        }
    }
    String::from_utf8_lossy(&buf[9..12]).parse().ok()
}

/// Connects, and waits until the server has accepted `n` connections in
/// all, so the connections it holds are in the order they were made.
fn connect_nth(p: &HlsPublisher, addr: SocketAddr, n: u64) -> TcpStream {
    let s = connect(addr);
    let st = server_stats_when(p, |s| s.connections_accepted >= n);
    assert_eq!(st.connections_accepted, n, "{st:?}");
    s
}

/// Whether the server has ended `s`, which it was sent nothing on.
#[cfg(target_os = "linux")]
fn ended_with_nothing_sent(s: &mut TcpStream) -> bool {
    let (end, _, got) = wait_end_tcp(s, Instant::now(), SLACK);
    end != End::Open && got == 0
}

#[test]
fn at_the_cap_a_newcomer_takes_the_place_of_the_oldest_connection_with_no_request() {
    // The head deadline is long: no held connection ends by it here.
    let (p, addr, _dir) = start("cap-evict", "max_connections=2&request_timeout=60000", 376);
    let mut a = connect_nth(&p, addr, 1);
    let mut b = connect_nth(&p, addr, 2);
    let mut c = connect(addr);
    c.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
    assert_eq!(read_response(&mut c), 200, "the newcomer is served");
    let (end, took, got) = wait_end_tcp(&mut a, Instant::now(), SLACK);
    assert_eq!(
        (end, got),
        (End::Eof, 0),
        "the oldest is closed, not reset, after {took:?}"
    );
    b.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
    assert_eq!(read_response(&mut b), 200, "the other is still served");
    let st = p.server_stats().unwrap();
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.connections_evicted
        ),
        (3, 0, 1),
        "{st:?}"
    );
    p.finish().unwrap();
}

#[test]
fn at_the_cap_with_every_response_in_progress_a_newcomer_is_refused_and_a_freed_place_serves_the_next()
 {
    let (p, addr, _dir) = start(
        "cap-busy",
        "max_connections=2&write_timeout=600000",
        STALLING_SEGMENT,
    );
    let mut held = Vec::new();
    for _ in 0..2 {
        let mut s = connect(addr);
        s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
        assert_eq!(read_head(&mut s).0, 200);
        held.push(s);
    }
    let t0 = Instant::now();
    let mut over = connect(addr);
    let (end, took, got) = wait_end_tcp(&mut over, t0, SLACK);
    assert_ne!(
        end,
        End::Open,
        "the connection over the cap was held {took:?}"
    );
    assert_eq!(got, 0, "nothing is sent to a connection over the cap");
    let st = server_stats_when(&p, |s| s.connections_refused_cap >= 1);
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.connections_evicted
        ),
        (2, 1, 0),
        "{st:?}"
    );
    // The client's close resets the stalled response: its place is free
    // once the server has seen it.
    drop(held.remove(0));
    let deadline = Instant::now() + SLACK;
    while playlist_status(addr) != Some(200) {
        assert!(Instant::now() < deadline, "no place was freed by the close");
        std::thread::sleep(Duration::from_millis(20));
    }
    p.finish().unwrap();
}

/// A connection the server has ended keeps its place while it lingers and
/// no newcomer takes it. A silent client's head deadline ends it: where the
/// server reads its kernel's count (Linux, macOS, Windows) the kernel holds
/// nothing once the client has the server's end, so the place is free for
/// a newcomer: at once where the newcomer is told so from the count (Linux,
/// macOS), from the linger's next look at it on Windows; elsewhere the
/// linger waits for the client's end, and a newcomer is refused meanwhile.
#[test]
fn a_lingering_connection_gives_no_newcomer_its_place() {
    let (p, addr, _dir) = start_both(
        "cap-linger",
        "max_connections=1&request_timeout=300&write_timeout=600000",
        376,
    );
    let mut silent = connect(addr);
    let (end, _, got) = wait_end_tcp(&mut silent, Instant::now(), SLACK);
    assert_eq!((end, got), (End::Eof, 0), "the head deadline ends it");
    let st = server_stats_when(&p, |s| s.request_timeouts >= 1);
    assert_eq!(st.request_timeouts, 1, "{st:?}");
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let deadline = Instant::now() + SLACK;
        while status_from(addr, SECOND, Duration::ZERO) != Some(200) {
            assert!(Instant::now() < deadline, "the place was not freed");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    assert_eq!(
        status_from(addr, SECOND, Duration::ZERO),
        None,
        "a newcomer took the place"
    );
    let st = p.server_stats().unwrap();
    assert_eq!(st.connections_evicted, 0, "{st:?}");
    drop(silent);
    p.finish().unwrap();
}

/// A connection between requests gives its place only once its client has
/// taken every byte: one whose kernel still holds a response keeps it, and
/// the next oldest goes instead.
#[cfg(target_os = "linux")]
#[test]
fn at_the_cap_a_connection_between_requests_gives_its_place_once_its_client_has_taken_every_byte() {
    let (p, addr, _dir) = start(
        "cap-evict-idle",
        "max_connections=2&request_timeout=60000",
        KERNEL_SIZED_SEGMENT,
    );
    // The whole response is in the kernel; the client has read none of it.
    let mut holding = connect_small_window(addr);
    holding
        .write_all(get("/segment_00000.ts").as_bytes())
        .unwrap();
    let st = server_stats_when(&p, |s| s.connections_accepted >= 1);
    assert_eq!(st.connections_accepted, 1, "{st:?}");
    let mut idle = connect_nth(&p, addr, 2);
    idle.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
    assert_eq!(read_response(&mut idle), 200);
    assert_nothing_held_but_on(addr.port(), 1);
    let mut c = connect(addr);
    c.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
    assert_eq!(read_response(&mut c), 200, "the newcomer is served");
    assert!(ended_with_nothing_sent(&mut idle), "the idle one is closed");
    // Once its client has the response, the older one goes next.
    let (status, len, have) = read_head(&mut holding);
    assert_eq!((status, len), (200, KERNEL_SIZED_SEGMENT));
    read_body(&mut holding, len, have);
    assert_nothing_held_but_on(addr.port(), 0);
    let mut d = connect(addr);
    d.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
    assert_eq!(read_response(&mut d), 200, "the next newcomer is served");
    assert!(
        ended_with_nothing_sent(&mut holding),
        "the older one is closed"
    );
    c.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
    assert_eq!(read_response(&mut c), 200, "the newer one is still served");
    let st = p.server_stats().unwrap();
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.connections_evicted
        ),
        (4, 0, 2),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// A connection that sent a preflight counts under the cap, and between two
/// requests gives its place to a newcomer like any other.
#[cfg(target_os = "linux")]
#[test]
fn at_the_cap_a_connection_that_sent_a_preflight_gives_its_place_to_a_newcomer() {
    let (p, addr, _dir) = start(
        "preflight-cap",
        "max_connections=1&request_timeout=60000&cors_origin=*",
        376,
    );
    let mut asked = connect(addr);
    preflight(&mut asked);
    assert_nothing_held_but_on(addr.port(), 0);
    let mut c = connect(addr);
    c.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
    assert_eq!(read_response(&mut c), 200, "the newcomer is served");
    assert!(ended_with_nothing_sent(&mut asked), "the first is closed");
    let st = p.server_stats().unwrap();
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.connections_evicted
        ),
        (2, 0, 1),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// Waits until at most `n` of the server's connections on `port` hold a
/// byte their client has not acknowledged.
#[cfg(target_os = "linux")]
fn assert_nothing_held_but_on(port: u16, n: usize) {
    let deadline = Instant::now() + SLACK;
    loop {
        let holding = server_sockets(port).iter().filter(|(_, h)| *h > 0).count();
        if holding <= n {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{holding} connections hold bytes"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Threads that each connect, send nothing, and connect again as soon as
/// the server ends the connection.
struct SilentClients {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl SilentClients {
    fn start(addr: SocketAddr, n: usize) -> Self {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let threads = (0..n)
            .map(|_| {
                let stop = std::sync::Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut buf = [0u8; 64];
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let Ok(mut s) = TcpStream::connect(addr) else {
                            std::thread::sleep(Duration::from_millis(1));
                            continue;
                        };
                        let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                        loop {
                            match s.read(&mut buf) {
                                Err(e)
                                    if e.kind() == ErrorKind::WouldBlock
                                        || e.kind() == ErrorKind::TimedOut =>
                                {
                                    if stop.load(std::sync::atomic::Ordering::Relaxed) {
                                        break;
                                    }
                                }
                                _ => break,
                            }
                        }
                    }
                })
            })
            .collect();
        Self { stop, threads }
    }

    fn stop(self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for t in self.threads {
            t.join().unwrap();
        }
    }
}

/// Lets this process open at least `n` descriptors where the hard limit
/// allows: the soft limit may be as low as 256, macOS's default.
#[cfg(unix)]
fn allow_open_files(n: libc::rlim_t) {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls read or write one `rlimit` through a valid pointer.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 && l.rlim_cur < n {
            l.rlim_cur = n.min(l.rlim_max);
            libc::setrlimit(libc::RLIMIT_NOFILE, &l);
        }
    }
}

/// Clients that connect, send nothing, and connect again as soon as the
/// server ends the connection hold every place unless the server gives a
/// newcomer the place of the oldest of them.
#[test]
fn silent_clients_that_reconnect_at_once_do_not_keep_others_out() {
    let (p, addr, _dir) = start("cap-reconnect", "max_connections=8", 376);
    let silent = SilentClients::start(addr, 8);
    // Every place is held by a silent client before the others come.
    let st = server_stats_when(&p, |s| s.connections_accepted >= 8);
    assert!(st.connections_accepted >= 8, "{st:?}");
    let served = (0..40)
        .filter(|_| playlist_status(addr) == Some(200))
        .count();
    silent.stop();
    let st = p.server_stats().unwrap();
    // Not all 40: a newcomer whose request has not reached the kernel yet
    // while every silent client connects again becomes the oldest idle
    // connection and is closed in its turn. A client thread that stalls
    // between its connect and its write on a loaded machine is closed so,
    // about once in two thousand requests under `taskset -c 0,1`.
    assert!(served >= 36, "{served} of 40 requests; {st:?}");
    // The first request found every place held. A silent client closed for
    // one request may not have connected again before the next, which then
    // takes a free place.
    assert!(st.connections_evicted >= 1, "{st:?}");
    p.finish().unwrap();
}

/// More silent clients than the cap keep the server accepting and closing
/// connections back to back. A client whose request already waits in the
/// kernel when the server looks for a connection to close keeps its place,
/// though its task has not read the request yet.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_client_whose_request_waits_in_the_kernel_keeps_its_place_at_the_cap() {
    allow_open_files(1024);
    let (p, addr, _dir) = start("cap-flood", "max_connections=64", 376);
    let silent = SilentClients::start(addr, 256);
    let st = server_stats_when(&p, |s| s.connections_accepted >= 64);
    assert!(st.connections_accepted >= 64, "{st:?}");
    // Each request is written as soon as the connect returns.
    let served = (0..100)
        .filter(|_| playlist_status(addr) == Some(200))
        .count();
    silent.stop();
    let st = p.server_stats().unwrap();
    // Not all 100: a request that reaches the server's kernel only after
    // the cap less one newer connections have come finds its connection the
    // oldest idle one, closed. On macOS, with the server taking more than
    // ten thousand places a second, a few in a hundred did; with the rule
    // left out none is served.
    assert!(served >= 90, "{served} of 100 requests; {st:?}");
    p.finish().unwrap();
}

/// What a GET of the segment on a fresh connection got: `None` when the
/// server ended the connection before its response head, else the body
/// bytes read before the connection ended and the `Content-Length`.
fn segment_taken(addr: SocketAddr) -> Option<(usize, usize)> {
    let mut s = connect(addr);
    s.write_all(get("/segment_00000.ts").as_bytes()).ok()?;
    let mut buf = Vec::new();
    let mut b = vec![0u8; 64 * 1024];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        match s.read(&mut b) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&b[..n]),
            Err(e) if end_of(&e) == End::Reset => return None,
            Err(e) => panic!("{e}"),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200 "), "{head}");
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map(|v| v.trim().parse().unwrap())
        .expect("content-length");
    let mut got = buf.len() - head_end;
    while got < len {
        match s.read(&mut b) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) => {
                end_of(&e);
                break;
            }
        }
    }
    Some((got, len))
}

/// A response is never cut for a newcomer: not even while its client has
/// taken every byte the kernel held and the connection's task, behind the
/// accept loop, has not yet written more, nor once hyper has dropped the
/// body with the response's last few hundred kilobytes still in its
/// buffer. A small send buffer drains often.
#[test]
fn a_response_in_progress_is_never_cut_for_a_newcomer() {
    const SEGMENT: usize = 188 * 4_000;
    let (p, addr, _dir) = start("cap-big", "max_connections=8&send_buffer=8K", SEGMENT);
    let silent = SilentClients::start(addr, 32);
    let st = server_stats_when(&p, |s| s.connections_accepted >= 8);
    assert!(st.connections_accepted >= 8, "{st:?}");
    let mut taken = Vec::new();
    let mut tries = 0;
    while taken.len() < 10 && tries < 1_000 {
        tries += 1;
        if let Some(t) = segment_taken(addr) {
            taken.push(t);
        }
    }
    silent.stop();
    let st = p.server_stats().unwrap();
    let cut: Vec<_> = taken.iter().filter(|&&t| t != (SEGMENT, SEGMENT)).collect();
    assert_eq!(taken.len(), 10, "{tries} tries; {st:?}");
    assert!(cut.is_empty(), "cut (bytes, of): {cut:?}; {st:?}");
    p.finish().unwrap();
}

/// A TCP connection from the source address `src` to the server at `addr`
/// on 127.0.0.1, reached on ::1 from an IPv6 source.
fn connect_from(addr: SocketAddr, src: IpAddr) -> TcpStream {
    let to = match src {
        IpAddr::V4(_) => addr,
        IpAddr::V6(_) => SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), addr.port()),
    };
    let sock = socket2::Socket::new(
        socket2::Domain::for_address(to),
        socket2::Type::STREAM,
        None,
    )
    .unwrap();
    sock.bind(&SocketAddr::new(src, 0).into()).unwrap();
    sock.connect(&to.into()).unwrap();
    let s: TcpStream = sock.into();
    s.set_read_timeout(Some(SLACK)).unwrap();
    s
}

/// The second source of the tests whose clients come from two; to the
/// server a source is an IPv4 address or an IPv6 /64. All of 127/8 is the
/// loopback on Linux and Windows, so there it is 127.0.0.2. macOS has only
/// 127.0.0.1: there it is ::1, and the server binds both families
/// ([`BOTH`]).
#[cfg(not(target_os = "macos"))]
const SECOND: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 2));
#[cfg(target_os = "macos")]
const SECOND: IpAddr = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);

/// Where a server with clients from [`SECOND`] binds.
#[cfg(not(target_os = "macos"))]
const BOTH: &str = "127.0.0.1";
#[cfg(target_os = "macos")]
const BOTH: &str = "[::]";

/// Like [`start`], for clients from 127.0.0.1 and from [`SECOND`]; the
/// address given is the server's on 127.0.0.1.
fn start_both(label: &str, query: &str, segment_bytes: usize) -> (HlsPublisher, SocketAddr, Dir) {
    let (p, addr, dir) = publish(
        label,
        &format!("hls://{BOTH}:0?mode=event&{query}"),
        segment_bytes,
    );
    (p, on_127_0_0_1(addr), dir)
}

/// The server's address on 127.0.0.1, whatever it is bound to.
fn on_127_0_0_1(addr: SocketAddr) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], addr.port()))
}

/// Threads that each open a connection, send a request for the segment,
/// read nothing, and open another once the server has ended it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct StalledClients {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Connections that ended with a reset.
    resets: std::sync::Arc<std::sync::atomic::AtomicU64>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl StalledClients {
    /// `open` gives a connection to write the request on, and its socket
    /// to watch for the server's end.
    fn start<S: Write + 'static>(
        n: usize,
        open: impl Fn() -> Option<(S, TcpStream)> + Send + Sync + 'static,
    ) -> Self {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
        let stop = Arc::new(AtomicBool::new(false));
        let resets = Arc::new(AtomicU64::new(0));
        let open = Arc::new(open);
        let threads = (0..n)
            .map(|_| {
                let (stop, resets, open) = (stop.clone(), resets.clone(), open.clone());
                std::thread::spawn(move || {
                    while !stop.load(Relaxed) {
                        let Some((mut s, sock)) = open() else {
                            std::thread::sleep(Duration::from_millis(1));
                            continue;
                        };
                        if s.write_all(get("/segment_00000.ts").as_bytes()).is_err()
                            || s.flush().is_err()
                        {
                            continue;
                        }
                        if Self::ended_with_a_reset(&sock, &stop) {
                            resets.fetch_add(1, Relaxed);
                        }
                    }
                })
            })
            .collect();
        Self {
            stop,
            resets,
            threads,
        }
    }

    /// Waits, reading nothing, until the server ends `sock` or `stop` is
    /// set; whether the server reset it. A connection refused at the cap
    /// may fail the request's write instead (a broken pipe): it ended,
    /// with no reset counted.
    fn ended_with_a_reset(sock: &TcpStream, stop: &std::sync::atomic::AtomicBool) -> bool {
        let reset = |e: &std::io::Error| {
            matches!(
                e.kind(),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            )
        };
        let mut b = [0u8; 1];
        read_timeout(sock, Duration::from_millis(20));
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            // A reset is pending on the socket while the bytes before it
            // wait unread.
            match sock.take_error() {
                Ok(Some(e)) => return reset(&e),
                Ok(None) => {}
                Err(_) => return false,
            }
            match sock.peek(&mut b) {
                Ok(0) => return false,
                Ok(_) => std::thread::sleep(Duration::from_millis(20)),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => return reset(&e),
            }
        }
        false
    }

    /// Stops the threads; the number of connections the server reset.
    fn stop(self) -> u64 {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for t in self.threads {
            t.join().unwrap();
        }
        self.resets.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Plain connections from `src` for [`StalledClients`].
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn plain_from(addr: SocketAddr, src: IpAddr) -> impl Fn() -> Option<(TcpStream, TcpStream)> {
    move || {
        let s = connect_from(addr, src);
        let watch = s.try_clone().ok()?;
        Some((s, watch))
    }
}

/// Playlist requests every 50 ms for `run`: how many were served, of how
/// many.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn served_over(addr: SocketAddr, src: IpAddr, run: Duration) -> (usize, usize) {
    let t0 = Instant::now();
    let (mut served, mut tries) = (0, 0);
    while t0.elapsed() < run {
        tries += 1;
        if status_from(addr, src, Duration::ZERO) == Some(200) {
            served += 1;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    (served, tries)
}

/// The status of a playlist request from `src` written `wait` after the
/// connect; `None` when the server ended the connection before its head.
fn status_from(addr: SocketAddr, src: IpAddr, wait: Duration) -> Option<u16> {
    let mut s = connect_from(addr, src);
    std::thread::sleep(wait);
    s.write_all(get("/playlist.m3u8").as_bytes()).ok()?;
    let mut buf = Vec::new();
    let mut b = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut b) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&b[..n]),
            Err(e) if end_of(&e) == End::Reset => return None,
            Err(e) => panic!("{e}"),
        }
    }
    String::from_utf8_lossy(&buf[9..12]).parse().ok()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const LOOPBACK: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

/// Clients that request a segment, read nothing, and connect again once
/// the server ends the connection would hold every place for
/// `write_timeout` (30 s); a newcomer from another source takes the place
/// of one whose client has taken nothing for three seconds.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn clients_that_read_nothing_and_connect_again_do_not_keep_others_out() {
    allow_open_files(1024);
    let (p, addr, _dir) = start_both("cap-stalled", "max_connections=8", STALLING_SEGMENT);
    let stalled = StalledClients::start(8, plain_from(addr, LOOPBACK));
    let st = server_stats_when(&p, |s| s.connections_accepted >= 8);
    assert!(st.connections_accepted >= 8, "{st:?}");
    let (served, tries) = served_over(addr, SECOND, Duration::from_secs(5));
    let resets = stalled.stop();
    let st = p.server_stats().unwrap();
    assert!(served >= 4, "{served} of {tries} requests; {st:?}");
    // Not one place taken per request served: a newcomer may find the
    // place an earlier one left before the client whose place that one
    // took has connected again.
    assert!(
        st.connections_evicted >= 1,
        "{served} of {tries} requests, {resets} resets seen; {st:?}"
    );
    assert!(resets >= 1, "no client whose place was taken saw a reset");
    assert_eq!(st.write_timeouts, 0, "{st:?}");
    p.finish().unwrap();
}

/// A newcomer never takes the place of a stalled connection of its own
/// source: a client from the address of clients that take nothing waits,
/// a client from another source takes the place, and the stalled
/// connection is reset.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_newcomer_takes_no_stalled_place_of_its_own_source() {
    let (p, addr, _dir) = start_both("cap-own", "max_connections=1", STALLING_SEGMENT);
    let mut stalled = connect_from(addr, LOOPBACK);
    stalled
        .write_all(get("/segment_00000.ts").as_bytes())
        .unwrap();
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 1);
    std::thread::sleep(Duration::from_millis(3600));
    assert_eq!(
        status_from(addr, LOOPBACK, Duration::ZERO),
        None,
        "a newcomer of the stalled connection's own source took its place"
    );
    assert_eq!(status_from(addr, SECOND, Duration::ZERO), Some(200));
    let (end, took, got) = wait_end_tcp(&mut stalled, Instant::now(), SLACK);
    assert_eq!(
        (end, got < STALLING_SEGMENT),
        (End::Reset, true),
        "{got} bytes read, the end after {took:?}"
    );
    let st = p.server_stats().unwrap();
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.connections_evicted,
            st.write_timeouts
        ),
        (2, 1, 1, 0),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// Clients of one address that read nothing and connect again, one more
/// of them than the cap, do not keep out a client of another source: the
/// one over the cap takes no place of its own source, so the places of
/// those stalled go to the other source's newcomers.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn clients_that_read_nothing_one_more_than_the_cap_do_not_keep_out_another_source() {
    allow_open_files(1024);
    let (p, addr, _dir) = start_both(
        "cap-over",
        "max_connections=8&write_timeout=2000",
        STALLING_SEGMENT,
    );
    let stalled = StalledClients::start(9, plain_from(addr, LOOPBACK));
    let st = server_stats_when(&p, |s| s.connections_accepted >= 8);
    assert!(st.connections_accepted >= 8, "{st:?}");
    let (served, tries) = served_over(addr, SECOND, Duration::from_secs(5));
    stalled.stop();
    let st = p.server_stats().unwrap();
    assert!(served * 10 >= tries, "{served} of {tries} requests; {st:?}");
    p.finish().unwrap();
}

/// Silent clients from one address that connect again at once do not keep
/// out a client from another address that waits before its request: the
/// place a newcomer takes is one of the source that holds the most.
#[test]
fn silent_clients_from_one_address_do_not_keep_out_a_client_from_another() {
    let (p, addr, _dir) = start_both("cap-source", "max_connections=8", 376);
    let silent = SilentClients::start(addr, 8);
    let st = server_stats_when(&p, |s| s.connections_accepted >= 8);
    assert!(st.connections_accepted >= 8, "{st:?}");
    let served = (0..40)
        .filter(|_| status_from(addr, SECOND, Duration::from_millis(10)) == Some(200))
        .count();
    silent.stop();
    let st = p.server_stats().unwrap();
    assert_eq!(served, 40, "of 40 requests; {st:?}");
    p.finish().unwrap();
}

/// Reads a response to its end, pausing `pause` after every `every` bytes
/// of its body, at most `pauses` times; the body bytes read and its
/// `Content-Length`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_pausing(
    s: &mut TcpStream,
    every: usize,
    pause: Duration,
    mut pauses: usize,
) -> (usize, usize) {
    let (status, len, mut got) = read_head(s);
    assert_eq!(status, 200);
    let mut b = vec![0u8; 16 * 1024];
    let mut next = every;
    while got < len {
        match s.read(&mut b[..(len - got).min(16 * 1024)]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) => {
                end_of(&e);
                break;
            }
        }
        if got >= next && pauses > 0 {
            std::thread::sleep(pause);
            next += every;
            pauses -= 1;
        }
    }
    (got, len)
}

/// Clients from one address that read nothing and connect again take no
/// place from readers from another that pause for less than the three
/// seconds after which a client counts as stalled, while newcomers take
/// theirs. A reader that pauses longer loses its place to the next of them
/// that finds every place held, as to any newcomer of another source. Each
/// reader pauses three times, 8 MiB apart, more than any client kernel here
/// holds, so that it moves bytes between its pauses and outlasts the three
/// seconds after which the stalled clients' places can be taken.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn stalled_clients_from_one_address_take_no_place_from_slow_readers_from_another() {
    allow_open_files(1024);
    let (p, addr, _dir) = start_both("cap-mix", "max_connections=8", STALLING_SEGMENT);
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let mut s = connect_from(addr, SECOND);
            s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
            std::thread::spawn(move || {
                read_pausing(&mut s, 8 * 1024 * 1024, Duration::from_millis(1500), 3)
            })
        })
        .collect();
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 2);
    let stalled = StalledClients::start(6, plain_from(addr, LOOPBACK));
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 8);
    let mut served = 0;
    while readers.iter().any(|r| !r.is_finished()) {
        if status_from(addr, SECOND, Duration::ZERO) == Some(200) {
            served += 1;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let taken: Vec<_> = readers.into_iter().map(|r| r.join().unwrap()).collect();
    let resets = stalled.stop();
    let st = p.server_stats().unwrap();
    assert!(
        taken.iter().all(|&(got, len)| got == len),
        "{taken:?}; {resets} resets of the stalled clients; {st:?}"
    );
    assert!(served >= 3, "{served} newcomers served; {st:?}");
    assert_eq!(st.write_timeouts, 0, "{st:?}");
    p.finish().unwrap();
}

/// The source that holds the most places, all of them taking their
/// responses, does not keep a newcomer from the places of a source whose
/// clients take nothing: of the sources with a stalled connection, the
/// one that holds the most gives its place.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn readers_of_the_largest_source_do_not_shield_clients_of_another_that_take_nothing() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    allow_open_files(1024);
    let (p, addr, _dir) = start_both("cap-shield", "max_connections=16", STALLING_SEGMENT);
    let stop = Arc::new(AtomicBool::new(false));
    // Nine readers from the second source, each taking 64 KiB every 50 ms:
    // more than a second of their segment is left when the test ends.
    let readers: Vec<_> = (0..9)
        .map(|_| {
            let stop = Arc::clone(&stop);
            let mut s = connect_from(addr, SECOND);
            s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
            std::thread::spawn(move || {
                let mut b = vec![0u8; 64 * 1024];
                let mut got = 0usize;
                while !stop.load(Relaxed) {
                    match s.read(&mut b) {
                        Ok(0) => return Err(format!("ended after {got} bytes")),
                        Ok(n) => got += n,
                        Err(e) => return Err(format!("{e} after {got} bytes")),
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(got)
            })
        })
        .collect();
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 9);
    // Seven clients from 127.0.0.1 that request the segment and read
    // nothing.
    let stalled: Vec<_> = (0..7)
        .map(|_| {
            let mut s = connect_from(addr, LOOPBACK);
            s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
            s
        })
        .collect();
    let st = server_stats_when(&p, |s| s.connections_accepted >= 16);
    assert_eq!(st.connections_accepted, 16, "{st:?}");
    std::thread::sleep(Duration::from_millis(3600));
    let status = status_from(addr, SECOND, Duration::ZERO);
    stop.store(true, Relaxed);
    let read: Vec<_> = readers.into_iter().map(|r| r.join().unwrap()).collect();
    drop(stalled);
    let st = p.server_stats().unwrap();
    assert!(read.iter().all(Result::is_ok), "{read:?}; {st:?}");
    assert_eq!(
        (
            status,
            st.connections_refused_cap,
            st.connections_evicted,
            st.write_timeouts
        ),
        (Some(200), 0, 1, 0),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// From one address, the connection whose client has taken nothing for
/// longest gives its place, reset; one whose client took some of its
/// response since keeps its place and its response.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn at_the_cap_the_connection_stalled_longest_gives_its_place_reset() {
    let (p, addr, _dir) = start_both("cap-longest", "max_connections=2", STALLING_SEGMENT);
    let mut older = connect(addr);
    older
        .write_all(get("/segment_00000.ts").as_bytes())
        .unwrap();
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 1);
    std::thread::sleep(Duration::from_millis(300));
    let mut newer = connect(addr);
    newer
        .write_all(get("/segment_00000.ts").as_bytes())
        .unwrap();
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 2);
    std::thread::sleep(Duration::from_millis(500));
    // The newer client takes some of its response, more than its kernel
    // needs to open its window again, then nothing.
    let (status, len, mut have) = read_head(&mut newer);
    assert_eq!((status, len), (200, STALLING_SEGMENT));
    let mut some = vec![0u8; 256 * 1024];
    newer.read_exact(&mut some).unwrap();
    have += some.len();
    // Both have taken nothing for more than three seconds since.
    std::thread::sleep(Duration::from_millis(3600));
    assert_eq!(
        status_from(addr, SECOND, Duration::ZERO),
        Some(200),
        "the newcomer is served"
    );
    let (end, took, got) = wait_end_tcp(&mut older, Instant::now(), SLACK);
    assert_eq!(
        (end, got < STALLING_SEGMENT),
        (End::Reset, true),
        "the older: {got} bytes read, its end after {took:?}"
    );
    read_body(&mut newer, len, have);
    let st = p.server_stats().unwrap();
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.connections_evicted,
            st.write_timeouts
        ),
        (3, 0, 1, 0),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// From one address, the connection whose client has taken nothing for
/// longest gives its place, reset, though it joined after one whose client
/// took some of its response since, which keeps its place and its response.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn at_the_cap_the_connection_stalled_longest_gives_its_place_though_it_joined_last() {
    let (p, addr, _dir) = start_both("cap-longest-last", "max_connections=2", STALLING_SEGMENT);
    // Small windows: a kernel that sizes its own window goes on taking
    // bytes for a while after its client stops reading.
    let mut older = connect_small_window(addr);
    older
        .write_all(get("/segment_00000.ts").as_bytes())
        .unwrap();
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 1);
    std::thread::sleep(Duration::from_millis(300));
    let mut newer = connect_small_window(addr);
    newer
        .write_all(get("/segment_00000.ts").as_bytes())
        .unwrap();
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 2);
    std::thread::sleep(Duration::from_millis(500));
    // The older client takes some of its response, more than its kernel
    // needs to open its window again, then nothing.
    let (status, len, mut have) = read_head(&mut older);
    assert_eq!((status, len), (200, STALLING_SEGMENT));
    let mut some = vec![0u8; 256 * 1024];
    older.read_exact(&mut some).unwrap();
    have += some.len();
    // Both have taken nothing for more than three seconds since.
    std::thread::sleep(Duration::from_millis(3600));
    assert_eq!(
        status_from(addr, SECOND, Duration::ZERO),
        Some(200),
        "the newcomer is served"
    );
    let (end, took, got) = wait_end_tcp(&mut newer, Instant::now(), SLACK);
    assert_eq!(
        (end, got < STALLING_SEGMENT),
        (End::Reset, true),
        "the newer: {got} bytes read, its end after {took:?}"
    );
    read_body(&mut older, len, have);
    let st = p.server_stats().unwrap();
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.connections_evicted,
            st.write_timeouts
        ),
        (3, 0, 1, 0),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// Of two sources whose clients take nothing, the one that holds more places
/// gives one of them, though the other's client has taken nothing for longer;
/// the other keeps its place and its response.
#[cfg(target_os = "linux")]
#[test]
fn at_the_cap_the_source_holding_more_stalled_places_gives_one() {
    use std::net::Ipv4Addr;
    let (p, addr, _dir) = start("cap-more-places", "max_connections=3", STALLING_SEGMENT);
    let mut alone = connect_from(addr, IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)));
    alone
        .write_all(get("/segment_00000.ts").as_bytes())
        .unwrap();
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 1);
    std::thread::sleep(Duration::from_millis(300));
    let mut pair: Vec<TcpStream> = (2..=3)
        .map(|n| {
            let mut s = connect(addr);
            s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
            let _ = server_stats_when(&p, |s| s.connections_accepted >= n);
            s
        })
        .collect();
    // All three have taken nothing for more than three seconds since.
    std::thread::sleep(Duration::from_millis(3600));
    assert_eq!(
        status_from(
            addr,
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3)),
            Duration::ZERO
        ),
        Some(200),
        "the newcomer is served"
    );
    // The pair's reset one ends at once; the other reads on until the wait
    // runs out.
    let mut ends: Vec<End> = pair
        .iter_mut()
        .map(|s| wait_end_tcp(s, Instant::now(), Duration::from_secs(1)).0)
        .collect();
    ends.sort_by_key(|e| *e != End::Reset);
    assert_eq!(ends, [End::Reset, End::Open], "the pair's ends");
    let (status, len, have) = read_head(&mut alone);
    assert_eq!((status, len), (200, STALLING_SEGMENT));
    read_body(&mut alone, len, have);
    let st = p.server_stats().unwrap();
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.connections_evicted,
            st.write_timeouts
        ),
        (4, 0, 1, 0),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// A connection whose client has taken nothing for less than three seconds
/// keeps its place, and its response arrives whole once the client reads.
#[test]
fn a_connection_whose_client_takes_nothing_keeps_its_place_for_three_seconds() {
    let (p, addr, _dir) = start_both("cap-floor", "max_connections=1", STALLING_SEGMENT);
    let mut s = connect(addr);
    s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    let t0 = Instant::now();
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 1);
    let mut refused = 0;
    while t0.elapsed() < Duration::from_millis(2500) {
        assert_eq!(
            status_from(addr, SECOND, Duration::ZERO),
            None,
            "a newcomer took the place"
        );
        refused += 1;
        std::thread::sleep(Duration::from_millis(50));
    }
    let (status, len, have) = read_head(&mut s);
    assert_eq!((status, len), (200, STALLING_SEGMENT));
    read_body(&mut s, len, have);
    let st = p.server_stats().unwrap();
    assert_eq!(
        (st.connections_refused_cap, st.connections_evicted),
        (refused, 0),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// Under a write timeout shorter than six seconds, a newcomer takes the
/// place of a connection whose client has taken nothing for half of it,
/// before the write timeout resets that connection.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn under_a_short_write_timeout_a_place_is_taken_after_half_of_it() {
    let (p, addr, _dir) = start_both(
        "cap-half",
        "max_connections=1&write_timeout=2000",
        STALLING_SEGMENT,
    );
    let t0 = Instant::now();
    let mut stalled = connect_small_window(addr);
    stalled
        .write_all(get("/segment_00000.ts").as_bytes())
        .unwrap();
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 1);
    while status_from(addr, SECOND, Duration::ZERO) != Some(200) {
        assert!(t0.elapsed() < SLACK, "no newcomer was served");
        std::thread::sleep(Duration::from_millis(50));
    }
    let served = t0.elapsed();
    let st = p.server_stats().unwrap();
    assert_eq!(
        (st.connections_evicted, st.write_timeouts),
        (1, 0),
        "served {served:?} after the connect; {st:?}"
    );
    assert!(
        served >= Duration::from_secs(1),
        "the place was taken {served:?} after the connect"
    );
    p.finish().unwrap();
}

/// A connection the server has ended, whose client takes nothing of the
/// response its kernel holds, gives its place to a newcomer once its client
/// has taken nothing for three seconds; it is reset.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_closed_connection_whose_client_takes_nothing_gives_its_place_after_three_seconds() {
    let (p, addr, _dir) = start_both("cap-closed", "max_connections=1", KERNEL_SIZED_SEGMENT);
    let mut ended = connect_small_window(addr);
    ended
        .write_all(get_closing("/segment_00000.ts").as_bytes())
        .unwrap();
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 1);
    std::thread::sleep(Duration::from_millis(3600));
    assert_eq!(status_from(addr, SECOND, Duration::ZERO), Some(200));
    let (end, took, got) = wait_end_tcp(&mut ended, Instant::now(), SLACK);
    assert_eq!(
        (end, got < KERNEL_SIZED_SEGMENT),
        (End::Reset, true),
        "{got} bytes read, the end after {took:?}"
    );
    let st = p.server_stats().unwrap();
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.connections_evicted,
            st.write_timeouts
        ),
        (2, 0, 1, 0),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// A client that takes its response at 256 KiB a second on loopback (64 KiB
/// every quarter of a second) is never cut, while clients from its own
/// address that read nothing give their places to newcomers from another.
/// Only that shape is pinned: over a 1 500-byte path of a few milliseconds
/// a client's kernel acknowledges a slower reader in steps of up to about
/// 11 s, so a client reading below about 1 Mbit/s there can lose its place
/// at the cap (measured in network namespaces; see the server's stall
/// bound). No test here runs that shape: how far apart the steps come
/// depends on the kernel.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_client_reading_256_kib_a_second_on_loopback_keeps_its_place() {
    const SEGMENT: usize = 188 * 8_000;
    allow_open_files(1024);
    let (p, addr, _dir) = start_both("cap-slow", "max_connections=4", SEGMENT);
    let mut slow = connect(addr);
    slow.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    let reader = std::thread::spawn(move || {
        read_pausing(&mut slow, 64 * 1024, Duration::from_millis(250), usize::MAX)
    });
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 1);
    let stalled = StalledClients::start(3, plain_from(addr, LOOPBACK));
    let _ = server_stats_when(&p, |s| s.connections_accepted >= 4);
    let mut served = 0;
    while !reader.is_finished() {
        if status_from(addr, SECOND, Duration::ZERO) == Some(200) {
            served += 1;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let (got, len) = reader.join().unwrap();
    stalled.stop();
    let st = p.server_stats().unwrap();
    assert_eq!(got, len, "{st:?}");
    assert!(served >= 1, "{st:?}");
    p.finish().unwrap();
}

#[test]
fn a_client_that_reads_nothing_is_reset_at_the_write_timeout() {
    let (p, addr, _dir) = start("stall", "write_timeout=1000", STALLING_SEGMENT);
    let mut s = connect(addr);
    s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    // Reads nothing until the server has given up on the write.
    let st = server_stats_when(&p, |s| s.write_timeouts >= 1);
    let (end, took, got) = wait_end_tcp(&mut s, Instant::now(), SLACK);
    assert_eq!(
        (end, got < STALLING_SEGMENT),
        (End::Reset, true),
        "{got} bytes read in {took:?}"
    );
    assert_eq!((st.write_timeouts, st.request_timeouts), (1, 0), "{st:?}");
    p.finish().unwrap();
}

/// The bytes the server's kernel holds for its one connection on `port`
/// once the count has stayed the same for 150 ms.
#[cfg(target_os = "linux")]
fn held_once_steady(port: u16) -> u64 {
    let deadline = Instant::now() + SLACK;
    let mut last = (u64::MAX, 0);
    loop {
        let held: u64 = server_sockets(port).iter().map(|&(_, held)| held).sum();
        last = if held == last.0 {
            (held, last.1 + 1)
        } else {
            (held, 0)
        };
        if held > 0 && last.1 == 3 {
            return held;
        }
        assert!(Instant::now() < deadline, "the count never settled: {held}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The server sets each connection's send buffer, 256 KiB by default:
/// Linux doubles the value set, and holds about that for a client that
/// reads nothing (it checks for room before each write of up to 64 KiB, so
/// the last may pass it). Its own sizing would grow a loopback connection's
/// buffer to about 2.6 MB.
#[cfg(target_os = "linux")]
#[test]
fn the_kernel_holds_at_most_the_send_buffer_for_a_client_that_reads_nothing() {
    let one_write = 64 * 1024;
    for (query, most) in [
        ("", 2 * 256 * 1024 + one_write),
        ("send_buffer=64K", 2 * 64 * 1024 + one_write),
    ] {
        let (p, addr, _dir) = start(
            "send-buffer",
            &format!("write_timeout=600000&{query}"),
            STALLING_SEGMENT,
        );
        let s = connect(addr);
        (&s).write_all(get("/segment_00000.ts").as_bytes()).unwrap();
        let held = held_once_steady(addr.port());
        assert!(held <= most, "{query:?}: {held} bytes held, at most {most}");
        drop(s);
        p.finish().unwrap();
    }
}

/// A client whose requests the server has kept up with, so that Linux would
/// have grown the connection's receive buffer to megabytes by its own sizing,
/// stops reading and sends on. The server, whose response waits, reads no
/// more, and its kernel takes what a receive buffer of 64 KiB has room for.
#[cfg(target_os = "linux")]
#[test]
fn a_client_that_stops_reading_holds_little_loopback() {
    const MOST: u64 = 300_000;
    /// What the client must send at full speed for the kernel to have had a
    /// reason to grow the buffer.
    const SENT_BEFORE: usize = 1_000_000;
    let (p, addr, _dir) = start("sends-on", "write_timeout=600000", STALLING_SEGMENT);
    let mut s = connect(addr);
    s.set_nonblocking(true).unwrap();
    let heads = format!(
        "HEAD /segment_00000.ts HTTP/1.1\r\nHost: t\r\nX-Pad: {}\r\n\r\n",
        "a".repeat(4000)
    )
    .repeat(20);
    let heads_after_a_get = get("/segment_00000.ts") + &heads;

    let mut buf = vec![0u8; 1024 * 1024];
    let (mut requests, mut at) = (heads.as_bytes(), 0);
    let mut stopped_after = None;
    let mut sent = 0;
    let t0 = Instant::now();
    let mut last_taken = t0;
    // Until the client has stopped reading, its writes have waited for
    // 300 ms and the server has a response waiting.
    let (unread, held) = loop {
        if stopped_after.is_some() && last_taken.elapsed() >= Duration::from_millis(300) {
            let rows = tcp_rows(addr.port()).unwrap();
            let server = rows.iter().find(|row| row.state != LISTEN);
            let server = server.expect("the server's socket");
            if server.held > 0 {
                break (server.unread, server.held);
            }
        }
        let mut idle = true;
        if stopped_after.is_none() {
            match s.read(&mut buf) {
                Ok(n) => {
                    assert!(n > 0, "the server closed the connection");
                    idle = false;
                }
                Err(e) => assert_eq!(e.kind(), ErrorKind::WouldBlock, "{e}"),
            }
            if at == 0 && sent >= SENT_BEFORE && t0.elapsed() >= Duration::from_secs(1) {
                stopped_after = Some(sent);
                requests = heads_after_a_get.as_bytes();
            }
        }
        match s.write(&requests[at..]) {
            Ok(n) => {
                sent += n;
                at = (at + n) % requests.len();
                last_taken = Instant::now();
                idle = false;
            }
            Err(e) => assert_eq!(e.kind(), ErrorKind::WouldBlock, "{e}"),
        }
        if idle {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            t0.elapsed() < SLACK * 2,
            "the row's precondition is not met: {sent} bytes sent, {stopped_after:?} of them \
             while the client read, the last {:?} ago",
            last_taken.elapsed()
        );
    };
    assert!(
        unread <= MOST,
        "{unread} bytes received and unread, at most {MOST}; {held} to send; the client \
         sent {stopped_after:?} bytes while it read"
    );
    drop(s);
    p.finish().unwrap();
}

#[test]
fn a_client_that_shuts_its_side_and_reads_nothing_keeps_its_place_until_the_reset() {
    let (p, addr, _dir) = start(
        "half-close",
        "write_timeout=2000&max_connections=1",
        STALLING_SEGMENT,
    );
    let t0 = Instant::now();
    let mut s = connect(addr);
    s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    server_stats_when(&p, |s| s.connections_accepted >= 1);
    // Well inside the write timeout: the place is still held.
    std::thread::sleep(Duration::from_millis(300));
    assert_refused_at_the_cap(addr);
    let st = server_stats_when(&p, |s| s.write_timeouts >= 1);
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.write_timeouts
        ),
        (1, 1, 1),
        "{st:?}"
    );
    let (end, took, got) = wait_end_tcp(&mut s, t0, SLACK);
    assert_eq!(
        (end, got < STALLING_SEGMENT),
        (End::Reset, true),
        "{got} bytes read, the end after {took:?}"
    );
    p.finish().unwrap();
}

#[test]
fn a_client_that_shuts_its_side_and_then_reads_gets_the_segment_whole() {
    let (p, addr, _dir) = start("half-close-reader", "", STALLING_SEGMENT);
    let mut s = connect(addr);
    s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    // The server's writes wait on the client while the client's end of its
    // side is there to be read.
    std::thread::sleep(Duration::from_millis(300));
    let (status, len, have) = read_head(&mut s);
    assert_eq!((status, len), (200, STALLING_SEGMENT));
    let (end, took, got) = wait_end_tcp(&mut s, Instant::now(), SLACK);
    assert_eq!(
        (end, have + got),
        (End::Eof, STALLING_SEGMENT),
        "the end after {took:?}"
    );
    let st = p.server_stats().unwrap();
    assert_eq!(st.write_timeouts, 0, "{st:?}");
    p.finish().unwrap();
}

#[test]
fn a_closed_connection_whose_client_takes_nothing_keeps_its_place_until_the_reset() {
    let (send_buffer, segment) = KERNEL_SIZED;
    let (p, addr, _dir) = start(
        "close-held",
        &format!("write_timeout=2000&max_connections=2{send_buffer}"),
        segment,
    );
    let t0 = Instant::now();
    let mut held = Vec::new();
    // Both ends the server makes after a whole response.
    for req in [
        get_closing("/segment_00000.ts"),
        "GET /segment_00000.ts HTTP/1.0\r\n\r\n".to_string(),
    ] {
        let mut s = connect_small_window(addr);
        s.write_all(req.as_bytes()).unwrap();
        held.push(s);
    }
    server_stats_when(&p, |s| s.connections_accepted >= 2);
    // Well inside the write timeout.
    std::thread::sleep(Duration::from_millis(300));
    let seen: Vec<String> = held.iter().map(kernels).collect();
    assert_refused_at_the_cap(addr);
    let st = server_stats_when(&p, |s| s.write_timeouts >= 2);
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.write_timeouts
        ),
        (2, 1, 2),
        "{st:?}"
    );
    for (s, seen) in held.iter_mut().zip(seen) {
        let (end, took, got) = wait_end_tcp(s, t0, SLACK);
        assert_eq!(
            (end, got < segment),
            (End::Reset, true),
            "{got} bytes read, the end after {took:?}; inside the write timeout {seen}"
        );
    }
    #[cfg(target_os = "linux")]
    assert_nothing_held(addr.port());
    p.finish().unwrap();
}

#[test]
fn a_connection_ended_at_the_head_deadline_keeps_its_place_while_its_client_takes_nothing() {
    let (send_buffer, segment) = KERNEL_SIZED;
    let (p, addr, _dir) = start(
        "head-deadline-held",
        &format!("request_timeout=500&write_timeout=2000&max_connections=1{send_buffer}"),
        segment,
    );
    let t0 = Instant::now();
    let mut s = connect_small_window(addr);
    s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    // Past the head deadline, inside the write timeout.
    std::thread::sleep(Duration::from_millis(1000));
    let seen = kernels(&s);
    assert_refused_at_the_cap(addr);
    let st = server_stats_when(&p, |s| s.write_timeouts >= 1);
    // Only where the server reads its kernel's count (Linux, macOS,
    // Windows) does it see that the client had not taken the response when
    // the head deadline came.
    let request_timeouts = if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        0
    } else {
        1
    };
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.write_timeouts,
            st.request_timeouts
        ),
        (1, 1, 1, request_timeouts),
        "{st:?}"
    );
    let (end, took, got) = wait_end_tcp(&mut s, t0, SLACK);
    assert_eq!(
        (end, got < segment),
        (End::Reset, true),
        "{got} bytes read, the end after {took:?}; inside the write timeout {seen}"
    );
    #[cfg(target_os = "linux")]
    assert_nothing_held(addr.port());
    p.finish().unwrap();
}

/// Where the server has no count of the bytes its kernel holds (other than
/// Linux, macOS and Windows), the client's end of its side ends the linger.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_client_that_shuts_its_side_and_takes_nothing_of_a_short_response_keeps_its_place() {
    let (send_buffer, segment) = KERNEL_SIZED;
    let (p, addr, _dir) = start(
        "half-close-short",
        &format!("write_timeout=2000&max_connections=1{send_buffer}"),
        segment,
    );
    let t0 = Instant::now();
    let mut s = connect_small_window(addr);
    s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    server_stats_when(&p, |s| s.connections_accepted >= 1);
    // Well inside the write timeout.
    std::thread::sleep(Duration::from_millis(300));
    let seen = kernels(&s);
    assert_refused_at_the_cap(addr);
    let st = server_stats_when(&p, |s| s.write_timeouts >= 1);
    assert_eq!(
        (
            st.connections_accepted,
            st.connections_refused_cap,
            st.write_timeouts
        ),
        (1, 1, 1),
        "{st:?}"
    );
    let (end, took, got) = wait_end_tcp(&mut s, t0, SLACK);
    assert_eq!(
        (end, got < segment),
        (End::Reset, true),
        "{got} bytes read, the end after {took:?}; inside the write timeout {seen}"
    );
    #[cfg(target_os = "linux")]
    assert_nothing_held(addr.port());
    p.finish().unwrap();
}

/// Where the server has no count of the bytes its kernel holds (other than
/// Linux, macOS and Windows), a linger ends one write timeout after it
/// began.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_slow_reader_of_a_closed_connection_gets_every_byte() {
    let write_timeout = Duration::from_millis(1000);
    // The server's kernel takes the response whole, so that the connection
    // lingers for as long as the client reads: 2.1 MB with the kernel's own
    // sizing of its buffer. A loopback client lets more in only a 64 KiB
    // segment at a time, so it reads fast enough to move one each write
    // timeout.
    #[cfg(not(any(target_os = "macos", windows)))]
    let (send_buffer, segment, rate) = ("0", 188 * 11_200, 512 * 1024);
    // Windows takes a write that waits whole, and only once enough of what it
    // holds has gone: at 512 KiB/s the slowest write was taken after 0.98 to
    // 1.01 s, so the write timeout decided the row. What it holds goes in
    // steps of the client's whole window, 654 854 bytes there: at this rate
    // one takes 156 ms, about a sixth of the write timeout.
    #[cfg(windows)]
    let (send_buffer, segment, rate) = ("0", 188 * 56_000, 4 * 1024 * 1024);
    // macOS's own sizing takes about 340 KB, so the buffer is asked for, and
    // its client's window opens by 261 KB at a time: at this rate about every
    // quarter of a second. A small buffer asked for keeps the kernel from
    // tuning it, which could make the steps longer.
    #[cfg(target_os = "macos")]
    let (send_buffer, segment, rate) = ("4M", 188 * 16_800, WELL_ABOVE_THE_RATE);
    let query = format!("write_timeout=1000&send_buffer={send_buffer}");
    let (p, addr, _dir) = start("slow-close", &query, segment);
    let mut s = if cfg!(target_os = "macos") {
        connect_small_window(addr)
    } else {
        connect(addr)
    };
    s.write_all(get_closing("/segment_00000.ts").as_bytes())
        .unwrap();
    let (status, len, have) = read_head(&mut s);
    assert_eq!((status, len), (200, segment));
    let watch = timeline::Watch::start(&s);
    // About four seconds for the whole body, three on macOS, two and a half
    // on Windows.
    let (mut last_read, mut longest) = (Instant::now(), Duration::ZERO);
    let (end, took, got) = read_at_rate_hitting(&mut s, rate, SLACK * 2, |_, got| {
        longest = longest.max(last_read.elapsed());
        last_read = Instant::now();
        watch.read(got);
    });
    let idle = last_read.elapsed();
    let seen = watch.stop();
    let st = p.server_stats().unwrap();
    // A reset prints the timeline's figures in its own message.
    if end == End::Eof {
        seen.assert_shape(write_timeout);
    }
    assert_eq!(
        (end, have + got),
        (End::Eof, segment),
        "the end after {took:?}, {idle:?} after the last read that gave bytes (the longest time \
         between two before it {longest:?}); {st:?}; {seen}"
    );
    assert!(
        took > 2 * write_timeout,
        "read in {took:?}: too fast to outlast the write timeout"
    );
    assert_eq!((st.write_timeouts, st.request_timeouts), (0, 0), "{st:?}");
    p.finish().unwrap();
}

#[test]
fn a_client_that_ends_its_side_after_taking_its_response_frees_its_place_at_once() {
    let (p, addr, _dir) = start("client-end", "max_connections=1", 376);
    // Each round connects only once the server has ended the last one.
    for round in 0..10 {
        let mut s = connect(addr);
        s.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
        assert_eq!(read_response(&mut s), 200, "round {round}");
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let (end, took, _) = wait_end_tcp(&mut s, Instant::now(), SLACK);
        assert_eq!(end, End::Eof, "round {round}, the end after {took:?}");
    }
    let st = p.server_stats().unwrap();
    assert_eq!(
        (st.connections_accepted, st.connections_refused_cap),
        (10, 0),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// A client that keeps its socket open holds back its acknowledgement of
/// the server's FIN for tens of milliseconds: that FIN holds no place.
/// Where a newcomer at the cap is not told from the kernel's count that the
/// last client has taken everything (other than Linux and macOS), it is
/// refused until the linger's next look at the count, up to 50 ms on, and
/// takes the place from then.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_client_that_takes_a_closed_response_frees_its_place_at_once() {
    let (p, addr, _dir) = start("client-takes", "max_connections=1", 376);
    let mut kept = Vec::new();
    for round in 0..10 {
        let Some((mut s, status, len, have)) = served_closing(addr, "/playlist.m3u8") else {
            let st = p.server_stats().unwrap();
            panic!("refused at the cap after {} served; {st:?}", kept.len());
        };
        assert_eq!(status, 200, "after {} served", kept.len());
        let (end, took, got) = wait_end_tcp(&mut s, Instant::now(), SLACK);
        assert_eq!(end, End::Eof, "round {round}, the end after {took:?}");
        assert_eq!(have + got, len, "after {} served", kept.len());
        kept.push(s);
    }
    let st = p.server_stats().unwrap();
    assert_eq!(
        (st.connections_accepted, st.connections_refused_cap),
        (10, 0),
        "{st:?}"
    );
    p.finish().unwrap();
}

/// A GET after which the server closes the connection, sent on a new
/// connection: the stream and the response head's status, `Content-Length`
/// and body bytes read with it, or `None` when the connection is refused
/// at the cap.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn served_closing(addr: SocketAddr, path: &str) -> Option<(TcpStream, u16, usize, usize)> {
    let mut s = connect(addr);
    let _ = s.write_all(get_closing(path).as_bytes());
    let mut buf = Vec::new();
    let mut b = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        match s.read(&mut b) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&b[..n]),
            Err(e) if end_of(&e) == End::Reset => return None,
            Err(e) => panic!("{e}"),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let status = head[9..12].parse().unwrap();
    let len = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse().unwrap())
        })
        .unwrap_or(0);
    Some((s, status, len, buf.len() - head_end))
}

/// A client that takes a response too large for one look and keeps its
/// socket open: the server sees within a fraction of a second that it has
/// taken every byte. Not run where a newcomer at the cap is not told so from
/// the kernel's count (other than Linux and macOS).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_client_that_takes_a_long_closed_response_frees_its_place_within_a_second() {
    let (p, addr, _dir) = start(
        "client-takes-long",
        "max_connections=1",
        KERNEL_SIZED_SEGMENT,
    );
    let bound = Duration::from_secs(1);
    let mut kept = Vec::new();
    let mut since = Instant::now();
    for round in 0..10 {
        let (mut s, status, len, have) = loop {
            if let Some(served) = served_closing(addr, "/segment_00000.ts") {
                break served;
            }
            assert!(
                since.elapsed() < bound,
                "round {round}: no place {:?} after the last client took its response",
                since.elapsed()
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!((status, len), (200, KERNEL_SIZED_SEGMENT), "round {round}");
        let (end, took, got) = wait_end_tcp(&mut s, Instant::now(), SLACK);
        assert_eq!(
            (end, have + got),
            (End::Eof, KERNEL_SIZED_SEGMENT),
            "round {round}, the end after {took:?}"
        );
        since = Instant::now();
        kept.push(s);
    }
    let st = p.server_stats().unwrap();
    assert_eq!(
        (
            st.connections_accepted,
            st.write_timeouts,
            st.request_timeouts
        ),
        (10, 0, 0),
        "{st:?}"
    );
    p.finish().unwrap();
}

#[test]
fn a_lingering_connection_is_reset_when_the_server_stops() {
    let (send_buffer, segment) = KERNEL_SIZED;
    // The write deadline is far off: only the stop ends this connection.
    let (p, addr, _dir) = start(
        "linger-stop",
        &format!("write_timeout=600000{send_buffer}"),
        segment,
    );
    let mut s = connect_small_window(addr);
    s.write_all(get_closing("/segment_00000.ts").as_bytes())
        .unwrap();
    wait_lingering(addr.port());
    let seen = kernels(&s);
    p.finish().unwrap();
    let (end, took, got) = wait_end_tcp(&mut s, Instant::now(), SLACK);
    assert_eq!(
        (end, got < segment),
        (End::Reset, true),
        "{got} bytes read in {took:?} after the stop; before it {seen}"
    );
}

#[test]
fn a_lingering_client_that_sends_more_than_it_may_is_reset() {
    // The write deadline is far off: only what the client sends ends this.
    let (p, addr, _dir) = start(
        "linger-flood",
        "write_timeout=600000&max_connections=1",
        KERNEL_SIZED_SEGMENT,
    );
    let mut s = connect_small_window(addr);
    s.write_all(get_closing("/segment_00000.ts").as_bytes())
        .unwrap();
    wait_lingering(addr.port());
    // Twice what a lingering connection reads and discards.
    let junk = vec![b'x'; 128 * 1024];
    let _ = s.write_all(&junk);
    // The client has taken nothing yet, so only the reset frees the place.
    wait_for_the_place(addr, "the junk freed no place");
    let (end, took, got) = wait_end_tcp(&mut s, Instant::now(), SLACK);
    assert_eq!(
        (end, got < KERNEL_SIZED_SEGMENT),
        (End::Reset, true),
        "{got} bytes read, the end after {took:?}"
    );
    let st = p.server_stats().unwrap();
    assert_eq!(st.write_timeouts, 0, "{st:?}");
    p.finish().unwrap();
}

#[test]
fn a_lingering_client_that_sends_exactly_what_it_may_gets_its_response_whole() {
    // The write deadline is far off: only the client ends this.
    let (p, addr, _dir) = start(
        "linger-discard-cap",
        "write_timeout=600000&max_connections=1",
        KERNEL_SIZED_SEGMENT,
    );
    let mut s = connect_small_window(addr);
    s.write_all(get_closing("/segment_00000.ts").as_bytes())
        .unwrap();
    wait_lingering(addr.port());
    // Exactly what a lingering connection reads and discards.
    s.write_all(&vec![b'x'; 64 * 1024]).unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    let (status, len, have) = read_head(&mut s);
    assert_eq!((status, len), (200, KERNEL_SIZED_SEGMENT));
    let (end, took, got) = wait_end_tcp(&mut s, Instant::now(), SLACK);
    assert_eq!(
        (end, have + got),
        (End::Eof, KERNEL_SIZED_SEGMENT),
        "the end after {took:?}"
    );
    let st = p.server_stats().unwrap();
    assert_eq!(st.write_timeouts, 0, "{st:?}");
    p.finish().unwrap();
}

/// Waits until a server whose cap is one serves a playlist again.
fn wait_for_the_place(addr: SocketAddr, what: &str) {
    let deadline = Instant::now() + SLACK;
    while playlist_status(addr) != Some(200) {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Where the server has no count of the bytes its kernel holds (other than
/// Linux, macOS and Windows), the client's end of its side ends the linger.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_lingering_client_that_resets_after_ending_its_side_frees_its_place_at_once() {
    let (send_buffer, segment) = KERNEL_SIZED;
    // The write deadline is far off: only the client's reset ends this.
    let (p, addr, _dir) = start(
        "linger-client-reset",
        &format!("write_timeout=600000&max_connections=1{send_buffer}"),
        segment,
    );
    let s = connect_small_window(addr);
    (&s).write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    wait_lingering(addr.port());
    // The place is held: only the reset can free it.
    assert_refused_at_the_cap(addr);
    // Closed with the response unread: the client's kernel resets.
    drop(s);
    wait_for_the_place(addr, "the client's reset freed no place");
    let st = p.server_stats().unwrap();
    assert_eq!(st.write_timeouts, 0, "{st:?}");
    p.finish().unwrap();
}

#[test]
fn a_client_that_resets_in_the_middle_of_a_response_frees_its_place_at_once() {
    // The write deadline is far off: only the client's reset ends this.
    let (p, addr, _dir) = start(
        "mid-response-reset",
        "write_timeout=600000&max_connections=1",
        STALLING_SEGMENT,
    );
    let mut s = connect(addr);
    s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    let mut b = vec![0u8; 1 << 20];
    let mut got = 0;
    while got < b.len() {
        let n = s.read(&mut b[got..]).unwrap();
        assert!(n > 0, "EOF after {got} bytes");
        got += n;
    }
    // Closed with most of the response unread: the client's kernel resets.
    drop(s);
    wait_for_the_place(addr, "the client's reset freed no place");
    let st = p.server_stats().unwrap();
    assert_eq!(st.write_timeouts, 0, "{st:?}");
    p.finish().unwrap();
}

/// The client's kernel's next expected sequence number, read in
/// `TCP_REPAIR` mode (needs `CAP_NET_ADMIN`).
#[cfg(target_os = "linux")]
fn next_expected_seq(s: &TcpStream) -> u32 {
    use std::os::fd::AsRawFd;
    const TCP_RECV_QUEUE: libc::c_int = 1;
    let fd = s.as_raw_fd();
    let set = |opt: libc::c_int, v: libc::c_int| {
        // SAFETY: `s` keeps the descriptor open; the option reads one int.
        let rc = unsafe {
            libc::setsockopt(fd, libc::SOL_TCP, opt, (&v as *const libc::c_int).cast(), 4)
        };
        assert_eq!(rc, 0, "option {opt}: {}", std::io::Error::last_os_error());
    };
    set(libc::TCP_REPAIR, 1);
    set(libc::TCP_REPAIR_QUEUE, TCP_RECV_QUEUE);
    let mut seq: u32 = 0;
    let mut len: libc::socklen_t = 4;
    // SAFETY: as above; the option writes four bytes through the pointer.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_TCP,
            libc::TCP_QUEUE_SEQ,
            (&mut seq as *mut u32).cast(),
            &mut len,
        )
    };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    set(libc::TCP_REPAIR, 0);
    seq
}

/// The internet checksum (RFC 1071) of `b`.
#[cfg(target_os = "linux")]
fn internet_checksum(b: &[u8]) -> u16 {
    let mut sum: u32 = b
        .chunks(2)
        .map(|c| u32::from(u16::from_be_bytes([c[0], c.get(1).copied().unwrap_or(0)])))
        .sum();
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// One ICMP host unreachable about the server's segment `seq` on the
/// loopback connection between the two ports, as a router on the path
/// may send it (needs `CAP_NET_RAW`).
#[cfg(target_os = "linux")]
fn send_host_unreachable(server_port: u16, client_port: u16, seq: u32) {
    // The quoted IPv4 header of the server's segment, then the first eight
    // bytes of its TCP header.
    let mut ip = vec![
        0x45, 0, 0, 40, 0, 0, 0x40, 0, 64, 6, 0, 0, 127, 0, 0, 1, 127, 0, 0, 1,
    ];
    let c = internet_checksum(&ip);
    ip[10..12].copy_from_slice(&c.to_be_bytes());
    let mut m = vec![3u8, 1, 0, 0, 0, 0, 0, 0];
    m.extend_from_slice(&ip);
    m.extend_from_slice(&server_port.to_be_bytes());
    m.extend_from_slice(&client_port.to_be_bytes());
    m.extend_from_slice(&seq.to_be_bytes());
    let c = internet_checksum(&m);
    m[2..4].copy_from_slice(&c.to_be_bytes());
    // SAFETY: a raw socket opened, used once with valid buffers and closed.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_ICMP);
        assert!(fd >= 0, "raw socket: {}", std::io::Error::last_os_error());
        let to = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: 0,
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes([127, 0, 0, 1]),
            },
            sin_zero: [0; 8],
        };
        let sent = libc::sendto(
            fd,
            m.as_ptr().cast(),
            m.len(),
            0,
            (&to as *const libc::sockaddr_in).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        );
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        assert_eq!(sent, m.len() as isize, "{err}");
    }
}

/// Runs `scenario` in this test's copy inside a new network namespace,
/// whose only interface is loopback: there the test may send ICMP errors
/// through a raw socket and read sequence numbers in `TCP_REPAIR` mode,
/// and the kernel's counters see only this server and its clients. The
/// namespace is unprivileged (a user namespace) where the host allows it,
/// and entered through `sudo -n` where `TST_NETNS_SUDO=1` says the host has
/// password-less sudo.
#[cfg(target_os = "linux")]
fn in_a_network_namespace(test: &str, scenario: impl FnOnce()) {
    use std::process::Command;
    use tst_test_helpers::capability::skip_unless_required;
    /// Set in the copy of the test that runs inside the namespace.
    const CHILD: &str = "TST_HLS_NETNS_CHILD";
    let ip = |args: &[&str]| Command::new("ip").args(args).output();
    if std::env::var_os(CHILD).is_some() {
        let up = ip(&["link", "set", "lo", "up"]).expect("run ip");
        assert!(
            up.status.success(),
            "{}",
            String::from_utf8_lossy(&up.stderr)
        );
        return scenario();
    }
    if let Err(e) = ip(&["-V"]) {
        return skip_unless_required("NETNS", format!("no ip tool: {e}"));
    }
    let exe = std::env::current_exe().unwrap();
    let args = [test, "--exact", "--nocapture", "--test-threads=1"];
    let sudo = std::env::var("TST_NETNS_SUDO").is_ok_and(|v| v == "1");
    let mut cmd = if sudo {
        let mut c = Command::new("sudo");
        c.args(["-n", "unshare", "--net", "--", "env"])
            .arg(format!("{CHILD}=1"));
        c
    } else {
        let mut c = Command::new("unshare");
        c.args(["--user", "--map-root-user", "--net", "--"])
            .env(CHILD, "1");
        c
    };
    let out = match cmd.arg(&exe).args(args).output() {
        Ok(out) => out,
        Err(e) => return skip_unless_required("NETNS", format!("cannot run unshare: {e}")),
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // The child ran the scenario only if the harness reports this test.
    if out.status.success() {
        assert!(text.contains("1 passed"), "the child ran no test: {text}");
        return;
    }
    if !text.contains("running 1 test") {
        return skip_unless_required("NETNS", format!("no network namespace: {text}"));
    }
    panic!("the scenario failed inside the namespace:\n{text}");
}

/// One ICMP host unreachable about the server's next segment to `s`.
#[cfg(target_os = "linux")]
fn hit(server: SocketAddr, s: &TcpStream) {
    let client_port = s.local_addr().unwrap().port();
    send_host_unreachable(server.port(), client_port, next_expected_seq(s));
}

/// Linux takes an ICMP unreachable about an established connection as a
/// soft error: the connection and the bytes it holds stay. A client still
/// reading while its linger is hit by them gets every byte.
#[cfg(target_os = "linux")]
#[test]
fn icmp_unreachables_during_a_linger_cost_its_reader_nothing() {
    in_a_network_namespace(
        "icmp_unreachables_during_a_linger_cost_its_reader_nothing",
        || {
            let (p, addr, _dir) = start(
                "linger-icmp-reader",
                "write_timeout=2000&max_connections=1",
                KERNEL_SIZED_SEGMENT,
            );
            let mut s = connect(addr);
            s.write_all(get_closing("/segment_00000.ts").as_bytes())
                .unwrap();
            wait_lingering(addr.port());
            let (status, len, have) = read_head(&mut s);
            assert_eq!((status, len), (200, KERNEL_SIZED_SEGMENT));
            // About four seconds for the whole body, one error a read.
            let mut sent = 0;
            let (end, took, got) = read_at_rate_hitting(&mut s, 64 * 1024, SLACK * 2, |s, _| {
                hit(addr, s);
                sent += 1;
            });
            assert_eq!(
                (end, have + got),
                (End::Eof, KERNEL_SIZED_SEGMENT),
                "{sent} ICMP errors, the end after {took:?}"
            );
            let st = p.server_stats().unwrap();
            assert_eq!(st.write_timeouts, 0, "{st:?}");
            assert_nothing_held(addr.port());
            p.finish().unwrap();
        },
    );
}

/// A client that takes nothing keeps its place through the ICMP errors,
/// so the bytes its kernel holds stay inside the cap until the write
/// timeout resets it.
#[cfg(target_os = "linux")]
#[test]
fn icmp_unreachables_during_a_linger_leave_a_non_reader_inside_the_cap() {
    in_a_network_namespace(
        "icmp_unreachables_during_a_linger_leave_a_non_reader_inside_the_cap",
        || {
            let write_timeout = Duration::from_millis(2000);
            let (p, addr, _dir) = start(
                "linger-icmp-idle",
                "write_timeout=2000&max_connections=1",
                KERNEL_SIZED_SEGMENT,
            );
            let t0 = Instant::now();
            let mut s = connect(addr);
            s.write_all(get_closing("/segment_00000.ts").as_bytes())
                .unwrap();
            wait_lingering(addr.port());
            // Its answers to the server's persist timer would clear a soft
            // error before the server's next look at it: send many.
            for _ in 0..100 {
                hit(addr, &s);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_refused_at_the_cap(addr);
            let st = server_stats_when(&p, |s| s.write_timeouts >= 1);
            let (end, took, got) = wait_end_tcp(&mut s, t0, SLACK);
            assert_eq!(
                (end, got < KERNEL_SIZED_SEGMENT),
                (End::Reset, true),
                "{got} bytes read, the end after {took:?}"
            );
            assert!(took >= write_timeout, "reset after {took:?}");
            assert_eq!(st.write_timeouts, 1, "{st:?}");
            assert_nothing_held(addr.port());
            p.finish().unwrap();
        },
    );
}

#[test]
fn a_lingering_client_that_never_ends_its_side_is_reset_and_its_place_freed() {
    let write_timeout = Duration::from_millis(1000);
    let (send_buffer, segment) = KERNEL_SIZED;
    let (p, addr, _dir) = start(
        "linger-reset",
        &format!("write_timeout=1000&max_connections=1{send_buffer}"),
        segment,
    );
    let t0 = Instant::now();
    let mut s = connect_small_window(addr);
    s.write_all(get_closing("/segment_00000.ts").as_bytes())
        .unwrap();
    // Reads nothing until the server has given up on the client.
    wait_lingering(addr.port());
    let seen = kernels(&s);
    let st = server_stats_when(&p, |s| s.write_timeouts >= 1);
    let (end, took, got) = wait_end_tcp(&mut s, t0, SLACK);
    assert_eq!(
        (end, got < segment),
        (End::Reset, true),
        "{got} bytes read, the end after {took:?}; inside the write timeout {seen}"
    );
    assert!(took >= write_timeout, "reset after {took:?}");
    assert_eq!((st.write_timeouts, st.request_timeouts), (1, 0), "{st:?}");
    let deadline = Instant::now() + SLACK;
    while playlist_status(addr) != Some(200) {
        assert!(Instant::now() < deadline, "the reset freed no place");
        std::thread::sleep(Duration::from_millis(20));
    }
    #[cfg(target_os = "linux")]
    assert_nothing_held(addr.port());
    p.finish().unwrap();
}

#[test]
fn a_steady_reader_outlasts_the_write_timeout() {
    let write_timeout = Duration::from_millis(1000);
    let (p, addr, _dir) = start("steady", "write_timeout=1000", STALLING_SEGMENT);
    let mut s = connect(addr);
    s.write_all(get_closing("/segment_00000.ts").as_bytes())
        .unwrap();
    let (status, len, have) = read_head(&mut s);
    assert_eq!((status, len), (200, STALLING_SEGMENT));
    // About four seconds for the whole body, in reads a tenth of a second
    // apart: the writer stalls many times, never for the write timeout.
    let (end, took, got) = read_at_rate(&mut s, 8 * 1024 * 1024, SLACK * 2);
    assert_eq!(
        (end, have + got),
        (End::Eof, STALLING_SEGMENT),
        "the end after {took:?}"
    );
    assert!(
        took > 2 * write_timeout,
        "read in {took:?}: too fast to outlast the write timeout"
    );
    let st = p.server_stats().unwrap();
    assert_eq!(st.write_timeouts, 0, "{st:?}");
    p.finish().unwrap();
}

/// A connection whose receive buffer is a few KiB: a client reading it
/// slowly lets bytes through often, a few at a time, and one reading
/// nothing takes no more of a response than that. It is asked before the
/// connection opens, and on Linux a buffer asked for is not sized by the
/// kernel's own tuning. macOS still enlarges it to whole segments, at least
/// the loopback route's 48 KiB, and grows it by sixteen segments whenever
/// less than that is free, while it is no larger than the size asked plus
/// sixteen segments (`tcp_mss` in its `tcp_input.c`, `tcp_sbrcv_grow_rwin`
/// in `tcp_subr.c`): on loopback, with 16 KiB segments, to about 327 KB at
/// first. Each read then trims it to what it holds (`tcp_sbrcv_trim` in
/// `tcp_input.c`), and a window too small to announce is announced as none
/// (`tcp_output.c`), so its window next opens only once the client has read
/// down to that size, by sixteen segments, about 261 KB, at once: a reader
/// of 128 KiB a second lets the server's kernel take nothing for about 2 s
/// at a time. On Windows such a client's kernel held 8 KiB of an 8.4 MB
/// response while it read nothing (seen on a CI runner).
fn connect_small_window(addr: SocketAddr) -> TcpStream {
    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    sock.set_recv_buffer_size(4096).unwrap();
    sock.connect(&addr.into()).unwrap();
    let s = TcpStream::from(sock);
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s
}

/// Reads `s`, whose request was written at `asked` and whose body has
/// `left` bytes still to come, at 8 KiB a second, below the default
/// `min_send_rate`, until the server counts it in `write_timeouts`, then at
/// once until the connection ends: the count came while it read, no sooner
/// than one `write_timeout` after the request, and the reset cut the body.
/// A reader that stopped would meet the write timeout instead. macOS hands
/// out what its kernel holds before it reports a reset (`soreceive` in its
/// `uipc_socket.c`), and the window there holds more than such a reader
/// takes in the wait ([`connect_small_window`]).
fn assert_slow_reader_reset(
    p: &HlsPublisher,
    s: &mut TcpStream,
    asked: Instant,
    write_timeout: Duration,
    left: usize,
) {
    let mut counted = None;
    let (end, took, got) = read_at_rate_while(s, 8 * 1024, SLACK * 2, |_, _| {
        if p.server_stats().unwrap().write_timeouts >= 1 {
            counted = Some(asked.elapsed());
        }
        counted.is_none()
    });
    // Unless the reset was read, the count was seen as the reading stopped.
    let st = match end {
        End::Open => p.server_stats().unwrap(),
        _ => server_stats_when(p, |s| s.write_timeouts >= 1),
    };
    assert_eq!(
        st.write_timeouts, 1,
        "{got} bytes read in {took:?}, the connection {end:?}; {st:?}"
    );
    let seen = counted.unwrap_or_else(|| asked.elapsed());
    assert!(seen >= write_timeout, "counted within {seen:?}");
    // A reset already read is not read again.
    let (end, got) = match end {
        End::Open => {
            let (end, _, rest) = wait_end_tcp(s, Instant::now(), SLACK);
            (end, got + rest)
        }
        end => (end, got),
    };
    assert_eq!(
        (end, got < left),
        (End::Reset, true),
        "{got} of {left} bytes read"
    );
}

/// A rate well above the default `min_send_rate` at which a reader through
/// a small window ([`connect_small_window`]) lets the server's kernel take
/// bytes several times within a one-second `write_timeout`: 128 KiB a
/// second, and 1 MiB on macOS, whose window opens about 261 KB at a time.
#[cfg(not(target_os = "macos"))]
const WELL_ABOVE_THE_RATE: usize = 128 * 1024;
#[cfg(target_os = "macos")]
const WELL_ABOVE_THE_RATE: usize = 1024 * 1024;

/// With small buffers on both sides a reader moves bytes every fraction of
/// a second, so the write timeout alone keeps any of them. Below 32 KiB a
/// second, the default `min_send_rate`, one is reset once a write timeout
/// has passed; well above it one reads on. On macOS the window of the
/// reader below the rate opens only every half minute or so, so there the
/// write timeout resets it.
#[test]
fn a_reader_below_the_minimum_send_rate_is_reset_and_one_above_it_reads_on() {
    let write_timeout = Duration::from_millis(1000);
    let (p, addr, _dir) = start(
        "send-rate",
        "write_timeout=1000&send_buffer=4K",
        STALLING_SEGMENT,
    );
    let mut slow = connect_small_window(addr);
    let asked = Instant::now();
    slow.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    let (status, len, have) = read_head(&mut slow);
    assert_eq!(status, 200);
    assert_slow_reader_reset(&p, &mut slow, asked, write_timeout, len - have);

    let mut fast = connect_small_window(addr);
    fast.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    let (status, _, _) = read_head(&mut fast);
    assert_eq!(status, 200);
    let began = Instant::now();
    let mut counted = None;
    let (end, took, got) =
        read_at_rate_hitting(&mut fast, WELL_ABOVE_THE_RATE, 3 * write_timeout, |_, _| {
            if counted.is_none() && p.server_stats().unwrap().write_timeouts >= 2 {
                counted = Some(began.elapsed());
            }
        });
    let st = p.server_stats().unwrap();
    assert_eq!(end, End::Open, "{got} bytes read in {took:?}; {st:?}");
    assert_eq!(
        st.write_timeouts, 1,
        "{got} bytes read in {took:?}, a second count seen {counted:?} into it; {st:?}"
    );
    p.finish().unwrap();
}

/// The rate rule holds while a connection the server has ended lingers:
/// the kernel takes the whole response at once, and its count falls only
/// as fast as a client with a small window reads. On macOS the window of
/// the reader below the rate opens too rarely for the rule to judge it:
/// there the write timeout resets it, and the rule itself is not tried.
#[test]
fn a_lingering_reader_below_the_minimum_send_rate_is_reset_and_one_above_it_is_let_go() {
    let (p, addr, _dir) = start(
        "send-rate-linger",
        "write_timeout=1000&max_connections=2",
        KERNEL_SIZED_SEGMENT,
    );
    let mut slow = connect_small_window(addr);
    let asked = Instant::now();
    slow.write_all(get_closing("/segment_00000.ts").as_bytes())
        .unwrap();
    let (status, len, have) = read_head(&mut slow);
    assert_eq!(status, 200);
    let write_timeout = Duration::from_millis(1000);
    assert_slow_reader_reset(&p, &mut slow, asked, write_timeout, len - have);

    let mut fast = connect_small_window(addr);
    fast.write_all(get_closing("/segment_00000.ts").as_bytes())
        .unwrap();
    let (status, len, have) = read_head(&mut fast);
    assert_eq!((status, len), (200, KERNEL_SIZED_SEGMENT));
    let (end, took, got) = read_at_rate(&mut fast, 128 * 1024, SLACK * 2);
    assert_eq!(
        (end, have + got),
        (End::Eof, KERNEL_SIZED_SEGMENT),
        "the end after {took:?}"
    );
    let st = p.server_stats().unwrap();
    assert_eq!(st.write_timeouts, 1, "{st:?}");
    p.finish().unwrap();
}

/// Reads the rest of a response whose head `read_head` has read.
fn read_body(s: &mut TcpStream, len: usize, have: usize) {
    let mut body = vec![0u8; len - have];
    s.read_exact(&mut body).unwrap();
}

/// The rate rule judges a client only while a response is sent: the time
/// between its requests counts for nothing, nor does a reply hyper makes
/// on its own (the 431 to a head over the limit). At 4 MiB a second, a
/// window held open over the time between two 2.1 MB segments would see
/// far less than that.
#[test]
fn a_keep_alive_client_is_not_judged_on_the_time_between_its_requests() {
    let segment = 188 * 11_200;
    let (p, addr, _dir) = start(
        "send-rate-idle",
        "write_timeout=1000&min_send_rate=4M",
        segment,
    );
    let mut s = connect(addr);
    for _ in 0..2 {
        s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
        let (status, len, have) = read_head(&mut s);
        assert_eq!((status, len), (200, segment));
        read_body(&mut s, len, have);
        std::thread::sleep(Duration::from_millis(1500));
        s.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
        let (status, len, have) = read_head(&mut s);
        assert_eq!(status, 200);
        read_body(&mut s, len, have);
        std::thread::sleep(Duration::from_millis(1500));
    }
    let big = format!(
        "GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nX-Pad: {}\r\n\r\n",
        "a".repeat(17 * 1024)
    );
    s.write_all(big.as_bytes()).unwrap();
    assert_eq!(read_response(&mut s), 431);
    let (end, _, _) = wait_end_tcp(&mut s, Instant::now(), SLACK);
    assert_eq!(end, End::Eof);
    let st = server_stats_when(&p, |s| s.heads_too_large >= 1);
    assert_eq!(st.write_timeouts, 0, "{st:?}");
    p.finish().unwrap();
}

#[test]
fn a_client_that_reads_gets_a_segment_of_many_chunks_whole() {
    let (p, addr, dir) = start("whole", "write_timeout=1000", STALLING_SEGMENT);
    let file = std::fs::read(dir.0.join("segment_00000.ts")).unwrap();
    let mut s = connect(addr);
    s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    let mut buf = Vec::new();
    let mut b = vec![0u8; 64 * 1024];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = s.read(&mut b).unwrap();
        assert!(n > 0, "EOF before a response head");
        buf.extend_from_slice(&b[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
    assert!(
        head.contains(&format!("content-length: {}\r\n", file.len())),
        "{head}"
    );
    let mut body = buf.split_off(head_end);
    while body.len() < file.len() {
        let n = s.read(&mut b).unwrap();
        assert!(n > 0, "EOF after {} of {} bytes", body.len(), file.len());
        body.extend_from_slice(&b[..n]);
    }
    assert!(body == file, "the body differs from the segment file");
    p.finish().unwrap();
}

#[test]
fn a_stalled_client_is_reset_when_the_server_stops() {
    // The write deadline is far off: only the stop ends this connection.
    let (p, addr, _dir) = start("stall-stop", "write_timeout=600000", STALLING_SEGMENT);
    let mut s = connect(addr);
    s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
    let (status, _, _) = read_head(&mut s);
    assert_eq!(status, 200);
    p.finish().unwrap();
    let (end, took, got) = wait_end_tcp(&mut s, Instant::now(), SLACK);
    assert_eq!(
        (end, got < STALLING_SEGMENT),
        (End::Reset, true),
        "{got} bytes read in {took:?} after the stop"
    );
}

#[test]
fn a_timeout_of_duration_max_means_never() {
    let dir = tmpdir("never");
    let limits = HttpLimits::default()
        .with_request_timeout(Duration::MAX)
        .with_write_timeout(Duration::MAX);
    let mut p = HlsPublisherBuilder::from_url("hls://127.0.0.1:0?mode=event")
        .unwrap()
        .output_dir(&dir.0)
        .http_limits(limits)
        .build()
        .unwrap();
    p.push_ts(&[0x47; 376]).unwrap();
    p.cut_segment().unwrap();
    let mut s = connect(p.local_addr().unwrap());
    for path in ["/playlist.m3u8", "/segment_00000.ts"] {
        s.write_all(get(path).as_bytes()).unwrap();
        assert_eq!(read_response(&mut s), 200, "{path}");
    }
    p.finish().unwrap();
}

#[test]
fn every_401_is_counted() {
    let (p, addr, _dir) = start("auth", "auth_user=alice&auth_pass=s3cret", 376);
    let mut s = connect(addr);
    for _ in 0..2 {
        s.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
        assert_eq!(read_response(&mut s), 401);
    }
    let st = server_stats_when(&p, |s| s.auth_rejected >= 2);
    assert_eq!(
        (st.connections_accepted, st.auth_rejected),
        (1, 2),
        "{st:?}"
    );
    p.finish().unwrap();
}

#[test]
fn a_publisher_without_a_server_has_no_server_stats() {
    let dir = tmpdir("no-server");
    let p = HlsPublisherBuilder::from_url("hls://127.0.0.1:0?mode=event")
        .unwrap()
        .output_dir(&dir.0)
        .no_server()
        .build()
        .unwrap();
    assert!(p.server_stats().is_none());
    p.finish().unwrap();
}

#[test]
fn the_serving_handle_keeps_the_counters_from_before_the_finish() {
    let (p, addr, _dir) = start("handle", "auth_user=alice&auth_pass=s3cret", 376);
    let mut s = connect(addr);
    s.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
    assert_eq!(read_response(&mut s), 401);
    let h = p.finish_serving().unwrap();
    s.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
    assert_eq!(read_response(&mut s), 401);
    let st = stats_when(|| h.server_stats(), |s| s.auth_rejected >= 2);
    assert_eq!(
        (st.connections_accepted, st.auth_rejected),
        (1, 2),
        "{st:?}"
    );
    h.shutdown();
}

#[cfg(feature = "tls")]
mod tls {
    use super::*;
    use std::sync::Arc;

    /// A self-signed certificate for `localhost` and `127.0.0.1`, written as
    /// PEM files; the DER form is the client's trust anchor.
    pub(super) struct Cert {
        pub(super) cert: std::path::PathBuf,
        pub(super) key: std::path::PathBuf,
        pub(super) der: rustls::pki_types::CertificateDer<'static>,
    }

    pub(super) fn cert(dir: &Dir) -> Cert {
        let made = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .unwrap();
        let (cert, key) = (dir.0.join("cert.pem"), dir.0.join("key.pem"));
        std::fs::write(&cert, made.cert.pem()).unwrap();
        std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
        Cert {
            cert,
            key,
            der: made.cert.der().clone(),
        }
    }

    pub(super) fn start_tls(
        label: &str,
        query: &str,
        segment_bytes: usize,
    ) -> (HlsPublisher, SocketAddr, Cert, Dir, Dir) {
        start_tls_on("127.0.0.1", label, query, segment_bytes)
    }

    /// Like [`start_tls`], for clients from 127.0.0.1 and from [`SECOND`].
    fn start_tls_both(
        label: &str,
        query: &str,
        segment_bytes: usize,
    ) -> (HlsPublisher, SocketAddr, Cert, Dir, Dir) {
        start_tls_on(BOTH, label, query, segment_bytes)
    }

    /// An `hlss://` server bound to `host`; the address given is its
    /// address on 127.0.0.1.
    fn start_tls_on(
        host: &str,
        label: &str,
        query: &str,
        segment_bytes: usize,
    ) -> (HlsPublisher, SocketAddr, Cert, Dir, Dir) {
        let cert_dir = tmpdir(&format!("{label}-cert"));
        std::fs::create_dir_all(&cert_dir.0).unwrap();
        let c = cert(&cert_dir);
        let url = format!(
            "hlss://{host}:0?mode=event&cert={}&key={}&{query}",
            c.cert.display(),
            c.key.display()
        );
        let (p, addr, dir) = publish(label, &url, segment_bytes);
        (p, on_127_0_0_1(addr), c, dir, cert_dir)
    }

    /// The status of the response head read from `s`.
    fn status_of(s: &mut impl Read) -> std::io::Result<u16> {
        let mut head = Vec::new();
        let mut b = [0u8; 4096];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match s.read(&mut b)? {
                0 => return Err(ErrorKind::UnexpectedEof.into()),
                n => head.extend_from_slice(&b[..n]),
            }
        }
        Ok(String::from_utf8_lossy(&head[9..12]).parse().unwrap_or(0))
    }

    /// A TLS stream to `addr` that trusts `c`, its handshake done.
    pub(super) fn client(
        addr: SocketAddr,
        c: &Cert,
    ) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
        client_on(connect(addr), c)
    }

    /// A TLS stream over `sock` that trusts `c`, its handshake done.
    fn client_on(
        sock: TcpStream,
        c: &Cert,
    ) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
        try_client_on(sock, c).expect("handshake")
    }

    /// [`client_on`], or what ended the handshake.
    fn try_client_on(
        sock: TcpStream,
        c: &Cert,
    ) -> std::io::Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(c.der.clone()).unwrap();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
        let mut s = rustls::StreamOwned::new(conn, sock);
        while s.conn.is_handshaking() {
            s.conn.complete_io(&mut s.sock)?;
        }
        Ok(s)
    }

    #[test]
    fn a_tls_client_that_stops_inside_its_client_hello_is_closed() {
        let (p, addr, _c, _dir, _cert_dir) = start_tls("half-hello", "request_timeout=500", 376);
        let t0 = Instant::now();
        let mut s = connect(addr);
        // A handshake record header announcing 512 bytes, then 4 of them.
        s.write_all(&[0x16, 0x03, 0x01, 0x02, 0x00, 0x01, 0x00, 0x01, 0xfc])
            .unwrap();
        let deadline = Duration::from_millis(500);
        let (end, took, _) = wait_end_tcp(&mut s, t0, deadline + SLACK);
        assert_eq!(end, End::Eof, "a half handshake, after {took:?}");
        assert!(
            took >= deadline,
            "closed after {took:?}, before the deadline"
        );
        let st = server_stats_when(&p, |s| s.request_timeouts >= 1);
        assert_eq!(
            (st.request_timeouts, st.tls_handshake_failures),
            (1, 0),
            "{st:?}"
        );
        p.finish().unwrap();
    }

    #[test]
    fn a_failed_tls_handshake_is_counted_apart_from_a_timeout() {
        let (p, addr, _c, _dir, _cert_dir) = start_tls("tls-fail", "", 376);
        let mut s = connect(addr);
        // Plain HTTP to a TLS server is not a ClientHello.
        s.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
        let st = server_stats_when(&p, |s| s.tls_handshake_failures >= 1);
        assert_eq!(
            (st.tls_handshake_failures, st.request_timeouts),
            (1, 0),
            "{st:?}"
        );
        p.finish().unwrap();
    }

    #[test]
    fn a_tls_client_is_served_within_the_limits() {
        let (p, addr, c, _dir, _cert_dir) = start_tls("tls-served", "request_timeout=5000", 376);
        let mut s = client(addr, &c);
        s.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
        assert_eq!(read_response(&mut s), 200);
        p.finish().unwrap();
    }

    #[test]
    fn a_tls_client_that_reads_nothing_is_reset_at_the_write_timeout() {
        let (p, addr, c, _dir, _cert_dir) =
            start_tls("tls-stall", "write_timeout=1000", STALLING_SEGMENT);
        let mut s = client(addr, &c);
        s.write_all(get("/segment_00000.ts").as_bytes()).unwrap();
        s.flush().unwrap();
        let st = server_stats_when(&p, |s| s.write_timeouts >= 1);
        let (end, took, got) = wait_end(
            &mut s,
            |s, d| read_timeout(&s.sock, d),
            Instant::now(),
            SLACK,
        );
        assert_eq!(
            (end, got < STALLING_SEGMENT),
            (End::Reset, true),
            "{got} bytes read in {took:?}"
        );
        assert_eq!((st.write_timeouts, st.request_timeouts), (1, 0), "{st:?}");
        p.finish().unwrap();
    }

    /// A TLS newcomer at the cap takes the place of a connection of
    /// another source whose client has taken nothing for three seconds;
    /// that one is reset.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_tls_newcomer_takes_the_place_of_a_client_that_takes_nothing() {
        let (p, addr, c, _dir, _cert_dir) =
            start_tls_both("tls-take", "max_connections=1", STALLING_SEGMENT);
        let mut stalled = client(addr, &c);
        stalled
            .write_all(get("/segment_00000.ts").as_bytes())
            .unwrap();
        stalled.flush().unwrap();
        let _ = server_stats_when(&p, |s| s.connections_accepted >= 1);
        std::thread::sleep(Duration::from_millis(3600));
        let mut newcomer = client_on(connect_from(addr, SECOND), &c);
        newcomer
            .write_all(get("/playlist.m3u8").as_bytes())
            .unwrap();
        assert_eq!(read_response(&mut newcomer), 200);
        let (end, took, got) = wait_end(
            &mut stalled,
            |s, d| read_timeout(&s.sock, d),
            Instant::now(),
            SLACK,
        );
        assert_eq!(
            (end, got < STALLING_SEGMENT),
            (End::Reset, true),
            "{got} bytes read in {took:?}"
        );
        let st = p.server_stats().unwrap();
        assert_eq!(
            (
                st.connections_accepted,
                st.connections_evicted,
                st.connections_refused_cap,
                st.write_timeouts
            ),
            (2, 1, 0, 0),
            "{st:?}"
        );
        p.finish().unwrap();
    }

    /// Silent clients from one address that connect again at once do not
    /// keep out TLS clients from another, whose handshake leaves their
    /// connection waiting longer than any plain request.
    #[test]
    fn silent_clients_from_one_address_do_not_keep_out_tls_clients_from_another() {
        #[cfg(unix)]
        allow_open_files(2048);
        for (cap, silent) in [(8, 8), (64, 256)] {
            let (p, addr, c, _dir, _cert_dir) =
                start_tls_both("tls-source", &format!("max_connections={cap}"), 376);
            let loops = SilentClients::start(addr, silent);
            let st = server_stats_when(&p, |s| s.connections_accepted >= cap);
            assert!(st.connections_accepted >= cap, "{st:?}");
            // Each client not served: which, what ended it, after how long,
            // and the server's counts then.
            let mut failed = Vec::new();
            for i in 0..10 {
                // Apart enough that this client's own ended connections are
                // gone before its next.
                std::thread::sleep(Duration::from_millis(100));
                let t0 = Instant::now();
                let handshake = try_client_on(connect_from(addr, SECOND), &c)
                    .map_err(|e| std::io::Error::new(e.kind(), format!("in the handshake: {e}")));
                match handshake.and_then(|mut s| {
                    s.write_all(get("/playlist.m3u8").as_bytes())?;
                    status_of(&mut s)
                }) {
                    Ok(200) => {}
                    other => failed.push((i, other, t0.elapsed(), p.server_stats().unwrap())),
                }
            }
            loops.stop();
            let st = p.server_stats().unwrap();
            assert!(
                failed.is_empty(),
                "cap {cap}, {silent} silent clients: {failed:?}; {st:?}"
            );
            p.finish().unwrap();
        }
    }
}
