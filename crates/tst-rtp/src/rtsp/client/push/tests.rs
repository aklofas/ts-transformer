//! The publish facade against a scripted server: what it writes, in which
//! order and on which channels, and what its calls return when the server,
//! the caller or the connection ends the session.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tst_core::mpegts::common::Pts90khz;
use tst_core::transport::{BrokenCause, EndReason, Transport, TransportError};
use tst_test_helpers::timing::scaled;

use super::{
    PUSH_MP2T_MAX_PAYLOAD, PushCloseOutcome, PushDescription, PushError, PushStats,
    PushStatsHandle, RtspPush, VideoTrack,
};
use crate::error::RtspError;
use crate::packet::RtpHeader;
use crate::rtcp::{ReceiverReport, ReportBlock, SenderReport};
use crate::rtsp::client::builder::RtspClientBuilder;
use crate::rtsp::client::media_queue::MEDIA_QUEUE_BOUND;
use crate::rtsp::client::{RtspCancelHandle, RtspClient};
use crate::rtsp::message::{RtspMethod, RtspRequest};

mod ended;

/// The session id the scripted server names.
const SESSION: &str = "abc";

const SPS: &[u8] = &[0x67, 0x42, 0xC0, 0x1F, 0xDA, 0x01, 0x40, 0x16];
const PPS: &[u8] = &[0x68, 0xCE, 0x3C, 0x80];

/// One thing the client wrote.
#[derive(Debug)]
enum Unit {
    /// A request, with its body.
    Request(RtspRequest),
    /// A `$` frame: its channel and what it carries.
    Frame(u8, Vec<u8>),
}

/// The first whole unit of `buf` and its length, once all of it is there.
fn split_unit(buf: &[u8]) -> Option<(Unit, usize)> {
    if *buf.first()? == b'$' {
        let len = usize::from(u16::from_be_bytes([*buf.get(2)?, *buf.get(3)?]));
        let carried = buf.get(4..4 + len)?;
        return Some((Unit::Frame(buf[1], carried.to_vec()), 4 + len));
    }
    let head_len = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = String::from_utf8_lossy(&buf[..head_len]).to_ascii_lowercase();
    let body_len = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map_or(0, |v| v.trim().parse::<usize>().expect("a body length"));
    let whole = buf.get(..head_len + body_len)?;
    let (request, used) = RtspRequest::parse(whole).expect("a well-formed request");
    assert_eq!(used, whole.len(), "bytes of the request left over");
    Some((Unit::Request(request), used))
}

/// The server's end of one connection, driven by a test's script.
struct Peer {
    sock: TcpStream,
    /// What was read; the bytes from `at` on are not yet handed out.
    pending: Vec<u8>,
    at: usize,
    /// Where a read lands.
    chunk: Vec<u8>,
}

impl Peer {
    /// The next whole unit; `None` once the client has closed or reset the
    /// connection.
    fn read_unit(&mut self) -> Option<Unit> {
        loop {
            if let Some((unit, used)) = split_unit(&self.pending[self.at..]) {
                self.at += used;
                return Some(unit);
            }
            // What was handed out goes, once per read and not per unit.
            self.pending.drain(..self.at);
            self.at = 0;
            match self.sock.read(&mut self.chunk) {
                Ok(0) => return None,
                Ok(n) => self.pending.extend_from_slice(&self.chunk[..n]),
                // How a hang-up with bytes unread shows, by platform.
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                    ) =>
                {
                    return None;
                }
                Err(e) => panic!("the scripted server's read failed: {e}"),
            }
        }
    }

    /// The next unit, which has to be a request.
    fn request(&mut self) -> RtspRequest {
        match self.read_unit() {
            Some(Unit::Request(request)) => request,
            Some(Unit::Frame(channel, carried)) => panic!(
                "expected a request, got {} bytes on channel {channel}",
                carried.len()
            ),
            None => panic!("expected a request, the client hung up"),
        }
    }

    /// Answer `request` with `status` (code and reason) and `headers`
    /// (whole lines, each with its CRLF).
    fn answer(&mut self, request: &RtspRequest, status: &str, headers: &str) {
        let reply = reply(request, status, headers);
        self.sock.write_all(&reply).expect("the server's reply");
    }

    /// A whole publish handshake, each request answered `200`: ANNOUNCE, a
    /// SETUP per track on the channels it asks for, RECORD; a keepalive
    /// ping among them too. Returns the requests.
    fn accept_push(&mut self) -> Vec<RtspRequest> {
        let mut seen = Vec::new();
        loop {
            let request = self.request();
            if request.method == RtspMethod::Setup {
                let transport = request.headers["transport"].replace(";mode=record", "");
                let headers =
                    format!("Session: {SESSION};timeout=55\r\nTransport: {transport}\r\n");
                self.answer(&request, "200 OK", &headers);
            } else {
                self.answer(&request, "200 OK", "");
            }
            let recording = request.method == RtspMethod::Record;
            seen.push(request);
            if recording {
                return seen;
            }
        }
    }

    /// Everything up to and with the TEARDOWN, every request answered
    /// `200`.
    fn until_teardown(&mut self) -> Vec<Unit> {
        let mut seen = Vec::new();
        loop {
            let unit = self.read_unit().expect("a TEARDOWN before the hang-up");
            let mut last = false;
            if let Unit::Request(request) = &unit {
                last = request.method == RtspMethod::Teardown;
                // A push that was dropped does not wait for the TEARDOWN's
                // answer and may have hung up by now.
                let written = self.sock.write_all(&reply(request, "200 OK", ""));
                assert!(last || written.is_ok(), "the server's reply: {written:?}");
            }
            seen.push(unit);
            if last {
                return seen;
            }
        }
    }

    /// Everything the client writes until it hangs up; nothing is answered.
    fn until_hangup(&mut self) -> Vec<Unit> {
        std::iter::from_fn(|| self.read_unit()).collect()
    }

    /// Read to the end of the connection, answering nothing: at most
    /// `chunk` bytes a read, with `period` before each.
    fn read_through(&mut self, chunk: usize, period: Duration) -> Ended {
        let mut buf = vec![0u8; chunk];
        let mut teardown = false;
        loop {
            while let Some((unit, used)) = split_unit(&self.pending[self.at..]) {
                self.at += used;
                teardown |= matches!(&unit, Unit::Request(r) if r.method == RtspMethod::Teardown);
            }
            self.pending.drain(..self.at);
            self.at = 0;
            if !period.is_zero() {
                std::thread::sleep(period);
            }
            match self.sock.read(&mut buf) {
                Ok(0) => {
                    return Ended {
                        teardown,
                        end: None,
                    };
                }
                Ok(n) => self.pending.extend_from_slice(&buf[..n]),
                Err(e) => {
                    return Ended {
                        teardown,
                        end: Some(e.kind()),
                    };
                }
            }
        }
    }
}

/// How a scripted server's reads ended: whether a TEARDOWN came, and the
/// error that ended them (`None` for the clean end of an in-order close).
#[derive(Debug)]
struct Ended {
    teardown: bool,
    end: Option<ErrorKind>,
}

impl Ended {
    /// A reset, as each platform reports one.
    fn is_reset(&self) -> bool {
        matches!(
            self.end,
            Some(ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted)
        )
    }
}

/// A reply to `request`: `status`, its `CSeq` and `headers`.
fn reply(request: &RtspRequest, status: &str, headers: &str) -> Vec<u8> {
    let cseq = &request.headers["cseq"];
    format!("RTSP/1.0 {status}\r\nCSeq: {cseq}\r\n{headers}\r\n").into_bytes()
}

/// A listener on loopback whose first connection `script` serves on a
/// thread of its own. A script that fails panics with what it expected,
/// which drops the connection.
fn serve<T: Send + 'static>(
    script: impl FnOnce(&mut Peer) -> T + Send + 'static,
) -> (u16, JoinHandle<T>) {
    serve_on(TcpListener::bind("127.0.0.1:0").unwrap(), script)
}

/// [`serve`] on `listener`.
fn serve_on<T: Send + 'static>(
    listener: TcpListener,
    script: impl FnOnce(&mut Peer) -> T + Send + 'static,
) -> (u16, JoinHandle<T>) {
    let port = listener.local_addr().unwrap().port();
    let thread = std::thread::Builder::new()
        .name("scripted-rtsp-server".into())
        .spawn(move || {
            let (sock, _) = listener.accept().expect("the client connects");
            // A script the client never satisfies fails here, not never.
            sock.set_read_timeout(Some(scaled(Duration::from_secs(20))))
                .unwrap();
            let mut peer = Peer {
                sock,
                pending: Vec::new(),
                at: 0,
                chunk: vec![0; 256 * 1024],
            };
            script(&mut peer)
        })
        .unwrap();
    (port, thread)
}

fn joined<T>(peer: JoinHandle<T>) -> T {
    peer.join().expect("the scripted server's script")
}

fn builder(port: u16, rest: &str) -> RtspClientBuilder {
    RtspClientBuilder::new(&format!("rtsp://127.0.0.1:{port}{rest}")).unwrap()
}

/// What a script that takes the handshake and reads to the TEARDOWN
/// returns: the handshake's requests, then every unit behind them.
type Seen = (Vec<RtspRequest>, Vec<Unit>);

/// A recording push of `desc` at `rest` (path and query), and the server
/// that takes its handshake and everything up to its TEARDOWN.
fn recording_at(rest: &str, desc: &PushDescription) -> (RtspPush, JoinHandle<Seen>) {
    let (port, peer) = serve(|peer| (peer.accept_push(), peer.until_teardown()));
    let push = RtspPush::connect(builder(port, rest), desc).unwrap();
    (push, peer)
}

fn recording(desc: &PushDescription) -> (RtspPush, JoinHandle<Seen>) {
    recording_at("/live", desc)
}

/// Close `push`, which the server accepts, and return what the server saw.
fn closed(push: RtspPush, peer: JoinHandle<Seen>) -> Seen {
    push.close().expect("an accepted TEARDOWN");
    joined(peer)
}

/// A recording push whose server takes the handshake, then reads nothing
/// until `open` is sent, then runs `rest`.
fn recording_gated<T: Send + 'static>(
    desc: &PushDescription,
    rest: impl FnOnce(&mut Peer) -> T + Send + 'static,
) -> (RtspPush, mpsc::Sender<()>, JoinHandle<T>) {
    let (open, gate) = mpsc::channel::<()>();
    let (port, peer) = serve(move |peer| {
        peer.accept_push();
        gate.recv_timeout(scaled(Duration::from_secs(20)))
            .expect("the test opens the gate");
        rest(peer)
    });
    let push = RtspPush::connect(builder(port, "/live"), desc).unwrap();
    (push, open, peer)
}

fn elementary(klv: bool) -> PushDescription {
    let video = VideoTrack::H264 {
        parameter_sets: vec![SPS.to_vec(), PPS.to_vec()],
    };
    PushDescription::Elementary { video, klv }
}

/// `nals` behind four-byte start codes.
fn annexb(nals: &[&[u8]]) -> Vec<u8> {
    nals.iter()
        .flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat())
        .collect()
}

/// A NAL unit of `len` bytes behind `header`, with no zero byte in it (so
/// no start code).
fn nal(header: &[u8], len: usize) -> Vec<u8> {
    let filler = (0..len - header.len()).map(|i| (i % 251) as u8 + 1);
    header.iter().copied().chain(filler).collect()
}

/// `count` TS packets filled with `fill`.
fn ts(count: usize, fill: u8) -> Vec<u8> {
    let mut packet = [fill; 188];
    packet[0] = 0x47;
    packet.repeat(count)
}

fn pts(ticks: i64) -> Pts90khz {
    Pts90khz::new(ticks)
}

/// The frames among `units`: channel and what each carries.
fn frames(units: &[Unit]) -> Vec<(u8, &[u8])> {
    units
        .iter()
        .filter_map(|unit| match unit {
            Unit::Frame(channel, carried) => Some((*channel, carried.as_slice())),
            Unit::Request(_) => None,
        })
        .collect()
}

/// What the frames on `channel` carry, in order.
fn on_channel(units: &[Unit], channel: u8) -> Vec<&[u8]> {
    let on = frames(units).into_iter().filter(|(c, _)| *c == channel);
    on.map(|(_, carried)| carried).collect()
}

/// The requests among `units`.
fn requests(units: &[Unit]) -> Vec<&RtspRequest> {
    units
        .iter()
        .filter_map(|unit| match unit {
            Unit::Request(request) => Some(request),
            Unit::Frame(..) => None,
        })
        .collect()
}

/// An RTP packet's header and payload.
fn rtp(packet: &[u8]) -> (RtpHeader, &[u8]) {
    let parsed = RtpHeader::decode(packet).expect("an RTP packet");
    (
        parsed.header,
        &packet[parsed.payload_offset..parsed.payload_end],
    )
}

/// The sender report that opens a compound RTCP packet.
fn sender_report(packet: &[u8]) -> SenderReport {
    SenderReport::decode(packet).expect("a sender report").0
}

/// A receiver report about `ssrc`.
fn receiver_report(ssrc: u32, fraction_lost: u8, cumulative_lost: i32) -> Vec<u8> {
    let block = ReportBlock {
        ssrc,
        fraction_lost,
        cumulative_lost,
        extended_highest_seq: 0,
        jitter: 0,
        last_sr: 0,
        delay_since_last_sr: 0,
    };
    let report = ReceiverReport {
        ssrc: 0x5E77_E700,
        report_blocks: vec![block],
    };
    report.encode().unwrap()
}

/// `carried` as a `$` frame on `channel`.
fn interleaved(channel: u8, carried: &[u8]) -> Vec<u8> {
    [
        &[b'$', channel][..],
        &(carried.len() as u16).to_be_bytes(),
        carried,
    ]
    .concat()
}

/// Wait until `cond` holds; fail when it does not within five seconds.
fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
    let give_up = Instant::now() + scaled(Duration::from_secs(5));
    while !cond() {
        assert!(Instant::now() < give_up, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn is_explicit_close(e: &PushError) -> bool {
    matches!(e, PushError::Transport(TransportError::ExplicitClose))
}

fn broken_cause(e: &TransportError) -> Option<BrokenCause> {
    match e {
        TransportError::Broken { cause, .. } => Some(*cause),
        _ => None,
    }
}

// ---- the handshake ---------------------------------------------------

#[test]
fn connect_runs_announce_setup_record_with_consecutive_cseqs_from_1() {
    let (push, peer) = recording(&elementary(true));
    assert_eq!(push.session_id(), SESSION);
    let (handshake, rest) = closed(push, peer);
    let methods: Vec<RtspMethod> = handshake.iter().map(|r| r.method).collect();
    use RtspMethod::{Announce, Record, Setup};
    assert_eq!(methods, [Announce, Setup, Setup, Record]);
    let cseqs: Vec<&str> = handshake
        .iter()
        .map(|r| r.headers["cseq"].as_str())
        .collect();
    assert_eq!(cseqs, ["1", "2", "3", "4"]);
    let teardown = requests(&rest);
    assert_eq!(teardown.len(), 1);
    assert_eq!(teardown[0].headers["cseq"], "5");
    assert_eq!(teardown[0].headers["session"], SESSION);
}

#[test]
fn the_announce_body_is_the_sdp_for_the_description() {
    use base64::Engine as _;
    let b64 = |nal: &[u8]| base64::engine::general_purpose::STANDARD.encode(nal);

    let (push, peer) = recording(&elementary(true));
    let (handshake, _) = closed(push, peer);
    let announce = &handshake[0];
    assert_eq!(announce.headers["content-type"], "application/sdp");
    let body = String::from_utf8(announce.body.to_vec()).unwrap();
    let lines: Vec<&str> = body.split("\r\n").collect();
    assert_eq!(lines[0], "v=0");
    // The origin is the control connection's local address.
    let origin: Vec<&str> = lines[1].split(' ').collect();
    assert_eq!(origin[0], "o=-");
    assert!(origin[1].parse::<u32>().is_ok(), "{}", lines[1]);
    assert_eq!(origin[2..], ["1", "IN", "IP4", "127.0.0.1"]);
    let fmtp = format!(
        "a=fmtp:96 packetization-mode=1;profile-level-id=42C01F;sprop-parameter-sets={},{}",
        b64(SPS),
        b64(PPS)
    );
    let media: Vec<&str> = lines
        .iter()
        .copied()
        .skip_while(|l| !l.starts_with("m="))
        .collect();
    assert_eq!(
        media,
        [
            "m=video 0 RTP/AVP 96",
            "a=rtpmap:96 H264/90000",
            fmtp.as_str(),
            "a=control:streamid=0",
            "m=application 0 RTP/AVP 97",
            "a=rtpmap:97 smpte336m/90000",
            "a=control:streamid=1",
            "",
        ]
    );
    assert!(crate::sdp::Sdp::parse(&announce.body).is_ok());
}

/// A client whose control socket has an IPv4-mapped IPv6 local address
/// names the IPv4 address as its origin. Linux only: elsewhere a socket
/// that dials a mapped address is not dual-stack by default.
#[cfg(target_os = "linux")]
#[test]
fn an_ipv4_mapped_local_address_is_announced_as_ipv4() {
    let (port, peer) = serve(|peer| (peer.accept_push(), peer.until_teardown()));
    let mapped = RtspClientBuilder::new(&format!("rtsp://[::ffff:127.0.0.1]:{port}/live")).unwrap();
    let push = RtspPush::connect(mapped, &PushDescription::Mp2t).unwrap();
    let local = push.client().local_ip;
    assert!(local.is_some_and(|ip| ip.is_ipv4()), "{local:?}");
    let (handshake, _) = closed(push, peer);
    let body = String::from_utf8(handshake[0].body.to_vec()).unwrap();
    assert!(body.contains(" 1 IN IP4 127.0.0.1\r\n"), "{body}");
    assert!(body.contains("c=IN IP4 0.0.0.0\r\n"), "{body}");
}

/// A socket that does not tell its local address: the description names
/// the unspecified address of the family the client is connected over.
#[test]
fn an_unknown_local_address_is_announced_as_the_unspecified_one() {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let v4: IpAddr = Ipv4Addr::new(192, 0, 2, 7).into();
    let v6: IpAddr = Ipv6Addr::LOCALHOST.into();
    assert_eq!(super::origin_address(Some(v4), v6), v4);
    assert_eq!(super::origin_address(None, v4), Ipv4Addr::UNSPECIFIED);
    assert_eq!(super::origin_address(None, v6), Ipv6Addr::UNSPECIFIED);
}

#[test]
fn an_mp2t_description_announces_one_track_of_payload_type_33() {
    let (push, peer) = recording(&PushDescription::Mp2t);
    let (handshake, _) = closed(push, peer);
    let body = String::from_utf8(handshake[0].body.to_vec()).unwrap();
    assert!(body.contains("m=video 0 RTP/AVP 33\r\n"), "{body}");
    assert_eq!(body.matches("m=").count(), 1);
    assert_eq!(handshake.len(), 3, "ANNOUNCE, one SETUP, RECORD");
}

#[test]
fn setup_urls_append_streamid_to_the_request_url() {
    for (path, track_url) in [
        ("/live", "/live/streamid="),
        ("/live/", "/live/streamid="),
        ("/a/b", "/a/b/streamid="),
        ("/", "/streamid="),
        ("", "/streamid="),
    ] {
        let (push, peer) = recording_at(path, &elementary(true));
        let (handshake, rest) = closed(push, peer);
        let port = handshake[0]
            .uri
            .strip_prefix("rtsp://127.0.0.1:")
            .and_then(|r| r.split('/').next())
            .unwrap()
            .to_string();
        let at = |rest: &str| format!("rtsp://127.0.0.1:{port}{rest}");
        let uris: Vec<&str> = handshake.iter().map(|r| r.uri.as_str()).collect();
        assert_eq!(
            uris,
            [
                at(path),
                format!("{}0", at(track_url)),
                format!("{}1", at(track_url)),
                at(path)
            ],
            "path {path:?}"
        );
        // The session's own requests keep the URL as given.
        assert_eq!(requests(&rest)[0].uri, at(path), "path {path:?}");
    }
}

#[test]
fn each_setup_carries_mode_record_and_later_ones_the_bare_session_id() {
    let (mut push, peer) = recording(&elementary(true));
    push.pause().unwrap();
    let (handshake, rest) = closed(push, peer);
    let (first, second, record) = (&handshake[1], &handshake[2], &handshake[3]);
    assert_eq!(
        first.headers["transport"],
        "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record"
    );
    assert_eq!(
        second.headers["transport"],
        "RTP/AVP/TCP;unicast;interleaved=2-3;mode=record"
    );
    assert!(!handshake[0].headers.contains_key("session"));
    assert!(!first.headers.contains_key("session"));
    // The server said `abc;timeout=55`.
    assert_eq!(second.headers["session"], SESSION);
    assert_eq!(record.headers["session"], SESSION);
    for later in requests(&rest) {
        assert_eq!(later.headers["session"], SESSION, "{:?}", later.method);
    }
}

#[test]
fn any_2xx_is_success_for_announce_setup_record_and_pause() {
    let (port, peer) = serve(|peer| {
        let announce = peer.request();
        peer.answer(&announce, "201 Created", "");
        let setup = peer.request();
        let headers = "Session: abc\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n";
        peer.answer(&setup, "202 Accepted", headers);
        let record = peer.request();
        peer.answer(&record, "204 No Content", "");
        let pause = peer.request();
        assert_eq!(pause.method, RtspMethod::Pause);
        peer.answer(&pause, "250 Fine", "");
        peer.until_teardown().len()
    });
    let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    push.pause().unwrap();
    push.close().unwrap();
    assert_eq!(joined(peer), 1, "only the TEARDOWN followed the PAUSE");
}

#[test]
fn a_refused_announce_is_protocol_with_its_status() {
    let (port, peer) = serve(|peer| {
        let announce = peer.request();
        peer.answer(&announce, "415 Unsupported Media Type", "");
        peer.until_hangup().len()
    });
    let r = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t);
    assert!(
        matches!(&r, Err(RtspError::Protocol { code: 415, .. })),
        "{r:?}"
    );
    assert_eq!(joined(peer), 0, "nothing follows a refused ANNOUNCE");
}

#[test]
fn a_3xx_to_announce_is_protocol_and_not_followed() {
    let elsewhere = TcpListener::bind("127.0.0.1:0").unwrap();
    elsewhere.set_nonblocking(true).unwrap();
    let location = format!(
        "Location: rtsp://127.0.0.1:{}/moved\r\n",
        elsewhere.local_addr().unwrap().port()
    );
    let (port, peer) = serve(move |peer| {
        let announce = peer.request();
        peer.answer(&announce, "302 Found", &location);
        peer.until_hangup().len()
    });
    let r = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t);
    assert!(
        matches!(&r, Err(RtspError::Protocol { code: 302, .. })),
        "{r:?}"
    );
    // The client is gone by now: it wrote nothing more here, and it never
    // connected there.
    assert_eq!(joined(peer), 0);
    let nobody = elsewhere.accept().map(|_| ());
    assert_eq!(nobody.map_err(|e| e.kind()), Err(ErrorKind::WouldBlock));
}

