//! What `accept` answers for a connection that its client reset while it
//! waited in the listen queue, through std, mio, tokio and (on Unix) the
//! bare system call.

mod classify;

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ROUNDS: usize = 50;
/// For the client's close or reset to reach the listener's side. Nothing on
/// the listener tells when it has, short of the accept under measurement.
const SETTLE: Duration = Duration::from_millis(20);
/// How long an accept may take and still count as "at once".
const AT_ONCE: Duration = Duration::from_millis(300);
/// How long the next, ordinary connection may take to come out.
const NEXT: Duration = Duration::from_secs(3);
const READ: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Reset,
    BytesThenReset,
    Closed,
    Open,
    /// An ordinary connection is accepted right before each reset one.
    ResetAfterAGoodOne,
}

impl Shape {
    const ALL: [Shape; 5] = [
        Shape::Reset,
        Shape::BytesThenReset,
        Shape::Closed,
        Shape::Open,
        Shape::ResetAfterAGoodOne,
    ];

    fn name(self) -> &'static str {
        match self {
            Shape::Reset => "(a) connect, reset",
            Shape::BytesThenReset => "(b) connect, write, reset",
            Shape::Closed => "(c) connect, close in order",
            Shape::Open => "(d) connect, stay open",
            Shape::ResetAfterAGoodOne => "(e) an ordinary one accepted, then connect, reset",
        }
    }
}

/// Where a listener is bound, and the address its clients dial.
#[derive(Clone, Copy)]
enum Family {
    V4,
    V6,
    /// Bound to `[::]`, reached over IPv4.
    V4OnDual,
}

impl Family {
    const ALL: [Family; 3] = [Family::V4, Family::V6, Family::V4OnDual];

    fn name(self) -> &'static str {
        match self {
            Family::V4 => "127.0.0.1",
            Family::V6 => "::1",
            Family::V4OnDual => "[::]-by-IPv4",
        }
    }

    /// A listener that does not block, and what a client dials.
    fn listen(self) -> (TcpListener, SocketAddr) {
        let l = match self {
            Family::V4 => TcpListener::bind("127.0.0.1:0").expect("bind"),
            Family::V6 => TcpListener::bind("[::1]:0").expect("bind"),
            Family::V4OnDual => {
                let s = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None)
                    .expect("a socket");
                s.set_only_v6(false).expect("IPV6_V6ONLY off");
                let any: SocketAddr = "[::]:0".parse().expect("an address");
                s.bind(&any.into()).expect("bind");
                s.listen(128).expect("listen");
                s.into()
            }
        };
        l.set_nonblocking(true).expect("set_nonblocking");
        let mut to = l.local_addr().expect("local_addr");
        if let Family::V4OnDual = self {
            to.set_ip([127, 0, 0, 1].into());
        }
        (l, to)
    }
}

/// An IPv4 address that an IPv6 socket names is the same address.
fn same(a: SocketAddr, b: SocketAddr) -> bool {
    a.ip().to_canonical() == b.ip().to_canonical() && a.port() == b.port()
}

fn connect(to: SocketAddr) -> (TcpStream, SocketAddr) {
    let c = TcpStream::connect_timeout(&to, Duration::from_secs(5)).expect("the client connects");
    let at = c.local_addr().expect("the client's own address");
    (c, at)
}

fn reset(c: TcpStream) {
    socket2::SockRef::from(&c)
        .set_linger(Some(Duration::ZERO))
        .expect("SO_LINGER");
    drop(c);
}

/// The client's part of a round: its address, and its socket if it is open.
fn client(shape: Shape, to: SocketAddr) -> (SocketAddr, Option<TcpStream>) {
    let (mut c, at) = connect(to);
    let kept = match shape {
        Shape::Reset | Shape::ResetAfterAGoodOne => {
            reset(c);
            None
        }
        Shape::BytesThenReset => {
            c.write_all(b"OPTIONS * RTSP/1.0\r\n\r\n").expect("write");
            reset(c);
            None
        }
        Shape::Closed => {
            drop(c);
            None
        }
        Shape::Open => Some(c),
    };
    std::thread::sleep(SETTLE);
    (at, kept)
}

