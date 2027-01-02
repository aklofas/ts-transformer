//! What the library's own servers do when a client resets its connection
//! while the connection waits in the listen queue.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener as StdListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tst_tcp::TcpListener;
use tst_webrtc::{MountConfig, WhepServer};

const ROUNDS: usize = 50;
/// For a reset, or a connection, to reach the listener's side.
const SETTLE: Duration = Duration::from_millis(20);
const ANSWER: Duration = Duration::from_secs(3);
/// No row runs longer than this.
const ROW: Duration = Duration::from_secs(40);

static PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn panics() -> Vec<String> {
    std::mem::take(&mut PANICS.lock().unwrap())
}

#[derive(Clone, Copy)]
struct Place {
    bind: &'static str,
    dial: &'static str,
}

const PLACES: [Place; 4] = [
    Place { bind: "[::1]", dial: "::1" },
    Place { bind: "[::]", dial: "::1" },
    Place { bind: "[::]", dial: "127.0.0.1" },
    Place { bind: "127.0.0.1", dial: "127.0.0.1" },
];

impl Place {
    fn name(self) -> String {
        format!("{} dialled by {}", self.bind, self.dial)
    }
    fn to(self, port: u16) -> SocketAddr {
        SocketAddr::new(self.dial.parse::<IpAddr>().unwrap(), port)
    }
}

fn connect(to: SocketAddr) -> io::Result<TcpStream> {
    TcpStream::connect_timeout(&to, Duration::from_secs(3))
}

fn reset(c: TcpStream) {
    socket2::SockRef::from(&c).set_linger(Some(Duration::ZERO)).expect("SO_LINGER");
    drop(c);
}

fn words(e: &io::Error) -> String {
    format!("{:?}, os error {:?}, \"{e}\"", e.kind(), e.raw_os_error())
}

#[derive(Default)]
struct Tally(BTreeMap<String, usize>);

impl Tally {
    fn add(&mut self, line: String) {
        *self.0.entry(line).or_default() += 1;
    }
    fn print(self, row: &str) {
        println!("ROW {row}");
        for (line, n) in self.0 {
            println!("  {n:4} x {line}");
        }
    }
}

/// One answer of an accept call, in words; the peer it named, if any.
type Answer = (String, Option<SocketAddr>);

/// Runs `accept` on its own thread, again after every answer, as a caller
/// that keeps serving does. `gated`: each call waits for a word first, so
/// it begins with the connection already in the queue.
struct Loop {
    answers: mpsc::Receiver<Answer>,
    go: Option<mpsc::Sender<()>>,
}

impl Loop {
    fn start(gated: bool, mut accept: impl FnMut() -> Option<Answer> + Send + 'static) -> Loop {
        let (tell, answers) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            loop {
                if gated && wait.recv().is_err() {
                    return;
                }
                let answer = match catch_unwind(AssertUnwindSafe(&mut accept)) {
                    Ok(Some(a)) => a,
                    Ok(None) => return,
                    Err(_) => (format!("PANIC {}", panics().join(" | ")), None),
                };
                if tell.send(answer).is_err() {
                    return;
                }
            }
        });
        Loop { answers, go: gated.then_some(go) }
    }

    fn next(&self) -> Answer {
        if let Some(go) = &self.go {
            go.send(()).expect("the accepting thread runs");
        }
        self.answers
            .recv_timeout(ANSWER)
            .unwrap_or_else(|_| ("no answer".into(), None))
    }
}

fn reset_rounds(row: &str, to: SocketAddr, served: &Loop) {
    let mut reset_ones = Tally::default();
    let mut ordinary = Tally::default();
    let begun = Instant::now();
    for _ in 0..ROUNDS {
        if begun.elapsed() > ROW {
            ordinary.add("row cut short at its time limit".into());
            break;
        }
        let good = match connect(to) {
            Ok(c) => c,
            Err(e) => {
                ordinary.add(format!("could not connect: {}", words(&e)));
                break;
            }
        };
        let at = good.local_addr().unwrap();
        let (line, peer) = served.next();
        let right = peer.is_some_and(|p| p.port() == at.port());
        ordinary.add(format!("{line}, its own address: {right}"));
        drop(good);

        let bad = connect(to).expect("the client connects");
        let at = bad.local_addr().unwrap();
        reset(bad);
        std::thread::sleep(SETTLE);
        let (line, peer) = served.next();
        reset_ones.add(match peer {
            Some(p) => format!("{line}, its own address: {}", p.port() == at.port()),
            None => line,
        });
    }
    reset_ones.print(&format!("{row} | the reset connection"));
    ordinary.print(&format!("{row} | the ordinary connection of each round"));
}

