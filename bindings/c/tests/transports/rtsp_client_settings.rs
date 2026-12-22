//! `tst_rtsp_client_builder_media_source`, `tst_rtsp_client_builder_udp_port_range`,
//! `tst_rtsp_client_builder_connect_to` and the RTP receivers' `_get_source_rejected` getters: the setters refuse a
//! bad value with `TST_E_INVALID_CONFIG`, and the settings reach the client. A
//! scripted RTSP server on 127.0.0.1 sets up a UDP session and then sends its
//! media from 127.0.0.2, which the default setting turns away and
//! `TST_RTSP_MEDIA_SOURCE_ANY` takes; the SETUP's `client_port=` lies in the
//! range; a `source=` host name in the SETUP reply that does not resolve is
//! ignored; a client given its address reaches a server whose URL host does not
//! resolve. An `rtp://` receiver pinned by `?source=` counts what a second
//! address sends.
//!
//! The tests that send from 127.0.0.2 run on Linux, which routes every
//! 127.0.0.0/8 address to the loopback. Each waits under one deadline, 10 s
//! (scaled by `TST_TEST_TIMEOUT_SCALE`), inside the network group's 20 s kill;
//! a receive is bounded by the URL's `recv_timeout`, so no wait parks.
#![cfg(feature = "rtp")]

use std::ffi::CString;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tst_core::mpegts::common::Pts90khz;
use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
use tst_test_helpers::listener::has_accepted;
use tstrans::error::{TstError, tst_get_last_error};
use tstrans::event::TstEvent;
use tstrans::handle::TstRtspClientBuilder;
use tstrans::rtp::{
    tst_rtp_demux_receiver_close, tst_rtp_demux_receiver_get_source_rejected,
    tst_rtp_demux_receiver_next_event, tst_rtp_demux_receiver_open, tst_rtp_receiver_close,
    tst_rtp_receiver_get_source_rejected, tst_rtp_receiver_recv_ts, tst_rtp_recv_open,
};
use tstrans::{
    TstRtspMediaSource, tst_rtsp_client_builder_connect, tst_rtsp_client_builder_connect_to,
    tst_rtsp_client_builder_free, tst_rtsp_client_builder_keepalive,
    tst_rtsp_client_builder_media_source, tst_rtsp_client_builder_transport_pref,
    tst_rtsp_client_builder_udp_port_range, tst_rtsp_session_into_demux_receiver,
    tst_rtsp_session_play, tst_rtsp_session_teardown_and_free,
};

use crate::common::{last_error_msg, scaled, ts_null_packet};
use crate::rtsp_client_connect::builder;

const SDP: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=settings\r\nt=0 0\r\n\
                   a=control:*\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n";
const SECOND: &str = "127.0.0.2";
const INVALID: i32 = TstError::InvalidConfig as i32;

fn deadline() -> Instant {
    Instant::now() + scaled(Duration::from_secs(10))
}

fn media_source(b: *mut TstRtspClientBuilder, kind: i32, ip: Option<&str>) -> i32 {
    let ip = ip.map(|s| CString::new(s).unwrap());
    unsafe {
        tst_rtsp_client_builder_media_source(
            b,
            kind,
            ip.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
        )
    }
}

// ---------------------------------------------------------------------------
// The setters refuse a bad value
// ---------------------------------------------------------------------------

#[test]
fn media_source_setter_accepts_the_three_kinds_and_refuses_a_missing_ip() {
    assert_eq!(TstRtspMediaSource::SetupReply as i32, 0);
    assert_eq!(TstRtspMediaSource::Ip as i32, 1);
    assert_eq!(TstRtspMediaSource::Any as i32, 2);
    let b = builder("rtsp://127.0.0.1:554/live");
    assert_eq!(media_source(b, 0, None), 0, "{}", last_error_msg());
    assert_eq!(media_source(b, 2, None), 0, "{}", last_error_msg());
    assert_eq!(
        media_source(b, 1, Some("127.0.0.2")),
        0,
        "{}",
        last_error_msg()
    );
    assert_eq!(
        media_source(b, 1, Some("2001:db8::7")),
        0,
        "{}",
        last_error_msg()
    );
    for (kind, ip) in [
        (1, None),
        (1, Some("cam.lan")),
        (1, Some("10.0.0.5:554")),
        (3, None),
        (-1, None),
    ] {
        assert_eq!(media_source(b, kind, ip), INVALID, "kind {kind} ip {ip:?}");
        assert_eq!(unsafe { tst_get_last_error() }, INVALID);
    }
    assert_eq!(media_source(std::ptr::null_mut(), 2, None), INVALID);
    unsafe { tst_rtsp_client_builder_free(b) };
}