/// What came with an accepted connection.
struct Accepted {
    stream: TcpStream,
    /// The address `accept` gave.
    from: Result<SocketAddr, String>,
}

type Answer = io::Result<Accepted>;

trait Listen {
    /// The next answer that is not "would block", or `None` by `within`.
    fn accept(&mut self, within: Duration) -> Option<Answer>;
}

fn poll_accept(within: Duration, mut once: impl FnMut() -> Answer) -> Option<Answer> {
    let end = Instant::now() + within;
    loop {
        match once() {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            answer => return Some(answer),
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn accepted((stream, from): (TcpStream, SocketAddr)) -> Accepted {
    Accepted {
        stream,
        from: Ok(from),
    }
}

struct Std(TcpListener);

/// std asserts on an address the kernel did not write: a panic is an answer.
fn std_once(l: &TcpListener) -> Answer {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| l.accept().map(accepted)))
        .unwrap_or_else(|_| Err(io::Error::other("std PANICKED in accept")))
}

impl Listen for Std {
    fn accept(&mut self, within: Duration) -> Option<Answer> {
        poll_accept(within, || std_once(&self.0))
    }
}

struct Mio {
    poll: mio::Poll,
    listener: mio::net::TcpListener,
}

impl Mio {
    fn new(l: TcpListener) -> Mio {
        let poll = mio::Poll::new().expect("mio's poll");
        let mut listener = mio::net::TcpListener::from_std(l);
        poll.registry()
            .register(&mut listener, mio::Token(0), mio::Interest::READABLE)
            .expect("register");
        Mio { poll, listener }
    }
}

impl Listen for Mio {
    fn accept(&mut self, within: Duration) -> Option<Answer> {
        let mut events = mio::Events::with_capacity(8);
        let end = Instant::now() + within;
        loop {
            match self.listener.accept() {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                answer => return Some(answer.map(|(s, a)| accepted((s.into(), a)))),
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            match self.poll.poll(&mut events, Some(left)) {
                Err(e) if e.kind() != io::ErrorKind::Interrupted => panic!("mio's poll: {e}"),
                _ => {}
            }
        }
    }
}

struct Tokio {
    rt: tokio::runtime::Runtime,
    listener: tokio::net::TcpListener,
}

impl Tokio {
    fn new(l: TcpListener) -> Tokio {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let listener = {
            let _in = rt.enter();
            tokio::net::TcpListener::from_std(l).expect("a tokio listener")
        };
        Tokio { rt, listener }
    }
}

impl Listen for Tokio {
    fn accept(&mut self, within: Duration) -> Option<Answer> {
        let listener = &self.listener;
        self.rt.block_on(async {
            let answer = tokio::time::timeout(within, listener.accept()).await.ok()?;
            Some(answer.and_then(|(s, a)| Ok(accepted((s.into_std()?, a)))))
        })
    }
}

/// `accept(2)` itself, with a zeroed address, so what the kernel wrote is
/// seen.
#[cfg(unix)]
struct Bare(TcpListener);

#[cfg(unix)]
impl Listen for Bare {
    fn accept(&mut self, within: Duration) -> Option<Answer> {
        bare_once(&self.0, within)
    }
}

#[cfg(unix)]
fn bare_once(listener: &TcpListener, within: Duration) -> Option<Answer> {
    use std::os::fd::{AsRawFd, FromRawFd};
    poll_accept(within, || {
        let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        let fd = unsafe {
            libc::accept(listener.as_raw_fd(), (&raw mut addr).cast(), &raw mut len)
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Accepted {
            stream: unsafe { TcpStream::from_raw_fd(fd) },
            from: Err(format!(
                "address length {len}, family {} (AF_INET is {}, AF_INET6 {})",
                addr.ss_family,
                libc::AF_INET,
                libc::AF_INET6
            )),
        })
    })
}

fn error(e: &io::Error) -> String {
    format!("{:?}, os error {:?}, \"{e}\"", e.kind(), e.raw_os_error())
}

fn first_read(s: &mut TcpStream) -> String {
    if let Err(e) = s.set_nonblocking(true) {
        return format!("not read, set_nonblocking Err({})", error(&e));
    }
    let end = Instant::now() + READ;
    let mut buf = [0u8; 64];
    loop {
        match s.read(&mut buf) {
            Ok(0) => return "end of stream".into(),
            Ok(n) => return format!("{n} bytes"),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return format!("Err({})", error(&e)),
        }
        if Instant::now() >= end {
            return "nothing to read".into();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// One accept's answer in words without ports, so that rounds compare.
fn describe(answer: Answer, client: SocketAddr, before: Option<SocketAddr>) -> String {
    let Accepted { mut stream, from } = match answer {
        Ok(a) => a,
        Err(e) => return format!("accept Err({})", error(&e)),
    };
    let from = match from {
        Err(raw) => raw,
        Ok(a) if same(a, client) => "the client's address".into(),
        Ok(a) if before.is_some_and(|b| same(a, b)) => "the address of the connection BEFORE".into(),
        Ok(a) => format!("ANOTHER address (ip {}, port zero: {})", a.ip(), a.port() == 0),
    };
    let peer = match stream.peer_addr() {
        Ok(a) if same(a, client) => "the client's".into(),
        Ok(a) => format!("another (ip {}, port zero: {})", a.ip(), a.port() == 0),
        Err(e) => format!("Err({})", error(&e)),
    };
    format!(
        "accept Ok with {from}; peer_addr(): {peer}; first read: {}",
        first_read(&mut stream)
    )
}

type Errors = BTreeMap<String, (bool, bool)>;

fn note_class(answer: &Answer, errors: &mut Errors) {
    if let Err(e) = answer {
        errors.insert(
            error(e),
            (
                classify::lost_its_connection(e),
                classify::one_connection_failed(e),
            ),
        );
    }
}

fn run(
    library: &str,
    family: Family,
    make: impl Fn(TcpListener) -> Box<dyn Listen>,
    errors: &mut Errors,
) {
    for shape in Shape::ALL {
        let (l, to) = family.listen();
        let mut l = make(l);
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        let mut before = None;
        for _ in 0..ROUNDS {
            if shape == Shape::ResetAfterAGoodOne {
                let (good, at) = connect(to);
                match l.accept(NEXT) {
                    Some(Ok(_)) => {}
                    Some(Err(e)) => println!("  the ordinary one: accept Err({})", error(&e)),
                    None => println!("  the ordinary one: no answer within {NEXT:?}"),
                }
                before = Some(at);
                drop(good);
            }
            let (at, _kept) = client(shape, to);
            let begun = Instant::now();
            let line = match l.accept(AT_ONCE) {
                Some(answer) => {
                    let took = begun.elapsed();
                    note_class(&answer, errors);
                    let when = if took < Duration::from_millis(50) {
                        "at once"
                    } else {
                        "after more than 50 ms"
                    };
                    format!("{when}: {}", describe(answer, at, before))
                }
                None => {
                    // Does the reset one come out with the next connection?
                    let (_next, next_at) = connect(to);
                    match l.accept(NEXT) {
                        None => format!("nothing within {AT_ONCE:?}, nor at the next connection"),
                        Some(Ok(a)) if a.stream.peer_addr().is_ok_and(|p| same(p, next_at)) => {
                            format!("nothing within {AT_ONCE:?}; the next connection came out alone")
                        }
                        Some(answer) => {
                            note_class(&answer, errors);
                            let text = describe(answer, at, before);
                            // The next connection leaves the queue too.
                            let _ = l.accept(NEXT);
                            format!("only at the next connection: {text}")
                        }
                    }
                }
            };
            *seen.entry(line).or_default() += 1;
            before = Some(at);
        }
        println!("{library} over {} | {}", family.name(), shape.name());
        for (line, count) in seen {
            println!("  {count:3} x {line}");
        }
    }
}

/// How far a race has come, for when it stands still.
#[derive(Default)]
struct Progress {
    step: Mutex<&'static str>,
    seen: Mutex<BTreeMap<String, usize>>,
    connected: AtomicUsize,
    not_connected: AtomicUsize,
    clients_done: AtomicUsize,
}

impl Progress {
    fn step(&self, step: &'static str) {
        *self.step.lock().unwrap() = step;
    }
}

/// Many clients connect and reset at once while the other side accepts
/// without a pause, so that a reset also lands while an accept is under way.
/// On a thread of its own, left behind if it stands still.
fn racing<A: FnMut() -> Option<Answer> + 'static>(
    library: &str,
    family: Family,
    make: impl FnOnce(TcpListener) -> A + Send + 'static,
) {
    const THREADS: usize = 4;
    const EACH: usize = 2000;
    let (l, to) = family.listen();
    let progress = Arc::new(Progress::default());
    for _ in 0..THREADS {
        let p = progress.clone();
        std::thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(10);
            for _ in 0..EACH {
                if Instant::now() > end {
                    break;
                }
                match TcpStream::connect_timeout(&to, Duration::from_secs(5)) {
                    Ok(c) => {
                        // The other side may have closed it already.
                        let _ = socket2::SockRef::from(&c).set_linger(Some(Duration::ZERO));
                        p.connected.fetch_add(1, Relaxed);
                    }
                    Err(_) => _ = p.not_connected.fetch_add(1, Relaxed),
                }
            }
            p.clients_done.fetch_add(1, Relaxed);
        });
    }
    let p = progress.clone();
    let server = std::thread::spawn(move || {
        let mut errors = Errors::new();
        let mut accept = make(l);
        // Ends one second after the last client, with nothing left to accept.
        let mut idle_since: Option<Instant> = None;
        loop {
            p.step("accept");
            let Some(answer) = accept() else {
                if p.clients_done.load(Relaxed) == THREADS
                    && idle_since.get_or_insert_with(Instant::now).elapsed()
                        > Duration::from_secs(1)
                {
                    return errors;
                }
                continue;
            };
            note_class(&answer, &mut errors);
            let line = match answer {
                Err(e) => format!("accept Err({})", error(&e)),
                Ok(a) => {
                    let from = match a.from {
                        Err(raw) => raw,
                        Ok(at) if at.ip().to_canonical() == to.ip() => "a client's ip".into(),
                        Ok(at) => format!("ANOTHER ip {}", at.ip()),
                    };
                    p.step("peer_addr");
                    let peer = a.stream.peer_addr();
                    p.step("drop of the accepted socket");
                    drop(a.stream);
                    match peer {
                        Ok(_) => format!("accept Ok with {from}; peer_addr() Ok"),
                        Err(e) => format!("accept Ok with {from}; peer_addr() Err({})", error(&e)),
                    }
                }
            };
            *p.seen.lock().unwrap().entry(line).or_default() += 1;
        }
    });
    let begun = Instant::now();
    while !server.is_finished() && begun.elapsed() < Duration::from_secs(25) {
        std::thread::sleep(Duration::from_millis(50));
    }
    println!(
        "{library} over {} | (g) {THREADS} clients connect and reset without a pause",
        family.name()
    );
    println!(
        "  {} connected, {} could not connect",
        progress.connected.load(Relaxed),
        progress.not_connected.load(Relaxed)
    );
    for (line, count) in progress.seen.lock().unwrap().iter() {
        println!("  {count:5} x {line}");
    }
    if server.is_finished() {
        classes(library, &server.join().expect("the accepting side"));
    } else {
        println!(
            "  STANDS STILL after {:?} in: {}; clients done: {}",
            begun.elapsed(),
            progress.step.lock().unwrap(),
            progress.clients_done.load(Relaxed)
        );
    }
}

fn race_all() {
    for family in Family::ALL {
        #[cfg(unix)]
        racing("accept(2)", family, |l| move || bare_once(&l, Duration::ZERO));
        racing("std", family, |l| {
            move || poll_accept(Duration::ZERO, || std_once(&l))
        });
        racing("tokio", family, |l| {
            let mut l = Tokio::new(l);
            move || l.accept(Duration::from_millis(100))
        });
    }
}

/// An accept that waits already while a client connects and resets, many
/// times over: the order in which a server's loop meets it. A last ordinary
/// connection ends the run.
fn waiting(family: Family, errors: &mut Errors) {
    const CONNECTIONS: usize = 300;
    let (l, to) = family.listen();
    let mut l = Tokio::new(l);
    let (tell, last) = std::sync::mpsc::channel();
    let clients = std::thread::spawn(move || {
        for _ in 0..CONNECTIONS {
            reset(connect(to).0);
            std::thread::sleep(Duration::from_millis(1));
        }
        // Its address is told before it connects, so it is always known.
        let c = socket2::Socket::new(socket2::Domain::for_address(to), socket2::Type::STREAM, None)
            .expect("a socket");
        c.bind(&SocketAddr::new(to.ip(), 0).into())
            .expect("bind");
        let at = c.local_addr().expect("local_addr").as_socket().expect("an IP address");
        tell.send(at).expect("the accepting side waits");
        c.connect(&to.into()).expect("the last client connects");
        // Open until the accepting side has seen it.
        std::thread::sleep(Duration::from_secs(3));
        drop(c);
    });
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut last_at = None;
    loop {
        let Some(answer) = l.accept(NEXT) else {
            println!("  no answer within {NEXT:?}: the last connection never came out");
            break;
        };
        note_class(&answer, errors);
        let line = match answer {
            Err(e) => format!("accept Err({})", error(&e)),
            Ok(a) => match a.stream.peer_addr() {
                Ok(at) => {
                    last_at = last_at.or_else(|| last.try_recv().ok());
                    if last_at.is_some_and(|l| same(l, at)) {
                        break;
                    }
                    let same = a.from == Ok(at);
                    format!("accept Ok, peer_addr() Ok, the two agree: {same}")
                }
                Err(e) => format!("accept Ok, peer_addr() Err({})", error(&e)),
            },
        };
        *seen.entry(line).or_default() += 1;
    }
    clients.join().expect("the clients");
    println!(
        "tokio over {} | (f) the accept waits while {CONNECTIONS} clients connect and reset",
        family.name()
    );
    for (line, count) in seen {
        println!("  {count:3} x {line}");
    }
}

fn main() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(500));
        println!("HUNG: the measurement did not end within 500 s");
        std::process::exit(2);
    });

    for family in Family::ALL {
        #[cfg(unix)]
        {
            let mut errors = Errors::new();
            run("accept(2)", family, |l| Box::new(Bare(l)), &mut errors);
            classes("accept(2)", &errors);
        }
        let mut errors = Errors::new();
        run("std", family, |l| Box::new(Std(l)), &mut errors);
        classes("std", &errors);
        let mut errors = Errors::new();
        run("mio", family, |l| Box::new(Mio::new(l)), &mut errors);
        classes("mio", &errors);
        let mut errors = Errors::new();
        run("tokio", family, |l| Box::new(Tokio::new(l)), &mut errors);
        waiting(family, &mut errors);
        classes("tokio", &errors);
    }
    race_all();
    println!("END OF MEASUREMENT");
}

fn classes(library: &str, errors: &Errors) {
    println!("{library} | classes of the distinct errors");
    if errors.is_empty() {
        println!("  no error from accept");
    }
    for (e, (rtsp, hls)) in errors {
        let word = |one: bool| {
            if one {
                "one connection's failure, no pause"
            } else {
                "a lasting failure, the loop PAUSES"
            }
        };
        println!("  Err({e}): RTSP loop: {}; HLS loop: {}", word(*rtsp), word(*hls));
    }
}
