//! The C leg of the URL corpus (`crates/tst-integration/tests/fixtures/
//! scenarios/url-corpus/corpus.toml`): every row's URL goes through the C entry point
//! the corpus header names for its scheme and role, and the outcome must match
//! the row's. C exposes no parsed URL, so only the outcome is compared: `ok`
//! for a valid row, the expected kind's `TST_E_*` code for a refused one,
//! unless the row's `open` table states other outcomes for the `c` leg.
//! The rows state a `tls` build's outcomes; in a build without `tls` every
//! `tcps://` row must be refused with `TST_E_TCP_TLS` and say TLS is not
//! built in ([`tls_absent_outcome`]). Every `tcps://` row is valid today;
//! both tcp entry points read the URL (and a listener binds) before they look
//! at TLS, so a refused `tcps://` row would answer its own kind in either
//! build and needs this rule narrowed to valid rows. The `rtsps://` and
//! `hlss://` rows go through builders that only parse, so their outcome is
//! the same either way. The leg also needs `mbedtls`: without it a valid rist
//! row with a secret is refused and the srt peer cannot take a passphrase, so
//! neither can be judged. No CI job builds the six transports without it; a
//! per-build rule for encryption, as for `tls`, is the answer if one does.
//! For the wire schemes (rtsp) a valid row is also connected to a recording
//! peer, and the request heads must show the record's credentials and keys.

#![cfg(all(
    feature = "srt",
    feature = "rtp",
    feature = "udp",
    feature = "tcp",
    feature = "hls",
    feature = "rist",
    feature = "mbedtls"
))]

#[allow(dead_code)]
#[path = "common/mod.rs"]
mod common;

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use tst_integration::scenarios::url::{self, DIR, Record, Row, TLS_FILES};
use tst_srt::{SrtListenerBuilder, SrtSocketBuilder};
use tstrans::config::{tst_sender_config_free, tst_sender_config_new};
use tstrans::error::{TstError, tst_clear_last_error, tst_get_last_error};
use tstrans::hls::{
    tst_hls_publisher_builder_free, tst_hls_publisher_builder_from_url,
    tst_hls_publisher_builder_new,
};
use tstrans::receiver::ts_receiver::{tst_receiver_close, tst_receiver_open_listener};
use tstrans::rist::{
    tst_rist_receiver_close, tst_rist_recv_open, tst_rist_sender_close, tst_rist_sender_open,
};
use tstrans::rtp::receiver::{tst_rtp_receiver_close, tst_rtp_recv_open};
use tstrans::rtp::sender::{tst_rtp_sender_close, tst_rtp_sender_open};
use tstrans::sender::ts_sender::{tst_sender_close, tst_sender_open};
use tstrans::tcp::{
    tst_tcp_listener_free, tst_tcp_listener_from_url, tst_tcp_sender_close, tst_tcp_sender_open,
};
use tstrans::udp::{
    tst_udp_receiver_close, tst_udp_recv_open, tst_udp_sender_close, tst_udp_sender_open,
};
use tstrans::{
    tst_rtsp_client_builder_connect, tst_rtsp_client_builder_free,
    tst_rtsp_client_builder_keepalive, tst_rtsp_client_builder_new,
    tst_rtsp_session_teardown_and_free,
};

/// The loopback address of an srt row's URL, when the URL parses. The peer
/// goes up whatever the record says: should C accept a URL the record calls
/// invalid, the open still returns (and the mismatch is reported) instead of
/// waiting in accept forever.
fn peer_addr(row: &Row) -> Option<String> {
    let u = tst_srt::SrtUrl::parse(&row.url).ok()?;
    let host = if u.host.is_empty() {
        "127.0.0.1"
    } else {
        u.host.as_str()
    };
    Some(if host.contains(':') {
        format!("[{host}]:{}", u.port)
    } else {
        format!("{host}:{}", u.port)
    })
}

/// The port of a loopback TCP listener that accepts and drops every
/// connection, started once. A caller dialing a closed loopback port is
/// refused at once on Linux but only after about two seconds of SYN retries
/// on Windows, so the tcp caller rows dial this instead.
fn tcp_peer() -> u16 {
    static PORT: OnceLock<u16> = OnceLock::new();
    *PORT.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the tcp drop peer");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                drop(conn);
            }
        });
        port
    })
}