/// An address no datagram can come from (unspecified, multicast,
/// broadcast, also written IPv4-mapped) is refused where it is set, by the
/// rule the client's connect refuses it by.
#[test]
fn media_source_setter_refuses_an_address_no_datagram_can_come_from() {
    let b = builder("rtsp://127.0.0.1:554/live");
    for ip in [
        "0.0.0.0",
        "::",
        "239.1.1.1",
        "ff15::1",
        "255.255.255.255",
        "::ffff:255.255.255.255",
        "::ffff:0.0.0.0",
    ] {
        assert_eq!(media_source(b, 1, Some(ip)), INVALID, "{ip}");
        assert_eq!(unsafe { tst_get_last_error() }, INVALID);
        assert!(
            last_error_msg().contains("no datagram can come from"),
            "{ip}: {}",
            last_error_msg()
        );
    }
    for ip in ["127.0.0.2", "::1", "10.0.0.5"] {
        assert_eq!(
            media_source(b, 1, Some(ip)),
            0,
            "{ip}: {}",
            last_error_msg()
        );
    }
    unsafe { tst_rtsp_client_builder_free(b) };
}

#[test]
fn udp_port_range_setter_refuses_an_empty_range() {
    let b = builder("rtsp://127.0.0.1:554/live");
    for (lo, hi) in [(0, 10), (10, 5), (5005, 5006), (5004, 5004), (65535, 65535)] {
        assert_eq!(
            unsafe { tst_rtsp_client_builder_udp_port_range(b, lo, hi) },
            INVALID,
            "{lo}-{hi}"
        );
        assert!(
            last_error_msg().contains("udp port range"),
            "{}",
            last_error_msg()
        );
    }
    // 5006 and 5007 are the one pair of the second range.
    for (lo, hi) in [(5004, 5019), (5005, 5007), (65534, 65535)] {
        assert_eq!(
            unsafe { tst_rtsp_client_builder_udp_port_range(b, lo, hi) },
            0,
            "{lo}-{hi}"
        );
    }
    assert_eq!(
        unsafe { tst_rtsp_client_builder_udp_port_range(std::ptr::null_mut(), 5004, 5019) },
        INVALID
    );
    unsafe { tst_rtsp_client_builder_free(b) };
}

/// Calls the setter with `addrs`, a `None` entry being NULL.
fn connect_to(b: *mut TstRtspClientBuilder, addrs: &[Option<&str>]) -> i32 {
    let texts: Vec<Option<CString>> = addrs
        .iter()
        .map(|a| a.map(|s| CString::new(s).unwrap()))
        .collect();
    let ptrs: Vec<*const std::os::raw::c_char> = texts
        .iter()
        .map(|t| t.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()))
        .collect();
    unsafe { tst_rtsp_client_builder_connect_to(b, ptrs.as_ptr(), ptrs.len()) }
}

#[test]
fn connect_to_setter_refuses_what_it_would_not_dial() {
    let b = builder("rtsp://127.0.0.1:554/live");
    let good = Some("127.0.0.1");
    for (addrs, text) in [
        (&[][..], "empty"),
        (&[good, None], "addrs[1] is null"),
        (&[Some("cam.lan")], "not an IPv4 or IPv6 address literal"),
        (
            &[Some("10.0.0.5:554")],
            "not an IPv4 or IPv6 address literal",
        ),
        (&[Some("010.0.0.1")], "not an IPv4 or IPv6 address literal"),
        (&[Some("fe80::1%2")], "not an IPv4 or IPv6 address literal"),
        (&[good, Some("0.0.0.0")], "names no single host"),
        (&[Some("ff02::1")], "names no single host"),
        (&[Some("::ffff:255.255.255.255")], "names no single host"),
    ] {
        assert_eq!(connect_to(b, addrs), INVALID, "{addrs:?}");
        assert_eq!(unsafe { tst_get_last_error() }, INVALID);
        assert!(
            last_error_msg().contains(text),
            "{addrs:?}: {}",
            last_error_msg()
        );
    }
    assert_eq!(
        unsafe { tst_rtsp_client_builder_connect_to(b, std::ptr::null(), 1) },
        INVALID
    );
    assert!(
        last_error_msg().contains("addrs is null"),
        "{}",
        last_error_msg()
    );
    assert_eq!(connect_to(std::ptr::null_mut(), &[good]), INVALID);
    assert_eq!(
        connect_to(b, &[good, Some("2001:db8::7")]),
        0,
        "{}",
        last_error_msg()
    );
    unsafe { tst_rtsp_client_builder_free(b) };
}