#[test]
fn frames_use_the_channels_the_server_assigned() {
    let (port, peer) = serve(|peer| {
        let announce = peer.request();
        peer.answer(&announce, "200 OK", "");
        let setup = peer.request();
        assert!(setup.headers["transport"].contains("interleaved=0-1"));
        let headers = "Session: abc\r\nTransport: RTP/AVP/TCP;unicast;interleaved=6-7\r\n";
        peer.answer(&setup, "200 OK", headers);
        let record = peer.request();
        peer.answer(&record, "200 OK", "");
        peer.until_teardown()
    });
    let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    push.send_ts(&ts(7, 1)).unwrap();
    push.close().unwrap();
    let units = joined(peer);
    let channels: Vec<u8> = frames(&units).iter().map(|(c, _)| *c).collect();
    // The report, the packet, the report `close` sends.
    assert_eq!(channels, [7, 6, 7]);
}

/// The reply headers of a SETUP the client can use, on `channels`.
fn usable_setup(channels: &str) -> String {
    format!("Session: {SESSION}\r\nTransport: RTP/AVP/TCP;unicast;interleaved={channels}\r\n")
}

/// What a server saw of a client whose `setup_record` it answered with a
/// reply the client cannot use.
struct RefusedSetup {
    result: Result<(), RtspError>,
    /// The requests the server read behind that reply, each answered `200`.
    after: Vec<RtspRequest>,
    /// The client, alive: the server has seen its connection end all the
    /// same.
    client: RtspClient,
}

/// `setup_record` of a video and a KLV track against a server that answers
/// the SETUP of track `bad` `200` with `headers` and the ones before it as
/// asked.
fn setup_answered(bad: usize, headers: &'static str) -> RefusedSetup {
    setup_answered_with(bad, "200 OK", headers)
}

/// [`setup_answered`] with `status` on the SETUP of track `bad`.
fn setup_answered_with(bad: usize, status: &'static str, headers: &'static str) -> RefusedSetup {
    let (noted, notes) = mpsc::channel();
    let (hung_up, hang_up) = mpsc::channel();
    let (port, peer) = serve(move |peer| {
        let announce = peer.request();
        peer.answer(&announce, "200 OK", "");
        for track in 0..bad {
            let setup = peer.request();
            let channels = format!("{}-{}", 2 * track, 2 * track + 1);
            peer.answer(&setup, "200 OK", &usable_setup(&channels));
        }
        let setup = peer.request();
        peer.answer(&setup, status, headers);
        while let Some(Unit::Request(request)) = peer.read_unit() {
            // Noted before it is answered: the client reads the note once
            // it has the answer.
            noted.send(request.clone()).unwrap();
            peer.answer(&request, "200 OK", "");
        }
        hung_up.send(()).unwrap();
    });
    let mut client = builder(port, "/live").connect().unwrap();
    client.announce(&elementary(true)).unwrap();
    let result = client.setup_record();
    // The call waited for the client's thread to end.
    let thread_holds = Arc::strong_count(&client.life.session_dead) - 1;
    assert_eq!(thread_holds, 0, "the client's thread still runs");
    // With the client still here: its drop would end the connection too.
    hang_up
        .recv_timeout(scaled(Duration::from_secs(2)))
        .expect("the refused reply did not end the connection");
    joined(peer);
    let after = notes.try_iter().collect();
    RefusedSetup {
        result,
        after,
        client,
    }
}

/// The client is finished: its reason is the server's fault, its session
/// reads dead, a request that would be written finds no connection, and
/// there is no session left to tear down.
fn assert_finished(mut client: RtspClient) {
    let reason = client.life.end_reason.get();
    assert!(
        matches!(reason, Some(EndReason::ProtocolError { .. })),
        "{reason:?}"
    );
    assert!(!client.is_session_alive());
    assert!(client.session_id.is_none());
    let r = client.options();
    assert!(matches!(&r, Err(RtspError::Io(_))), "{r:?}");
    let r = client.describe();
    assert!(matches!(&r, Err(RtspError::Io(_))), "{r:?}");
    let r = client.announce(&elementary(true));
    assert!(matches!(&r, Err(RtspError::Io(_))), "{r:?}");
    let r = client.setup_record();
    assert!(matches!(&r, Err(RtspError::Io(_))), "{r:?}");
    let r = client.play();
    assert!(matches!(&r, Err(RtspError::BadResponse { .. })), "{r:?}");
    client.teardown().unwrap();
    client.close().unwrap();
}

const UDP_REPLY: &str =
    "Session: abc\r\nTransport: RTP/AVP;unicast;client_port=5000-5001;server_port=6000-6001\r\n";

/// The client takes no session from a reply it refuses, so on the first
/// track it has none to tear down: ending the connection is what tells the
/// server.
#[test]
fn a_refused_first_setup_reply_ends_the_connection_without_a_teardown() {
    let seen = setup_answered(0, UDP_REPLY);
    assert!(
        matches!(&seen.result, Err(RtspError::BadResponse { .. })),
        "{:?}",
        seen.result
    );
    assert!(seen.after.is_empty(), "{:?}", seen.after);
    assert_finished(seen.client);
}

#[test]
fn a_udp_reply_to_a_second_record_setup_is_bad_response_and_tears_down() {
    let seen = setup_answered(1, UDP_REPLY);
    assert!(
        matches!(&seen.result, Err(RtspError::BadResponse { .. })),
        "{:?}",
        seen.result
    );
    // The TEARDOWN, then the end of the connection.
    assert_eq!(seen.after.len(), 1, "one request follows the reply");
    assert_eq!(seen.after[0].method, RtspMethod::Teardown);
    assert_eq!(seen.after[0].headers["session"], SESSION);
    assert_finished(seen.client);
}

#[test]
fn a_second_setup_reply_that_reuses_a_channel_is_bad_response_and_tears_down() {
    let seen = setup_answered(
        1,
        "Session: abc\r\nTransport: RTP/AVP/TCP;unicast;interleaved=1-2\r\n",
    );
    assert!(
        matches!(&seen.result, Err(RtspError::BadResponse { .. })),
        "{:?}",
        seen.result
    );
    assert_eq!(seen.after.len(), 1, "one request follows the reply");
    assert_eq!(seen.after[0].method, RtspMethod::Teardown);
    assert_finished(seen.client);
}

/// A `401` with no challenge to answer is an unusable reply as well.
#[test]
fn a_401_without_a_challenge_to_a_record_setup_ends_the_connection_too() {
    let seen = setup_answered_with(1, "401 Unauthorized", "");
    assert!(
        matches!(&seen.result, Err(RtspError::BadResponse { .. })),
        "{:?}",
        seen.result
    );
    assert_eq!(seen.after.len(), 1, "one request follows the reply");
    assert_eq!(seen.after[0].method, RtspMethod::Teardown);
    assert_finished(seen.client);
}

#[test]
fn a_first_setup_2xx_without_a_session_header_is_bad_response_and_ends_the_connection() {
    let seen = setup_answered(0, "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n");
    assert!(
        matches!(&seen.result, Err(RtspError::BadResponse { .. })),
        "{:?}",
        seen.result
    );
    assert!(seen.after.is_empty(), "{:?}", seen.after);
    assert_finished(seen.client);
}

/// `record` looks at the client's own state first: without a session and
/// every track set up it asks nothing of its thread or its connection.
#[test]
fn record_on_a_client_that_is_not_set_up_is_refused_by_the_client_itself() {
    // No session: the first SETUP reply named none, and the client ended
    // its connection over it.
    let seen = setup_answered(0, "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n");
    let r = seen.client.record();
    assert!(
        matches!(
            &r,
            Err(RtspError::NotAllowed {
                detail: "RECORD before every track is set up"
            })
        ),
        "{r:?}"
    );
    // A session, and one track of two set up.
    let (port, peer) = serve(|peer| {
        let announce = peer.request();
        peer.answer(&announce, "200 OK", "");
        let first = peer.request();
        peer.answer(&first, "200 OK", &usable_setup("0-1"));
        let second = peer.request();
        peer.answer(&second, "461 Unsupported Transport", "");
        requests(&peer.until_hangup())
            .iter()
            .map(|r| r.method)
            .collect::<Vec<_>>()
    });
    let mut client = builder(port, "/live").connect().unwrap();
    client.announce(&elementary(true)).unwrap();
    let r = client.setup_record();
    assert!(
        matches!(&r, Err(RtspError::Protocol { code: 461, .. })),
        "{r:?}"
    );
    let r = client.record();
    assert!(matches!(&r, Err(RtspError::NotAllowed { .. })), "{r:?}");
    // No RECORD: only the TEARDOWN of the dropped client's session.
    assert_eq!(joined(peer), [RtspMethod::Teardown]);
}

#[test]
fn a_setup_reply_whose_transport_does_not_parse_ends_the_connection_too() {
    let seen = setup_answered(
        0,
        "Session: abc\r\nTransport: RTP/AVP/TCP;unicast;interleaved=one-two\r\n",
    );
    assert!(
        matches!(&seen.result, Err(RtspError::UnsupportedTransport)),
        "{:?}",
        seen.result
    );
    assert!(seen.after.is_empty(), "{:?}", seen.after);
    assert_finished(seen.client);
}

/// A SETUP the server refuses changes nothing: the same call again sets
/// the track up.
#[test]
fn a_refused_setup_is_protocol_and_the_call_can_be_made_again() {
    let (port, peer) = serve(|peer| {
        let announce = peer.request();
        peer.answer(&announce, "200 OK", "");
        let refused = peer.request();
        peer.answer(&refused, "503 Service Unavailable", "");
        let mut seen = vec![refused];
        seen.extend(peer.accept_push());
        (seen, peer.until_teardown())
    });
    let mut client = builder(port, "/live").connect().unwrap();
    client.announce(&PushDescription::Mp2t).unwrap();
    let r = client.setup_record();
    assert!(
        matches!(&r, Err(RtspError::Protocol { code: 503, .. })),
        "{r:?}"
    );
    client.setup_record().unwrap();
    let push = client.record().unwrap();
    let (handshake, _) = closed(push, peer);
    let methods: Vec<RtspMethod> = handshake.iter().map(|r| r.method).collect();
    use RtspMethod::{Record, Setup};
    assert_eq!(methods, [Setup, Setup, Record]);
    assert_eq!(handshake[0].uri, handshake[1].uri);
}

/// `record` consumes the client, so a refused RECORD ends it: the drop
/// tears the session down.
#[test]
fn a_refused_record_is_protocol_and_the_dropped_client_tears_down() {
    let (port, peer) = serve(|peer| {
        let announce = peer.request();
        peer.answer(&announce, "200 OK", "");
        let setup = peer.request();
        peer.answer(&setup, "200 OK", &usable_setup("0-1"));
        let record = peer.request();
        assert_eq!(record.method, RtspMethod::Record);
        peer.answer(&record, "403 Forbidden", "");
        peer.until_hangup()
    });
    let r = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t);
    assert!(
        matches!(&r, Err(RtspError::Protocol { code: 403, .. })),
        "{r:?}"
    );
    let after = joined(peer);
    let after = requests(&after);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].method, RtspMethod::Teardown);
    assert_eq!(after[0].headers["session"], SESSION);
}

#[test]
fn transport_udp_is_refused_before_any_setup_is_written() {
    let (port, peer) = serve(|peer| {
        let announce = peer.request();
        peer.answer(&announce, "200 OK", "");
        peer.until_hangup().len()
    });
    let r = RtspPush::connect(builder(port, "/live?transport=udp"), &PushDescription::Mp2t);
    assert!(matches!(&r, Err(RtspError::UnsupportedTransport)), "{r:?}");
    assert_eq!(joined(peer), 0, "nothing follows the ANNOUNCE");
}

#[test]
fn transport_tcp_and_no_transport_key_both_publish_interleaved() {
    for rest in ["/live", "/live?transport=tcp"] {
        let (push, peer) = recording_at(rest, &PushDescription::Mp2t);
        let (handshake, _) = closed(push, peer);
        assert!(
            handshake[1].headers["transport"].starts_with("RTP/AVP/TCP;"),
            "{rest}"
        );
    }
}

#[test]
fn a_description_without_parameter_sets_is_refused_and_nothing_is_written() {
    let (port, peer) = serve(|peer| peer.until_hangup().len());
    let mut client = builder(port, "/live").connect().unwrap();
    let no_pps = PushDescription::Elementary {
        video: VideoTrack::H264 {
            parameter_sets: vec![SPS.to_vec()],
        },
        klv: false,
    };
    let r = client.announce(&no_pps);
    assert!(matches!(&r, Err(RtspError::NotAllowed { .. })), "{r:?}");
    drop(client);
    assert_eq!(joined(peer), 0);
}

#[test]
fn a_key_frame_yields_its_parameter_sets_and_one_without_them_is_refused() {
    let idr = nal(&[0x65], 40);
    let key_frame = annexb(&[SPS, PPS, &idr]);
    match VideoTrack::h264_from_key_frame(&key_frame).unwrap() {
        VideoTrack::H264 { parameter_sets } => assert_eq!(parameter_sets, [SPS, PPS]),
        other => panic!("{other:?}"),
    }
    let r = VideoTrack::h264_from_key_frame(&annexb(&[&idr]));
    assert!(matches!(&r, Err(RtspError::NotAllowed { .. })), "{r:?}");

    let (vps, sps, pps) = (nal(&[0x40, 1], 8), nal(&[0x42, 1], 8), nal(&[0x44, 1], 8));
    let slice = nal(&[0x26, 1], 40);
    match VideoTrack::h265_from_key_frame(&annexb(&[&vps, &sps, &pps, &slice])).unwrap() {
        VideoTrack::H265 {
            vps: v,
            sps: s,
            pps: p,
        } => assert_eq!((v, s, p), (vps.clone(), sps.clone(), pps)),
        other => panic!("{other:?}"),
    }
    let r = VideoTrack::h265_from_key_frame(&annexb(&[&vps, &sps, &slice]));
    assert!(matches!(&r, Err(RtspError::NotAllowed { .. })), "{r:?}");
}

#[test]
fn setup_record_and_record_out_of_order_are_refused_and_nothing_is_written() {
    let (port, peer) = serve(|peer| {
        let announce = peer.request();
        peer.answer(&announce, "200 OK", "");
        peer.until_hangup().len()
    });
    let mut client = builder(port, "/live").connect().unwrap();
    let r = client.setup_record();
    assert!(matches!(&r, Err(RtspError::NotAllowed { .. })), "{r:?}");
    client.announce(&PushDescription::Mp2t).unwrap();
    let r = client.announce(&PushDescription::Mp2t);
    assert!(matches!(&r, Err(RtspError::NotAllowed { .. })), "{r:?}");
    let r = client.record();
    assert!(matches!(&r, Err(RtspError::NotAllowed { .. })), "{r:?}");
    assert_eq!(joined(peer), 0, "nothing follows the one ANNOUNCE");
}

#[test]
fn a_refused_request_on_a_cancelled_client_reports_the_cancel() {
    let (port, peer) = serve(|peer| {
        let announce = peer.request();
        peer.answer(&announce, "200 OK", "");
        peer.until_hangup().len()
    });
    let mut client = builder(port, "/live?transport=udp").connect().unwrap();
    client.announce(&PushDescription::Mp2t).unwrap();
    client.cancel_handle().cancel();
    // Refused by the client's thread, by the description, by the URL's
    // transport, and again by the client's thread.
    let r = client.announce(&PushDescription::Mp2t);
    assert!(matches!(&r, Err(RtspError::LocalCancel)), "{r:?}");
    let no_sets = PushDescription::Elementary {
        video: VideoTrack::H264 {
            parameter_sets: Vec::new(),
        },
        klv: false,
    };
    let r = client.announce(&no_sets);
    assert!(matches!(&r, Err(RtspError::LocalCancel)), "{r:?}");
    let r = client.setup_record();
    assert!(matches!(&r, Err(RtspError::LocalCancel)), "{r:?}");
    let r = client.record();
    assert!(matches!(&r, Err(RtspError::LocalCancel)), "{r:?}");
    assert_eq!(joined(peer), 0, "nothing follows the one ANNOUNCE");
}

#[test]
fn a_cancel_between_announce_and_setup_returns_local_cancel_and_leaves_no_thread() {
    let (port, peer) = serve(|peer| {
        let announce = peer.request();
        peer.answer(&announce, "200 OK", "");
        // The SETUP is written, as every request of a cancelled client
        // is; it gets no answer.
        peer.until_hangup()
    });
    let mut client = builder(port, "/live").connect().unwrap();
    client.announce(&PushDescription::Mp2t).unwrap();
    client.cancel_handle().cancel();
    let r = client.setup_record();
    assert!(matches!(&r, Err(RtspError::LocalCancel)), "{r:?}");
    let thread_holds = client.life.session_dead.clone();
    drop(client);
    eventually("the client's thread ended", || {
        Arc::strong_count(&thread_holds) == 1
    });
    let after = joined(peer);
    let methods: Vec<RtspMethod> = requests(&after).iter().map(|r| r.method).collect();
    assert_eq!(methods, [RtspMethod::Setup]);
}

/// The server answers the ANNOUNCE one byte at a time, `pause` apart, with
/// `pad` bytes of header: whether the client took the whole reply.
fn dribbled_announce(
    pad: usize,
    pause: Duration,
    timeout: Duration,
) -> (Result<(), RtspError>, Duration) {
    let (port, peer) = serve(move |peer| {
        let announce = peer.request();
        let headers = format!("X-Pad: {}\r\n", "x".repeat(pad));
        for byte in reply(&announce, "200 OK", &headers) {
            // The client leaves when its deadline passes.
            if peer.sock.write_all(&[byte]).is_err() {
                return;
            }
            std::thread::sleep(pause);
        }
        peer.until_hangup();
    });
    let mut client = builder(port, "/live")
        .request_timeout(Some(timeout))
        .connect()
        .unwrap();
    let t0 = Instant::now();
    let r = client.announce(&PushDescription::Mp2t);
    let took = t0.elapsed();
    drop(client);
    joined(peer);
    (r, took)
}

