//! RTCP from a session's peer. A TCP-interleaved PLAY reader that sends
//! RTCP receiver reports as `$` frames on its RTCP channel (RFC 7826 §14;
//! live555, GStreamer rtspsrc and VLC all do when forced to TCP) must keep
//! its session: the next RTSP request is answered 200, not 413. Before the
//! fix only publisher sessions drained `$` frames; a reader's RR bytes
//! stayed at the buffer head and were framed as non-UTF-8 RTSP headers.
//!
//! RTCP is also liveness (RFC 7826 §10.5): a reader's reports keep its
//! session past the idle bound on either transport, a UDP reader's only when
//! they come from the control connection's IP, walk whole, open with a
//! report and report on the session's own source; a UDP publisher's sender
//! or receiver reports keep its session too, but not past its publish idle
//! timeout, which counts media alone.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use tst_rtp::rtcp::{ReceiverReport, ReportBlock, SdesPacket, SenderReport};
use tst_rtp::{RtspServer, RtspServerBuilder};

use crate::fixtures::raw_rtsp::scaled;
use crate::fixtures::raw_rtsp::{header, make_muxer_cfg, request, session_id};
use crate::fixtures::raw_rtsp_publisher::{RawPublisher, SDP_MP2T, sr_packet};

/// The RTCP channel of an `interleaved=A-B` Transport answer.
fn rtcp_channel_of(transport: &str) -> u8 {
    let pair = transport
        .split("interleaved=")
        .nth(1)
        .expect("interleaved= in Transport");
    let (_rtp, rest) = pair.split_once('-').expect("A-B pair");
    rest.chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .expect("channel number")
}

#[test]
fn a_tcp_reader_that_sends_rtcp_receiver_reports_keeps_its_session() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let _mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().expect("bound").port();

    let mut tcp = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    let setup = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert!(setup.starts_with("RTSP/1.0 200"), "{setup}");
    let sid = session_id(&setup);
    let rtcp_ch = rtcp_channel_of(header(&setup, "Transport"));
    let play = request(
        &mut tcp,
        &format!("PLAY rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 2\r\nSession: {sid}\r\n\r\n"),
    );
    assert!(play.starts_with("RTSP/1.0 200"), "{play}");

    // RFC 3550 §6.4.2 receiver report with no report blocks: V=2 RC=0
    // PT=201 length=1 (8 bytes), SSRC 0xDEADBEEF — framed per RFC 7826 §14.
    let rr = [0x80u8, 0xC9, 0x00, 0x01, 0xDE, 0xAD, 0xBE, 0xEF];
    let mut frame = vec![b'$', rtcp_ch, 0, rr.len() as u8];
    frame.extend_from_slice(&rr);
    tcp.write_all(&frame).expect("write RR");

    // The reader's keepalive. Before the fix: `RTSP/1.0 413` + FIN.
    let ping = request(
        &mut tcp,
        &format!(
            "OPTIONS rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 3\r\nSession: {sid}\r\n\r\n"
        ),
    );
    assert!(
        ping.starts_with("RTSP/1.0 200"),
        "a reader that sent one RTCP receiver report was answered: {ping}"
    );
    let _ = server.stop();
}

/// A started server with the mount `/live` and the publish mount `/pub`,
/// whose sessions time out after 1 s: the idle bound after SETUP is then
/// 1 s + max(0.5 s, 2 s) = 3 s.
fn short_timeout_server() -> (RtspServer, u16) {
    let mut b = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
    b.session_timeout(Duration::from_secs(1));
    let server = b.build().unwrap();
    server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    (server, port)
}

/// The idle bound of [`short_timeout_server`]'s sessions.
const BOUND: Duration = Duration::from_secs(3);

/// How often the tests below send their RTCP.
const TICK: Duration = Duration::from_millis(250);

/// `key=value` out of a `Transport` header value.
fn transport_param<'a>(transport: &'a str, key: &str) -> &'a str {
    transport
        .split(';')
        .find_map(|p| p.trim().strip_prefix(key)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("{key} in {transport}"))
}