fn tcp_rows() {
    for place in PLACES {
        for gated in [true, false] {
            let l = TcpListener::bind(format!("{}:0", place.bind).parse().unwrap()).expect("bind");
            let to = place.to(l.local_addr().unwrap().port());
            let row = format!(
                "tcp listener, {}, {}",
                place.name(),
                if gated { "accept_blocking called with it queued" } else { "accept_blocking waiting" }
            );
            if let Err(e) = connect(to).map(drop) {
                println!("ROW {row}\n  skipped: {}", words(&e));
                continue;
            }
            let _ = l.accept_blocking();
            let cancel = l.cancel_handle();
            let served = Loop::start(gated, move || match l.accept_blocking() {
                Ok(t) => Some(("Ok".into(), Some(t.peer()))),
                Err(tst_tcp::error::TcpError::Closed) => None,
                Err(tst_tcp::error::TcpError::Io(e)) => Some((format!("Err(Io {})", words(&e)), None)),
                Err(e) => Some((format!("Err({e:?})"), None)),
            });
            reset_rounds(&row, to, &served);
            cancel.cancel();
        }
    }
}

/// An ordinary request, and what came of it.
fn preflight(to: SocketAddr) -> String {
    let asked = || -> io::Result<String> {
        let mut c = connect(to)?;
        c.set_read_timeout(Some(ANSWER))?;
        c.write_all(b"OPTIONS /cam HTTP/1.1\r\nHost: x\r\n\r\n")?;
        let mut text = Vec::new();
        c.read_to_end(&mut text)?;
        let text = String::from_utf8_lossy(&text);
        Ok(text.lines().next().unwrap_or("closed without an answer").to_string())
    };
    asked().unwrap_or_else(|e| match e.kind() {
        ErrorKind::ConnectionRefused => "connection REFUSED".into(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut => "no answer within 3 s".into(),
        _ => format!("failed: {}", words(&e)),
    })
}

fn whep(place: Place) -> (WhepServer, SocketAddr) {
    let server = WhepServer::bind(&format!("whep://{}:0?media_port=0", place.bind)).expect("bind");
    let to = place.to(server.local_addr().port());
    (server, to)
}

/// What the server itself still says, and how it stops.
fn aftermath(server: &WhepServer) -> String {
    let mount = server.add_mount("/later", MountConfig::default()).is_ok();
    let begun = Instant::now();
    server.stop();
    let quick = begun.elapsed() < Duration::from_secs(1);
    format!(
        "add_mount ok: {mount}; stop under 1 s: {quick}, threads joined: {}",
        server.threads_joined_for_test()
    )
}

/// The server reads one client's request while another connects and resets:
/// the accept that follows finds the reset one in the queue.
fn whep_queued(place: Place) {
    let row = format!("WHEP server, {}, reset while another request is read", place.name());
    let mut seen = Tally::default();
    let begun = Instant::now();
    for _ in 0..ROUNDS {
        if begun.elapsed() > ROW {
            seen.add("row cut short at its time limit".into());
            break;
        }
        let (server, to) = whep(place);
        let first = preflight(to);
        if !first.contains("204") {
            seen.add(format!("the first request: {first}"));
            break;
        }
        let mut slow = connect(to).expect("connects");
        slow.set_read_timeout(Some(ANSWER)).expect("SO_RCVTIMEO");
        std::thread::sleep(SETTLE);
        reset(connect(to).expect("connects"));
        std::thread::sleep(SETTLE);
        slow.write_all(b"OPTIONS /cam HTTP/1.1\r\nHost: x\r\n\r\n").expect("write");
        let _ = slow.read_to_end(&mut Vec::new());
        std::thread::sleep(SETTLE);
        let next = preflight(to);
        let after = aftermath(&server);
        let p = panics();
        let p = if p.is_empty() { "no panic".into() } else { format!("PANIC {}", p.join(" | ")) };
        seen.add(format!("{p}; the next request: {next}; {after}"));
    }
    seen.print(&row);
}

/// The accept waits; one client connects and resets again and again.
fn whep_waiting(place: Place) {
    const MOST: usize = 500;
    let row = format!("WHEP server, {}, {MOST} resets against a waiting accept", place.name());
    let mut seen = Tally::default();
    for _ in 0..5 {
        let (server, to) = whep(place);
        if !preflight(to).contains("204") {
            seen.add("the first request failed".into());
            break;
        }
        let begun = Instant::now();
        let mut n = 0;
        let end = loop {
            match connect(to) {
                Ok(c) => {
                    // The server may have closed it already.
                    let _ = socket2::SockRef::from(&c).set_linger(Some(Duration::ZERO));
                }
                Err(e) => break format!("connect {n} failed: {:?}", e.kind()),
            }
            n += 1;
            if !PANICS.lock().unwrap().is_empty() {
                break format!("a panic after {n} connections");
            }
            if n == MOST || begun.elapsed() > Duration::from_secs(8) {
                break format!("{n} connections, no panic");
            }
        };
        std::thread::sleep(Duration::from_millis(100));
        let next = preflight(to);
        let after = aftermath(&server);
        seen.add(format!("{end}; panics {:?}; the next request: {next}; {after}", panics()));
    }
    seen.print(&row);
}

/// Other ways to accept, on the same connections.
fn other_ways() {
    type Way = fn(&StdListener) -> io::Result<(TcpStream, Option<SocketAddr>)>;
    let ways: [(&str, Way); 4] = [
        ("std accept", |l| l.accept().map(|(s, a)| (s, Some(a)))),
        ("socket2 accept", |l| {
            socket2::SockRef::from(l).accept().map(|(s, a)| (s.into(), a.as_socket()))
        }),
        ("socket2 accept_raw", |l| {
            socket2::SockRef::from(l).accept_raw().map(|(s, a)| (s.into(), a.as_socket()))
        }),
        ("socket2 accept_raw, close-on-exec", |l| {
            let (s, a) = socket2::SockRef::from(l).accept_raw()?;
            #[cfg(unix)]
            s.set_cloexec(true)?;
            Ok((s.into(), a.as_socket()))
        }),
    ];
    for place in PLACES {
        for (name, way) in ways {
            let l = StdListener::bind(format!("{}:0", place.bind)).expect("bind");
            let to = place.to(l.local_addr().unwrap().port());
            let row = format!("{name}, {}", place.name());
            if let Err(e) = connect(to).map(drop) {
                println!("ROW {row}\n  skipped: {}", words(&e));
                continue;
            }
            let _ = l.accept();
            let served = Loop::start(true, move || {
                Some(match way(&l) {
                    Ok((s, a)) => {
                        let peer = match s.peer_addr() {
                            Ok(_) => "Ok".to_string(),
                            Err(e) => format!("Err({})", words(&e)),
                        };
                        (format!("Ok, address given: {}, peer_addr() {peer}", a.is_some()), a)
                    }
                    Err(e) => (format!("Err({})", words(&e)), None),
                })
            });
            reset_rounds(&row, to, &served);
        }
    }
}

/// Leaves `byte` on the stack where the next call's frames will be.
#[inline(never)]
fn leave_on_the_stack(byte: u8) {
    std::hint::black_box([byte; 16384]);
}

#[inline(never)]
fn leave_deep<const N: usize>(byte: u8) {
    std::hint::black_box([byte; N]);
}

/// How much of the stack has to be filled for the listener's own call to
/// find it.
fn deep_rows() {
    let fills: [(&str, fn(u8)); 5] = [
        ("4 KiB", leave_deep::<4096>),
        ("16 KiB", leave_deep::<16384>),
        ("64 KiB", leave_deep::<65536>),
        ("256 KiB", leave_deep::<262144>),
        ("1 MiB", leave_deep::<1048576>),
    ];
    for (size, fill) in fills {
        for byte in [30, 2] {
            let l = TcpListener::bind("[::1]:0".parse().unwrap()).expect("bind");
            let to = l.local_addr().unwrap();
            let mut seen = Tally::default();
            for _ in 0..ROUNDS {
                reset(connect(to).expect("connects"));
                std::thread::sleep(SETTLE);
                let answer = catch_unwind(AssertUnwindSafe(|| {
                    fill(byte);
                    l.accept_blocking().map(drop)
                }));
                seen.add(match answer {
                    Ok(r) => format!("{r:?}"),
                    Err(_) => format!("PANIC {}", panics().join(" | ")),
                });
            }
            seen.print(&format!("tcp listener, [::1], one reset connection, {size} of {byte}"));
        }
    }
}

/// An ordinary connection and a reset one both wait before the first call;
/// the calls then follow each other with nothing, or with `byte` left on the
/// stack, between them. A third, ordinary connection is asked for last.
fn two_queued(
    row: &str,
    to: SocketAddr,
    byte: Option<u8>,
    mut accept: impl FnMut() -> Result<(), String>,
) {
    let mut seen = Tally::default();
    for _ in 0..ROUNDS {
        let good = connect(to).expect("connects");
        reset(connect(to).expect("connects"));
        std::thread::sleep(SETTLE);
        let first = accept();
        let second = catch_unwind(AssertUnwindSafe(|| {
            if let Some(byte) = byte {
                leave_on_the_stack(byte);
            }
            accept()
        }));
        let second = match second {
            Ok(r) => format!("{r:?}"),
            Err(_) => format!("PANIC {}", panics().join(" | ")),
        };
        let next = connect(to).expect("connects");
        std::thread::sleep(SETTLE);
        let third = accept();
        drop((good, next));
        seen.add(format!("first {first:?}; reset one: {second}; the next: {third:?}"));
    }
    seen.print(row);
}

fn two_queued_rows() {
    for place in PLACES {
        // 30 is macOS's AF_INET6, 2 AF_INET; 0 is no family.
        for byte in [None, Some(30), Some(2), Some(0)] {
            let l = TcpListener::bind(format!("{}:0", place.bind).parse().unwrap()).expect("bind");
            let to = place.to(l.local_addr().unwrap().port());
            let what = format!("{}, both queued, on the stack {byte:?}", place.name());
            if connect(to).is_err() {
                println!("ROW {what}\n  skipped");
                continue;
            }
            l.accept_blocking().expect("the first connection");
            two_queued(&format!("tcp listener, {what}"), to, byte, || match l.accept_blocking() {
                Ok(_) => Ok(()),
                Err(tst_tcp::error::TcpError::Io(e)) => Err(words(&e)),
                Err(e) => Err(format!("{e:?}")),
            });
            let l = StdListener::bind(format!("{}:0", place.bind)).expect("bind");
            let to = place.to(l.local_addr().unwrap().port());
            two_queued(&format!("std accept, {what}"), to, byte, || {
                l.accept().map(drop).map_err(|e| words(&e))
            });
            let l = StdListener::bind(format!("{}:0", place.bind)).expect("bind");
            let to = place.to(l.local_addr().unwrap().port());
            two_queued(&format!("socket2 accept_raw, {what}"), to, byte, || {
                let (_, a) = socket2::SockRef::from(&l).accept_raw().map_err(|e| words(&e))?;
                a.as_socket().map(drop).ok_or_else(|| "no address".into())
            });
        }
    }
}

fn main() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(540));
        println!("HUNG: the measurement did not end within 540 s");
        std::process::exit(2);
    });
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        let at = info.location().map(|l| format!("{}:{}", l.file(), l.line()));
        let what = info
            .payload_as_str()
            .unwrap_or("a payload that is no text");
        let line = format!("[{thread}] {what} at {}", at.unwrap_or_default());
        PANICS.lock().unwrap().push(line);
    }));
    if std::env::args().any(|a| a == "deep") {
        deep_rows();
        println!("END OF MEASUREMENT");
        return;
    }
    two_queued_rows();
    if std::env::args().any(|a| a == "all") {
        tcp_rows();
        other_ways();
    }
    for place in PLACES {
        let (server, to) = whep(place);
        let reachable = connect(to).map(drop);
        drop(server);
        if let Err(e) = reachable {
            println!("ROW WHEP server, {}\n  skipped: {}", place.name(), words(&e));
            continue;
        }
        whep_queued(place);
        whep_waiting(place);
    }
    println!("END OF MEASUREMENT");
}