#[test]
fn an_announce_reply_dribbled_bytewise_completes_or_times_out_at_the_deadline() {
    let (r, _) = dribbled_announce(0, Duration::from_millis(1), Duration::from_secs(10));
    assert!(r.is_ok(), "{r:?}");

    // Ten seconds of dribble against a 300 ms deadline: the bytes that
    // keep coming do not move it.
    let deadline = Duration::from_millis(300);
    let (r, took) = dribbled_announce(2_000, Duration::from_millis(5), deadline);
    assert!(matches!(&r, Err(RtspError::Timeout)), "{r:?}");
    assert!(
        took >= deadline && took < deadline + scaled(Duration::from_secs(2)),
        "the announce returned after {took:?}"
    );
}

// ---- what the data calls write ----------------------------------------

#[test]
fn send_ts_is_one_rtp_packet_pt_33_per_call() {
    let (mut push, peer) = recording(&PushDescription::Mp2t);
    let payloads = [ts(7, 1), ts(1, 2), ts(3, 3)];
    for payload in &payloads {
        push.send_ts(payload).unwrap();
    }
    let stats = push.stats();
    assert_eq!(stats.packets_sent, 3);
    assert_eq!(stats.bytes_sent, (3 * 12 + 11 * 188) as u64);
    let (_, units) = closed(push, peer);
    let packets = on_channel(&units, 0);
    assert_eq!(packets.len(), 3);
    let (first, _) = rtp(packets[0]);
    for (i, (packet, payload)) in packets.iter().zip(&payloads).enumerate() {
        let (header, carried) = rtp(packet);
        assert_eq!(header.payload_type, 33);
        assert!(!header.marker);
        assert_eq!(header.ssrc, first.ssrc);
        assert_eq!(header.seq, first.seq.wrapping_add(i as u16));
        assert_eq!(carried, payload.as_slice());
    }
}

#[test]
fn an_access_unit_is_fu_a_fragments_of_at_most_1400_bytes_with_the_marker_on_the_last() {
    let (mut push, peer) = recording(&elementary(false));
    let idr = nal(&[0x65], 3_000);
    push.send_video(&annexb(&[SPS, PPS, &idr]), pts(90_000))
        .unwrap();
    let (_, units) = closed(push, peer);
    let packets: Vec<(RtpHeader, &[u8])> = on_channel(&units, 0).into_iter().map(rtp).collect();
    // The parameter sets whole, then the slice in three fragments.
    assert_eq!(packets.len(), 5);
    assert_eq!(packets[0].1, SPS);
    assert_eq!(packets[1].1, PPS);
    let mut slice = vec![0x65];
    for (i, (header, payload)) in packets.iter().enumerate() {
        assert_eq!(header.payload_type, 96);
        assert_eq!(header.timestamp, packets[0].0.timestamp);
        assert_eq!(header.seq, packets[0].0.seq.wrapping_add(i as u16));
        assert_eq!(header.marker, i == 4, "packet {i}");
        assert!(payload.len() <= 1_400, "packet {i}: {}", payload.len());
        if i >= 2 {
            // A fragment that is not the last is as large as allowed.
            assert!(i == 4 || payload.len() == 1_400, "packet {i}");
            // FU-A: the indicator, then start and end bits over the type.
            assert_eq!(payload[0], 0x60 | 28);
            let (start, end) = (payload[1] & 0x80 != 0, payload[1] & 0x40 != 0);
            assert_eq!((start, end), (i == 2, i == 4), "packet {i}");
            assert_eq!(payload[1] & 0x1F, 5);
            slice.extend_from_slice(&payload[2..]);
        }
    }
    assert_eq!(slice, idr);
}

#[test]
fn an_h265_push_announces_h265_and_fragments_its_access_units() {
    let (vps, sps, pps) = (nal(&[0x40, 1], 8), nal(&[0x42, 1], 8), nal(&[0x44, 1], 8));
    let video = VideoTrack::H265 {
        vps: vps.clone(),
        sps,
        pps,
    };
    let (mut push, peer) = recording(&PushDescription::Elementary { video, klv: false });
    let slice = nal(&[0x26, 1], 3_000);
    push.send_video(&annexb(&[&vps, &slice]), pts(0)).unwrap();
    let (handshake, units) = closed(push, peer);
    let body = String::from_utf8(handshake[0].body.to_vec()).unwrap();
    assert!(body.contains("a=rtpmap:96 H265/90000\r\n"), "{body}");
    let packets: Vec<(RtpHeader, &[u8])> = on_channel(&units, 0).into_iter().map(rtp).collect();
    assert_eq!(packets.len(), 4);
    assert_eq!(packets[0].1, vps);
    for (i, (header, payload)) in packets.iter().enumerate().skip(1) {
        // A fragmentation unit is NAL type 49.
        assert_eq!((payload[0] >> 1) & 0x3F, 49, "packet {i}");
        assert!(payload.len() <= 1_400);
        assert_eq!(header.marker, i == 3);
    }
}

#[test]
fn a_klv_unit_is_one_rtp_packet_with_the_marker() {
    let (mut push, peer) = recording(&elementary(true));
    // Far over a video packet's size, and the most one packet carries.
    let units_sent = [nal(&[0x06, 0x0E], 5_000), nal(&[0x06, 0x0E], 65_523)];
    for (i, unit) in units_sent.iter().enumerate() {
        push.send_klv(unit, pts(3_000 * i as i64)).unwrap();
    }
    let (_, units) = closed(push, peer);
    let packets: Vec<(RtpHeader, &[u8])> = on_channel(&units, 2).into_iter().map(rtp).collect();
    assert_eq!(packets.len(), 2);
    for ((header, payload), unit) in packets.iter().zip(&units_sent) {
        assert_eq!(header.payload_type, 97);
        assert!(header.marker);
        assert_eq!(*payload, unit.as_slice());
    }
    assert_eq!(
        packets[1].0.timestamp.wrapping_sub(packets[0].0.timestamp),
        3_000
    );
}

#[test]
fn a_klv_unit_over_one_frame_is_split_with_the_marker_on_its_last_packet() {
    let (mut push, peer) = recording(&elementary(true));
    let unit = nal(&[0x06, 0x0E], 65_524);
    push.send_klv(&unit, pts(0)).unwrap();
    let (_, units) = closed(push, peer);
    let packets: Vec<(RtpHeader, &[u8])> = on_channel(&units, 2).into_iter().map(rtp).collect();
    let markers: Vec<bool> = packets.iter().map(|(h, _)| h.marker).collect();
    assert_eq!(markers, [false, true]);
    assert_eq!([packets[0].1, packets[1].1].concat(), unit);
}

#[test]
fn a_two_mebibyte_access_unit_is_sent_whole() {
    let (mut push, peer) = recording(&elementary(false));
    let idr = nal(&[0x65], 2 * 1024 * 1024);
    push.send_video(&annexb(&[&idr]), pts(0)).unwrap();
    let (_, units) = closed(push, peer);
    let packets = on_channel(&units, 0);
    assert!(
        packets.len() > MEDIA_QUEUE_BOUND,
        "{} packets do not overrun the queue",
        packets.len()
    );
    let mut slice = vec![0x65];
    for (i, packet) in packets.iter().enumerate() {
        let (header, payload) = rtp(packet);
        assert_eq!(header.marker, i + 1 == packets.len());
        slice.extend_from_slice(&payload[2..]);
    }
    assert!(slice == idr, "the access unit did not arrive whole");
}

/// A recording push on which `refused` runs, and what the server then saw
/// behind the handshake: a refused call queues nothing.
fn nothing_is_sent_by(desc: &PushDescription, refused: impl FnOnce(&mut RtspPush)) {
    let (mut push, peer) = recording(desc);
    refused(&mut push);
    assert_eq!(push.stats().packets_sent, 0);
    assert_eq!(push.stats().sender_reports_sent, 0);
    assert!(push.is_session_alive());
    let (_, units) = closed(push, peer);
    assert!(frames(&units).is_empty(), "{:?}", frames(&units));
}

#[test]
fn send_ts_refuses_a_payload_over_1316_as_too_large() {
    nothing_is_sent_by(&PushDescription::Mp2t, |push| {
        let r = push.send_ts(&ts(8, 0));
        let too_large = TransportError::TooLarge {
            len: 1504,
            max: 1316,
        };
        assert_eq!(r, Err(too_large));
    });
}

#[test]
fn send_ts_refuses_a_misaligned_payload_as_broken() {
    nothing_is_sent_by(&PushDescription::Mp2t, |push| {
        let mut no_sync = ts(2, 0);
        no_sync[188] = 0x48;
        for bad in [&[][..], &ts(1, 0)[..187], &ts(2, 0)[..189], &no_sync[..]] {
            let e = push.send_ts(bad).unwrap_err();
            assert_eq!(
                broken_cause(&e),
                Some(BrokenCause::Unspecified),
                "{} bytes: {e:?}",
                bad.len()
            );
        }
        // A refused payload does not end the push.
        assert!(Transport::is_alive(&*push));
    });
}

#[test]
fn send_video_on_an_mp2t_push_is_no_such_track() {
    nothing_is_sent_by(&PushDescription::Mp2t, |push| {
        let r = push.send_video(&annexb(&[&nal(&[0x65], 20)]), pts(0));
        assert!(matches!(r, Err(PushError::NoSuchTrack("video"))), "{r:?}");
        let r = push.send_klv(&[1, 2, 3], pts(0));
        assert!(matches!(r, Err(PushError::NoSuchTrack("KLV"))), "{r:?}");
    });
}

#[test]
fn send_klv_without_a_klv_track_is_no_such_track() {
    nothing_is_sent_by(&elementary(false), |push| {
        let r = push.send_klv(&[1, 2, 3], pts(0));
        assert!(matches!(r, Err(PushError::NoSuchTrack("KLV"))), "{r:?}");
    });
}

#[test]
fn an_access_unit_with_no_nal_is_empty() {
    nothing_is_sent_by(&elementary(true), |push| {
        for no_nal in [&[][..], &[0, 0, 0, 1][..], &[9, 9, 9][..]] {
            let r = push.send_video(no_nal, pts(0));
            assert!(
                matches!(r, Err(PushError::Empty("access unit"))),
                "{no_nal:?}: {r:?}"
            );
        }
        let r = push.send_klv(&[], pts(0));
        assert!(matches!(r, Err(PushError::Empty("KLV unit"))), "{r:?}");
    });
}

#[test]
fn send_ts_on_an_elementary_push_is_broken() {
    nothing_is_sent_by(&elementary(true), |push| {
        let e = push.send_ts(&ts(7, 0)).unwrap_err();
        assert_eq!(broken_cause(&e), Some(BrokenCause::Unspecified), "{e:?}");
        let e = Transport::send_bytes(push, &ts(7, 0)).unwrap_err();
        assert_eq!(broken_cause(&e), Some(BrokenCause::Unspecified), "{e:?}");
    });
}

// ---- sender reports -----------------------------------------------------

#[test]
fn the_first_sender_report_precedes_the_first_rtp_packet_on_each_track() {
    let (mut push, peer) = recording(&elementary(true));
    let idr = nal(&[0x65], 100);
    push.send_video(&annexb(&[&idr]), pts(1_000)).unwrap();
    push.send_klv(&[7; 30], pts(1_000)).unwrap();
    push.send_video(&annexb(&[&idr]), pts(4_000)).unwrap();
    assert_eq!(push.stats().sender_reports_sent, 2);
    let (_, units) = closed(push, peer);
    let sent = frames(&units);
    let channels: Vec<u8> = sent.iter().map(|(c, _)| *c).collect();
    // Video on 0 and 1, KLV on 2 and 3; `close` ends with a report each.
    assert_eq!(channels, [1, 0, 3, 2, 0, 1, 3]);
    for (report, packet) in [(sent[0].1, sent[1].1), (sent[2].1, sent[3].1)] {
        let (report, (header, _)) = (sender_report(report), rtp(packet));
        assert_eq!(report.ssrc, header.ssrc);
        assert_eq!(report.rtp_timestamp, header.timestamp);
        assert_eq!(report.sender_packet_count, 0);
        assert_eq!(report.sender_octet_count, 0);
    }
    // The last report of a track counts what it sent and repeats the times
    // of its last packet.
    let (last, (header, _)) = (sender_report(sent[5].1), rtp(sent[4].1));
    assert_eq!(last.sender_packet_count, 2);
    assert_eq!(last.sender_octet_count, 200);
    assert_eq!(last.rtp_timestamp, header.timestamp);
    assert_eq!(sender_report(sent[6].1).sender_packet_count, 1);
}

#[test]
fn a_sender_report_follows_every_five_seconds_of_wall_time() {
    let (mut push, peer) = recording(&PushDescription::Mp2t);
    push.send_ts(&ts(1, 0)).unwrap();
    // Inside the interval, on a clock one second ahead: the seam adds to
    // the real clock, so the edge is kept four real seconds away.
    push.clock_skew = Duration::from_secs(1);
    push.send_ts(&ts(1, 0)).unwrap();
    assert_eq!(push.stats().sender_reports_sent, 1);
    push.clock_skew = Duration::from_secs(5);
    push.send_ts(&ts(1, 0)).unwrap();
    assert_eq!(push.stats().sender_reports_sent, 2);
    // The interval starts again at that report.
    push.clock_skew = Duration::from_secs(6);
    push.send_ts(&ts(1, 0)).unwrap();
    assert_eq!(push.stats().sender_reports_sent, 2);
    push.clock_skew = Duration::from_secs(10);
    push.send_ts(&ts(1, 0)).unwrap();
    let (_, units) = closed(push, peer);
    let channels: Vec<u8> = frames(&units).iter().map(|(c, _)| *c).collect();
    assert_eq!(channels, [1, 0, 0, 1, 0, 0, 1, 0, 1]);
    let reports: Vec<SenderReport> = on_channel(&units, 1)
        .into_iter()
        .map(sender_report)
        .collect();
    let counts: Vec<u32> = reports.iter().map(|r| r.sender_packet_count).collect();
    assert_eq!(counts, [0, 2, 4, 5]);
    assert_eq!(reports[1].sender_octet_count, 2 * 188);
}

#[test]
fn video_and_klv_reports_share_one_ntp_base() {
    let (mut push, peer) = recording(&elementary(true));
    // The KLV unit is 50 ms after the access unit.
    let (video_pts, klv_pts): (i64, i64) = (900_000, 904_500);
    push.send_video(&annexb(&[&nal(&[0x65], 100)]), pts(video_pts))
        .unwrap();
    push.send_klv(&[7; 30], pts(klv_pts)).unwrap();
    let (_, units) = closed(push, peer);
    let video = sender_report(on_channel(&units, 1)[0]);
    let klv = sender_report(on_channel(&units, 3)[0]);
    assert_ne!(video.ssrc, klv.ssrc);
    let (video_packet, _) = rtp(on_channel(&units, 0)[0]);
    let (klv_packet, _) = rtp(on_channel(&units, 2)[0]);
    assert_eq!(video.rtp_timestamp, video_packet.timestamp);
    assert_eq!(klv.rtp_timestamp, klv_packet.timestamp);
    // 50 ms in 32.32 fixed point.
    let fifty_ms = (((klv_pts - video_pts) as u64) << 32) / 90_000;
    assert_eq!(klv.ntp_timestamp - video.ntp_timestamp, fifty_ms);
    // The base is the wall clock: within a minute of now.
    let now = crate::rtcp::sender::ntp_from_system_time(std::time::SystemTime::now());
    assert!(now.abs_diff(video.ntp_timestamp) >> 32 < 60);
}

/// The timeline starts at the first data call, whichever track it is on.
#[test]
fn the_first_data_call_can_be_send_klv() {
    let (mut push, peer) = recording(&elementary(true));
    let (klv_pts, video_pts): (i64, i64) = (900_000, 904_500);
    push.send_klv(&[7; 30], pts(klv_pts)).unwrap();
    push.send_video(&annexb(&[&nal(&[0x65], 100)]), pts(video_pts))
        .unwrap();
    let (_, units) = closed(push, peer);
    let channels: Vec<u8> = frames(&units).iter().map(|(c, _)| *c).collect();
    // The KLV's report and packet, the video's, and the two last reports
    // in track order.
    assert_eq!(channels, [3, 2, 1, 0, 1, 3]);
    let klv = sender_report(on_channel(&units, 3)[0]);
    let video = sender_report(on_channel(&units, 1)[0]);
    assert_eq!(klv.rtp_timestamp, rtp(on_channel(&units, 2)[0]).0.timestamp);
    let fifty_ms = (((video_pts - klv_pts) as u64) << 32) / 90_000;
    assert_eq!(video.ntp_timestamp - klv.ntp_timestamp, fifty_ms);
    let now = crate::rtcp::sender::ntp_from_system_time(std::time::SystemTime::now());
    assert!(now.abs_diff(klv.ntp_timestamp) >> 32 < 60);
}

#[test]
fn an_mp2t_report_pairs_the_wall_clock_with_the_packets_timestamp() {
    let (mut push, peer) = recording(&PushDescription::Mp2t);
    push.send_ts(&ts(1, 0)).unwrap();
    let (_, units) = closed(push, peer);
    let report = sender_report(on_channel(&units, 1)[0]);
    let (packet, _) = rtp(on_channel(&units, 0)[0]);
    assert_eq!(report.rtp_timestamp, packet.timestamp);
    let now = crate::rtcp::sender::ntp_from_system_time(std::time::SystemTime::now());
    assert!(now.abs_diff(report.ntp_timestamp) >> 32 < 60);
}

#[test]
fn a_receiver_report_in_the_same_segment_as_the_setup_reply_is_counted() {
    let (port, peer) = serve(|peer| {
        let announce = peer.request();
        peer.answer(&announce, "200 OK", "");
        let setup = peer.request();
        let headers = "Session: abc\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n";
        let mut segment = reply(&setup, "200 OK", headers);
        segment.extend(interleaved(1, &receiver_report(1, 0, 0)));
        peer.sock.write_all(&segment).unwrap();
        let record = peer.request();
        peer.answer(&record, "200 OK", "");
        peer.until_teardown().len()
    });
    let push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    eventually("the receiver report counted", || {
        push.stats().receiver_reports == 1
    });
    push.close().unwrap();
    joined(peer);
}

#[test]
fn a_receiver_report_for_a_track_reaches_the_loss_figures() {
    let (port, peer) = serve(|peer| {
        peer.accept_push();
        // The track's first frame is its sender report, which names the
        // SSRC a report block has to name.
        let Some(Unit::Frame(1, report)) = peer.read_unit() else {
            panic!("expected the first sender report");
        };
        let ssrc = sender_report(&report).ssrc;
        let about_another = interleaved(1, &receiver_report(!ssrc, 200, 999));
        peer.sock.write_all(&about_another).unwrap();
        let about_ours = interleaved(1, &receiver_report(ssrc, 77, 5));
        peer.sock.write_all(&about_ours).unwrap();
        // A frame on the channel the client sends its media on.
        peer.sock.write_all(&interleaved(0, &[0; 20])).unwrap();
        peer.until_teardown().len()
    });
    let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    push.send_ts(&ts(1, 0)).unwrap();
    eventually("both receiver reports and the stray frame", || {
        let stats = push.stats();
        stats.receiver_reports == 2 && stats.frames_dropped_inbound == 1
    });
    let stats = push.stats();
    assert_eq!((stats.fraction_lost_q8, stats.cumulative_lost), (77, 5));
    let socket = Transport::socket_stats(&push).unwrap();
    assert_eq!(socket.packets_lost_send, 5);
    assert_eq!(socket.packets_sent, 1);
    assert_eq!(socket.bytes_sent, 200);
    push.close().unwrap();
    joined(peer);
}

#[test]
fn the_loss_figures_are_those_of_the_track_whose_report_came_last() {
    let (second, gate) = mpsc::channel::<()>();
    let (port, peer) = serve(move |peer| {
        peer.accept_push();
        // Each track opens with its sender report, then its packet.
        let mut ssrcs = Vec::new();
        for _ in 0..4 {
            if let Some(Unit::Frame(1 | 3, report)) = peer.read_unit() {
                ssrcs.push(sender_report(&report).ssrc);
            }
        }
        let about_video = interleaved(1, &receiver_report(ssrcs[0], 10, 1));
        peer.sock.write_all(&about_video).unwrap();
        gate.recv_timeout(scaled(Duration::from_secs(20))).unwrap();
        let about_klv = interleaved(3, &receiver_report(ssrcs[1], 20, 2));
        peer.sock.write_all(&about_klv).unwrap();
        peer.until_teardown().len()
    });
    let mut push = RtspPush::connect(builder(port, "/live"), &elementary(true)).unwrap();
    push.send_video(&annexb(&[&nal(&[0x65], 50)]), pts(0))
        .unwrap();
    push.send_klv(&[7; 30], pts(0)).unwrap();
    eventually("the video's report", || push.stats().receiver_reports == 1);
    let stats = push.stats();
    assert_eq!((stats.fraction_lost_q8, stats.cumulative_lost), (10, 1));
    second.send(()).unwrap();
    eventually("the KLV's report", || push.stats().receiver_reports == 2);
    let stats = push.stats();
    assert_eq!((stats.fraction_lost_q8, stats.cumulative_lost), (20, 2));
    push.close().unwrap();
    joined(peer);
}