/// A UDP port free on `url`'s loopback host when this returns.
fn free_udp_port(url: &str) -> u16 {
    let host = if url.contains("[::1]") {
        "::1"
    } else {
        "127.0.0.1"
    };
    let s = std::net::UdpSocket::bind((host, 0)).expect("bind a UDP port to read it");
    s.local_addr().unwrap().port()
}

/// The port `entry` puts in `row`'s placeholder: the drop peer's for a tcp
/// caller, else a free UDP port the entry or its srt peer binds.
fn run_port(entry: &str, row: &Row) -> u16 {
    match entry {
        "tst_tcp_sender_open" => tcp_peer(),
        "tst_sender_open" | "tst_receiver_open_listener" | "tst_rist_recv_open" => {
            free_udp_port(&row.url)
        }
        other => panic!("{}: no port for {other}'s placeholder", row.label()),
    }
}

/// A directory for the corpus's certificate placeholder: a self-signed
/// certificate and its key. Removed when dropped.
fn tls_dir() -> tempfile::TempDir {
    let cert =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string(), "localhost".to_string()])
            .expect("generate a self-signed certificate");
    let dir = tempfile::tempdir().expect("a directory for the certificate");
    let [crt, key] = TLS_FILES;
    std::fs::write(dir.path().join(crt), cert.cert.pem()).unwrap();
    std::fs::write(dir.path().join(key), cert.signing_key.serialize_pem()).unwrap();
    dir
}

/// The last-error code after an open returned null (or a negative status).
fn last_code() -> Option<i32> {
    Some(unsafe { tst_get_last_error() })
}

/// Run an open that returns a handle, close the handle, and report the
/// outcome: `None` when it returned one.
fn open_close<T>(open: impl FnOnce() -> *mut T, close: impl FnOnce(*mut T)) -> Option<i32> {
    unsafe { tst_clear_last_error() };
    let h = open();
    if h.is_null() {
        last_code()
    } else {
        close(h);
        None
    }
}

/// Open `row`'s URL through `entry`; `None` when the open returned.
fn probe(entry: &str, row: &Row) -> Option<i32> {
    let c_url = CString::new(row.url.as_str()).expect("corpus URLs hold no NUL");
    let u = c_url.as_ptr();
    unsafe {
        match entry {
            // An SRT caller would wait out its connect timeout against a
            // closed port, so the URL's address gets a loopback listener that
            // accepts once; the accept is cancelled as soon as the open
            // returns. The listener takes the URL's passphrase: libsrt
            // rejects a handshake whose encryption the peer lacks only after
            // about a second.
            "tst_sender_open" => {
                let peer = peer_addr(row).map(|addr| {
                    let mut builder = SrtListenerBuilder::new();
                    if let Some(p) = tst_srt::SrtUrl::parse(&row.url)
                        .ok()
                        .and_then(|u| u.config.passphrase)
                    {
                        builder.passphrase(p);
                    }
                    let mut listener = builder
                        .bind(addr)
                        .unwrap_or_else(|e| panic!("{}: peer listener: {e}", row.label()));
                    let cancel = listener.cancel_handle();
                    let accept = std::thread::spawn(move || {
                        let _ = listener.accept_timeout(common::scaled(Duration::from_secs(5)));
                    });
                    (cancel, accept)
                });
                let cfg = tst_sender_config_new();
                let r = open_close(|| tst_sender_open(u, cfg), |h| tst_sender_close(h));
                tst_sender_config_free(cfg);
                if let Some((cancel, accept)) = peer {
                    cancel.cancel();
                    accept.join().expect("peer accept thread");
                }
                r
            }
            // The listener's open blocks in accept, so the URL's address gets
            // a loopback caller; its handshake retries until the bind lands,
            // which takes milliseconds.
            "tst_receiver_open_listener" => {
                let dial = peer_addr(row).map(|addr| {
                    std::thread::spawn(move || {
                        SrtSocketBuilder::new()
                            .connect_timeout(common::scaled(Duration::from_secs(5)))
                            .connect(addr)
                    })
                });
                let r = open_close(|| tst_receiver_open_listener(u), |h| tst_receiver_close(h));
                if let Some(dial) = dial {
                    let _ = dial.join().expect("peer caller thread");
                }
                r
            }
            "tst_rtp_sender_open" => {
                open_close(|| tst_rtp_sender_open(u), |h| tst_rtp_sender_close(h))
            }
            "tst_rtp_recv_open" => {
                open_close(|| tst_rtp_recv_open(u), |h| tst_rtp_receiver_close(h))
            }
            "tst_rtsp_client_builder_new" => open_close(
                || tst_rtsp_client_builder_new(u),
                |h| tst_rtsp_client_builder_free(h),
            ),
            "tst_udp_sender_open" => {
                open_close(|| tst_udp_sender_open(u), |h| tst_udp_sender_close(h))
            }
            "tst_udp_recv_open" => {
                open_close(|| tst_udp_recv_open(u), |h| tst_udp_receiver_close(h))
            }
            "tst_tcp_sender_open" => {
                open_close(|| tst_tcp_sender_open(u), |h| tst_tcp_sender_close(h))
            }
            "tst_tcp_listener_from_url" => open_close(
                || tst_tcp_listener_from_url(u),
                |h| tst_tcp_listener_free(h),
            ),
            "tst_hls_publisher_builder_from_url" => {
                tst_clear_last_error();
                let b = tst_hls_publisher_builder_new();
                assert!(!b.is_null(), "tst_hls_publisher_builder_new returned null");
                let rc = tst_hls_publisher_builder_from_url(b, u);
                tst_hls_publisher_builder_free(b);
                (rc != 0).then_some(rc)
            }
            "tst_rist_sender_open" => {
                open_close(|| tst_rist_sender_open(u), |h| tst_rist_sender_close(h))
            }
            "tst_rist_recv_open" => {
                open_close(|| tst_rist_recv_open(u), |h| tst_rist_receiver_close(h))
            }
            other => panic!("{}: the C leg has no entry point {other:?}", row.label()),
        }
    }
}