/// An RR from `reporter` with one report block per SSRC in `on`, then an
/// SDES: the compound a receiver sends (RFC 3550 §6.1).
fn report_on(reporter: u32, on: &[u32]) -> Vec<u8> {
    let mut v = ReceiverReport {
        ssrc: reporter,
        report_blocks: on.iter().map(|&ssrc| block(ssrc)).collect(),
    }
    .encode()
    .unwrap();
    v.extend(
        SdesPacket {
            ssrc: reporter,
            cname: "reader@127.0.0.1".into(),
        }
        .encode()
        .unwrap(),
    );
    v
}

fn block(ssrc: u32) -> ReportBlock {
    ReportBlock {
        ssrc,
        fraction_lost: 0,
        cumulative_lost: 0,
        extended_highest_seq: 1,
        jitter: 0,
        last_sr: 0,
        delay_since_last_sr: 0,
    }
}

/// Whether the server has closed `tcp`, read without waiting.
fn closed(tcp: &mut TcpStream) -> bool {
    tcp.set_nonblocking(true).unwrap();
    let mut buf = [0u8; 4096];
    let gone = loop {
        match tcp.read(&mut buf) {
            Ok(0) => break true,
            Ok(_) => {} // a stray frame or reply; read on
            Err(e) if e.kind() == ErrorKind::WouldBlock => break false,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                ) =>
            {
                break true;
            }
            Err(e) => panic!("unexpected read error: {e}"),
        }
    };
    tcp.set_nonblocking(false).unwrap();
    gone
}

/// A UDP reader of `/live` that has played: its control connection, the
/// server's RTCP port and the session's SSRC from the SETUP reply, and the
/// socket its reports come from.
struct UdpReader {
    tcp: TcpStream,
    port: u16,
    sid: String,
    cseq: u32,
    server_rtp: u16,
    server_rtcp: u16,
    ssrc: u32,
    rtcp: UdpSocket,
    rtp: UdpSocket,
    /// When the server answered the last request: the idle bound runs from
    /// there while nothing else keeps the session.
    answered: Instant,
}

impl UdpReader {
    fn play(port: u16) -> Self {
        let mut reader = Self::set_up(port);
        reader.in_session("PLAY");
        reader
    }

    /// A reader of `/live` that has set up and not played.
    fn set_up(port: u16) -> Self {
        let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
        tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
            .unwrap();
        let mut reader = Self {
            tcp,
            port,
            sid: String::new(),
            cseq: 0,
            server_rtp: 0,
            server_rtcp: 0,
            ssrc: 0,
            rtcp: UdpSocket::bind("127.0.0.1:0").unwrap(),
            rtp: UdpSocket::bind("127.0.0.1:0").unwrap(),
            answered: Instant::now(),
        };
        reader.setup();
        reader
    }

    /// A UDP SETUP of `/live` on this connection: a new session, its
    /// server ports and its SSRC.
    fn setup(&mut self) {
        self.cseq += 1;
        let setup = request(
            &mut self.tcp,
            &format!(
                "SETUP rtsp://127.0.0.1:{}/live/trackID=0 RTSP/1.0\r\nCSeq: {}\r\n\
                 Transport: RTP/AVP;unicast;client_port={}-{}\r\n\r\n",
                self.port,
                self.cseq,
                self.rtp.local_addr().unwrap().port(),
                // Only the RTP port is sent to; the reports' source port is
                // not checked.
                self.rtp.local_addr().unwrap().port().saturating_add(1)
            ),
        );
        assert!(setup.starts_with("RTSP/1.0 200"), "{setup}");
        let transport = header(&setup, "Transport");
        let (a, b) = transport_param(transport, "server_port")
            .split_once('-')
            .unwrap();
        self.sid = session_id(&setup);
        self.server_rtp = a.parse().unwrap();
        self.server_rtcp = b.parse().unwrap();
        self.ssrc = u32::from_str_radix(transport_param(transport, "ssrc"), 16).unwrap();
        self.answered = Instant::now();
    }

    /// `method` on `/live` in this reader's session; asserts a 200.
    fn in_session(&mut self, method: &str) {
        self.cseq += 1;
        let r = request(
            &mut self.tcp,
            &format!(
                "{method} rtsp://127.0.0.1:{}/live RTSP/1.0\r\nCSeq: {}\r\nSession: {}\r\n\r\n",
                self.port, self.cseq, self.sid
            ),
        );
        assert!(r.starts_with("RTSP/1.0 200"), "{method}: {r}");
        self.answered = Instant::now();
    }