// ---- how a push ends ----------------------------------------------------

#[test]
fn close_after_an_accepted_teardown_is_clean_teardown() {
    let (mut push, peer) = recording(&PushDescription::Mp2t);
    push.send_ts(&ts(7, 0)).unwrap();
    let reason = push.client().life.end_reason.clone();
    let cancel = push.cancel_handle();
    assert_eq!(push.end_reason(), None);
    push.close().unwrap();
    assert_eq!(reason.get(), Some(EndReason::CleanTeardown));
    // Closing ends the client, whose handle reads cancelled from then on.
    assert!(cancel.is_cancelled());
    joined(peer);
}

#[test]
fn close_with_a_refused_teardown_returns_its_status_and_records_cancelled() {
    let (port, peer) = serve(|peer| {
        peer.accept_push();
        let teardown = peer.request();
        assert_eq!(teardown.method, RtspMethod::Teardown);
        // Without a `CSeq`, as one server refuses a method it lacks.
        let refusal = b"RTSP/1.0 501 Not Implemented\r\n\r\n";
        peer.sock.write_all(refusal).unwrap();
        peer.until_hangup().len()
    });
    let push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    let reason = push.client().life.end_reason.clone();
    let r = push.close();
    assert!(
        matches!(&r, Err(RtspError::Protocol { code: 501, .. })),
        "{r:?}"
    );
    assert_eq!(reason.get(), Some(EndReason::Cancelled));
    assert_eq!(joined(peer), 0);
}

#[test]
fn close_with_an_unanswered_teardown_times_out_and_records_cancelled() {
    let (port, peer) = serve(|peer| {
        peer.accept_push();
        peer.until_hangup().len()
    });
    let push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    let reason = push.client().life.end_reason.clone();
    let t0 = Instant::now();
    let r = push.close();
    assert!(matches!(&r, Err(RtspError::Timeout)), "{r:?}");
    // The TEARDOWN's 500 ms, not the request timeout's ten seconds.
    assert!(
        t0.elapsed() < scaled(Duration::from_secs(3)),
        "{:?}",
        t0.elapsed()
    );
    assert_eq!(reason.get(), Some(EndReason::Cancelled));
    assert_eq!(joined(peer), 1, "the TEARDOWN and nothing else");
}

#[test]
fn transport_close_with_a_refused_teardown_records_cancelled() {
    let (port, peer) = serve(|peer| {
        peer.accept_push();
        let teardown = peer.request();
        peer.answer(&teardown, "500 Internal Server Error", "");
        peer.until_hangup().len()
    });
    let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    Transport::close(&mut push);
    assert_eq!(push.end_reason(), Some(EndReason::Cancelled));
    // Closed is not alive, also while the server still holds the
    // connection.
    assert!(!push.is_session_alive());
    assert_eq!(push.send_ts(&ts(7, 0)), Err(TransportError::Closed));
    drop(push);
    assert_eq!(joined(peer), 0, "one TEARDOWN, and none from the drop");
}

/// A KLV unit so large that a queue of them is far more than the
/// connection holds while the server reads nothing.
static BIG_UNIT: [u8; 60_000] = [0xAB; 60_000];

/// Send [`BIG_UNIT`]s until the queue is full, against a server that reads
/// nothing: whatever the connection still takes, most of them stay
/// queued. Returns the number sent.
///
/// The server has to read again within five seconds of the connection
/// taking its last byte, or the client ends the connection as stalled:
/// a test fills (some 60 MB of copies) and opens its gate well inside
/// that, also many times slower than natively.
fn fill_the_queue(push: &mut RtspPush) -> usize {
    let queue = push.client().driver.media_queue();
    let mut sent = 0;
    while queue.len() < MEDIA_QUEUE_BOUND {
        push.send_klv(&BIG_UNIT, pts(sent as i64)).unwrap();
        sent += 1;
    }
    sent
}

/// The stall rule would end the wait only after five seconds, so within
/// the bound here nothing but the cancel does.
#[test]
fn a_cancel_makes_a_parked_send_explicit_close_promptly() {
    let (mut push, open, peer) = recording_gated(&elementary(true), |peer| peer.until_hangup());
    let canceller = std::thread::spawn({
        let (queue, cancel) = (push.client().driver.media_queue(), push.cancel_handle());
        move || {
            eventually("the media queue full", || queue.len() == MEDIA_QUEUE_BOUND);
            // Pacing: the sender is parked by now, not between two sends.
            std::thread::sleep(Duration::from_millis(50));
            let at = Instant::now();
            cancel.cancel();
            at
        }
    });
    let refused = loop {
        if let Err(e) = push.send_klv(&BIG_UNIT, pts(0)) {
            break e;
        }
    };
    let returned = Instant::now();
    assert!(is_explicit_close(&refused), "{refused:?}");
    let cancelled = canceller.join().unwrap();
    let took = returned.saturating_duration_since(cancelled);
    assert!(
        took <= scaled(Duration::from_secs(1)),
        "the parked send returned {took:?} after the cancel"
    );
    // The caller's send recorded the end; the session itself is open.
    assert_eq!(push.end_reason(), Some(EndReason::Cancelled));
    assert!(push.is_session_alive());
    assert!(!Transport::is_alive(&push));
    let r = push.send_video(&annexb(&[&nal(&[0x65], 20)]), pts(0));
    assert!(r.as_ref().is_err_and(is_explicit_close), "{r:?}");
    // The cancel is reported ahead of a call the push would refuse anyway.
    assert_eq!(push.send_ts(&ts(7, 0)), Err(TransportError::ExplicitClose));
    let r = push.pause();
    assert!(matches!(&r, Err(RtspError::LocalCancel)), "{r:?}");
    // The drop gives its TEARDOWN half a second to be written: the server
    // is reading again before it starts.
    let queue = push.client().driver.media_queue();
    open.send(()).unwrap();
    eventually("the server reading again", || {
        queue.len() < MEDIA_QUEUE_BOUND
    });
    drop(push);
    // The cancelled pause wrote no PAUSE; the drop wrote its TEARDOWN.
    let units = joined(peer);
    let methods: Vec<RtspMethod> = requests(&units).iter().map(|r| r.method).collect();
    assert_eq!(methods, [RtspMethod::Teardown]);
}

#[test]
fn drop_drops_the_queue_and_writes_teardown() {
    let (mut push, open, peer) = recording_gated(&elementary(true), |peer| peer.until_hangup());
    fill_the_queue(&mut push);
    let queued = push.stats().packets_sent + push.stats().sender_reports_sent;
    let queue = push.client().driver.media_queue();
    let reason = push.client().life.end_reason.clone();
    // The server reads again, and the push is dropped with its queue all
    // but full.
    open.send(()).unwrap();
    eventually("the server reading again", || {
        queue.len() < MEDIA_QUEUE_BOUND
    });
    let t0 = Instant::now();
    drop(push);
    let took = t0.elapsed();
    // A drain would have had tens of megabytes to wait for.
    assert!(took < scaled(Duration::from_secs(2)), "Drop took {took:?}");
    assert_eq!(reason.get(), Some(EndReason::Cancelled));
    let units = joined(peer);
    let dropped = queue.dropped_at_close();
    assert!(dropped > 0, "nothing was dropped");
    // What was not dropped arrived, and the TEARDOWN behind it.
    assert_eq!(frames(&units).len() as u64 + dropped, queued);
    let Some(Unit::Request(last)) = units.last() else {
        panic!("the last thing written is not a request");
    };
    assert_eq!(last.method, RtspMethod::Teardown);
    assert_eq!(requests(&units).len(), 1);
}

/// The media queue can close with no reason recorded (the client's
/// thread is gone without having said why): a data call then reports the
/// push closed.
#[test]
fn a_closed_queue_with_no_reason_recorded_is_closed() {
    use crate::rtsp::client::media_queue::MediaWaitEnd;
    let (push, peer) = recording(&PushDescription::Mp2t);
    assert_eq!(push.end_reason(), None);
    assert_eq!(push.refusal(MediaWaitEnd::Ended), TransportError::Closed);
    // Reporting it recorded nothing.
    assert_eq!(push.end_reason(), None);
    closed(push, peer);
}

/// A push whose server took the handshake and then did `ending` to the
/// connection, once the client's thread has recorded the end.
fn ended_by(ending: impl FnOnce(&mut Peer) + Send + 'static) -> (RtspPush, JoinHandle<()>) {
    let (port, peer) = serve(move |peer| {
        peer.accept_push();
        ending(peer);
    });
    let push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    eventually("the client's thread recorded the end", || {
        push.end_reason().is_some()
    });
    (push, peer)
}

