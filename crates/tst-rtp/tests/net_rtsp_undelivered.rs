//! What a caller learns of an RTSP push whose ended connection was reset
//! because the server had not acknowledged its last bytes: the push's
//! statistic and one warning.
//!
//! The warning is logged on the client's own thread, so only a subscriber of
//! the whole process sees it. That is why this binary holds one test and
//! nothing else.
//!
//! Linux only: elsewhere the client has no count of unacknowledged bytes and
//! closes in order.
#![cfg(target_os = "linux")]

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tst_rtp::{PushDescription, PushStatsHandle, RtspClientBuilder, RtspPush};

/// The shortest bound the setting takes.
const BOUND: Duration = Duration::from_secs(1);
const WAIT: Duration = Duration::from_secs(10);

/// The warnings of the client's thread.
static WARNINGS: Mutex<Vec<Fields>> = Mutex::new(Vec::new());

struct Warnings;

#[derive(Debug, Default)]
struct Fields {
    message: String,
    peer: String,
    undelivered: Option<u64>,
}

impl tracing::field::Visit for Fields {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "undelivered_bytes" {
            self.undelivered = Some(value);
        }
    }
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => self.message = format!("{value:?}"),
            "peer" => self.peer = format!("{value:?}"),
            _ => {}
        }
    }
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        *meta.level() == tracing::Level::WARN && meta.target() == "tst_rtp::client::driver"
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        WARNINGS.lock().unwrap().push(fields);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// The head of the next request on `sock`, its body (the ANNOUNCE's) read
/// too. Nothing is read beyond it.
fn request(sock: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        sock.read_exact(&mut byte).expect("a request");
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let length = value(&head, "Content-Length").map_or(0, |v| v.parse().unwrap());
    sock.read_exact(&mut vec![0u8; length]).unwrap();
    head
}

fn value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

fn answer(sock: &mut TcpStream, head: &str, more: &str) {
    let cseq = value(head, "CSeq").expect("a CSeq");
    // A client that hung up in the meantime needs no answer.
    let _ = sock.write_all(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{more}\r\n").as_bytes());
}

/// A server that takes a push's handshake and then runs `script`; its
/// receive buffer is small, so what it does not read stays in the client's
/// kernel.
fn serve<T: Send + 'static>(
    script: impl FnOnce(TcpStream) -> T + Send + 'static,
) -> (String, JoinHandle<T>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    socket2::SockRef::from(&listener)
        .set_recv_buffer_size(4096)
        .unwrap();
    let url = format!("rtsp://{}/live", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(WAIT)).unwrap();
        loop {
            let head = request(&mut sock);
            let more = match value(&head, "Transport") {
                Some(t) => format!("Session: 1;timeout=55\r\nTransport: {t}\r\n"),
                None => String::new(),
            };
            answer(&mut sock, &head, &more);
            if head.starts_with("RECORD ") {
                return script(sock);
            }
        }
    });
    (url, server)
}

/// Read to the end of the connection; how it ended, `None` for the clean
/// end.
fn read_out(mut sock: TcpStream) -> Option<ErrorKind> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match sock.read(&mut buf) {
            Ok(0) => return None,
            Ok(_) => {}
            Err(e) => return Some(e.kind()),
        }
    }
}

/// A server that reads nothing after the handshake until told to.
fn stopped() -> (String, mpsc::Sender<()>, JoinHandle<Option<ErrorKind>>) {
    let (open, gate) = mpsc::channel::<()>();
    let (url, server) = serve(move |sock| {
        gate.recv_timeout(WAIT).expect("the test lets it read");
        read_out(sock)
    });
    (url, open, server)
}

fn client(url: &str) -> RtspClientBuilder {
    RtspClientBuilder::new(url)
        .unwrap()
        .no_auto_keepalive(true)
        .undelivered_timeout(BOUND)
}

fn push_to(url: &str) -> RtspPush {
    RtspPush::connect(client(url), &PushDescription::Mp2t).unwrap()
}