/// `camera.invalid` (RFC 2606's reserved name) resolves nowhere, so the
/// session proves the name was not looked up; a refused list after the good
/// one leaves it in place.
#[test]
fn a_given_address_is_dialled_and_the_urls_host_stays_in_the_request() {
    let server = UdpSessionServer::start("", UdpSocket::bind("127.0.0.1:0").unwrap());
    let url = format!("rtsp://camera.invalid:{}/live", server.port);
    let b = builder(&url);
    unsafe {
        tst_rtsp_client_builder_transport_pref(b, 1);
        tst_rtsp_client_builder_keepalive(b, false);
    }
    assert_eq!(
        connect_to(b, &[Some("127.0.0.1")]),
        0,
        "{}",
        last_error_msg()
    );
    assert_eq!(connect_to(b, &[]), INVALID);
    let session = unsafe { tst_rtsp_client_builder_connect(b) };
    assert!(!session.is_null(), "{}", last_error_msg());
    unsafe { tst_rtsp_session_teardown_and_free(session) };
    let first = server.requests().remove(0);
    assert!(first.starts_with(&format!("DESCRIBE {url} ")), "{first}");
}

/// The host resolves, and to an address that would answer: the dial ends at
/// the list all the same.
#[test]
fn a_host_that_resolves_is_not_dialled_after_the_given_addresses_fail() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    for host in ["127.0.0.1", "localhost"] {
        let b = builder(&format!("rtsp://{host}:{port}/live"));
        assert_eq!(connect_to(b, &[Some("::1")]), 0, "{}", last_error_msg());
        let session = unsafe { tst_rtsp_client_builder_connect(b) };
        assert!(session.is_null(), "{host}: connected");
        assert_eq!(
            unsafe { tst_get_last_error() },
            TstError::RtspIo as i32,
            "{host}: {}",
            last_error_msg()
        );
    }
    assert!(!has_accepted(&l));
}

// ---------------------------------------------------------------------------
// The getters count what a pin turned away
// ---------------------------------------------------------------------------

/// One RTP/MP2T datagram (payload type 33) of seven null TS packets.
fn null_datagram() -> Vec<u8> {
    let mut d = vec![0x80, 33, 0, 1, 0, 0, 0, 0, 0, 0x5E, 0x77, 0x71];
    for _ in 0..7 {
        d.extend_from_slice(&ts_null_packet());
    }
    d
}

/// A socket bound to 127.0.0.2, or `None` (with the reason printed) where that
/// address cannot be bound; never on Linux.
fn second_address() -> Option<UdpSocket> {
    match UdpSocket::bind((SECOND, 0)) {
        Ok(s) => Some(s),
        Err(e) if cfg!(target_os = "linux") => panic!("{SECOND} cannot be bound on Linux: {e}"),
        Err(e) => {
            eprintln!("skipped: {SECOND} cannot be bound here ({e})");
            None
        }
    }
}

/// Opens an `rtp://127.0.0.1:<port>?source=127.0.0.1&recv_timeout=100`
/// handle through `open`, on fresh ports until one opens (its RTCP companion
/// takes `port + 1`, which another process may hold). Returns it and its port.
fn open_pinned<T>(open: impl Fn(*const std::os::raw::c_char) -> *mut T) -> (*mut T, u16) {
    for _ in 0..20 {
        let port = crate::common_net::free_udp_port();
        let url = CString::new(format!(
            "rtp://127.0.0.1:{port}?source=127.0.0.1&recv_timeout=100"
        ))
        .unwrap();
        let h = open(url.as_ptr());
        if !h.is_null() {
            return (h, port);
        }
    }
    panic!("no rtp:// receiver opened: {}", last_error_msg());
}