    /// Send `datagram` from the reader's RTCP socket to the server's.
    fn report(&self, datagram: &[u8]) {
        self.rtcp
            .send_to(datagram, ("127.0.0.1", self.server_rtcp))
            .unwrap();
    }
}

/// Run `tick` every [`TICK`] until `done` says so or the connection
/// closes; returns when it closed, if it did. Panics after `give_up`.
fn watch(
    tcp: &mut TcpStream,
    give_up: Duration,
    mut tick: impl FnMut(),
    mut done: impl FnMut() -> bool,
) -> Option<Instant> {
    let t0 = Instant::now();
    loop {
        if closed(tcp) {
            return Some(Instant::now());
        }
        if done() {
            return None;
        }
        assert!(t0.elapsed() < give_up, "nothing decided within {give_up:?}");
        tick();
        std::thread::sleep(TICK);
    }
}

/// RFC 7826 §10.5: the RTCP message proves liveness. A UDP reader that
/// sends nothing but receiver reports on its session's source keeps the
/// session for twice the idle bound, and is reaped at the bound once the
/// reports stop. Before, nothing read the reader's RTCP port and the
/// session was closed at the bound.
#[test]
fn a_udp_reader_that_sends_only_receiver_reports_keeps_its_session_until_they_stop() {
    let (server, port) = short_timeout_server();
    let mut r = UdpReader::play(port);
    let report = report_on(0x1234_5678, &[r.ssrc]);
    let until = r.answered + 2 * BOUND;
    let closed_at = watch(
        &mut r.tcp.try_clone().unwrap(),
        2 * BOUND + scaled(Duration::from_secs(10)),
        || r.report(&report),
        || Instant::now() >= until,
    );
    assert!(
        closed_at.is_none(),
        "closed {:?} after PLAY while its receiver reports kept coming (bound {BOUND:?})",
        closed_at.map(|t| t - r.answered)
    );
    let stopped = Instant::now();
    let closed_at = watch(
        &mut r.tcp,
        BOUND + scaled(Duration::from_secs(10)),
        || {},
        || false,
    )
    .expect("watch returns only at the close");
    let after = closed_at - stopped;
    assert!(
        after >= BOUND - TICK - Duration::from_millis(300),
        "closed {after:?} after the last report, before the bound {BOUND:?}"
    );
    let _ = server.stop();
}

/// A receiver report may carry 31 report blocks (its report count is five
/// bits): one of about 800 bytes whose block on the session's source comes
/// last keeps the session as a short one does.
#[test]
fn a_udp_readers_report_of_thirty_one_blocks_keeps_its_session() {
    let (server, port) = short_timeout_server();
    let r = UdpReader::play(port);
    let mut on: Vec<u32> = (1..=30).map(|i| 0x0BAD_0000 + i).collect();
    on.push(r.ssrc);
    let report = report_on(0x1234_5678, &on);
    assert!(report.len() > 750, "{}", report.len());
    let until = r.answered + 2 * BOUND;
    let closed_at = watch(
        &mut r.tcp.try_clone().unwrap(),
        2 * BOUND + scaled(Duration::from_secs(10)),
        || r.report(&report),
        || Instant::now() >= until,
    );
    assert!(
        closed_at.is_none(),
        "closed {:?} after PLAY while its {}-byte reports kept coming (bound {BOUND:?})",
        closed_at.map(|t| t - r.answered),
        report.len()
    );
    let _ = server.stop();
}

/// Where a class's datagram goes, and from where.
#[derive(Clone, Copy)]
enum Path {
    /// From the reader's IP to the server's RTCP port.
    Rtcp,
    /// From the reader's IP to the server's RTP port, which is never read.
    Rtp,
    /// From 127.0.0.2, another IP than the control connection's.
    Stranger,
}