/// What `send_ts` returns once the end has reached the media queue. The
/// client's thread records the end before it closes the queue, so a send
/// in between is still taken; a refused one counts nothing.
fn refused_send(push: &mut RtspPush) -> TransportError {
    let give_up = Instant::now() + scaled(Duration::from_secs(5));
    loop {
        let before = push.stats().packets_sent;
        if let Err(e) = push.send_ts(&ts(7, 0)) {
            assert_eq!(push.stats().packets_sent, before, "a refused send counted");
            return e;
        }
        assert!(Instant::now() < give_up, "sends were still taken");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn the_peer_closing_gives_broken_clean_eof() {
    let (mut push, peer) = ended_by(|_| {});
    let e = refused_send(&mut push);
    assert_eq!(broken_cause(&e), Some(BrokenCause::CleanEof), "{e:?}");
    assert_eq!(push.end_reason(), Some(EndReason::CleanTeardown));
    assert!(!Transport::is_alive(&push));
    joined(peer);
}

/// The server resets only after it has read something the client sent
/// behind the handshake: a reset can discard what the other side has not
/// read yet, the RECORD's answer included.
#[test]
fn a_reset_gives_broken_unspecified() {
    let (port, peer) = serve(|peer| {
        peer.accept_push();
        peer.read_unit().expect("the client's first frame");
        // Closing with no linger time resets the connection.
        socket2::SockRef::from(&peer.sock)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
    });
    let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    push.send_ts(&ts(7, 0)).unwrap();
    eventually("the client's thread recorded the reset", || {
        push.end_reason().is_some()
    });
    let e = refused_send(&mut push);
    assert_eq!(broken_cause(&e), Some(BrokenCause::Unspecified), "{e:?}");
    assert!(
        matches!(push.end_reason(), Some(EndReason::TransportFailed { .. })),
        "{:?}",
        push.end_reason()
    );
    joined(peer);
}

/// A send that finds the push ended has queued nothing: neither its
/// packet nor the sender report that goes ahead of it.
#[test]
fn a_send_refused_because_the_push_ended_queued_nothing() {
    // The server resets once `connect` has read the RECORD's answer, which
    // a reset could discard.
    let (mut push, open, peer) = recording_gated(&PushDescription::Mp2t, |peer| {
        socket2::SockRef::from(&peer.sock)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
    });
    open.send(()).unwrap();
    let queue = push.client().driver.media_queue();
    eventually("the media queue closed", || queue.is_closed());
    let e = push.send_ts(&ts(7, 0)).unwrap_err();
    assert_eq!(broken_cause(&e), Some(BrokenCause::Unspecified), "{e:?}");
    let stats = push.stats();
    assert_eq!(stats.sender_reports_sent, 0);
    assert_eq!(stats.packets_sent, 0);
    assert_eq!(queue.dropped_at_close(), 0);
    joined(peer);
}

/// The server reads the first frame of a send only once the send has
/// queued its report and its packet together, so that send returned `Ok`,
/// whatever ends the push after it.
#[test]
fn a_send_whose_first_frame_the_peer_read_returned_ok() {
    let (read_tx, read) = mpsc::channel();
    let (port, peer) = serve(move |peer| {
        peer.accept_push();
        let first = peer.read_unit().expect("the client's first frame");
        read_tx.send(()).unwrap();
        socket2::SockRef::from(&peer.sock)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        first
    });
    let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    let sent = push.send_ts(&ts(7, 0));
    read.recv_timeout(scaled(Duration::from_secs(5)))
        .expect("the server read a frame");
    assert_eq!(sent, Ok(()));
    let stats = push.stats();
    assert_eq!(stats.sender_reports_sent, 1);
    assert_eq!(stats.packets_sent, 1);
    // What it read is the report that goes ahead of the packet.
    assert!(
        matches!(joined(peer), Unit::Frame(1, _)),
        "the first frame is not the report"
    );
}

/// One round of the test below: a KLV push against a server that reads
/// nothing, its queue filled to one free place, then a send whose report
/// is due, cancelled once it waits for room. Returns the queue's length
/// before that send and after it, and the counts before and after; `None`
/// when the send found room after all and was taken whole.
///
/// The connection can take bytes at any time, also long after it last
/// did: a write the client's thread makes when it is woken can then move
/// a frame out and leave room. Waiting for the queue's length to hold
/// does not prevent it.
fn a_cancelled_paired_send() -> Option<(usize, usize, PushStats, PushStats)> {
    let (mut push, open, peer) = recording_gated(&elementary(true), |peer| peer.until_hangup());
    let queue = push.client().driver.media_queue();
    let mut sent = 0;
    while queue.len() < MEDIA_QUEUE_BOUND - 1 {
        push.send_klv(&BIG_UNIT, pts(sent)).unwrap();
        sent += 1;
    }
    let (queued, before) = (queue.len(), push.stats());
    // The KLV track's next report is due.
    push.clock_skew = Duration::from_secs(5);
    let returned = Arc::new(AtomicBool::new(false));
    let canceller = std::thread::spawn({
        let (queue, cancel, returned) = (queue.clone(), push.cancel_handle(), returned.clone());
        move || {
            let give_up = Instant::now() + scaled(Duration::from_secs(5));
            while queue.parked() == 0 {
                if returned.load(Ordering::Acquire) {
                    return;
                }
                assert!(Instant::now() < give_up, "the send never waited for room");
                std::thread::sleep(Duration::from_millis(1));
            }
            cancel.cancel();
        }
    });
    let r = push.send_klv(&BIG_UNIT, pts(sent));
    returned.store(true, Ordering::Release);
    canceller.join().unwrap();
    let (left, after) = (queue.len(), push.stats());
    // The drop gives its TEARDOWN half a second to be written: the server
    // is reading again before it starts.
    open.send(()).unwrap();
    eventually("the server reading again", || queue.len() < left);
    drop(push);
    joined(peer);
    if r.is_ok() {
        return None;
    }
    assert!(r.as_ref().is_err_and(is_explicit_close), "{r:?}");
    Some((queued, left, before, after))
}

/// A sender report and the packet behind it wait for room together: a
/// send cancelled there has queued neither, so no report reaches the
/// server for a send the caller was told failed.
#[test]
fn a_send_cancelled_while_its_report_and_packet_wait_for_room_queued_neither() {
    // A round whose send found room after all refused nothing: the next
    // one runs.
    let (queued, left, before, after) = (0..3)
        .find_map(|_| a_cancelled_paired_send())
        .expect("in three rounds no send with a due report waited for room");
    assert_eq!(
        after.sender_reports_sent, before.sender_reports_sent,
        "the cancelled send counted its report"
    );
    assert_eq!(after.packets_sent, before.packets_sent);
    // The client's thread can still have written a frame of the earlier
    // sends: the queue may only have shrunk.
    assert!(
        left <= queued,
        "the cancelled send queued a frame: {left} after {queued}"
    );
}

#[test]
fn a_framing_violation_gives_broken_and_protocol_error() {
    let (mut push, peer) = ended_by(|peer| {
        let garbage = b"RTSP/1.0 200 OK\r\nContent-Length: many\r\n\r\n";
        peer.sock.write_all(garbage).unwrap();
        peer.until_hangup();
    });
    let e = refused_send(&mut push);
    assert_eq!(broken_cause(&e), Some(BrokenCause::Unspecified), "{e:?}");
    assert!(
        matches!(push.end_reason(), Some(EndReason::ProtocolError { .. })),
        "{:?}",
        push.end_reason()
    );
    drop(push);
    joined(peer);
}

#[test]
fn a_ping_answered_454_gives_broken_and_session_expired() {
    let (port, peer) = serve(|peer| {
        peer.accept_push();
        let ping = peer.request();
        assert_eq!(ping.method, RtspMethod::Options);
        peer.answer(&ping, "454 Session Not Found", "");
        peer.until_hangup();
    });
    let pinging = builder(port, "/live").keepalive_interval(Duration::from_millis(40));
    let mut push = RtspPush::connect(pinging, &PushDescription::Mp2t).unwrap();
    // The flag is stored after the reason: wait on the flag, then read it.
    eventually("the session dead", || !push.is_session_alive());
    assert_eq!(push.end_reason(), Some(EndReason::SessionExpired));
    let e = refused_send(&mut push);
    assert_eq!(broken_cause(&e), Some(BrokenCause::Unspecified), "{e:?}");
    assert_eq!(push.end_reason(), Some(EndReason::SessionExpired));
    drop(push);
    joined(peer);
}

/// On a session the server forgot, its connection still open, the client
/// refuses a pause and a resume itself: neither is written.
#[test]
fn pause_and_resume_on_an_expired_session_are_not_allowed() {
    let (port, peer) = serve(|peer| {
        peer.accept_push();
        let ping = peer.request();
        assert_eq!(ping.method, RtspMethod::Options);
        peer.answer(&ping, "454 Session Not Found", "");
        peer.until_hangup()
    });
    let pinging = builder(port, "/live").keepalive_interval(Duration::from_millis(40));
    let mut push = RtspPush::connect(pinging, &PushDescription::Mp2t).unwrap();
    eventually("the ping's answer recorded", || {
        push.end_reason() == Some(EndReason::SessionExpired)
    });
    let r = push.pause();
    assert!(matches!(r, Err(RtspError::NotAllowed { .. })), "{r:?}");
    let r = push.resume();
    assert!(matches!(r, Err(RtspError::NotAllowed { .. })), "{r:?}");
    drop(push);
    // Only the TEARDOWN of the drop followed the ping.
    let methods: Vec<RtspMethod> = joined(peer)
        .iter()
        .filter_map(|unit| match unit {
            Unit::Request(request) => Some(request.method),
            Unit::Frame(..) => None,
        })
        .collect();
    assert_eq!(methods, [RtspMethod::Teardown]);
}

#[test]
fn a_send_after_a_cancel_and_a_peer_close_is_explicit_close() {
    // The server closes first, then the caller cancels.
    let (mut push, peer) = ended_by(|_| {});
    push.cancel_handle().cancel();
    assert_eq!(push.send_ts(&ts(7, 0)), Err(TransportError::ExplicitClose));
    joined(peer);

    // The caller cancels first, then the server closes.
    let (close, closing) = mpsc::channel::<()>();
    let (port, peer) = serve(move |peer| {
        peer.accept_push();
        closing
            .recv_timeout(scaled(Duration::from_secs(20)))
            .unwrap();
    });
    let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    push.cancel_handle().cancel();
    close.send(()).unwrap();
    eventually("the session dead", || !push.is_session_alive());
    assert!(push.end_reason().is_some());
    assert_eq!(push.send_ts(&ts(7, 0)), Err(TransportError::ExplicitClose));
    joined(peer);
}

#[test]
fn close_delivers_every_queued_frame_then_teardown() {
    let (mut push, open, peer) = recording_gated(&elementary(true), |peer| peer.until_teardown());
    let sent = fill_the_queue(&mut push);
    let queue = push.client().driver.media_queue();
    open.send(()).unwrap();
    push.close().unwrap();
    assert_eq!(queue.dropped_at_close(), 0);
    let units = joined(peer);
    let packets = on_channel(&units, 2);
    assert_eq!(packets.len(), sent);
    let (first, _) = rtp(packets[0]);
    for (i, packet) in packets.iter().enumerate() {
        assert_eq!(rtp(packet).0.seq, first.seq.wrapping_add(i as u16));
    }
    // Every frame, then the TEARDOWN.
    assert_eq!(units.len(), sent + 3, "two reports and the TEARDOWN");
    assert!(matches!(units.last(), Some(Unit::Request(r)) if r.method == RtspMethod::Teardown));
}

/// `close` on a session the server forgot while media was queued: a ping
/// is answered `454` with the queue full, the frames are dropped, and the
/// TEARDOWN that `close` still writes is answered `teardown_status`. With
/// no status the server answers nothing: it fires the push's cancel when
/// it reads the TEARDOWN, so the cancel lands after the close's wait for
/// the queue has ended, and hangs up.
fn close_after_expiry_dropped_media(
    teardown_status: Option<&'static str>,
) -> Result<(), RtspError> {
    closed_after_expiry_dropped_media(teardown_status, RtspPush::close).0
}

/// [`close_after_expiry_dropped_media`] with `close` as the way the push
/// is closed; returns what `close` did and the push's handle.
fn closed_after_expiry_dropped_media<T>(
    teardown_status: Option<&'static str>,
    close: impl FnOnce(RtspPush) -> T,
) -> (T, PushStatsHandle) {
    let (held, holding) = mpsc::channel::<()>();
    let (open, gate) = mpsc::channel::<RtspCancelHandle>();
    let (port, peer) = serve(move |peer| {
        peer.accept_push();
        // A ping is held unanswered while the client fills its queue
        // against a server that reads nothing.
        let ping = peer.request();
        assert_eq!(ping.method, RtspMethod::Options);
        held.send(()).unwrap();
        let cancel = gate
            .recv_timeout(scaled(Duration::from_secs(20)))
            .expect("the test opens the gate");
        // From here on the server knows no session: the held ping and
        // every later one are answered so.
        peer.answer(&ping, "454 Session Not Found", "");
        loop {
            let unit = peer.read_unit().expect("a TEARDOWN before the hang-up");
            let Unit::Request(request) = unit else {
                continue;
            };
            if request.method == RtspMethod::Teardown {
                match teardown_status {
                    Some(status) => peer.answer(&request, status, ""),
                    None => cancel.cancel(),
                }
                return;
            }
            peer.answer(&request, "454 Session Not Found", "");
        }
    });
    let pinging = builder(port, "/live").keepalive_interval(Duration::from_millis(40));
    let mut push = RtspPush::connect(pinging, &elementary(true)).unwrap();
    let handle = push.stats_handle();
    holding
        .recv_timeout(scaled(Duration::from_secs(5)))
        .expect("a ping reaches the server");
    fill_the_queue(&mut push);
    let queue = push.client().driver.media_queue();
    open.send(push.cancel_handle()).unwrap();
    // The flag is stored after the reason: wait on the flag, then read it.
    eventually("the session dead", || !push.is_session_alive());
    assert_eq!(push.end_reason(), Some(EndReason::SessionExpired));
    // The queue closes a moment after the session is marked dead.
    eventually("the queued frames dropped", || {
        push.stats().frames_dropped_at_close > 0
    });
    let dropped = push.stats().frames_dropped_at_close;
    assert_eq!(handle.stats().frames_dropped_at_close, dropped);
    let r = close(push);
    assert_eq!(queue.dropped_at_close(), dropped);
    // The handle keeps the loss readable once the push is gone.
    assert_eq!(handle.stats().frames_dropped_at_close, dropped);
    // The server read the TEARDOWN: its script ends there.
    joined(peer);
    (r, handle)
}

/// A session the server forgot while media was queued: the frames are
/// dropped, the TEARDOWN is still written and answered `454`, which ends
/// the session as asked, and `close` does not report that as success.
#[test]
fn close_after_a_ping_454_dropped_queued_media_is_an_error() {
    let r = close_after_expiry_dropped_media(Some("454 Session Not Found"));
    assert!(
        matches!(&r, Err(RtspError::Protocol { code: 454, .. })),
        "{r:?}"
    );
}

/// The loss is what `close` reports, whatever the server then makes of
/// the TEARDOWN: a refusal with another status does not take its place.
#[test]
fn close_reports_the_lost_media_whatever_the_teardown_is_answered() {
    let r = close_after_expiry_dropped_media(Some("501 Not Implemented"));
    assert!(
        matches!(&r, Err(RtspError::Protocol { code: 454, .. })),
        "{r:?}"
    );
}

/// The cancel comes first: a close that lost media and whose cancel has
/// fired by the time it returns reports the cancel, not the loss. Here the
/// cancel fires once the wait for the queue is over, while the TEARDOWN
/// waits for its reply.
#[test]
fn a_cancelled_close_that_lost_media_reports_the_cancel() {
    let r = close_after_expiry_dropped_media(None);
    assert!(matches!(&r, Err(RtspError::LocalCancel)), "{r:?}");
}

/// A frame announces its length in 16 bits: what does not fit is refused,
/// not cut.
#[test]
fn a_frame_over_the_16_bit_length_is_too_large() {
    use super::session::frame;
    let most = vec![0xA5u8; usize::from(u16::MAX) - 12];
    let whole = frame(7, &[&[1u8; 12], &most]).unwrap();
    assert_eq!(whole.len(), 4 + 65_535);
    assert_eq!(whole[..4], [b'$', 7, 0xFF, 0xFF]);
    assert_eq!(whole[4..16], [1u8; 12]);
    assert_eq!(whole[16..], most[..]);
    // One byte more, wherever it is.
    for parts in [
        [&[1u8; 13][..], &most[..]],
        [&[1u8; 12][..], &[most.as_slice(), &[0]].concat()[..]],
    ] {
        let r = frame(7, &parts);
        assert!(
            matches!(
                r,
                Err(TransportError::TooLarge {
                    len: 65_536,
                    max: 65_535
                })
            ),
            "{r:?}"
        );
    }
}

// ---- what close calls lost media -------------------------------------

mod lost {
    use super::super::session::{Queued, QueuedKinds, media_lost};
    use crate::rtsp::client::media_queue::{MEDIA_QUEUE_BOUND, MediaWaitEnd};
    use tst_core::transport::EndReason;

    use Queued::{Media, Report};

    fn noted(kinds: &[Queued]) -> QueuedKinds {
        let mut q = QueuedKinds::default();
        for k in kinds {
            q.note(*k);
        }
        q
    }

    /// `media_lost` for a session that expired while the close waited.
    fn expired(kinds: &[Queued], dropped: u64) -> bool {
        media_lost(
            Err(MediaWaitEnd::Ended),
            Some(EndReason::SessionExpired),
            &noted(kinds),
            dropped,
        )
    }

    #[test]
    fn nothing_dropped_is_nothing_lost() {
        assert!(!expired(&[Report, Media, Media, Report], 0));
    }

    #[test]
    fn only_the_closes_own_reports_dropped_is_nothing_lost() {
        // Two tracks: media, then the last report of each.
        assert!(!expired(&[Report, Media, Report, Media, Report, Report], 2));
    }

    #[test]
    fn media_dropped_with_the_reports_behind_it_is_lost() {
        assert!(expired(&[Report, Media, Media, Report], 2));
        assert!(expired(&[Report, Media, Media, Report], 4));
    }

    /// A paused push queues no last report at its close; the reports its
    /// pause queued are not media.
    #[test]
    fn only_a_pauses_reports_dropped_is_nothing_lost() {
        assert!(!expired(&[Report, Media, Media, Report, Report], 2));
    }

    /// A send queued its leading report and the queue then refused the
    /// packet: the caller saw that send fail, and the report is not media.
    #[test]
    fn the_report_of_a_refused_send_dropped_is_nothing_lost() {
        assert!(!expired(&[Report, Media, Report], 1));
    }

    #[test]
    fn a_close_ended_by_its_cancel_or_drained_reports_no_loss() {
        let q = noted(&[Report, Media, Media]);
        let expired = Some(EndReason::SessionExpired);
        assert!(!media_lost(
            Err(MediaWaitEnd::Cancelled),
            expired.clone(),
            &q,
            2
        ));
        assert!(!media_lost(Ok(()), expired, &q, 0));
    }

    /// Media dropped for another end is reported by the TEARDOWN that
    /// cannot be written, not as an expired session.
    #[test]
    fn media_dropped_for_another_end_is_not_an_expired_session() {
        let q = noted(&[Report, Media, Media]);
        for reason in [
            None,
            Some(EndReason::CleanTeardown),
            Some(EndReason::Cancelled),
        ] {
            assert!(!media_lost(Err(MediaWaitEnd::Ended), reason, &q, 2));
        }
    }

    /// The note keeps as many frames as the queue holds, so every frame
    /// the queue can drop is among them, and none older.
    #[test]
    fn the_note_keeps_as_many_frames_as_the_queue_holds() {
        let mut q = QueuedKinds::default();
        q.note(Media);
        for _ in 0..MEDIA_QUEUE_BOUND {
            q.note(Report);
        }
        assert_eq!(q.len(), MEDIA_QUEUE_BOUND);
        // The media frame fell out: the queue could not still hold it.
        assert!(!q.media_among_last(u64::MAX));
        q.note(Media);
        assert!(q.media_among_last(1));
        assert!(!q.media_among_last(0));
    }
}

/// The push notes each frame it queues as a report or media, also the
/// last reports of its close, and nothing for a call it refuses.
#[test]
fn the_push_notes_what_it_queues() {
    use super::session::Queued::{Media, Report};
    let (mut push, peer) = recording(&PushDescription::Mp2t);
    push.send_ts(&ts(7, 0)).unwrap();
    push.send_ts(&ts(7, 1)).unwrap();
    // Refused before anything is queued.
    assert!(push.send_ts(&ts(1, 0)[..100]).is_err());
    assert_eq!(push.queued.kinds(), [Report, Media, Media]);
    Transport::close(&mut push);
    assert_eq!(push.queued.kinds(), [Report, Media, Media, Report]);
    drop(push);
    joined(peer);
}

/// A session the server forgot after every frame was written: nothing was
/// lost, so `close` reports the TEARDOWN's answer, which accepts the end.
#[test]
fn close_after_a_ping_454_with_nothing_queued_is_the_teardowns_result() {
    let (port, peer) = serve(|peer| {
        peer.accept_push();
        // Pings are held until both frames of the one send were read, so
        // the session ends with nothing left to write.
        let mut frames = 0;
        let mut held = Vec::new();
        while frames < 2 || held.is_empty() {
            match peer.read_unit().expect("frames and a ping") {
                Unit::Frame(..) => frames += 1,
                Unit::Request(ping) => {
                    assert_eq!(ping.method, RtspMethod::Options);
                    held.push(ping);
                }
            }
        }
        for ping in &held {
            peer.answer(ping, "454 Session Not Found", "");
        }
        loop {
            let unit = peer.read_unit().expect("a TEARDOWN before the hang-up");
            let Unit::Request(request) = unit else {
                panic!("a frame after the session ended");
            };
            peer.answer(&request, "454 Session Not Found", "");
            if request.method == RtspMethod::Teardown {
                return;
            }
        }
    });
    let pinging = builder(port, "/live").keepalive_interval(Duration::from_millis(40));
    let mut push = RtspPush::connect(pinging, &PushDescription::Mp2t).unwrap();
    push.send_ts(&ts(7, 0)).unwrap();
    eventually("the ping's answer recorded", || {
        push.end_reason() == Some(EndReason::SessionExpired)
    });
    assert_eq!(push.stats().frames_dropped_at_close, 0);
    push.close().unwrap();
    joined(peer);
}

#[test]
fn transport_close_delivers_the_queue_tears_down_once_and_later_sends_are_closed() {
    let (mut push, open, peer) = recording_gated(&elementary(true), |peer| peer.until_teardown());
    let sent = fill_the_queue(&mut push);
    open.send(()).unwrap();
    Transport::close(&mut push);
    assert_eq!(push.end_reason(), Some(EndReason::CleanTeardown));
    assert!(!push.is_session_alive());
    // One answer from the control calls too, whether or not the stopped
    // thread has ended yet.
    for _ in 0..2 {
        let closed = "the push is closed";
        let r = push.pause();
        assert!(
            matches!(&r, Err(RtspError::NotAllowed { detail }) if *detail == closed),
            "{r:?}"
        );
        let r = push.resume();
        assert!(
            matches!(&r, Err(RtspError::NotAllowed { detail }) if *detail == closed),
            "{r:?}"
        );
        eventually("the client's thread ended", || {
            Arc::strong_count(&push.client().life.session_dead) == 1
        });
    }
    let r = push.send_klv(&[1, 2, 3], pts(0));
    assert!(
        matches!(r, Err(PushError::Transport(TransportError::Closed))),
        "{r:?}"
    );
    assert_eq!(push.send_ts(&ts(7, 0)), Err(TransportError::Closed));
    let r = Transport::send_bytes(&mut push, &ts(7, 0));
    assert_eq!(r, Err(TransportError::Closed));
    assert!(!Transport::is_alive(&push));
    assert!(Transport::socket_stats(&push).is_none());
    assert_eq!(push.stats().frames_dropped_at_close, 0);
    // The caller's own close is not a cancel.
    assert!(!push.cancel_handle().is_cancelled());
    let units = joined(peer);
    assert_eq!(on_channel(&units, 2).len(), sent);
    assert_eq!(units.len(), sent + 3, "two reports and the TEARDOWN");
    assert!(matches!(units.last(), Some(Unit::Request(r)) if r.method == RtspMethod::Teardown));
    // A second close and the consuming one write nothing: the server has
    // hung up, and neither fails on it.
    Transport::close(&mut push);
    push.close().unwrap();
}

#[test]
fn pause_drains_then_sends_pause_and_nothing_follows_it() {
    let (mut push, open, peer) = recording_gated(&elementary(true), |peer| peer.until_teardown());
    let sent = fill_the_queue(&mut push);
    open.send(()).unwrap();
    push.pause().unwrap();
    // A second pause is refused and queues no report.
    let r = push.pause();
    assert!(matches!(&r, Err(RtspError::NotAllowed { .. })), "{r:?}");
    assert_eq!(push.stats().sender_reports_sent, 2);
    push.close().unwrap();
    let units = joined(peer);
    // Every packet and the track's last report, then PAUSE, then nothing
    // but the TEARDOWN.
    assert_eq!(units.len(), sent + 4);
    assert_eq!(on_channel(&units[..sent + 2], 2).len(), sent);
    assert!(matches!(&units[sent + 1], Unit::Frame(3, _)));
    let tail = requests(&units[sent + 2..]);
    let tail: Vec<RtspMethod> = tail.iter().map(|r| r.method).collect();
    assert_eq!(tail, [RtspMethod::Pause, RtspMethod::Teardown]);
}

#[test]
fn resume_records_again_and_a_frame_sent_while_paused_is_written() {
    let (mut push, peer) = recording(&PushDescription::Mp2t);
    push.send_ts(&ts(1, 1)).unwrap();
    push.pause().unwrap();
    push.send_ts(&ts(1, 2)).unwrap();
    // A request goes ahead of queued media: the RECORD waits here until
    // the client's thread has taken the packet.
    let queue = push.client().driver.media_queue();
    eventually("the packet sent while paused taken", || queue.len() == 0);
    push.resume().unwrap();
    push.send_ts(&ts(1, 3)).unwrap();
    let (_, units) = closed(push, peer);
    let shape: Vec<String> = units
        .iter()
        .map(|unit| match unit {
            Unit::Request(r) => format!("{:?}", r.method),
            Unit::Frame(channel, _) => channel.to_string(),
        })
        .collect();
    assert_eq!(
        shape,
        ["1", "0", "1", "Pause", "0", "Record", "0", "1", "Teardown"]
    );
}

#[test]
fn resume_while_recording_is_refused_locally() {
    let (mut push, peer) = recording(&PushDescription::Mp2t);
    let r = push.resume();
    assert!(matches!(&r, Err(RtspError::NotAllowed { .. })), "{r:?}");
    assert!(push.is_session_alive());
    push.send_ts(&ts(1, 0)).unwrap();
    let (_, units) = closed(push, peer);
    let methods: Vec<RtspMethod> = requests(&units).iter().map(|r| r.method).collect();
    assert_eq!(methods, [RtspMethod::Teardown]);
}

#[test]
fn a_pause_answered_454_is_protocol_and_the_session_stays() {
    let (port, peer) = serve(|peer| {
        peer.accept_push();
        let pause = peer.request();
        peer.answer(&pause, "454 Session Not Found", "");
        peer.until_teardown()
    });
    let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    let r = push.pause();
    assert!(
        matches!(&r, Err(RtspError::Protocol { code: 454, .. })),
        "{r:?}"
    );
    assert!(push.is_session_alive());
    assert_eq!(push.end_reason(), None);
    push.send_ts(&ts(1, 0)).unwrap();
    push.close().unwrap();
    let units = joined(peer);
    assert_eq!(on_channel(&units, 0).len(), 1);
}

#[test]
fn the_transport_impl_reports_max_payload_1316_and_is_alive() {
    let (mut push, peer) = recording(&PushDescription::Mp2t);
    assert_eq!(PUSH_MP2T_MAX_PAYLOAD, 1316);
    assert_eq!(Transport::max_payload(&push), 1316);
    assert!(Transport::is_alive(&push));
    // The owner of a type-erased shell reaches the push itself.
    let any = Transport::as_any(&push).expect("the push opts in");
    assert_eq!(
        any.downcast_ref::<RtspPush>().map(RtspPush::session_id),
        Some(SESSION)
    );
    Transport::send_bytes(&mut push, &ts(7, 9)).unwrap();
    let handle = Transport::cancel_handle(&push).expect("a cancel handle");
    assert!(!handle.is_cancelled());
    let stats = Transport::socket_stats(&push).unwrap();
    assert_eq!((stats.packets_sent, stats.bytes_sent), (1, 12 + 1316));
    // The trait's handle is the push's own.
    handle.cancel();
    assert!(push.cancel_handle().is_cancelled());
    assert!(!Transport::is_alive(&push));
    drop(push);
    joined(peer);
}

// ---- the stats handle -------------------------------------------------

// The handle is read from threads the push is not on.
const _: fn() = || {
    fn sync<T: Sync + Send + Clone + std::fmt::Debug>() {}
    sync::<super::PushStatsHandle>();
    sync::<super::PushCloseOutcome>();
};

/// A send parks against a server that reads nothing: the handle answers on
/// another thread while the sending thread still holds the push.
#[test]
fn the_stats_handle_answers_while_a_send_holds_the_push() {
    let (mut push, open, peer) = recording_gated(&elementary(true), |peer| peer.until_hangup());
    let handle = push.stats_handle();
    let queue = push.client().driver.media_queue();
    let cancel = push.cancel_handle();
    let sender = std::thread::spawn(move || {
        let refused = loop {
            if let Err(e) = push.send_klv(&BIG_UNIT, pts(0)) {
                break e;
            }
        };
        (refused, push)
    });
    eventually("the media queue full", || queue.len() == MEDIA_QUEUE_BOUND);
    eventually("the send parked on the queue", || queue.parked() == 1);
    let (tx, rx) = mpsc::channel();
    let reader = {
        let handle = handle.clone();
        std::thread::spawn(move || {
            let _ = tx.send((handle.stats(), handle.end_reason()));
        })
    };
    let (stats, reason) = rx
        .recv_timeout(scaled(Duration::from_secs(5)))
        .expect("the handle answered while the send held the push");
    reader.join().unwrap();
    assert!(!sender.is_finished(), "the send still holds the push");
    assert!(stats.packets_sent >= MEDIA_QUEUE_BOUND as u64, "{stats:?}");
    assert_eq!(reason, None);

    cancel.cancel();
    let (refused, push) = sender.join().unwrap();
    assert!(is_explicit_close(&refused), "{refused:?}");
    assert_eq!(handle.stats(), push.stats());
    assert_eq!(handle.end_reason(), Some(EndReason::Cancelled));
    let queue = push.client().driver.media_queue();
    open.send(()).unwrap();
    eventually("the server reading again", || {
        queue.len() < MEDIA_QUEUE_BOUND
    });
    drop(push);
    joined(peer);
}

/// After `close` the handle reads the push's last counters: what the server
/// was sent, the close's own sender report included.
#[test]
fn the_stats_handle_answers_after_close_with_the_last_values() {
    let (mut push, peer) = recording(&PushDescription::Mp2t);
    let handle = push.stats_handle();
    for i in 0..3 {
        push.send_ts(&ts(7, i)).unwrap();
    }
    let before = push.stats();
    let (_, units) = closed(push, peer);
    let after = handle.stats();
    assert_eq!(after.packets_sent, before.packets_sent);
    assert_eq!(after.bytes_sent, before.bytes_sent);
    assert!(
        after.sender_reports_sent > before.sender_reports_sent,
        "{after:?}"
    );
    assert_eq!(
        frames(&units).len() as u64,
        after.packets_sent + after.sender_reports_sent,
        "every counted frame reached the server"
    );
    assert_eq!(after.frames_dropped_at_close, 0);
    assert_eq!(handle.end_reason(), Some(EndReason::CleanTeardown));
}

/// `RtspPush::stats` and the handle read the same counters, the RTCP loss
/// figures and the dropped inbound frames included.
#[test]
fn stats_and_the_handle_agree() {
    let (port, peer) = serve(|peer| {
        peer.accept_push();
        let Some(Unit::Frame(1, report)) = peer.read_unit() else {
            panic!("expected the first sender report");
        };
        let ssrc = sender_report(&report).ssrc;
        peer.sock
            .write_all(&interleaved(1, &receiver_report(ssrc, 77, 5)))
            .unwrap();
        peer.sock.write_all(&interleaved(0, &[0; 20])).unwrap();
        peer.until_teardown().len()
    });
    let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    let handle = push.stats_handle();
    push.send_ts(&ts(1, 0)).unwrap();
    eventually("the receiver report and the stray frame", || {
        let stats = handle.stats();
        stats.receiver_reports == 1 && stats.frames_dropped_inbound == 1
    });
    let stats = handle.stats();
    assert_eq!((stats.fraction_lost_q8, stats.cumulative_lost), (77, 5));
    assert_eq!(stats.packets_sent, 1);
    assert_eq!(stats, push.stats());
    assert_eq!(
        push.stats_handle().stats(),
        stats,
        "every handle reads the same"
    );
    assert_eq!(handle.end_reason(), push.end_reason());
    push.close().unwrap();
    joined(peer);
}

/// The server closes the connection: the handle names the end, also once
/// the push is gone.
#[test]
fn end_reason_through_the_handle_after_a_server_close() {
    let (mut push, peer) = ended_by(|_| {});
    let handle = push.stats_handle();
    assert_eq!(handle.end_reason(), Some(EndReason::CleanTeardown));
    refused_send(&mut push);
    assert_eq!(handle.stats(), push.stats());
    drop(push);
    assert_eq!(handle.end_reason(), Some(EndReason::CleanTeardown));
    joined(peer);
}

// ---- how a close ended, through the handle ------------------------------

/// A muxing shell over `push`, as a caller builds one.
fn shell(push: RtspPush) -> tst_pipeline::MuxSender<RtspPush> {
    use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
    let mut program = MuxerProgramConfigBuilder::new(1, 0x1000);
    program.add_video(0x1011, VideoCodec::H264);
    let mut config = MuxerConfig::builder();
    config.add_program(program.build());
    tst_pipeline::MuxSender::new(push, config.build().unwrap()).unwrap()
}

/// A recording push whose server answers the TEARDOWN with `status`, or
/// with nothing when there is none, and reads on until the hang-up.
fn recording_whose_teardown_gets(status: Option<&'static str>) -> (RtspPush, JoinHandle<()>) {
    let (port, peer) = serve(move |peer| {
        peer.accept_push();
        loop {
            let unit = peer.read_unit().expect("a TEARDOWN before the hang-up");
            let Unit::Request(request) = unit else {
                continue;
            };
            if request.method == RtspMethod::Teardown {
                if let Some(status) = status {
                    peer.answer(&request, status, "");
                }
                break;
            }
            peer.answer(&request, "200 OK", "");
        }
        peer.until_hangup();
    });
    let push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    (push, peer)
}

fn refused(code: u16, reason: &str) -> Option<PushCloseOutcome> {
    Some(PushCloseOutcome::TeardownRefused {
        code,
        reason: reason.to_string(),
    })
}

/// Whether `result`, what [`RtspPush::close`] returned, and `outcome`
/// describe the same case.
fn same_case(result: &Result<(), RtspError>, outcome: &PushCloseOutcome) -> bool {
    use PushCloseOutcome as O;
    match (result, outcome) {
        (Ok(()), O::Clean) => true,
        (Err(RtspError::LocalCancel), O::Cancelled) => true,
        (Err(RtspError::Timeout), O::TeardownTimedOut) => true,
        // A TEARDOWN answered `454` is accepted: as an error it is the loss.
        (Err(RtspError::Protocol { code: 454, .. }), O::MediaLost) => true,
        (Err(RtspError::Protocol { code, reason }), O::TeardownRefused { code: c, reason: r }) => {
            *code != 454 && code == c && reason == r
        }
        (
            Err(RtspError::LocalCancel | RtspError::Timeout | RtspError::Protocol { .. }),
            O::Failed { .. },
        ) => false,
        (Err(e), O::Failed { detail }) => *detail == e.to_string(),
        _ => false,
    }
}

#[test]
fn the_close_outcome_is_none_before_a_close() {
    let (mut push, peer) = recording(&PushDescription::Mp2t);
    let handle = push.stats_handle();
    assert_eq!(handle.close_outcome(), None);
    push.send_ts(&ts(7, 0)).unwrap();
    // A cancel ends the data calls; it is not a close.
    push.cancel_handle().cancel();
    assert_eq!(push.send_ts(&ts(7, 0)), Err(TransportError::ExplicitClose));
    assert_eq!(push.end_reason(), Some(EndReason::Cancelled));
    assert_eq!(handle.close_outcome(), None);
    // Nor is dropping the push, though it writes a TEARDOWN.
    drop(push);
    joined(peer);
    assert_eq!(handle.close_outcome(), None);

    // Nor the session's end from the server's side.
    let (push, peer) = ended_by(|_| {});
    let handle = push.stats_handle();
    assert_eq!(handle.end_reason(), Some(EndReason::CleanTeardown));
    assert_eq!(handle.close_outcome(), None);
    drop(push);
    joined(peer);
}

#[test]
fn a_clean_shell_close_records_clean() {
    let (push, peer) = recording(&PushDescription::Mp2t);
    let handle = push.stats_handle();
    let sender = shell(push);
    sender.finish().unwrap();
    assert_eq!(handle.close_outcome(), Some(PushCloseOutcome::Clean));
    assert_eq!(handle.end_reason(), Some(EndReason::CleanTeardown));
    joined(peer);
}

#[test]
fn a_shell_close_with_a_refused_teardown_records_the_refusal_and_its_status() {
    let (push, peer) = recording_whose_teardown_gets(Some("500 Internal Server Error"));
    let handle = push.stats_handle();
    let sender = shell(push);
    // The shell's own result has no place for the server's answer.
    sender.finish().unwrap();
    assert_eq!(
        handle.close_outcome(),
        refused(500, "Internal Server Error")
    );
    // The end reason alone does not tell a refusal from a cancel.
    assert_eq!(handle.end_reason(), Some(EndReason::Cancelled));
    drop(sender);
    joined(peer);
}

/// A session the server forgot while media was queued, closed through a
/// shell: the loss is recorded, whatever the TEARDOWN is answered.
#[test]
fn a_shell_close_after_a_forgotten_session_records_the_lost_media() {
    for status in ["454 Session Not Found", "501 Not Implemented"] {
        let (finished, handle) = closed_after_expiry_dropped_media(Some(status), |push| {
            let sender = shell(push);
            sender.finish()
        });
        finished.unwrap();
        assert_eq!(
            handle.close_outcome(),
            Some(PushCloseOutcome::MediaLost),
            "{status}"
        );
        assert_eq!(handle.end_reason(), Some(EndReason::SessionExpired));
    }
}

/// The cancel is set before the close, never during it.
#[test]
fn a_cancelled_close_records_the_cancel() {
    // The transport's close under a cancel the caller fired.
    let (mut push, peer) = recording_whose_teardown_gets(None);
    let handle = push.stats_handle();
    push.cancel_handle().cancel();
    Transport::close(&mut push);
    assert_eq!(handle.close_outcome(), Some(PushCloseOutcome::Cancelled));
    drop(push);
    joined(peer);

    // A muxing shell's `close` fires the cancel itself, then closes.
    let (push, peer) = recording_whose_teardown_gets(Some("200 OK"));
    let handle = push.stats_handle();
    let sender = shell(push);
    sender.close();
    assert_eq!(handle.close_outcome(), Some(PushCloseOutcome::Cancelled));
    drop(sender);
    joined(peer);
}

/// Each shape of a close, through the inherent `close`: what it returns
/// and the outcome it leaves describe the same case.
#[test]
fn the_inherent_close_and_the_outcome_agree() {
    let check = |result: Result<(), RtspError>,
                 handle: &PushStatsHandle,
                 expected: Option<PushCloseOutcome>| {
        let outcome = handle.close_outcome().expect("a close has run");
        assert!(same_case(&result, &outcome), "{result:?} and {outcome:?}");
        if let Some(expected) = expected {
            assert_eq!(outcome, expected);
        }
    };
    let close = |status: Option<&'static str>, cancelled: bool| {
        let (push, peer) = recording_whose_teardown_gets(status);
        let handle = push.stats_handle();
        if cancelled {
            push.cancel_handle().cancel();
        }
        let result = push.close();
        joined(peer);
        (result, handle)
    };

    // Accepted, by `200` and by `454` (the session is gone, as asked).
    for status in ["200 OK", "454 Session Not Found"] {
        let (result, handle) = close(Some(status), false);
        assert!(result.is_ok(), "{status}: {result:?}");
        check(result, &handle, Some(PushCloseOutcome::Clean));
    }
    // Refused.
    let (result, handle) = close(Some("501 Not Implemented"), false);
    check(result, &handle, refused(501, "Not Implemented"));
    // Not answered within the TEARDOWN's bound.
    let (result, handle) = close(None, false);
    check(result, &handle, Some(PushCloseOutcome::TeardownTimedOut));
    // Cancelled before the close.
    let (result, handle) = close(None, true);
    check(result, &handle, Some(PushCloseOutcome::Cancelled));
    // The connection had ended: the TEARDOWN cannot be written.
    let (push, peer) = ended_by(|_| {});
    let handle = push.stats_handle();
    let result = push.close();
    joined(peer);
    assert!(matches!(result, Err(RtspError::Io(_))), "{result:?}");
    assert!(
        matches!(
            handle.close_outcome(),
            Some(PushCloseOutcome::Failed { .. })
        ),
        "{:?}",
        handle.close_outcome()
    );
    check(result, &handle, None);
    // Media lost to a session the server forgot.
    let (result, handle) =
        closed_after_expiry_dropped_media(Some("454 Session Not Found"), RtspPush::close);
    check(result, &handle, Some(PushCloseOutcome::MediaLost));
}

/// The server chooses the reason phrase: the outcome, which lives as long
/// as any handle, keeps a short copy with no control character in it. The
/// error the close returns carries the phrase as sent.
#[test]
fn a_refused_teardowns_reason_is_kept_short_and_without_control_characters() {
    let sent = format!("Bad\u{1b}[2J\u{0}\u{7f}\u{85}{}", "\u{e9}".repeat(20_000));
    let status: &'static str = format!("500 {sent}").leak();
    let (push, peer) = recording_whose_teardown_gets(Some(status));
    let handle = push.stats_handle();
    let result = push.close();
    joined(peer);
    assert!(
        matches!(&result, Err(RtspError::Protocol { code: 500, reason }) if *reason == sent),
        "the error's reason is the server's"
    );
    let Some(PushCloseOutcome::TeardownRefused { code: 500, reason }) = handle.close_outcome()
    else {
        panic!("expected the refusal");
    };
    assert_eq!(reason.chars().count(), 256);
    let kept = format!(
        "Bad\u{fffd}[2J\u{fffd}\u{fffd}\u{fffd}{}",
        "\u{e9}".repeat(256 - 10)
    );
    assert_eq!(reason, kept);
}

#[test]
fn the_first_close_outcome_is_kept() {
    let (mut push, peer) = recording_whose_teardown_gets(Some("500 Internal Server Error"));
    let handle = push.stats_handle();
    Transport::close(&mut push);
    assert_eq!(
        handle.close_outcome(),
        refused(500, "Internal Server Error")
    );
    // A second close does nothing and reports nothing new.
    Transport::close(&mut push);
    assert_eq!(
        handle.close_outcome(),
        refused(500, "Internal Server Error")
    );
    // Nor does the inherent close of a push that is closed already: it has
    // no session left to end, so it succeeds.
    RtspPush::close(push).unwrap();
    assert_eq!(
        handle.close_outcome(),
        refused(500, "Internal Server Error")
    );
    joined(peer);
}

#[test]
fn the_outcome_answers_after_the_push_was_dropped() {
    let (push, peer) = recording(&PushDescription::Mp2t);
    let handle = push.stats_handle();
    let later = push.stats_handle();
    let sender = shell(push);
    sender.finish().unwrap();
    drop(sender);
    joined(peer);
    assert_eq!(handle.close_outcome(), Some(PushCloseOutcome::Clean));
    // Every handle reads the one outcome, clones included.
    assert_eq!(later.close_outcome(), Some(PushCloseOutcome::Clean));
    assert_eq!(
        handle.clone().close_outcome(),
        Some(PushCloseOutcome::Clean)
    );
}

/// A close parked on a server that reads nothing: the handle answers on
/// another thread, with no outcome yet, while the close still holds the
/// push.
#[test]
fn the_close_outcome_answers_none_while_the_close_holds_the_push() {
    let (mut push, open, peer) = recording_gated(&elementary(true), |peer| peer.until_teardown());
    fill_the_queue(&mut push);
    let handle = push.stats_handle();
    let queue = push.client().driver.media_queue();
    let closer = std::thread::spawn(move || push.close());
    // The close is inside its wait for the queue, and stays there until
    // the server reads.
    eventually("the close parked on the queue", || queue.parked() == 1);
    let (tx, rx) = mpsc::channel();
    let reader = {
        let handle = handle.clone();
        std::thread::spawn(move || {
            let _ = tx.send(handle.close_outcome());
        })
    };
    let outcome = rx
        .recv_timeout(scaled(Duration::from_secs(5)))
        .expect("the handle answered while the close held the push");
    reader.join().unwrap();
    assert!(!closer.is_finished(), "the close still holds the push");
    assert_eq!(outcome, None);

    open.send(()).unwrap();
    closer.join().unwrap().unwrap();
    assert_eq!(handle.close_outcome(), Some(PushCloseOutcome::Clean));
    joined(peer);
}

/// What an outcome keeps of a refusal whose reason phrase is `reason`.
fn kept_reason(reason: &str) -> String {
    let refused = Err(RtspError::Protocol {
        code: 500,
        reason: reason.to_string(),
    });
    let PushCloseOutcome::TeardownRefused { reason, .. } = PushCloseOutcome::of(&refused, false)
    else {
        panic!("expected the refusal");
    };
    reason
}

/// A line or paragraph separator would start a new line where the text
/// is printed.
#[test]
fn a_kept_reason_has_no_line_or_paragraph_separator() {
    assert_eq!(kept_reason("a\u{2028}b\u{2029}c"), "a\u{fffd}b\u{fffd}c");
}

/// Zero-width characters and directional marks hide or reorder text.
#[test]
fn a_kept_reason_has_no_zero_width_character_or_directional_mark() {
    assert_eq!(
        kept_reason("\u{200b}\u{200c}\u{200d}\u{200e}\u{200f}"),
        "\u{fffd}".repeat(5)
    );
}

/// An embedding or override makes text print in another order than it is
/// read in.
#[test]
fn a_kept_reason_has_no_bidirectional_embedding_or_override() {
    assert_eq!(
        kept_reason("ok\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}ok"),
        format!("ok{}ok", "\u{fffd}".repeat(5))
    );
}

/// The block from the word joiner on holds invisible operators,
/// directional isolates and deprecated format characters.
#[test]
fn a_kept_reason_has_no_joiner_isolate_or_invisible_operator() {
    let sent: String = ('\u{2060}'..='\u{206f}').collect();
    assert_eq!(kept_reason(&sent), "\u{fffd}".repeat(16));
}

/// A byte order mark inside a text is a zero-width no-break space.
#[test]
fn a_kept_reason_has_no_byte_order_mark() {
    assert_eq!(kept_reason("\u{feff}Bad"), "\u{fffd}Bad");
}

/// The characters next to each replaced range are ordinary text and are
/// kept, and the count of 256 is in characters.
#[test]
fn a_kept_reason_keeps_the_neighbours_of_the_replaced_ranges() {
    let neighbours = "\u{200a}\u{2010}\u{2027}\u{202f}\u{205f}\u{2070}\u{fefe}\u{ff01}";
    assert_eq!(kept_reason(neighbours), neighbours);
    assert_eq!(kept_reason(&"\u{2028}".repeat(300)), "\u{fffd}".repeat(256));
}

/// A failure's detail is kept by the same rule as a refusal's reason.
#[test]
fn a_kept_detail_is_cleaned_like_a_reason() {
    let failed = Err(RtspError::Tls("x\u{202e}y\u{2028}z".to_string()));
    let PushCloseOutcome::Failed { detail } = PushCloseOutcome::of(&failed, false) else {
        panic!("expected a failure");
    };
    assert!(detail.contains("x\u{fffd}y\u{fffd}z"), "{detail:?}");
}

/// A reader that sees the outcome of a shell's close also sees why the
/// session ended: the end is recorded before the outcome is kept.
#[test]
fn the_end_reason_is_recorded_before_a_transport_close_keeps_its_outcome() {
    let (mut push, peer) = recording_whose_teardown_gets(Some("500 Internal Server Error"));
    Transport::close(&mut push);
    assert_eq!(
        push.end_reason_at_outcome,
        Some(Some(EndReason::Cancelled)),
        "the end reason as it read when the outcome was kept"
    );
    assert_eq!(
        push.stats_handle().close_outcome(),
        refused(500, "Internal Server Error")
    );
    drop(push);
    joined(peer);
}

/// The bytes the client's kernel still holds on the control connection
/// (sent and unacknowledged or not sent) when a server that reads nothing
/// has made a send park, for a push built with `sndbuf`.
#[cfg(target_os = "linux")]
fn queued_in_the_kernel(sndbuf: Option<usize>) -> usize {
    use std::os::fd::AsRawFd;
    let (open, gate) = mpsc::channel::<()>();
    let (port, server) = serve(move |peer| {
        peer.accept_push();
        gate.recv_timeout(scaled(Duration::from_secs(20)))
            .expect("the test opens the gate");
        peer.until_hangup()
    });
    let (probe, socket) = mpsc::channel();
    let mut client = builder(port, "/live").socket_probe(probe);
    if let Some(bytes) = sndbuf {
        client = client.sndbuf(bytes);
    }
    let mut push = RtspPush::connect(client, &PushDescription::Mp2t).unwrap();
    let socket = socket.recv().unwrap();
    let queue = push.client().driver.media_queue();
    let cancel = push.cancel_handle();
    let sender = std::thread::spawn(move || {
        let refused = loop {
            if let Err(e) = push.send_ts(&ts(7, 0)) {
                break e;
            }
        };
        (refused, push)
    });
    eventually("the media queue full", || queue.len() == MEDIA_QUEUE_BOUND);
    eventually("the send parked on the queue", || queue.parked() == 1);
    // A client thread that was starved can have the queue full and the send
    // parked before the kernel has taken a byte, and what the kernel took
    // early the server has acknowledged: read the count once it is not zero
    // and has stopped growing (three reads 20 ms apart).
    let outq = || {
        let mut unsent: libc::c_int = -1;
        // SAFETY: `socket` is a live descriptor and TIOCOUTQ writes one c_int.
        let rc = unsafe { libc::ioctl(socket.as_raw_fd(), libc::TIOCOUTQ, &mut unsent) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        unsent
    };
    let mut unsent = outq();
    let mut steady = 0;
    eventually("the kernel full and steady", || {
        std::thread::sleep(Duration::from_millis(20));
        let now = outq();
        steady = if now > 0 && now == unsent {
            steady + 1
        } else {
            0
        };
        unsent = now;
        steady >= 3
    });
    cancel.cancel();
    let (refused, push) = sender.join().unwrap();
    assert!(
        matches!(refused, TransportError::ExplicitClose),
        "{refused:?}"
    );
    open.send(()).unwrap();
    // The probe's descriptor keeps the connection open: the server sees the
    // end only once it is gone too.
    drop(socket);
    drop(push);
    joined(server);
    usize::try_from(unsent).unwrap()
}

/// What a server that reads nothing leaves in the kernel is bounded by the
/// send buffer the system grants for `sndbuf`, not by what it sizes itself.
#[cfg(target_os = "linux")]
#[test]
fn a_server_that_reads_nothing_holds_at_most_the_send_buffer() {
    const ONE_MIB: usize = 1 << 20;
    let held = queued_in_the_kernel(Some(256 * 1024));
    assert!(0 < held && held < ONE_MIB, "{held} bytes queued");
}

/// A TEARDOWN the server answered ends the connection in order: the server
/// reads the end of the stream, not a reset.
#[test]
fn an_answered_teardown_closes_the_connection_in_order() {
    let (port, server) = serve(|peer| {
        peer.accept_push();
        peer.until_teardown();
        peer.sock.read(&mut [0; 64])
    });
    let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    for _ in 0..8 {
        push.send_ts(&ts(7, 0)).unwrap();
    }
    push.close().expect("an accepted TEARDOWN");
    let end = joined(server);
    assert!(matches!(end, Ok(0)), "{end:?}");
}

// ---- ending a connection to a server that reads, slowly ----------------

/// How the client ends the connection in the tests below.
#[derive(Clone, Copy, Debug)]
enum End {
    Drop,
    CancelThenClose,
    Close,
}

fn end(push: RtspPush, how: End) {
    match how {
        End::Drop => drop(push),
        End::CancelThenClose => {
            push.cancel_handle().cancel();
            let _ = push.close();
        }
        End::Close => {
            let _ = push.close();
        }
    }
}

/// What a server saw: bytes read after the handshake, whether it read a
/// TEARDOWN, and how its read ended (`None` for the clean end of an
/// in-order close).
type SlowSeen = (u64, bool, Option<ErrorKind>);

/// A listener whose accepted connection has a receive buffer of a few KiB,
/// served by a script that reads 4 KiB every 50 ms (80 KB/s): a peer that
/// takes bytes steadily and slowly, so the client holds bytes the kernel
/// has not taken for as long as it sends. It answers every request but a
/// TEARDOWN: the client may have closed by the time one is read, a reply
/// written to a closed connection is answered with a reset, and that reset
/// would be the script's own doing, not the way the client closed.
fn serve_slowly() -> (u16, JoinHandle<SlowSeen>) {
    use socket2::{Domain, Socket, Type};
    let sock = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    // Before `listen`, so the accepted socket inherits it.
    sock.set_recv_buffer_size(4096).unwrap();
    sock.bind(
        &"127.0.0.1:0"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into(),
    )
    .unwrap();
    sock.listen(1).unwrap();
    let listener: TcpListener = sock.into();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(scaled(Duration::from_secs(20))))
            .unwrap();
        let mut peer = Peer {
            sock,
            pending: Vec::new(),
            at: 0,
            chunk: vec![0; 256 * 1024],
        };
        peer.accept_push();
        let (mut pending, mut at, mut bytes, mut saw) = (Vec::<u8>::new(), 0usize, 0u64, false);
        let mut chunk = vec![0u8; 4096];
        let end = loop {
            while let Some((unit, used)) = split_unit(&pending[at..]) {
                at += used;
                if let Unit::Request(r) = &unit {
                    if r.method == RtspMethod::Teardown {
                        saw = true;
                    } else {
                        let _ = peer.sock.write_all(&reply(r, "200 OK", ""));
                    }
                }
            }
            pending.drain(..at);
            at = 0;
            std::thread::sleep(Duration::from_millis(50));
            match peer.sock.read(&mut chunk) {
                Ok(0) => break None,
                Ok(n) => {
                    bytes += n as u64;
                    pending.extend_from_slice(&chunk[..n]);
                }
                Err(e) => break Some(e.kind()),
            }
        };
        (bytes, saw, end)
    });
    (port, server)
}