/// Sends from 127.0.0.2 and reads through `recv` until `rejected` counts 3.
fn counts_what_the_second_address_sends<T>(
    h: *mut T,
    port: u16,
    recv: impl Fn(*mut T) -> i32,
    rejected: unsafe extern "C" fn(*mut T, *mut u64) -> i32,
) {
    let Some(second) = second_address() else {
        return;
    };
    let read = |h: *mut T| {
        let mut n = u64::MAX;
        assert_eq!(unsafe { rejected(h, &mut n) }, 0, "{}", last_error_msg());
        n
    };
    assert_eq!(read(h), 0);
    let until = deadline();
    while read(h) < 3 {
        assert!(
            Instant::now() < until,
            "rejected {} of the datagrams from {SECOND}",
            read(h)
        );
        second
            .send_to(&null_datagram(), ("127.0.0.1", port))
            .unwrap();
        // Bounded by the URL's recv_timeout: nothing from 127.0.0.2 passes.
        assert_ne!(recv(h), 0, "a receive returned data from {SECOND}");
    }
    let mut n = 0u64;
    assert_eq!(unsafe { rejected(std::ptr::null_mut(), &mut n) }, INVALID);
    assert_eq!(unsafe { rejected(h, std::ptr::null_mut()) }, INVALID);
}

#[test]
fn an_rtp_receiver_counts_rejected_sources() {
    let (h, port) = open_pinned(|url| unsafe { tst_rtp_recv_open(url) });
    let recv = |h| {
        let mut buf = [0u8; 7 * 188];
        let mut n = 0usize;
        unsafe { tst_rtp_receiver_recv_ts(h, buf.as_mut_ptr(), buf.len(), &mut n) }
    };
    counts_what_the_second_address_sends(h, port, recv, tst_rtp_receiver_get_source_rejected);
    unsafe { tst_rtp_receiver_close(h) };
}

#[test]
fn an_rtp_demux_receiver_counts_rejected_sources() {
    let (h, port) =
        open_pinned(|url| unsafe { tst_rtp_demux_receiver_open(url, std::ptr::null()) });
    let recv = |h| {
        let mut ev = TstEvent::default();
        unsafe { tst_rtp_demux_receiver_next_event(h, &mut ev) }
    };
    counts_what_the_second_address_sends(h, port, recv, tst_rtp_demux_receiver_get_source_rejected);
    unsafe { tst_rtp_demux_receiver_close(h) };
}

// ---------------------------------------------------------------------------
// The settings reach the client: a scripted server
// ---------------------------------------------------------------------------

/// RTP/MP2T datagrams of a muxed stream (PAT, PMT, H.264 on PID 0x1011),
/// seven TS packets each.
fn stream_datagrams() -> Vec<Vec<u8>> {
    let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
    prog.add_video(0x1011, VideoCodec::H264);
    let mut cfg = MuxerConfig::builder();
    cfg.add_program(prog.build());
    let mut mux = tst_core::mpegts::mux::Muxer::new(cfg.build().unwrap()).expect("muxer");
    let mut ts = Vec::new();
    let mut buf = [0u8; 188 * 32];
    for i in 0..8i64 {
        let au = [0u8, 0, 0, 1, 0x65, 0xbb, 0xbb, 0xbb];
        mux.push_video(&au, Pts90khz::new(i * 3000), true)
            .expect("push AU");
        loop {
            let got = mux.pull(&mut buf);
            if got == 0 {
                break;
            }
            ts.extend_from_slice(&buf[..got]);
        }
    }
    ts.chunks(7 * 188)
        .enumerate()
        .map(|(seq, chunk)| {
            let mut d = vec![0x80u8, 33];
            d.extend_from_slice(&(seq as u16).to_be_bytes());
            d.extend_from_slice(&(seq as u32 * 3000).to_be_bytes());
            d.extend_from_slice(&0x0005_E771u32.to_be_bytes());
            d.extend_from_slice(chunk);
            d
        })
        .collect()
}