/// How long an open that waits on its peer may take: a tcp caller row's (the
/// drop peer answers a plain dial at once and ends a TLS handshake by
/// closing) and an srt listener row's (the loopback caller connects within
/// milliseconds of the bind). Only a peer that never answers reaches it.
const PEER_BOUND: Duration = Duration::from_secs(5);

/// `probe`, and the last error's text read on the thread that opened. A tcp
/// caller row and an srt listener row open on a worker under `PEER_BOUND`: a
/// miss fails the row by name instead of the whole family by the runner's
/// timeout. The C open has no cancel before it returns: a missed tcp caller
/// ends at its own connect budget (10 s unless the URL sets one), and a
/// missed srt listener is released by one dial before the row fails, so it
/// does not keep its port while the other rows run.
fn probe_reporting(entry: &str, row: &Row) -> (Option<i32>, String) {
    let missed = match entry {
        "tst_tcp_sender_open" => "the peer never answered the connection",
        "tst_receiver_open_listener" => "no caller reached the listener",
        _ => {
            let code = probe(entry, row);
            return (code, common::last_error_msg());
        }
    };
    let (tx, rx) = mpsc::channel();
    let (worker_entry, worker_row) = (entry.to_string(), row.clone());
    let worker = std::thread::spawn(move || {
        let code = probe(&worker_entry, &worker_row);
        let _ = tx.send((code, common::last_error_msg()));
    });
    let bound = common::scaled(PEER_BOUND);
    if let Ok(answer) = rx.recv_timeout(bound) {
        return answer;
    }
    if entry == "tst_receiver_open_listener"
        && let Some(addr) = peer_addr(row)
    {
        // The accept returns to this dial and the worker closes the handle.
        let _ = SrtSocketBuilder::new()
            .connect_timeout(common::scaled(Duration::from_secs(2)))
            .connect(addr);
        if rx
            .recv_timeout(common::scaled(Duration::from_secs(2)))
            .is_ok()
        {
            let _ = worker.join();
        }
    }
    panic!(
        "{} via {entry}: the open did not return within {bound:?}; {missed}",
        row.label()
    )
}

// ── The RTSP wire probe ─────────────────────────────────────────────────────

/// How the recording peer answers.
#[derive(Clone, Copy)]
enum Peer {
    /// 461 to a UDP SETUP, so the SETUP sequence shows the transport choice.
    RefuseUdp,
    /// 401 to a DESCRIBE without credentials; stops at the first one with.
    Challenge,
}

/// The value of header `name` (case-insensitive) in a request head.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// One MP2T track (static payload type 33).
const MP2T_SDP: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=tst\r\nt=0 0\r\n\
                        a=control:*\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n";