/// A client that ends a connection to a server that reads at 80 KB/s,
/// by a drop or a `close()` without its caller's cancel, closes it in
/// order, though it still holds bytes the kernel has not taken: the server
/// reads what the kernel took and then the clean end of the stream, not a
/// reset. The client's send buffer is 4 KiB and 100 frames are queued,
/// 132 KB at 80 KB/s: the 64 KiB the stream holds take 0.8 s to drain,
/// 0.3 s more than the 500 ms the end waits for its TEARDOWN's bytes, so
/// the end finds the stream holding bytes.
#[test]
fn a_slow_server_that_reads_steadily_is_closed_in_order() {
    for how in [End::Drop, End::Close] {
        let (port, server) = serve_slowly();
        let mut push =
            RtspPush::connect(builder(port, "/live").sndbuf(4096), &PushDescription::Mp2t).unwrap();
        for _ in 0..100 {
            push.send_ts(&ts(7, 0)).unwrap();
        }
        end(push, how);
        let (bytes, saw, ended) = joined(server);
        assert_eq!(
            ended, None,
            "{how:?}: the server's read ended with {ended:?} after {bytes} bytes (a TEARDOWN read: {saw})"
        );
        assert!(bytes > 0, "{how:?}: the server read nothing");
    }
}

// ---- ending a connection to a server that reads at a fixed rate -------