/// The value of header `name` (case-insensitive) in a request head.
fn field<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

/// A one-connection RTSP server on 127.0.0.1 that answers OPTIONS, DESCRIBE
/// (one MP2T track), SETUP (the client's own Transport followed by
/// `reply_extra`), PLAY and TEARDOWN, and records every request head. From the
/// PLAY on it sends the stream's datagrams, over and over, from `media` to the
/// RTP port the SETUP asked for.
struct UdpSessionServer {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl UdpSessionServer {
    fn start(reply_extra: &'static str, media: UdpSocket) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (record, halt) = (Arc::clone(&requests), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            let Ok((sock, _)) = listener.accept() else {
                return;
            };
            sock.set_read_timeout(Some(scaled(Duration::from_secs(10))))
                .unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut out = sock;
            let mut sender: Option<JoinHandle<()>> = None;
            let mut media = Some(media);
            let mut rtp_port = 0u16;
            loop {
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => {
                            halt.store(true, Ordering::SeqCst);
                            if let Some(s) = sender.take() {
                                let _ = s.join();
                            }
                            return;
                        }
                        Ok(_) if line == "\r\n" => break,
                        Ok(_) => head.push_str(&line),
                    }
                }
                record.lock().unwrap().push(head.clone());
                let method = head.split(' ').next().unwrap_or_default().to_owned();
                let extra = match method.as_str() {
                    "DESCRIBE" => format!(
                        "Content-Type: application/sdp\r\nContent-Length: {}\r\n",
                        SDP.len()
                    ),
                    "SETUP" => {
                        let transport = field(&head, "transport").unwrap_or_default().to_owned();
                        rtp_port = transport
                            .split_once("client_port=")
                            .and_then(|(_, p)| p.split(['-', ';']).next())
                            .and_then(|p| p.parse().ok())
                            .unwrap_or(0);
                        format!(
                            "Session: DEADBEEF;timeout=60\r\nTransport: {transport}{reply_extra}\r\n"
                        )
                    }
                    "PLAY" | "TEARDOWN" => "Session: DEADBEEF\r\n".to_owned(),
                    _ => String::new(),
                };
                let body = if method == "DESCRIBE" { SDP } else { "" };
                let cseq = field(&head, "cseq").unwrap_or("1").to_owned();
                if out
                    .write_all(
                        format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{extra}\r\n{body}").as_bytes(),
                    )
                    .is_err()
                {
                    return;
                }
                if method == "PLAY"
                    && rtp_port != 0
                    && let Some(media) = media.take()
                {
                    let halt = Arc::clone(&halt);
                    sender = Some(std::thread::spawn(move || {
                        let datagrams = stream_datagrams();
                        while !halt.load(Ordering::SeqCst) {
                            for d in &datagrams {
                                let _ = media.send_to(d, ("127.0.0.1", rtp_port));
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }));
                }
            }
        });
        Self {
            port,
            requests,
            stop,
            thread: Some(thread),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    /// A UDP-forced, keepalive-off builder for this server; a receive on the
    /// receiver it becomes is bounded to 100 ms.
    fn udp_builder(&self) -> *mut TstRtspClientBuilder {
        let b = builder(&format!(
            "rtsp://127.0.0.1:{}/live?recv_timeout=100",
            self.port
        ));
        unsafe {
            tst_rtsp_client_builder_transport_pref(b, 1);
            tst_rtsp_client_builder_keepalive(b, false);
        }
        b
    }
}

impl Drop for UdpSessionServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Ends the accept of a server no client reached.
        drop(TcpStream::connect(("127.0.0.1", self.port)));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Plays a UDP session whose SETUP reply ends in `reply_extra` and whose