/// A running [`recording_peer`].
struct RecordingPeer {
    port: u16,
    /// Every request head, in arrival order.
    heads: Arc<Mutex<Vec<String>>>,
    /// Set once the peer accepted a connection.
    accepted: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

/// A loopback RTSP peer on port 0 that records every request head. It serves
/// one client and returns when the client hangs up or `mode` says stop.
fn recording_peer(mode: Peer) -> RecordingPeer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the RTSP peer");
    let port = listener.local_addr().unwrap().port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&heads);
    let accepted = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&accepted);
    let peer = std::thread::spawn(move || {
        let Ok((sock, _)) = listener.accept() else {
            return;
        };
        seen.store(true, Ordering::SeqCst);
        // The client always sends a request or hangs up, and the peer
        // returns on either; this bounds only a client that does neither.
        sock.set_read_timeout(Some(common::scaled(Duration::from_secs(5))))
            .unwrap();
        let mut reader = BufReader::new(sock.try_clone().unwrap());
        let mut out = sock;
        loop {
            // The client's requests carry no body: a head ends at the first
            // empty line.
            let mut head = String::new();
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            record.lock().unwrap().push(head.clone());
            let request_line = head.lines().next().unwrap_or_default();
            let method = request_line.split(' ').next().unwrap_or_default();
            let version = request_line.rsplit(' ').next().unwrap_or_default();
            let cseq = header(&head, "cseq").unwrap_or("1");
            let authorized = header(&head, "authorization").is_some();
            let transport = header(&head, "transport").unwrap_or_default();
            if matches!(mode, Peer::Challenge) && method == "DESCRIBE" && authorized {
                return;
            }
            let (status, extra, body) = match method {
                "DESCRIBE" if matches!(mode, Peer::Challenge) => (
                    "401 Unauthorized",
                    "WWW-Authenticate: Basic realm=\"t\"\r\n".to_owned(),
                    "",
                ),
                "OPTIONS" => (
                    "200 OK",
                    "Public: OPTIONS, DESCRIBE, SETUP, PLAY, PAUSE, TEARDOWN\r\n".to_owned(),
                    "",
                ),
                "DESCRIBE" => (
                    "200 OK",
                    format!(
                        "Content-Type: application/sdp\r\nContent-Length: {}\r\n",
                        MP2T_SDP.len()
                    ),
                    MP2T_SDP,
                ),
                "SETUP" if !transport.contains("/TCP") => {
                    ("461 Unsupported Transport", String::new(), "")
                }
                "SETUP" => (
                    "200 OK",
                    format!("Session: DEADBEEF;timeout=60\r\nTransport: {transport}\r\n"),
                    "",
                ),
                _ => ("200 OK", "Session: DEADBEEF\r\n".to_owned(), ""),
            };
            let reply = format!("{version} {status}\r\nCSeq: {cseq}\r\n{extra}\r\n{body}");
            if out.write_all(reply.as_bytes()).is_err() || method == "TEARDOWN" {
                return;
            }
        }
    });
    RecordingPeer {
        port,
        heads,
        accepted,
        thread: peer,
    }
}

/// `url` with its port replaced by `port` (inserted when the URL has none).
fn with_port(url: &str, port: u16) -> String {
    let (scheme, rest) = url.split_once("://").expect("an rtsp URL");
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(at) => authority.split_at(at + 1),
        None => ("", authority),
    };
    let host = match hostport.find(']') {
        Some(close) => &hostport[..=close],
        None => hostport.split(':').next().unwrap_or_default(),
    };
    format!("{scheme}://{userinfo}{host}:{port}{tail}")
}