/// R5's input classes, each on its own UDP reader session of one server,
/// one datagram a class every 250 ms: a report on the session's source
/// behind an empty one, or from a sender report, keeps its session for twice
/// the idle bound; every other class is reaped at the bound, never before
/// (a receive error ends no session).
#[test]
fn only_a_whole_report_on_the_sessions_source_from_the_readers_ip_keeps_a_udp_reader() {
    let (server, port) = short_timeout_server();
    // Only Linux answers on all of 127.0.0.0/8 by default.
    let stranger = match UdpSocket::bind("127.0.0.2:0") {
        Ok(s) => Some(s),
        Err(e) => {
            if cfg!(target_os = "linux") {
                panic!("bind 127.0.0.2: {e}");
            }
            eprintln!("the class from 127.0.0.2 is not run here: {e}");
            None
        }
    };
    /// An RR from SSRC 7 with one block per SSRC in `on`, alone.
    fn rr_on(on: &[u32]) -> Vec<u8> {
        ReceiverReport {
            ssrc: 7,
            report_blocks: on.iter().map(|&s| block(s)).collect(),
        }
        .encode()
        .unwrap()
    }
    type Make = Box<dyn Fn(u32) -> Vec<u8>>;
    let classes: Vec<(&str, bool, Path, Make)> = vec![
        (
            "an RR on our source behind an RR without blocks",
            true,
            Path::Rtcp,
            Box::new(|ssrc| [rr_on(&[]), rr_on(&[ssrc])].concat()),
        ),
        (
            "an SR on our source with its SDES",
            true,
            Path::Rtcp,
            Box::new(|ssrc| {
                let mut v = SenderReport {
                    ssrc: 7,
                    ntp_timestamp: 1,
                    rtp_timestamp: 2,
                    sender_packet_count: 3,
                    sender_octet_count: 4,
                    report_blocks: vec![block(ssrc)],
                }
                .encode()
                .unwrap();
                v.extend(&report_on(7, &[])[8..]);
                v
            }),
        ),
        (
            "ffmpeg's RR without blocks, SSRC 0",
            false,
            Path::Rtcp,
            Box::new(|_| vec![0x80, 0xC9, 0x00, 0x01, 0, 0, 0, 0]),
        ),
        (
            "an RR without blocks with its SDES",
            false,
            Path::Rtcp,
            Box::new(|_| report_on(7, &[])),
        ),
        (
            "an RR on another source",
            false,
            Path::Rtcp,
            Box::new(|ssrc| report_on(7, &[ssrc ^ 1])),
        ),
        (
            "junk after the report on our source",
            false,
            Path::Rtcp,
            Box::new(|ssrc| [report_on(7, &[ssrc]), vec![0xFF; 8]].concat()),
        ),
        (
            "a truncated last member",
            false,
            Path::Rtcp,
            Box::new(|ssrc| {
                let v = report_on(7, &[ssrc]);
                v[..v.len() - 4].to_vec()
            }),
        ),
        (
            "an SDES before the report on our source",
            false,
            Path::Rtcp,
            Box::new(|ssrc| {
                let v = report_on(7, &[ssrc]);
                let rr = 8 + 24;
                [&v[rr..], &v[..rr]].concat()
            }),
        ),
        (
            "a pad count of 0 on the report on our source",
            false,
            Path::Rtcp,
            Box::new(|ssrc| {
                let mut v = rr_on(&[ssrc]);
                v[0] |= 0x20;
                v[3] += 1;
                v.extend([0, 0, 0, 0]);
                v
            }),
        ),
        (
            "version 3",
            false,
            Path::Rtcp,
            Box::new(|ssrc| {
                let mut v = report_on(7, &[ssrc]);
                v[0] = (v[0] & 0x3F) | 0xC0;
                v
            }),
        ),
        (
            "a zero-length datagram",
            false,
            Path::Rtcp,
            Box::new(|_| Vec::new()),
        ),
        (
            "a report on our source whose first 2 KiB walk whole, and more",
            false,
            Path::Rtcp,
            Box::new(|ssrc| {
                // The report, an APP member that ends at byte 2 048 (the
                // read buffer's size), then another of 1 000 bytes: a read
                // cut at the buffer would walk whole.
                let report = report_on(7, &[ssrc]);
                let app = |len: usize| {
                    let words = u16::try_from(len / 4 - 1).unwrap();
                    let mut v = vec![0x80, 204];
                    v.extend(words.to_be_bytes());
                    v.resize(len, 0);
                    v
                };
                [app(2_048 - report.len()), app(1_000)]
                    .into_iter()
                    .fold(report, |v, m| [v, m].concat())
            }),
        ),
        (
            "the report on our source sent to the RTP port",
            false,
            Path::Rtp,
            Box::new(|ssrc| report_on(7, &[ssrc])),
        ),
        (
            "the report on our source from another IP",
            false,
            Path::Stranger,
            Box::new(|ssrc| report_on(7, &[ssrc])),
        ),
    ];
    struct Run {
        name: &'static str,
        kept: bool,
        path: Path,
        datagram: Vec<u8>,
        reader: UdpReader,
        closed_at: Option<Instant>,
    }
    let mut runs: Vec<Run> = classes
        .into_iter()
        .filter(|(_, _, path, _)| !matches!(path, Path::Stranger) || stranger.is_some())
        .map(|(name, kept, path, make)| {
            let reader = UdpReader::play(port);
            Run {
                name,
                kept,
                path,
                datagram: make(reader.ssrc),
                reader,
                closed_at: None,
            }
        })
        .collect();
    let until = runs.iter().map(|r| r.reader.answered).max().unwrap() + 2 * BOUND;
    let give_up = until + scaled(Duration::from_secs(10));
    loop {
        for run in runs.iter_mut().filter(|r| r.closed_at.is_none()) {
            if closed(&mut run.reader.tcp) {
                run.closed_at = Some(Instant::now());
                continue;
            }
            let r = &run.reader;
            let sent = match run.path {
                Path::Rtcp => r.rtcp.send_to(&run.datagram, ("127.0.0.1", r.server_rtcp)),
                Path::Rtp => r.rtcp.send_to(&run.datagram, ("127.0.0.1", r.server_rtp)),
                Path::Stranger => stranger
                    .as_ref()
                    .unwrap()
                    .send_to(&run.datagram, ("127.0.0.1", r.server_rtcp)),
            };
            sent.unwrap_or_else(|e| panic!("{}: send: {e}", run.name));
        }
        let reaped = runs.iter().all(|r| r.kept || r.closed_at.is_some());
        if reaped && Instant::now() >= until {
            break;
        }
        assert!(
            Instant::now() < give_up,
            "still open past {give_up:?}: {:?}",
            runs.iter()
                .filter(|r| !r.kept && r.closed_at.is_none())
                .map(|r| r.name)
                .collect::<Vec<_>>()
        );
        std::thread::sleep(TICK);
    }
    for run in &runs {
        let at = run.closed_at.map(|t| t - run.reader.answered);
        if run.kept {
            assert_eq!(
                at, None,
                "{}: closed while its reports kept coming",
                run.name
            );
        } else {
            let at = at.unwrap();
            assert!(
                at >= BOUND - Duration::from_millis(300),
                "{}: closed {at:?} after PLAY, before the bound {BOUND:?}",
                run.name
            );
        }
    }
    let _ = server.stop();
}