/// every datagram comes from 127.0.0.2, with the media source `kind`
/// (`None`: the setter not called), and returns whether an event was handed
/// out and what the receiver turned away, read when either `rejected >= 3`
/// or an event arrived.
fn play_from_the_second_address(
    reply_extra: &'static str,
    kind: Option<(i32, Option<&str>)>,
) -> Option<(bool, u64)> {
    let media = second_address()?;
    let server = UdpSessionServer::start(reply_extra, media);
    let b = server.udp_builder();
    if let Some((kind, ip)) = kind {
        assert_eq!(media_source(b, kind, ip), 0, "{}", last_error_msg());
    }
    let session = unsafe { tst_rtsp_client_builder_connect(b) };
    assert!(!session.is_null(), "{}", last_error_msg());
    assert_eq!(
        unsafe { tst_rtsp_session_play(session) },
        0,
        "{}",
        last_error_msg()
    );
    let rx = unsafe { tst_rtsp_session_into_demux_receiver(session, std::ptr::null()) };
    assert!(!rx.is_null(), "{}", last_error_msg());
    let until = deadline();
    let mut ev = TstEvent::default();
    let mut rejected = 0u64;
    let delivered = loop {
        if unsafe { tst_rtp_demux_receiver_next_event(rx, &mut ev) } == 0 {
            break true;
        }
        assert_eq!(
            unsafe { tst_rtp_demux_receiver_get_source_rejected(rx, &mut rejected) },
            0
        );
        if rejected >= 3 {
            break false;
        }
        assert!(
            Instant::now() < until,
            "neither an event nor 3 rejected: {}",
            last_error_msg()
        );
    };
    assert_eq!(
        unsafe { tst_rtp_demux_receiver_get_source_rejected(rx, &mut rejected) },
        0
    );
    unsafe { tst_rtp_demux_receiver_close(rx) };
    drop(server);
    Some((delivered, rejected))
}

#[test]
fn media_from_another_address_is_turned_away_by_default() {
    for kind in [None, Some((TstRtspMediaSource::SetupReply as i32, None))] {
        let Some((delivered, rejected)) = play_from_the_second_address("", kind) else {
            return;
        };
        assert!(
            !delivered,
            "{kind:?}: an event from {SECOND} was handed out"
        );
        assert!(rejected >= 3, "{kind:?}: rejected {rejected}");
    }
}

#[test]
fn media_source_any_or_its_ip_takes_media_from_another_address() {
    for kind in [
        (TstRtspMediaSource::Any as i32, None),
        (TstRtspMediaSource::Ip as i32, Some(SECOND)),
    ] {
        let Some((delivered, rejected)) = play_from_the_second_address("", Some(kind)) else {
            return;
        };
        assert!(delivered, "{kind:?}: no event from {SECOND}");
        assert_eq!(rejected, 0, "{kind:?}");
    }
}

/// `source=media.invalid` (RFC 2606's reserved name) cannot resolve: the
/// name is ignored, the connect succeeds and the session takes media from
/// the server's address alone, so what 127.0.0.2 sends is turned away.
#[test]
fn an_unresolvable_source_host_is_ignored_and_the_servers_address_pinned() {
    let Some((delivered, rejected)) = play_from_the_second_address(";source=media.invalid", None)
    else {
        return;
    };
    assert!(!delivered, "an event from {SECOND} was handed out");
    assert!(rejected >= 3, "rejected {rejected}");
}

#[test]
fn the_udp_port_range_reaches_the_setup() {
    // Below the kernel's ephemeral ports, so a port the operating system
    // picked never lands in the range.
    let (lo, hi) = (21200u16, 21231u16);
    let server = UdpSessionServer::start("", UdpSocket::bind("127.0.0.1:0").unwrap());
    let b = server.udp_builder();
    assert_eq!(
        unsafe { tst_rtsp_client_builder_udp_port_range(b, lo, hi) },
        0,
        "{}",
        last_error_msg()
    );
    let session = unsafe { tst_rtsp_client_builder_connect(b) };
    assert!(!session.is_null(), "{}", last_error_msg());
    let setup = server
        .requests()
        .into_iter()
        .find(|r| r.starts_with("SETUP "))
        .expect("a SETUP");
    unsafe { tst_rtsp_session_teardown_and_free(session) };
    let transport = field(&setup, "transport").unwrap_or_default();
    let ports = transport
        .split_once("client_port=")
        .map(|(_, p)| p.split(';').next().unwrap())
        .unwrap();
    let (rtp, rtcp) = ports.split_once('-').unwrap();
    let (rtp, rtcp): (u16, u16) = (rtp.parse().unwrap(), rtcp.parse().unwrap());
    assert!(
        lo <= rtp && rtcp <= hi && rtp % 2 == 0 && rtcp == rtp + 1,
        "{transport}"
    );
}