/// Standard base64 decoding, enough for a Basic `Authorization` value.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.trim_end_matches('=').bytes() {
        let v = ALPHABET.iter().position(|&a| a == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Connect `url` through the C RTSP client against a peer in `mode`; the
/// request heads the peer saw.
fn rtsp_run(url: &str, mode: Peer) -> Vec<String> {
    let RecordingPeer {
        port,
        heads,
        accepted,
        thread: peer,
    } = recording_peer(mode);
    let c_url = CString::new(with_port(url, port)).expect("corpus URLs hold no NUL");
    unsafe {
        let b = tst_rtsp_client_builder_new(c_url.as_ptr());
        if !b.is_null() {
            // Keepalive off: the recorded heads are only the connect's.
            tst_rtsp_client_builder_keepalive(b, false);
            let s = tst_rtsp_client_builder_connect(b);
            if !s.is_null() {
                tst_rtsp_session_teardown_and_free(s);
            }
        }
    }
    // Unblocks a peer still waiting in accept (the client never dialed).
    // Only then: the peer thread holds the listener until it returns, so this
    // connect finds it listening. Dialing a peer that already returned would
    // hit a closed port, which Windows refuses only after about two seconds.
    if !accepted.load(Ordering::SeqCst) {
        drop(TcpStream::connect(("127.0.0.1", port)));
    }
    peer.join().expect("RTSP peer thread");
    heads.lock().unwrap().clone()
}

/// Project the request heads of the two runs into a record.
fn rtsp_wire_record(plain: &[String], challenged: &[String]) -> Record {
    let mut rec = Record::default();
    let mut keys = BTreeMap::new();
    if let Some(first) = plain.first() {
        let mut parts = first.lines().next().unwrap_or_default().split(' ');
        let uri = parts.nth(1).unwrap_or_default();
        if let Some(version) = parts.next().and_then(|v| v.strip_prefix("RTSP/")) {
            keys.insert("rtsp_version".to_string(), version.to_string());
        }
        // A request URI carries no userinfo; one that leaked would show here.
        let rest = uri.split_once("://").map_or(uri, |(_, r)| r);
        let (rest, query) = match rest.split_once('?') {
            Some((rest, query)) => (rest, Some(query)),
            None => (rest, None),
        };
        rec.query = query.map(str::to_string);
        let end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..end];
        let host = match authority.rfind(':') {
            Some(c) if !authority.ends_with(']') => &authority[..c],
            _ => authority,
        };
        rec.host = Some(
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .to_string(),
        );
        rec.path = Some(rest[end..].to_string());
    }
    let setups: Vec<bool> = plain
        .iter()
        .filter(|h| h.starts_with("SETUP "))
        .map(|h| header(h, "transport").unwrap_or_default().contains("/TCP"))
        .collect();
    match setups.as_slice() {
        [true] => drop(keys.insert("transport".into(), "tcp".into())),
        [false, true] => {}
        [false] => drop(keys.insert("transport".into(), "udp".into())),
        other => drop(keys.insert("transport".into(), format!("SETUP sequence {other:?}"))),
    }
    let basic = challenged
        .iter()
        .find_map(|h| header(h, "authorization")?.strip_prefix("Basic "));
    if let Some(b64) = basic {
        let decoded = base64_decode(b64).map(|b| String::from_utf8_lossy(&b).into_owned());
        let decoded = decoded.unwrap_or_else(|| format!("<bad base64 {b64}>"));
        // An empty password reads as not set: the wire cannot tell it from
        // a URL with no password, which the client also answers with one.
        let (user, password) = decoded.split_once(':').unwrap_or((decoded.as_str(), ""));
        rec.username = Some(user.to_string());
        rec.password_set = (!password.is_empty()).then_some(true);
    }
    rec.keys = Some(keys);
    rec
}

/// For a wire row: run both peers and compare the declared fields.
fn rtsp_wire_mismatches(row: &Row, fields: &[String]) -> Vec<String> {
    let observed = rtsp_wire_record(
        &rtsp_run(&row.url, Peer::RefuseUdp),
        &rtsp_run(&row.url, Peer::Challenge),
    );
    fields
        .iter()
        .filter_map(|f| {
            let (want, got) = (row.wire_expect(f), url::field(&observed, f));
            (want != got).then(|| {
                format!(
                    "{} on the wire: {f} expected {want:?}, observed {got:?}",
                    row.label()
                )
            })
        })
        .collect()
}

/// The stable part of the last error a `tcps://` open leaves in a build
/// without `tls`.
const TLS_NOT_BUILT: &str = "TLS feature disabled but URL uses 'tcps://'";

/// The outcome of a `tcps://` row in a build without `tls`, whatever the row
/// states for a `tls` build: refused with `TST_E_TCP_TLS`, and the last
/// error says TLS is not built in. Opening, or a refusal of any other code
/// or text, fails the row.
fn tls_absent_outcome(observed: Option<i32>, last_error: &str) -> Result<(), String> {
    let want = TstError::TcpTls as i32;
    if observed == Some(want) && last_error.contains(TLS_NOT_BUILT) {
        return Ok(());
    }
    Err(format!(
        "built without tls: expected code {want} saying {TLS_NOT_BUILT:?}, observed {}",
        observed.map_or("ok".to_string(), |c| format!("code {c}"))
    ))
}