/// Only a session lifts the admission deadline, and a message in progress
/// keeps its own framing deadline: a reader's reports do not extend it. A
/// request left half-sent is closed at the bound of its first byte while
/// the reader's reports on its source keep coming.
#[test]
fn a_udp_readers_reports_do_not_extend_a_request_in_progress() {
    let (server, port) = short_timeout_server();
    let mut r = UdpReader::play(port);
    let report = report_on(7, &[r.ssrc]);
    r.tcp.write_all(b"OPTIONS rtsp://127.0.0.1").unwrap();
    let started = Instant::now();
    let closed_at = watch(
        &mut r.tcp.try_clone().unwrap(),
        BOUND + scaled(Duration::from_secs(10)),
        || r.report(&report),
        || false,
    )
    .expect("watch returns only at the close");
    let after = closed_at - started;
    assert!(
        after >= BOUND - Duration::from_millis(300),
        "closed {after:?} after the request's first byte, before the bound {BOUND:?}"
    );
    let _ = server.stop();
}

/// The RTCP socket is the role's, read afresh on every pass of the session
/// loop: after a second SETUP on the same connection (which makes a new
/// session with sockets and an SSRC of its own) the new session's reports
/// keep it, through PAUSE and a second PLAY; the first session's port and
/// SSRC keep nothing. (An accepted TEARDOWN ends the connection.)
#[test]
fn a_udp_readers_reports_keep_the_session_it_holds_now() {
    let (server, port) = short_timeout_server();
    let mut r = UdpReader::set_up(port);
    let (old_rtcp, old_ssrc) = (r.server_rtcp, r.ssrc);
    r.setup();
    assert_ne!(r.ssrc, old_ssrc, "a second SETUP makes a new source");
    r.in_session("PLAY");
    // Tight enough that a session the old reports keep fails the last
    // assertion inside the test's time budget.
    let give_up = BOUND + scaled(Duration::from_secs(3));
    // Each phase sends the current session's reports for half a second past
    // the bound of the request that began it.
    let keep_for_a_bound = |r: &mut UdpReader, what: &str| {
        let report = report_on(7, &[r.ssrc]);
        let until = r.answered + BOUND + Duration::from_millis(500);
        let closed_at = watch(
            &mut r.tcp.try_clone().unwrap(),
            give_up,
            || r.report(&report),
            || Instant::now() >= until,
        );
        assert!(
            closed_at.is_none(),
            "closed {what} while its reports kept coming"
        );
    };
    r.in_session("PAUSE");
    keep_for_a_bound(&mut r, "after PAUSE");
    r.in_session("PLAY");
    keep_for_a_bound(&mut r, "after the second PLAY");
    // The first session's reports, to its own port and to the new one. Its
    // port may be closed, or taken again: those go from a socket of their
    // own, whose sends may fail on an ICMP port unreachable.
    let old = report_on(7, &[old_ssrc]);
    let to_old_port = UdpSocket::bind("127.0.0.1:0").unwrap();
    let switched = Instant::now();
    let closed_at = watch(
        &mut r.tcp.try_clone().unwrap(),
        give_up,
        || {
            let _ = to_old_port.send_to(&old, ("127.0.0.1", old_rtcp));
            r.report(&old);
        },
        || false,
    )
    .expect("watch returns only at the close");
    let after = closed_at - switched;
    assert!(
        after >= BOUND - TICK - Duration::from_millis(300),
        "closed {after:?} after the last report on the session's source, before the bound {BOUND:?}"
    );
    let _ = server.stop();
}