/// The pace of a 4 Mbit/s stream of seven-packet datagrams.
#[cfg(target_os = "linux")]
const FRAME_PACE: Duration = Duration::from_micros(2632);

/// How a server's reads end: `None` for the clean end of an in-order
/// close, else the error kind (a reset).
#[cfg(target_os = "linux")]
fn read_to_the_end(sock: &mut TcpStream, chunk: usize, period: Duration) -> Option<ErrorKind> {
    let mut buf = vec![0u8; chunk];
    loop {
        if !period.is_zero() {
            std::thread::sleep(period);
        }
        match sock.read(&mut buf) {
            Ok(0) => return None,
            Ok(_) => {}
            Err(e) => return Some(e.kind()),
        }
    }
}

/// A push with a 256 KiB send buffer, sent to for `span` at the pace of a
/// live stream, which is faster than the server below reads.
#[cfg(target_os = "linux")]
fn pushed_for(port: u16, span: Duration) -> RtspPush {
    let mut push = RtspPush::connect(
        builder(port, "/live").sndbuf(256 * 1024),
        &PushDescription::Mp2t,
    )
    .unwrap();
    let (start, mut next) = (Instant::now(), Instant::now());
    while start.elapsed() < span {
        push.send_ts(&ts(7, 0)).unwrap();
        next += FRAME_PACE;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        }
    }
    push
}

/// The bytes the client's kernel holds unsent on `socket`.
#[cfg(target_os = "linux")]
fn kernel_unsent(socket: &TcpStream) -> libc::c_int {
    use std::os::fd::AsRawFd;
    let mut unsent: libc::c_int = -1;
    // SAFETY: `socket` is a live descriptor and TIOCOUTQ writes one c_int.
    let rc = unsafe { libc::ioctl(socket.as_raw_fd(), libc::TIOCOUTQ, &mut unsent) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    unsent
}

/// How the server's read ended for a push ended by `how` while its kernel
/// has taken no byte for over a second, to a server that reads again
/// later. The server reads at full speed for 0.5 s, pauses for 3.5 s and
/// then reads to the end; the push is sent to at 4 Mbit/s until the kernel
/// holds a full, unchanging queue, and the end begins 1.2 s after that, so
/// the stall is over a second old whatever steps the kernel takes bytes
/// in. The write stall is 60 s: only the end itself can reset.
#[cfg(target_os = "linux")]
fn ended_a_second_into_a_pause(how: End) -> Option<ErrorKind> {
    let (paused_tx, paused) = mpsc::channel::<()>();
    let (port, server) = serve(move |peer| {
        peer.accept_push();
        peer.sock
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let mut buf = vec![0u8; 64 * 1024];
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(500) {
            let _ = peer.sock.read(&mut buf);
        }
        paused_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(3500));
        peer.sock
            .set_read_timeout(Some(scaled(Duration::from_secs(60))))
            .unwrap();
        read_to_the_end(&mut peer.sock, 64 * 1024, Duration::ZERO)
    });
    let (tx, socket) = mpsc::channel();
    let mut push = RtspPush::connect(
        builder(port, "/live")
            .sndbuf(256 * 1024)
            .write_stall(Duration::from_secs(60))
            .socket_probe(tx),
        &PushDescription::Mp2t,
    )
    .unwrap();
    let socket = socket.recv().unwrap();
    let mut next = Instant::now();
    let (mut last, mut steady) = (-1, 0);
    let mut sampled = Instant::now();
    let mut paused_seen = false;
    let begun = Instant::now();
    while steady < 3 {
        assert!(
            begun.elapsed() < Duration::from_secs(10),
            "the kernel never filled"
        );
        push.send_ts(&ts(7, 0)).unwrap();
        next += FRAME_PACE;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        }
        let pause_begun = paused_seen || paused.try_recv().is_ok();
        paused_seen = pause_begun;
        if pause_begun && sampled.elapsed() >= Duration::from_millis(20) {
            sampled = Instant::now();
            let unsent = kernel_unsent(&socket);
            steady = if unsent > 0 && unsent == last {
                steady + 1
            } else {
                0
            };
            last = unsent;
        }
    }
    std::thread::sleep(Duration::from_millis(1200));
    drop(socket);
    end(push, how);
    joined(server)
}

/// A drop a second into a pause of a server that reads again leaves the
/// server a clean end of the stream, not a reset.
#[cfg(target_os = "linux")]
#[test]
fn an_end_a_second_into_a_pause_of_a_reading_server_closes_in_order() {
    let ended = ended_a_second_into_a_pause(End::Drop);
    assert_eq!(ended, None, "the server's read ended with {ended:?}");
}

/// The caller's cancel and a close a second into the same pause reset the
/// connection: the kernel holds a full queue it has not sent.
#[cfg(target_os = "linux")]
#[test]
fn a_cancel_a_second_into_a_pause_of_a_reading_server_resets() {
    let ended = ended_a_second_into_a_pause(End::CancelThenClose);
    assert_eq!(
        ended,
        Some(ErrorKind::ConnectionReset),
        "the server's read ended with {ended:?}"
    );
}

/// A drop of a push to a server that has stopped reading, before the
/// client's own write stall, closes the connection in order: the server
/// reads what the kernel held and then the clean end, not a reset. A
/// `close()` without a cancel waits for the media to drain and so meets
/// the write stall first; the caller's cancel and a close reset it (the
/// tests of the caller's cancel below).
#[cfg(target_os = "linux")]
#[test]
fn an_end_before_the_write_stall_closes_a_stopped_server_in_order() {
    let (open, gate) = mpsc::channel::<()>();
    let (port, server) = serve(move |peer| {
        peer.accept_push();
        gate.recv_timeout(scaled(Duration::from_secs(20)))
            .expect("the test opens the gate");
        read_to_the_end(&mut peer.sock, 64 * 1024, Duration::ZERO)
    });
    let push = pushed_for(port, Duration::from_secs(2));
    end(push, End::Drop);
    open.send(()).unwrap();
    let ended = joined(server);
    assert_eq!(ended, None, "the server's read ended with {ended:?}");
}

/// A server that reads normally sees the TEARDOWN of a push dropped after
/// a burst, and the connection is not reset.
#[test]
fn a_reading_server_sees_the_teardown_of_every_drop_after_a_burst() {
    for _ in 0..100 {
        let (port, server) = serve(|peer| {
            peer.accept_push();
            peer.until_teardown();
        });
        let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
        for _ in 0..300 {
            push.send_ts(&ts(7, 0)).unwrap();
        }
        end(push, End::Drop);
        joined(server);
    }
}

/// A push its caller cancels right after a burst, to a server that reads
/// normally, either closes in order (the server reads the TEARDOWN, then
/// the clean end) or, when the kernel still held bytes it had not sent, is
/// reset. What had not been sent is lost, so the server reads the reset
/// without the TEARDOWN; but the kernel goes on sending until the connection
/// closes, so it can also read the TEARDOWN and then the reset. How many reset
/// depends on the machine's load: the count is printed, not bounded. The
/// server answers nothing: a reply written after the client has gone would be
/// answered with a reset of the server's own making.
#[test]
fn a_cancel_after_a_burst_closes_in_order_or_resets() {
    let mut resets = 0;
    for round in 0..100 {
        let (port, server) = serve(|peer| {
            peer.accept_push();
            peer.read_through(64 * 1024, Duration::ZERO)
        });
        let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
        for _ in 0..300 {
            push.send_ts(&ts(7, 0)).unwrap();
        }
        end(push, End::CancelThenClose);
        let ended = joined(server);
        if ended.is_reset() {
            resets += 1;
        } else {
            assert!(
                ended.teardown && ended.end.is_none(),
                "round {round}: {ended:?}"
            );
        }
    }
    eprintln!("a cancel after a burst: {resets} of 100 ends reset");
}

// ---- the caller's cancel resets what the kernel has not sent -----------

/// [`serve`] on a listener whose accepted connection has a 4 KiB receive
/// buffer: once the server stops reading, its window shuts after a few KiB
/// and the rest stays in the client's kernel.
fn serve_small<T: Send + 'static>(
    script: impl FnOnce(&mut Peer) -> T + Send + 'static,
) -> (u16, JoinHandle<T>) {
    use socket2::{Domain, Socket, Type};
    let sock = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    // Before `listen`, so the accepted socket inherits it.
    sock.set_recv_buffer_size(4096).unwrap();
    sock.bind(
        &"127.0.0.1:0"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into(),
    )
    .unwrap();
    sock.listen(1).unwrap();
    serve_on(sock.into(), script)
}

/// A server that takes the handshake, reads nothing until `open` is sent,
/// then reads to the end of the connection.
fn stopped_server() -> (u16, mpsc::Sender<()>, JoinHandle<Ended>) {
    let (open, gate) = mpsc::channel::<()>();
    let (port, server) = serve_small(move |peer| {
        peer.accept_push();
        gate.recv_timeout(scaled(Duration::from_secs(20)))
            .expect("the test opens the gate");
        peer.read_through(64 * 1024, Duration::ZERO)
    });
    (port, open, server)
}

/// The bytes the client's kernel holds on `socket` and has not sent at all
/// (`SIOCOUTQNSD`), read here rather than through the function under test.
#[cfg(target_os = "linux")]
fn unsent_now(socket: &TcpStream) -> usize {
    use std::os::fd::AsRawFd;
    let mut unsent: libc::c_int = -1;
    // SAFETY: `socket` is a live descriptor and SIOCOUTQNSD writes one c_int.
    let rc = unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCOUTQNSD as _, &mut unsent) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    usize::try_from(unsent).unwrap()
}

/// Wait until the bytes the client's kernel has not sent are above 0 and
/// steady (three reads 20 ms apart); returns them.
#[cfg(target_os = "linux")]
fn steady_unsent(socket: &TcpStream) -> usize {
    let mut last = unsent_now(socket);
    let mut same = 0;
    eventually("the kernel's unsent bytes above 0 and steady", || {
        std::thread::sleep(Duration::from_millis(20));
        let now = unsent_now(socket);
        same = if now > 0 && now == last { same + 1 } else { 0 };
        last = now;
        same >= 3
    });
    last
}

/// `FIN_WAIT1` in `/proc/net/tcp`: closed in order with bytes unsent.
#[cfg(target_os = "linux")]
const FIN_WAIT1: u8 = 0x04;

/// `LAST_ACK` in `/proc/net/tcp`: closed in order after the server's end.
#[cfg(target_os = "linux")]
const LAST_ACK: u8 = 0x09;

/// The client's end of a control connection, by its two ports.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug)]
struct Ports {
    local: u16,
    server: u16,
}

#[cfg(target_os = "linux")]
impl Ports {
    fn of(socket: &TcpStream) -> Self {
        Self {
            local: socket.local_addr().unwrap().port(),
            server: socket.peer_addr().unwrap().port(),
        }
    }

    /// The state of the client's row in `/proc/self/net/tcp`, `None` once
    /// the socket is gone. Matched by both ports: a row of an earlier
    /// connection may still be in `TIME_WAIT`.
    fn row(self) -> Option<u8> {
        let port = |addr: &str| u16::from_str_radix(addr.rsplit(':').next()?, 16).ok();
        let table = std::fs::read_to_string("/proc/self/net/tcp").unwrap();
        table.lines().skip(1).find_map(|line| {
            let mut fields = line.split_whitespace().skip(1);
            let (local, remote, state) = (fields.next()?, fields.next()?, fields.next()?);
            if port(local) == Some(self.local) && port(remote) == Some(self.server) {
                u8::from_str_radix(state, 16).ok()
            } else {
                None
            }
        })
    }

    /// The bytes the client's kernel holds for the server, sent or not
    /// (the row's `tx_queue`); 0 once the socket is gone.
    fn held(self) -> usize {
        let port = |addr: &str| u16::from_str_radix(addr.rsplit(':').next()?, 16).ok();
        let table = std::fs::read_to_string("/proc/self/net/tcp").unwrap();
        table
            .lines()
            .skip(1)
            .find_map(|line| {
                let fields: Vec<&str> = line.split_whitespace().collect();
                (port(fields[1]) == Some(self.local) && port(fields[2]) == Some(self.server))
                    .then(|| fields[4].split(':').next())?
                    .and_then(|q| usize::from_str_radix(q, 16).ok())
            })
            .unwrap_or(0)
    }

    /// Wait until the client's socket is gone, as a reset leaves it. A row
    /// in `FIN_WAIT1`, an in-order close, fails at once.
    fn wait_gone(self) {
        eventually("the client's socket gone", || match self.row() {
            None => true,
            Some(FIN_WAIT1) => panic!("{self:?} was closed in order (FIN_WAIT1)"),
            Some(_) => false,
        });
    }

    /// Wait until the client's socket is closed in order with bytes unsent.
    fn wait_fin_wait1(self) {
        eventually("the client's socket in FIN_WAIT1", || {
            self.row() == Some(FIN_WAIT1)
        });
    }
}

/// A push of MPEG-TS built from `client` with a 256 KiB send buffer and a
/// 60 s write stall, so that only the test's own end can reset the
/// connection, and a clone of its control socket.
#[cfg(target_os = "linux")]
fn push_with_socket_from(client: RtspClientBuilder) -> (RtspPush, TcpStream) {
    let (tx, socket) = mpsc::channel();
    let push = RtspPush::connect(
        client
            .sndbuf(256 * 1024)
            .write_stall(Duration::from_secs(60))
            .socket_probe(tx),
        &PushDescription::Mp2t,
    )
    .unwrap();
    (push, socket.recv().unwrap())
}

#[cfg(target_os = "linux")]
fn push_with_socket(port: u16) -> (RtspPush, TcpStream) {
    push_with_socket_from(builder(port, "/live"))
}

/// Send on a thread, one frame per `pace`, until a send is refused; the
/// thread returns the refusal and the push.
#[cfg(target_os = "linux")]
fn sending_until_refused(
    mut push: RtspPush,
    pace: Duration,
) -> (
    Arc<crate::rtsp::client::media_queue::MediaQueue>,
    JoinHandle<(TransportError, RtspPush)>,
) {
    let queue = push.client().driver.media_queue();
    let sender = std::thread::spawn(move || {
        let mut next = Instant::now();
        let refused = loop {
            if let Err(e) = push.send_ts(&ts(7, 0)) {
                break e;
            }
            next += pace;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            }
        };
        (refused, push)
    });
    (queue, sender)
}