/// Send more than the server's kernel takes, and wait until the client's
/// thread has written it.
fn fill(push: &mut RtspPush) {
    let mut bundle = [0xffu8; 7 * 188];
    for packet in bundle.chunks_mut(188) {
        packet[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
    }
    for _ in 0..200 {
        push.send_ts(&bundle).unwrap();
    }
    std::thread::sleep(Duration::from_millis(300));
}

fn undelivered(stats: &PushStatsHandle) -> u64 {
    stats.stats().undelivered_bytes
}

#[test]
fn a_cut_is_counted_and_warned_once() {
    tracing::subscriber::set_global_default(Warnings).expect("the only subscriber");

    // A close the server answers: nothing is counted.
    let (url, server) = serve(|mut sock| {
        let head = request(&mut sock);
        assert!(head.starts_with("TEARDOWN "), "{head}");
        answer(&mut sock, &head, "");
        read_out(sock)
    });
    let push = push_to(&url);
    let clean = push.stats_handle();
    push.close().expect("an accepted TEARDOWN");
    assert_eq!(server.join().unwrap(), None);

    // The caller gives the push up: what is discarded is the caller's choice.
    let (url, open, server) = stopped();
    let mut push = push_to(&url);
    fill(&mut push);
    let cancelled = push.stats_handle();
    push.cancel_handle().cancel();
    let _ = push.close();
    open.send(()).unwrap();
    assert_eq!(server.join().unwrap(), Some(ErrorKind::ConnectionReset));

    // The bound passes. It takes a second, so a cut of one of the two
    // connections above would show by its end.
    let (url, open, server) = stopped();
    let mut push = push_to(&url);
    fill(&mut push);
    let cut = push.stats_handle();
    let ended = Instant::now();
    drop(push);
    assert_eq!(undelivered(&cut), 0, "counted before the bound");
    while undelivered(&cut) == 0 {
        assert!(ended.elapsed() < WAIT, "nothing counted");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(ended.elapsed() >= BOUND, "cut after {:?}", ended.elapsed());
    open.send(()).unwrap();
    assert_eq!(server.join().unwrap(), Some(ErrorKind::ConnectionReset));
    // The warning follows the count.
    while WARNINGS.lock().unwrap().is_empty() {
        assert!(ended.elapsed() < WAIT, "no warning");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(200));

    let counted = undelivered(&cut);
    assert!(
        counted > 100_000,
        "{counted} bytes of about 265 000 counted"
    );
    assert_eq!(undelivered(&clean), 0, "a clean end");
    assert_eq!(undelivered(&cancelled), 0, "a caller's cancel");
    let warnings = WARNINGS.lock().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let line = &warnings[0];
    assert!(line.message.contains("undelivered timeout"), "{line:?}");
    assert_eq!(line.undelivered, Some(counted));
    // The address alone: no scheme, no path.
    assert_eq!(url, format!("rtsp://{}/live", line.peer));
    drop(warnings);

    // A client given its addresses: the warning names the one that was
    // dialled in the end, not the first of the list and not the URL's host,
    // which resolves nowhere.
    let (url, open, server) = stopped();
    let addrs = ["127.0.0.2", "127.0.0.1"].map(|a| a.parse().unwrap());
    let named = client(&url.replace("127.0.0.1", "camera.invalid")).connect_to(&addrs);
    let mut push = RtspPush::connect(named, &PushDescription::Mp2t).unwrap();
    fill(&mut push);
    let cut = push.stats_handle();
    let ended = Instant::now();
    drop(push);
    while WARNINGS.lock().unwrap().len() < 2 {
        assert!(ended.elapsed() < WAIT, "no second warning");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(ended.elapsed() >= BOUND, "cut after {:?}", ended.elapsed());
    open.send(()).unwrap();
    assert_eq!(server.join().unwrap(), Some(ErrorKind::ConnectionReset));
    let line = &WARNINGS.lock().unwrap()[1];
    assert_eq!(line.undelivered, Some(undelivered(&cut)));
    assert_eq!(url, format!("rtsp://{}/live", line.peer));
}