/// A TCP-interleaved reader's RTCP frames are reads of its connection, and
/// every read of a connection that holds a session moves the idle bound: a
/// reader that sends only RTCP frames keeps its session for twice the bound,
/// and is reaped at the bound once they stop.
#[test]
fn a_tcp_reader_that_sends_only_rtcp_frames_keeps_its_session_until_they_stop() {
    let (server, port) = short_timeout_server();
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    let setup = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert!(setup.starts_with("RTSP/1.0 200"), "{setup}");
    let sid = session_id(&setup);
    let transport = header(&setup, "Transport");
    let rtcp_ch = rtcp_channel_of(transport);
    let ssrc = u32::from_str_radix(transport_param(transport, "ssrc"), 16).unwrap();
    let play = request(
        &mut tcp,
        &format!("PLAY rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 2\r\nSession: {sid}\r\n\r\n"),
    );
    assert!(play.starts_with("RTSP/1.0 200"), "{play}");
    let played = Instant::now();
    let report = report_on(7, &[ssrc]);
    let mut frame = vec![b'$', rtcp_ch];
    frame.extend(u16::try_from(report.len()).unwrap().to_be_bytes());
    frame.extend(&report);
    let mut writer = tcp.try_clone().unwrap();
    let until = played + 2 * BOUND;
    let closed_at = watch(
        &mut tcp,
        2 * BOUND + scaled(Duration::from_secs(10)),
        || writer.write_all(&frame).unwrap(),
        || Instant::now() >= until,
    );
    assert!(
        closed_at.is_none(),
        "closed {:?} after PLAY while its RTCP frames kept coming (bound {BOUND:?})",
        closed_at.map(|t| t - played)
    );
    let stopped = Instant::now();
    let closed_at = watch(
        &mut tcp,
        BOUND + scaled(Duration::from_secs(10)),
        || {},
        || false,
    )
    .expect("watch returns only at the close");
    assert!(
        closed_at - stopped >= BOUND - TICK - Duration::from_millis(300),
        "closed {:?} after the last frame, before the bound {BOUND:?}",
        closed_at - stopped
    );
    let _ = server.stop();
}