/// Wait until a send has parked on the full media queue.
#[cfg(target_os = "linux")]
fn wait_parked(queue: &crate::rtsp::client::media_queue::MediaQueue) {
    let give_up = Instant::now() + scaled(Duration::from_secs(30));
    while queue.parked() != 1 {
        assert!(Instant::now() < give_up, "no send parked");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Send `frames` frames, wait until the stream has handed them all to the
/// kernel, and return what the kernel then holds unsent, above 0 and
/// steady: no send is parked.
#[cfg(target_os = "linux")]
fn held_in_the_kernel(push: &mut RtspPush, socket: &TcpStream, frames: usize) -> usize {
    for _ in 0..frames {
        push.send_ts(&ts(7, 0)).unwrap();
    }
    push.client()
        .driver
        .drain_media(&push.cancel_handle())
        .unwrap();
    steady_unsent(socket)
}

/// The caller's cancel of a push to a server that reads nothing, once a
/// send has parked on the full queue, then `close()`: the connection is
/// reset, so the client's socket is gone at once, never left in
/// `FIN_WAIT1`, and the server reads what had reached it, then the reset,
/// and no TEARDOWN.
#[cfg(target_os = "linux")]
#[test]
fn a_cancelled_push_to_a_server_that_reads_nothing_is_reset() {
    let (port, open, server) = stopped_server();
    let (push, socket) = push_with_socket(port);
    let ports = Ports::of(&socket);
    let cancel = push.cancel_handle();
    let (queue, sender) = sending_until_refused(push, Duration::ZERO);
    wait_parked(&queue);
    steady_unsent(&socket);
    // Its descriptor would keep the socket open past the close.
    drop(socket);
    cancel.cancel();
    let (refused, push) = sender.join().unwrap();
    assert!(
        matches!(refused, TransportError::ExplicitClose),
        "{refused:?}"
    );
    let closed = push.close();
    assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
    ports.wait_gone();
    open.send(()).unwrap();
    let ended = joined(server);
    assert_eq!(ended.end, Some(ErrorKind::ConnectionReset), "{ended:?}");
    assert!(!ended.teardown, "{ended:?}");
}

/// The same before the send buffer has filled: the server's window has
/// shut on a few frames, which the kernel holds unsent, and no send waits.
#[cfg(target_os = "linux")]
#[test]
fn a_push_cancelled_before_its_send_buffer_fills_is_reset() {
    let (port, open, server) = stopped_server();
    let (mut push, socket) = push_with_socket(port);
    let ports = Ports::of(&socket);
    let queue = push.client().driver.media_queue();
    let cancel = push.cancel_handle();
    let mut sent = 0;
    while unsent_now(&socket) <= 8 * 1024 {
        assert!(sent < 100, "the server's window never shut");
        push.send_ts(&ts(7, 0)).unwrap();
        push.client().driver.drain_media(&cancel).unwrap();
        sent += 1;
    }
    // What the server's kernel still takes after the window seemed shut
    // is taken by now: the count is read again right before the cancel.
    std::thread::sleep(Duration::from_millis(50));
    let unsent = unsent_now(&socket);
    assert!(
        0 < unsent && unsent < 64 * 1024,
        "{unsent} bytes unsent after {sent} frames"
    );
    assert_eq!(queue.parked(), 0, "a send is parked");
    drop(socket);
    cancel.cancel();
    let closed = push.close();
    assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
    ports.wait_gone();
    open.send(()).unwrap();
    let ended = joined(server);
    assert_eq!(ended.end, Some(ErrorKind::ConnectionReset), "{ended:?}");
    assert!(!ended.teardown, "{ended:?}");
}

/// A server that reads a trickle (4 KiB every 500 ms) behind a push sent at
/// 4 Mbit/s: the caller's cancel while a send is parked, then `close()`,
/// resets the connection.
#[cfg(target_os = "linux")]
#[test]
fn a_cancelled_push_to_a_trickle_reader_with_a_send_parked_is_reset() {
    let (port, server) = serve_small(|peer| {
        peer.accept_push();
        peer.read_through(4096, Duration::from_millis(500))
    });
    let (push, socket) = push_with_socket(port);
    let ports = Ports::of(&socket);
    let cancel = push.cancel_handle();
    let (queue, sender) = sending_until_refused(push, FRAME_PACE);
    wait_parked(&queue);
    steady_unsent(&socket);
    drop(socket);
    cancel.cancel();
    let (refused, push) = sender.join().unwrap();
    assert!(
        matches!(refused, TransportError::ExplicitClose),
        "{refused:?}"
    );
    let closed = push.close();
    assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
    ports.wait_gone();
    let ended = joined(server);
    assert_eq!(ended.end, Some(ErrorKind::ConnectionReset), "{ended:?}");
}

/// The caller's cancel when the kernel has sent everything closes in order:
/// the server reads the TEARDOWN, then the clean end.
#[cfg(target_os = "linux")]
#[test]
fn a_cancel_with_nothing_unsent_closes_in_order_with_its_teardown() {
    for round in 0..50 {
        let (port, server) = serve(|peer| {
            peer.accept_push();
            peer.read_through(64 * 1024, Duration::ZERO)
        });
        let (mut push, socket) = push_with_socket(port);
        for _ in 0..10 {
            push.send_ts(&ts(7, 0)).unwrap();
        }
        let cancel = push.cancel_handle();
        push.client().driver.drain_media(&cancel).unwrap();
        eventually("the kernel sent everything", || unsent_now(&socket) == 0);
        drop(socket);
        cancel.cancel();
        let closed = push.close();
        assert!(
            matches!(closed, Err(RtspError::LocalCancel)),
            "round {round}: {closed:?}"
        );
        let ended = joined(server);
        assert!(
            ended.teardown && ended.end.is_none(),
            "round {round}: {ended:?}"
        );
    }
}

/// A cancel once the session is over changes nothing. (i) The server ended
/// the connection after RECORD: the caller's cancel and `close()` find no
/// connection and report as before. (ii) A handle kept past an answered
/// `close()`: its cancel finds nothing, and the server read the TEARDOWN
/// and the clean end.
#[test]
fn a_cancel_after_the_session_ended_changes_nothing() {
    let (port, server) = serve(|peer| {
        peer.accept_push();
    });
    let push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    joined(server);
    eventually("the session known dead", || !push.is_session_alive());
    let stats = push.stats_handle();
    assert_eq!(stats.end_reason(), Some(EndReason::CleanTeardown));
    push.cancel_handle().cancel();
    let closed = push.close();
    assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
    assert_eq!(stats.end_reason(), Some(EndReason::CleanTeardown));

    let (port, server) = serve(|peer| {
        peer.accept_push();
        loop {
            match peer.read_unit() {
                Some(Unit::Request(r)) if r.method == RtspMethod::Teardown => {
                    peer.answer(&r, "200 OK", "");
                    break;
                }
                Some(_) => {}
                None => panic!("the client hung up before its TEARDOWN"),
            }
        }
        peer.read_through(64 * 1024, Duration::ZERO)
    });
    let mut push = RtspPush::connect(builder(port, "/live"), &PushDescription::Mp2t).unwrap();
    let kept = push.cancel_handle();
    for _ in 0..8 {
        push.send_ts(&ts(7, 0)).unwrap();
    }
    let closed = push.close();
    assert!(closed.is_ok(), "{closed:?}");
    kept.cancel();
    let ended = joined(server);
    assert!(ended.end.is_none(), "{ended:?}");
}

/// A shell's own close of a push, which fires the push's cancel itself
/// before it closes the push, is not the caller's cancel: a push whose
/// kernel holds unsent bytes closes in order.
#[cfg(target_os = "linux")]
#[test]
fn a_shell_ending_a_push_without_the_callers_cancel_closes_in_order() {
    let (port, open, server) = stopped_server();
    let (mut push, socket) = push_with_socket(port);
    let ports = Ports::of(&socket);
    held_in_the_kernel(&mut push, &socket, 200);
    drop(socket);
    let sender = shell(push);
    sender.close();
    drop(sender);
    ports.wait_fin_wait1();
    open.send(()).unwrap();
    let ended = joined(server);
    assert!(ended.teardown && ended.end.is_none(), "{ended:?}");
}

/// `Transport::abandon`, what a sending shell calls after its caller's
/// cancel, resets a push whose kernel holds unsent bytes, with no cancel
/// fired before it, and fires the push's cancel; `Transport::close` closes
/// the same push in order.
#[cfg(target_os = "linux")]
#[test]
fn abandon_resets_a_push_whose_kernel_holds_unsent_bytes() {
    let (port, open, server) = stopped_server();
    let (mut push, socket) = push_with_socket(port);
    let ports = Ports::of(&socket);
    held_in_the_kernel(&mut push, &socket, 200);
    drop(socket);
    let handle = push.cancel_handle();
    Transport::abandon(&mut push);
    ports.wait_gone();
    assert!(handle.is_cancelled(), "abandon fired the push's cancel");
    drop(push);
    open.send(()).unwrap();
    let ended = joined(server);
    assert_eq!(ended.end, Some(ErrorKind::ConnectionReset), "{ended:?}");

    let (port, open, server) = stopped_server();
    let (mut push, socket) = push_with_socket(port);
    let ports = Ports::of(&socket);
    held_in_the_kernel(&mut push, &socket, 200);
    drop(socket);
    Transport::close(&mut push);
    drop(push);
    ports.wait_fin_wait1();
    open.send(()).unwrap();
    let ended = joined(server);
    assert!(ended.teardown && ended.end.is_none(), "{ended:?}");
}

/// A sending shell over a push, closed after its caller fired the push's
/// cancel, abandons the push, which resets it.
#[cfg(target_os = "linux")]
#[test]
fn a_shell_closed_after_the_callers_cancel_resets_the_push() {
    let (port, open, server) = stopped_server();
    let (mut push, socket) = push_with_socket(port);
    let ports = Ports::of(&socket);
    held_in_the_kernel(&mut push, &socket, 200);
    drop(socket);
    let cancel = push.cancel_handle();
    let mut sender = tst_pipeline::Sender::new(push, tst_pipeline::SenderConfig::default());
    cancel.cancel();
    sender.close();
    ports.wait_gone();
    drop(sender);
    open.send(()).unwrap();
    let ended = joined(server);
    assert_eq!(ended.end, Some(ErrorKind::ConnectionReset), "{ended:?}");
}

/// A Rust drop of a push closes in order, after its caller's cancel too:
/// only an end the caller asks for resets.
#[cfg(target_os = "linux")]
#[test]
fn a_drop_after_the_callers_cancel_closes_in_order() {
    let (port, open, server) = stopped_server();
    let (mut push, socket) = push_with_socket(port);
    let ports = Ports::of(&socket);
    held_in_the_kernel(&mut push, &socket, 200);
    drop(socket);
    push.cancel_handle().cancel();
    drop(push);
    ports.wait_fin_wait1();
    open.send(()).unwrap();
    let ended = joined(server);
    assert!(ended.teardown && ended.end.is_none(), "{ended:?}");
}

/// A binding's ending scope decides over the push's cancel: inside a
/// `Close` scope a cancelled push's `close()` is in order, inside an
/// `Abandon` scope an uncancelled one's resets, and so does its drop (a
/// binding's session collected after its caller's cancel).
#[cfg(target_os = "linux")]
#[test]
fn the_ending_scope_decides_over_the_flag() {
    use tst_pipeline::ending::{Ending, scoped};

    let (port, open, server) = stopped_server();
    let (mut push, socket) = push_with_socket(port);
    let ports = Ports::of(&socket);
    held_in_the_kernel(&mut push, &socket, 200);
    drop(socket);
    push.cancel_handle().cancel();
    let closed = scoped(Ending::Close, || push.close());
    assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
    ports.wait_fin_wait1();
    open.send(()).unwrap();
    let ended = joined(server);
    assert!(ended.teardown && ended.end.is_none(), "{ended:?}");

    let (port, open, server) = stopped_server();
    let (mut push, socket) = push_with_socket(port);
    let ports = Ports::of(&socket);
    held_in_the_kernel(&mut push, &socket, 200);
    drop(socket);
    // The server reads nothing, so the TEARDOWN goes unanswered.
    let closed = scoped(Ending::Abandon, || push.close());
    assert!(matches!(closed, Err(RtspError::Timeout)), "{closed:?}");
    ports.wait_gone();
    open.send(()).unwrap();
    let ended = joined(server);
    assert_eq!(ended.end, Some(ErrorKind::ConnectionReset), "{ended:?}");

    let (port, open, server) = stopped_server();
    let (mut push, socket) = push_with_socket(port);
    let ports = Ports::of(&socket);
    held_in_the_kernel(&mut push, &socket, 200);
    drop(socket);
    scoped(Ending::Abandon, || drop(push));
    ports.wait_gone();
    open.send(()).unwrap();
    let ended = joined(server);
    assert_eq!(ended.end, Some(ErrorKind::ConnectionReset), "{ended:?}");
}

/// Off Linux and Android the kernel gives no count of unsent bytes: the
/// caller's cancel and a close of a push to a server that has stopped
/// reading close in order, as before.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[test]
fn a_cancelled_push_to_a_stopped_server_closes_in_order_off_linux() {
    let (port, open, server) = stopped_server();
    let mut push = RtspPush::connect(
        builder(port, "/live")
            .sndbuf(256 * 1024)
            .write_stall(Duration::from_secs(60)),
        &PushDescription::Mp2t,
    )
    .unwrap();
    for _ in 0..100 {
        push.send_ts(&ts(7, 0)).unwrap();
    }
    push.cancel_handle().cancel();
    let closed = push.close();
    assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
    open.send(()).unwrap();
    let ended = joined(server);
    assert!(ended.end.is_none(), "{ended:?}");
}

/// A managed transport over a push, dropped without `close()`, fires the
/// push's cancel itself and drops the push: no caller's cancel, so a push
/// whose kernel holds unsent bytes closes in order.
#[cfg(target_os = "linux")]
#[test]
fn a_managed_transport_over_a_push_dropped_closes_in_order() {
    use tst_pipeline::{ManagedTransport, ReconnectPolicy};

    let (port, open, server) = stopped_server();
    let (mut push, socket) = push_with_socket(port);
    let ports = Ports::of(&socket);
    held_in_the_kernel(&mut push, &socket, 200);
    drop(socket);
    let managed = ManagedTransport::new(
        push,
        || Err(TransportError::Closed),
        ReconnectPolicy::default(),
    )
    .unwrap();
    drop(managed);
    ports.wait_fin_wait1();
    open.send(()).unwrap();
    let ended = joined(server);
    assert!(ended.teardown && ended.end.is_none(), "{ended:?}");
}

/// After the caller's cancel, the server's half-close and the caller's
/// `close()` race, from 1.5 ms before the close to 1.35 ms after it: each
/// round is reset (the socket gone, the server reads a reset) or closed in
/// order (the socket in `LAST_ACK` or gone, the server reads the clean
/// end), and `close()` reports the cancel within its bounds.
#[cfg(target_os = "linux")]
#[test]
fn the_servers_end_racing_the_callers_close_gives_one_of_two_ends() {
    use std::net::Shutdown;
    let (mut resets, mut in_order) = (0, 0);
    for round in 0..20u64 {
        let (before, micros) = if round < 10 {
            (true, 1500 - round * 150)
        } else {
            (false, (round - 10) * 150)
        };
        let offset = Duration::from_micros(micros);
        let (at_tx, at) = mpsc::channel::<Instant>();
        let (port, server) = serve_small(move |peer| {
            peer.accept_push();
            let close_at = at
                .recv_timeout(scaled(Duration::from_secs(20)))
                .expect("the test names the moment of its close");
            let end_at = if before {
                close_at - offset
            } else {
                close_at + offset
            };
            let now = Instant::now();
            if end_at > now {
                std::thread::sleep(end_at - now);
            }
            // It fails on a connection the client has already reset.
            let _ = peer.sock.shutdown(Shutdown::Write);
            peer.read_through(64 * 1024, Duration::ZERO)
        });
        let (mut push, socket) = push_with_socket(port);
        let ports = Ports::of(&socket);
        held_in_the_kernel(&mut push, &socket, 200);
        drop(socket);
        push.cancel_handle().cancel();
        let close_at = Instant::now() + Duration::from_millis(20);
        at_tx.send(close_at).unwrap();
        std::thread::sleep(close_at.saturating_duration_since(Instant::now()));
        let began = Instant::now();
        let closed = push.close();
        let took = began.elapsed();
        assert!(
            matches!(closed, Err(RtspError::LocalCancel)),
            "round {round}: {closed:?}"
        );
        // The TEARDOWN's 500 ms and the 2 s wait for the client's thread.
        assert!(
            took < scaled(Duration::from_millis(2500)),
            "round {round}: close took {took:?}"
        );
        let row = ports.row();
        let ended = joined(server);
        if ended.end.is_some() {
            assert_eq!(
                ended.end,
                Some(ErrorKind::ConnectionReset),
                "round {round}: {ended:?}"
            );
            assert_eq!(row, None, "round {round}: reset, yet the socket is {row:?}");
            resets += 1;
        } else {
            assert!(
                matches!(row, None | Some(LAST_ACK)),
                "round {round}: closed in order, the socket is {row:?}"
            );
            in_order += 1;
        }
    }
    eprintln!("the server's end racing the close: {resets} reset, {in_order} in order");
}

/// What the kernel holds unsent when the client chooses the reset can still
/// leave before the connection closes, the TEARDOWN with it: the server then
/// reads everything, the TEARDOWN, and the reset.
#[cfg(target_os = "linux")]
#[test]
fn a_reset_chosen_before_the_kernel_drains_follows_the_teardown() {
    let (open, gate) = mpsc::channel::<()>();
    let (drained_tx, drained) = mpsc::channel::<()>();
    let (port, server) = serve_small(move |peer| {
        peer.accept_push();
        gate.recv_timeout(scaled(Duration::from_secs(20)))
            .expect("the test opens the gate");
        while let Some(unit) = peer.read_unit() {
            if matches!(&unit, Unit::Request(r) if r.method == RtspMethod::Teardown) {
                drained_tx.send(()).unwrap();
                let rest = peer.read_through(64 * 1024, Duration::ZERO);
                return (true, rest.end);
            }
        }
        (false, None)
    });
    let (held_tx, held) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let mut client = builder(port, "/live");
    client.drop_gate = Some((held_tx, release_rx));
    let (mut push, socket) = push_with_socket_from(client);
    held_in_the_kernel(&mut push, &socket, 100);
    drop(socket);
    push.cancel_handle().cancel();
    let closing = std::thread::spawn(move || push.close());
    let reset = held
        .recv_timeout(scaled(Duration::from_secs(5)))
        .expect("the client's thread reached the drop");
    assert!(
        reset,
        "the kernel held unsent bytes, yet no reset was chosen"
    );
    open.send(()).unwrap();
    let read = drained.recv_timeout(scaled(Duration::from_secs(5)));
    release.send(()).unwrap();
    assert!(read.is_ok(), "no TEARDOWN reached the server");
    let closed = closing.join().unwrap();
    assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
    let (teardown, end) = joined(server);
    assert!(teardown);
    assert_eq!(end, Some(ErrorKind::ConnectionReset));
}

/// Accept an `rtsps://` push's handshake on the server's TLS stream, each
/// request answered `200`, up to and with its RECORD.
#[cfg(all(target_os = "linux", feature = "tls"))]
fn accept_push_over_tls(s: &mut rustls::StreamOwned<rustls::ServerConnection, TcpStream>) {
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        while let Some((unit, used)) = split_unit(&buf) {
            buf.drain(..used);
            let Unit::Request(r) = unit else {
                panic!("a frame in the handshake");
            };
            let headers = if r.method == RtspMethod::Setup {
                let transport = r.headers["transport"].replace(";mode=record", "");
                format!("Session: {SESSION};timeout=55\r\nTransport: {transport}\r\n")
            } else {
                String::new()
            };
            s.write_all(&reply(&r, "200 OK", &headers)).unwrap();
            s.flush().unwrap();
            if r.method == RtspMethod::Record {
                return;
            }
        }
        let n = s.read(&mut chunk).unwrap();
        assert!(n > 0, "the client hung up in the handshake");
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// The same reset on `rtsps://`: the kernel's count alone decides, whatever
/// rustls still holds.
#[cfg(all(target_os = "linux", feature = "tls"))]
#[test]
fn a_cancelled_rtsps_push_to_a_server_that_reads_nothing_is_reset() {
    use crate::rtsp::client::tls::test_peer::tls_test_peer;

    let (open, gate) = mpsc::channel::<()>();
    let (ended_tx, ended) = mpsc::channel();
    let (port, roots, peer) = tls_test_peer(
        move |mut s| {
            accept_push_over_tls(&mut s);
            gate.recv_timeout(scaled(Duration::from_secs(20)))
                .expect("the test opens the gate");
            s.sock
                .set_read_timeout(Some(scaled(Duration::from_secs(20))))
                .unwrap();
            let mut chunk = vec![0u8; 64 * 1024];
            let end = loop {
                match s.read(&mut chunk) {
                    Ok(0) => break None,
                    Ok(_) => {}
                    Err(e) => break Some(e.kind()),
                }
            };
            ended_tx.send(end).unwrap();
        },
        |_| {},
    );
    let client = RtspClientBuilder::new(&format!("rtsps://127.0.0.1:{port}/live"))
        .unwrap()
        .tls_root_certs(roots);
    let (push, socket) = push_with_socket_from(client);
    let ports = Ports::of(&socket);
    let cancel = push.cancel_handle();
    let (queue, sender) = sending_until_refused(push, Duration::ZERO);
    wait_parked(&queue);
    steady_unsent(&socket);
    drop(socket);
    cancel.cancel();
    let (refused, push) = sender.join().unwrap();
    assert!(
        matches!(refused, TransportError::ExplicitClose),
        "{refused:?}"
    );
    let closed = push.close();
    assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
    ports.wait_gone();
    open.send(()).unwrap();
    let end = ended
        .recv_timeout(scaled(Duration::from_secs(60)))
        .expect("the server's read ended");
    peer.join().unwrap();
    assert_eq!(end, Some(ErrorKind::ConnectionReset));
}
