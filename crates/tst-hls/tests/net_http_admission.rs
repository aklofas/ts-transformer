//! Admission limits of the built-in HTTP server against clients nobody has
//! authenticated: the head and TLS handshake deadlines, the head's size, the
//! cap on connections, the write stall and its reset. Each test sets small
//! limits through `hls://` URL keys.
//!
//! Timing: lower bounds are asserted exactly; upper bounds leave the
//! deadline plus 5 s. Where a test waits for the server it waits on a
//! condition with a deadline.

#![cfg(feature = "serve")]

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use tst_core::publisher::Publisher;
use tst_hls::{HlsPublisher, HlsPublisherBuilder};

/// The room an upper bound leaves past the deadline it checks.
const SLACK: Duration = Duration::from_secs(5);

fn tmpdir(label: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "hls-admission-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// A publisher serving `url` (its query sets the limits) with one committed
/// EVENT segment of `segment_bytes`, a multiple of 188.
fn publish(label: &str, url: &str, segment_bytes: usize) -> (HlsPublisher, SocketAddr) {
    let mut p = HlsPublisherBuilder::from_url(url)
        .unwrap()
        .output_dir(tmpdir(label))
        .build()
        .unwrap();
    let addr = p.local_addr().unwrap();
    let mut seg = vec![0u8; segment_bytes];
    for packet in seg.chunks_mut(188) {
        packet[0] = 0x47;
    }
    p.push_ts(&seg).unwrap();
    p.cut_segment().unwrap();
    (p, addr)
}

fn start(label: &str, query: &str, segment_bytes: usize) -> (HlsPublisher, SocketAddr) {
    publish(
        label,
        &format!("hls://127.0.0.1:0?mode=event&{query}"),
        segment_bytes,
    )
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
fn wait_end(
    s: &mut impl Read,
    set: impl Fn(Duration),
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
        set(left);
        match s.read(&mut buf) {
            Ok(0) => return (End::Eof, t0.elapsed(), got),
            Ok(n) => got += n,
            Err(e) => return (end_of(&e), t0.elapsed(), got),
        }
    }
}

fn wait_end_tcp(s: &mut TcpStream, t0: Instant, within: Duration) -> (End, Duration, usize) {
    let probe = s.try_clone().unwrap();
    wait_end(s, |d| probe.set_read_timeout(Some(d)).unwrap(), t0, within)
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

#[test]
fn a_silent_client_is_closed_at_the_head_deadline() {
    let (p, addr) = start("silent", "request_timeout=500", 376);
    let t0 = Instant::now();
    let mut s = connect(addr);
    let deadline = Duration::from_millis(500);
    let (end, took, _) = wait_end_tcp(&mut s, t0, deadline + SLACK);
    assert_ne!(
        end,
        End::Open,
        "a silent client is still open after {took:?}"
    );
    assert!(
        took >= deadline,
        "closed after {took:?}, before the deadline"
    );
    p.finish().unwrap();
}

#[test]
fn an_idle_keep_alive_connection_is_closed_at_the_head_deadline() {
    let (p, addr) = start("idle", "request_timeout=500", 376);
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
    let (p, addr) = start("head-limits", "", 376);
    let big = format!(
        "GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nX-Pad: {}\r\n\r\n",
        "a".repeat(17 * 1024)
    );
    // 64 header lines (Host and 63 more) are within the default; 65 are not.
    let mut seen = Vec::new();
    for (what, req) in [
        ("a 17 KiB head", big),
        ("65 header lines", request_with_headers(64)),
        ("64 header lines", request_with_headers(63)),
    ] {
        let mut s = connect(addr);
        s.write_all(req.as_bytes()).unwrap();
        let status = read_response(&mut s);
        let (end, _, _) = wait_end_tcp(&mut s, Instant::now(), Duration::from_secs(1));
        seen.push((what, status, end != End::Open));
    }
    // A 431 closes the connection; a 200 keeps it.
    assert_eq!(
        seen,
        [
            ("a 17 KiB head", 431, true),
            ("65 header lines", 431, true),
            ("64 header lines", 200, false),
        ]
    );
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

#[test]
fn the_connection_over_the_cap_is_closed_at_once_and_a_freed_place_serves_the_next() {
    // The head deadline is long: no held connection ends by it here.
    let (p, addr) = start("cap", "max_connections=2&request_timeout=60000", 376);
    let mut a = connect(addr);
    let mut b = connect(addr);
    let t0 = Instant::now();
    let mut over = connect(addr);
    let (end, took, got) = wait_end_tcp(&mut over, t0, SLACK);
    assert_ne!(
        end,
        End::Open,
        "the connection over the cap was held {took:?}"
    );
    assert_eq!(got, 0, "nothing is sent to a connection over the cap");
    for s in [&mut a, &mut b] {
        s.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
        assert_eq!(
            read_response(s),
            200,
            "a connection within the cap is served"
        );
    }
    drop(a);
    // The place is free once the server has seen the close.
    let deadline = Instant::now() + SLACK;
    while playlist_status(addr) != Some(200) {
        assert!(Instant::now() < deadline, "no place was freed by the close");
        std::thread::sleep(Duration::from_millis(20));
    }
    b.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
    assert_eq!(
        read_response(&mut b),
        200,
        "the other connection is still served"
    );
    p.finish().unwrap();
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

    pub(super) fn cert(label: &str) -> Cert {
        let made = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .unwrap();
        let dir = tmpdir(&format!("{label}-cert"));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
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
    ) -> (HlsPublisher, SocketAddr, Cert) {
        let c = cert(label);
        let url = format!(
            "hlss://127.0.0.1:0?mode=event&cert={}&key={}&{query}",
            c.cert.display(),
            c.key.display()
        );
        let (p, addr) = publish(label, &url, segment_bytes);
        (p, addr, c)
    }

    /// A TLS stream to `addr` that trusts `c`, its handshake done.
    pub(super) fn client(
        addr: SocketAddr,
        c: &Cert,
    ) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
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
        let mut s = rustls::StreamOwned::new(conn, connect(addr));
        while s.conn.is_handshaking() {
            s.conn.complete_io(&mut s.sock).expect("handshake");
        }
        s
    }

    #[test]
    fn a_tls_client_that_stops_inside_its_client_hello_is_closed() {
        let (p, addr, _c) = start_tls("half-hello", "request_timeout=500", 376);
        let t0 = Instant::now();
        let mut s = connect(addr);
        // A handshake record header announcing 512 bytes, then 4 of them.
        s.write_all(&[0x16, 0x03, 0x01, 0x02, 0x00, 0x01, 0x00, 0x01, 0xfc])
            .unwrap();
        let deadline = Duration::from_millis(500);
        let (end, took, _) = wait_end_tcp(&mut s, t0, deadline + SLACK);
        assert_ne!(
            end,
            End::Open,
            "a half handshake is still open after {took:?}"
        );
        assert!(
            took >= deadline,
            "closed after {took:?}, before the deadline"
        );
        p.finish().unwrap();
    }

    #[test]
    fn a_tls_client_is_served_within_the_limits() {
        let (p, addr, c) = start_tls("tls-served", "request_timeout=5000", 376);
        let mut s = client(addr, &c);
        s.write_all(get("/playlist.m3u8").as_bytes()).unwrap();
        assert_eq!(read_response(&mut s), 200);
        p.finish().unwrap();
    }
}