/// The RTCP arm takes one datagram a wake of the session loop and the loop
/// is not biased, so with a request and a datagram both ready the request
/// is taken first four times in five: a flood on the RTCP port, of reports
/// on the session's source and of junk, delays no reply beyond a few
/// datagrams' work. A flood of junk alone does not keep the session: it
/// is reaped at the bound.
#[test]
fn a_flood_on_a_udp_readers_rtcp_port_holds_up_no_reply_and_keeps_no_session() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let (server, port) = short_timeout_server();
    let mut r = UdpReader::play(port);
    let valid = Arc::new(AtomicBool::new(true));
    let stop = Arc::new(AtomicBool::new(false));
    let sent = Arc::new(AtomicU64::new(0));
    let flood = {
        let (valid, stop, sent) = (valid.clone(), stop.clone(), sent.clone());
        let socket = r.rtcp.try_clone().unwrap();
        let to = ("127.0.0.1", r.server_rtcp);
        let report = report_on(7, &[r.ssrc]);
        let junk = vec![0xFF_u8; 64];
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if valid.load(Ordering::Relaxed) {
                    let _ = socket.send_to(&report, to);
                }
                let _ = socket.send_to(&junk, to);
                sent.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    let mut latencies = Vec::new();
    for _ in 0..50 {
        let t0 = Instant::now();
        r.in_session("OPTIONS");
        latencies.push(t0.elapsed());
    }
    latencies.sort();
    eprintln!(
        "replies under the flood ({} sends): median {:?}, max {:?}",
        sent.load(Ordering::Relaxed),
        latencies[latencies.len() / 2],
        latencies[latencies.len() - 1]
    );
    assert!(
        latencies[latencies.len() - 1] < scaled(Duration::from_secs(1)),
        "a reply took {:?} under the flood",
        latencies[latencies.len() - 1]
    );
    valid.store(false, Ordering::Relaxed);
    let junk_only = Instant::now();
    // Looked for every millisecond, so that the lateness printed below is
    // the server's and not this loop's step.
    let give_up = BOUND + scaled(Duration::from_secs(10));
    let closed_at = loop {
        if closed(&mut r.tcp) {
            break Instant::now();
        }
        assert!(
            junk_only.elapsed() < give_up,
            "nothing decided within {give_up:?}"
        );
        std::thread::sleep(Duration::from_millis(1));
    };
    stop.store(true, Ordering::Relaxed);
    flood.join().unwrap();
    eprintln!(
        "closed {:?} after the flood turned to junk, {:?} past the bound",
        closed_at - junk_only,
        (closed_at - junk_only).saturating_sub(BOUND)
    );
    assert!(
        closed_at - junk_only >= BOUND - Duration::from_millis(300),
        "closed {:?} after the flood turned to junk, before the bound {BOUND:?}",
        closed_at - junk_only
    );
    let _ = server.stop();
}

/// A UDP publisher whose RTP pauses keeps its session with RTCP: a sender
/// report from the publisher's IP that walks whole is liveness, as its
/// media is. Before, only an admitted RTP datagram was, and the publisher
/// was reaped at the idle bound with its reports flowing.
#[test]
fn a_udp_publisher_that_sends_only_sender_reports_keeps_its_session_until_they_stop() {
    let (server, port) = short_timeout_server();
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let cp = client.local_addr().unwrap().port();
    let mut p = RawPublisher::connect(port);
    assert_eq!(p.announce("/pub", SDP_MP2T), 200);
    let (status, ports) = p.setup_udp("/pub", "streamid=0", cp);
    assert_eq!(status, 200);
    let (_, server_rtcp) = ports.unwrap();
    assert_eq!(p.record("/pub"), 200);
    let recorded = Instant::now();
    let report = sr_packet(0xABCD, 1, 0, 0);
    // `read_until` waits one tick for bytes that never come, or the close.
    let closed_within_a_tick =
        |p: &mut RawPublisher| p.read_until(b"\0never\0", Instant::now() + TICK).1;
    while recorded.elapsed() < 2 * BOUND {
        client.send_to(&report, ("127.0.0.1", server_rtcp)).unwrap();
        assert!(
            !closed_within_a_tick(&mut p),
            "closed {:?} after RECORD while its sender reports kept coming (bound {BOUND:?})",
            recorded.elapsed()
        );
    }
    let stopped = Instant::now();
    while !closed_within_a_tick(&mut p) {
        assert!(
            stopped.elapsed() < BOUND + scaled(Duration::from_secs(10)),
            "a publisher without media or reports was never reaped"
        );
    }
    assert!(
        stopped.elapsed() >= BOUND - TICK - Duration::from_millis(300),
        "closed {:?} after the last report, before the bound {BOUND:?}",
        stopped.elapsed()
    );
    let _ = server.stop();
}