/// The scheme families the C leg opens; each has its own test (and so its
/// own time budget), and a failure names the family.
const FAMILIES: [&str; 7] = ["srt", "rtp", "rtsp", "udp", "tcp", "hls", "rist"];

/// Run every row of `family` through its C entry point and assert the
/// outcomes; print the family's elapsed time and its slowest rows.
fn run_family(family: &str) {
    let started = Instant::now();
    let corpus = url::load();
    let rows: Vec<&Row> = corpus.url.iter().filter(|r| r.family() == family).collect();
    assert!(!rows.is_empty(), "the corpus has no {family} rows");
    let mut mismatches = Vec::new();
    let mut timings = Vec::new();
    let (mut absent, mut wire_rows) = (0, 0);
    let mut tls: Option<tempfile::TempDir> = None;
    for row in &rows {
        let (entry, _probe) = corpus.entry("c", row);
        if entry == "absent" {
            absent += 1;
            continue;
        }
        let port = if row.needs_port() {
            run_port(entry, row)
        } else {
            0
        };
        let dir = if row.needs_dir() {
            tls.get_or_insert_with(tls_dir).path().display().to_string()
        } else {
            DIR.to_string()
        };
        let row = &row.resolve(port, &dir);
        let row_started = Instant::now();
        let (observed, last_error) = probe_reporting(entry, row);
        let verdict = if row.scheme == "tcps" && !cfg!(feature = "tls") {
            tls_absent_outcome(observed, &last_error)
        } else {
            url::check_outcome_code(row, "c", observed)
        };
        if let Err(why) = verdict {
            mismatches.push(format!("{} via {entry}: {why}: {last_error}", row.label()));
        }
        let shown = row.shown_of_hidden(&last_error);
        if !shown.is_empty() {
            mismatches.push(format!(
                "{} via {entry}: the last error shows {shown:?}: {last_error}",
                row.label()
            ));
        }
        if let Some(fields) = corpus.wire_fields("c", row)
            && !row.expect.is_error()
        {
            wire_rows += 1;
            mismatches.extend(rtsp_wire_mismatches(row, &fields));
        }
        timings.push((row_started.elapsed(), row.label()));
    }
    timings.sort_by(|a, b| b.0.cmp(&a.0));
    let slowest: Vec<String> = timings
        .iter()
        .take(3)
        .map(|(d, l)| format!("{d:?} {l}"))
        .collect();
    eprintln!(
        "url corpus C leg, {family}: {} rows ({absent} absent) in {:?}; slowest: {}",
        rows.len(),
        started.elapsed(),
        slowest.join(" | ")
    );
    if corpus.legs["c"][family].contains_key("wire_schemes") {
        assert!(wire_rows > 0, "no {family} row reached the wire probe");
    }
    assert!(
        mismatches.is_empty(),
        "{} of {} {family} rows ({absent} have no C entry point) differ through C:\n{}",
        mismatches.len(),
        rows.len(),
        mismatches.join("\n")
    );
}

#[test]
fn url_corpus_srt_rows_match_through_c() {
    run_family("srt");
}

#[test]
fn url_corpus_rtp_rows_match_through_c() {
    run_family("rtp");
}

#[test]
fn url_corpus_rtsp_rows_match_through_c() {
    run_family("rtsp");
}

#[test]
fn url_corpus_udp_rows_match_through_c() {
    run_family("udp");
}

#[test]
fn url_corpus_tcp_rows_match_through_c() {
    run_family("tcp");
}

#[test]
fn url_corpus_hls_rows_match_through_c() {
    run_family("hls");
}

#[test]
fn url_corpus_rist_rows_match_through_c() {
    run_family("rist");
}

/// The family tests together cover the corpus: every family with a C entry
/// point has one, and every other row is declared absent for C.
#[test]
fn url_corpus_every_c_row_has_a_family_test() {
    let corpus = url::load();
    let mut uncovered = Vec::new();
    for row in &corpus.url {
        let (entry, _probe) = corpus.entry("c", row);
        if entry != "absent" && !FAMILIES.contains(&row.family()) {
            uncovered.push(row.label());
        }
    }
    for family in FAMILIES {
        if !corpus.url.iter().any(|r| r.family() == family) {
            uncovered.push(format!("{family}: a family test with no rows"));
        }
    }
    assert!(
        uncovered.is_empty(),
        "URL corpus rows no C family test runs:\n{}",
        uncovered.join("\n")
    );
}