/// A UDP publisher's session ends one idle bound after the last datagram
/// that kept it, as a UDP reader's does: the bound runs from the report's
/// own instant. Before, a report anywhere inside the bound bought a whole
/// new bound from the moment the session loop next looked, so the session
/// ended up to twice the bound after it.
#[test]
fn a_udp_publishers_session_ends_one_bound_after_its_last_report() {
    let (server, port) = short_timeout_server();
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let cp = client.local_addr().unwrap().port();
    let mut p = RawPublisher::connect(port);
    assert_eq!(p.announce("/pub", SDP_MP2T), 200);
    let (status, ports) = p.setup_udp("/pub", "streamid=0", cp);
    assert_eq!(status, 200);
    let (_, server_rtcp) = ports.unwrap();
    assert_eq!(p.record("/pub"), 200);
    let recorded = Instant::now();
    let report = sr_packet(0xABCD, 1, 0, 0);
    // `read_until` waits one tick for bytes that never come, or the close.
    let closed_within_a_tick =
        |p: &mut RawPublisher| p.read_until(b"\0never\0", Instant::now() + TICK).1;
    // Reports for half a second after RECORD, then none: the loop first
    // looks a bound after RECORD and finds the last one inside it.
    let mut last = recorded;
    while recorded.elapsed() < Duration::from_millis(500) {
        client.send_to(&report, ("127.0.0.1", server_rtcp)).unwrap();
        last = Instant::now();
        assert!(!closed_within_a_tick(&mut p), "closed while reporting");
    }
    while !closed_within_a_tick(&mut p) {
        assert!(
            last.elapsed() < 2 * BOUND + scaled(Duration::from_secs(10)),
            "a publisher without media or reports was never reaped"
        );
    }
    let after = last.elapsed();
    assert!(
        after >= BOUND - TICK - Duration::from_millis(300),
        "closed {after:?} after the last report, before the bound {BOUND:?}"
    );
    assert!(
        after <= BOUND + scaled(Duration::from_millis(1_500)),
        "closed {after:?} after the last report, well past the bound {BOUND:?}"
    );
    let _ = server.stop();
}

/// A publisher's RTCP keeps its session, not its publish: the opt-in
/// publish idle timeout counts RTP media alone, over UDP as over
/// TCP-interleaved, so a UDP publisher that sends only sender reports is
/// still ended by it.
#[test]
fn a_udp_publishers_sender_reports_do_not_hold_off_its_publish_idle_timeout() {
    let idle = Duration::from_secs(2);
    let mut b = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
    b.publish_idle_timeout(idle);
    let server = b.build().unwrap();
    server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let cp = client.local_addr().unwrap().port();
    let mut p = RawPublisher::connect(port);
    assert_eq!(p.announce("/pub", SDP_MP2T), 200);
    let (status, ports) = p.setup_udp("/pub", "streamid=0", cp);
    assert_eq!(status, 200);
    let (_, server_rtcp) = ports.unwrap();
    assert_eq!(p.record("/pub"), 200);
    let recorded = Instant::now();
    let report = sr_packet(0xABCD, 1, 0, 0);
    loop {
        client.send_to(&report, ("127.0.0.1", server_rtcp)).unwrap();
        if p.read_until(b"\0never\0", Instant::now() + TICK).1 {
            break;
        }
        assert!(
            recorded.elapsed() < idle + scaled(Duration::from_secs(10)),
            "a publisher that sends only sender reports outlived its publish idle timeout {idle:?}"
        );
    }
    assert!(
        recorded.elapsed() >= idle - Duration::from_millis(300),
        "closed {:?} after RECORD, before the publish idle timeout {idle:?}",
        recorded.elapsed()
    );
    let _ = server.stop();
}
