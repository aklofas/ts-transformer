//! An RTSP session over UDP and its RTCP port: the client's thread reads
//! the server's sender reports there, from the session's media source only
//! (RFC 2326 §12.39: the media, and so its RTCP, comes from the server's
//! address or the one its SETUP reply names), into the statistics the
//! session's receiver reports. The scripted server answers a UDP SETUP with
//! the ports of two sockets of its own; the test sends RTCP from them, and
//! from a second host, `127.0.0.2` (Linux only: there the whole
//! `127.0.0.0/8` is local).

use std::io::Write;
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use tst_core::transport::RecvTransport;
use tst_rtp::{
    ReceiverReport, RtcpStats, RtpRecvTransport, RtspClient, RtspClientBuilder, RtspMediaSource,
    RtspSession, SdesPacket, Sdp, SenderReport,
};
use tst_test_helpers::timing::scaled;

use crate::fixtures::raw_rtsp::try_header;
use crate::fixtures::raw_rtsp_server::{cseq_of, method_of};
use crate::fixtures::rtp_packets::build_rtp_packet;
use crate::fixtures::wait_for;
use crate::setup_reply::next_request;

const SDP: &[u8] =
    b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n";

const SERVER: &str = "127.0.0.1";
#[cfg(target_os = "linux")]
const OTHER_HOST: &str = "127.0.0.2";
#[cfg(target_os = "linux")]
const THIRD_HOST: &str = "127.0.0.3";

const H264_SDP: &[u8] = b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\n\
    m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1\r\n\
    a=control:trackID=0\r\n";

/// The SSRC the tests' media is sent with.
const MEDIA_SSRC: u32 = 0x5150_00AA;

/// The scripted server, as the test sees it.
struct RtcpServer {
    port: u16,
    /// The client's RTP and RTCP ports, from its SETUP's `client_port=`.
    client_ports: mpsc::Receiver<(u16, u16)>,
    /// The socket the SETUP reply names as the server's RTCP port.
    rtcp: UdpSocket,
}

/// A scripted RTSP server on `127.0.0.1`: it answers a UDP SETUP with the
/// client's own ports, `server_port=` naming two sockets it holds, and
/// `extra` behind them, under session `RTCP1`, and every other request with
/// `200`; it ends when the client goes.
fn rtcp_server(extra: &'static str) -> RtcpServer {
    rtcp_server_replying(Some(extra))
}

/// [`rtcp_server`] whose SETUP reply has no `Transport` header when `extra`
/// is `None`.
fn rtcp_server_replying(extra: Option<&'static str>) -> RtcpServer {
    let listener = TcpListener::bind((SERVER, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    // A port pair is written lower port first.
    let (mut rtp, mut rtcp) = (
        UdpSocket::bind((SERVER, 0)).unwrap(),
        UdpSocket::bind((SERVER, 0)).unwrap(),
    );
    if rtcp.local_addr().unwrap().port() < rtp.local_addr().unwrap().port() {
        std::mem::swap(&mut rtp, &mut rtcp);
    }
    let server_ports = (
        rtp.local_addr().unwrap().port(),
        rtcp.local_addr().unwrap().port(),
    );
    let (ports_tx, client_ports) = mpsc::channel();
    std::thread::spawn(move || {
        let _rtp = rtp;
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        while let Some(req) = next_request(&mut sock, &mut leftover) {
            let cseq = cseq_of(&req);
            let reply = match method_of(&req) {
                "DESCRIBE" => format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: application/sdp\r\n\
                     Content-Length: {}\r\n\r\n{}",
                    SDP.len(),
                    String::from_utf8_lossy(SDP)
                ),
                "SETUP" => {
                    let client = try_header(&req, "transport")
                        .and_then(|t| {
                            t.split(';')
                                .find_map(|p| p.trim().strip_prefix("client_port="))
                        })
                        .expect("a UDP SETUP names its client_port")
                        .to_string();
                    let (lo, hi) = client.split_once('-').expect("a client_port pair");
                    let _ = ports_tx.send((lo.parse().unwrap(), hi.parse().unwrap()));
                    let transport = extra.map_or(String::new(), |extra| {
                        format!(
                            "Transport: RTP/AVP;unicast;client_port={client};\
                             server_port={}-{}{extra}\r\n",
                            server_ports.0, server_ports.1
                        )
                    });
                    format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: RTCP1;timeout=60\r\n\
                         {transport}\r\n"
                    )
                }
                _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: RTCP1\r\n\r\n"),
            };
            if sock.write_all(reply.as_bytes()).is_err() {
                return;
            }
        }
    });
    RtcpServer {
        port,
        client_ports,
        rtcp,
    }
}

/// A client of `server` over UDP, built by `build` from the builder of its
/// URL; its MPEG-TS media set up, and the client's RTP and RTCP ports.
fn set_up_with(
    server: &RtcpServer,
    build: impl FnOnce(RtspClientBuilder) -> RtspClientBuilder,
) -> (RtspClient, RtspSession, (u16, u16)) {
    let url = format!("rtsp://{SERVER}:{}/live?transport=udp", server.port);
    let mut client = build(RtspClientBuilder::new(&url).unwrap())
        .connect()
        .unwrap();
    let session = client
        .setup_mp2t_auto(&Sdp::parse(SDP).unwrap())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    let ports = server
        .client_ports
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    (client, session, ports)
}

/// [`set_up_with`] with the default settings, played, and the session's
/// MPEG-TS transport.
fn played(server: &RtcpServer) -> (RtspClient, RtpRecvTransport, (u16, u16)) {
    let (mut client, session, ports) = set_up_with(server, |b| b);
    let transport = session.into_recv_transport();
    client.play().unwrap();
    (client, transport, ports)
}

/// A sender report of `ssrc` whose NTP timestamp's middle 32 bits are
/// `ntp_mid`.
fn sender_report(ssrc: u32, ntp_mid: u32) -> Vec<u8> {
    SenderReport {
        ssrc,
        ntp_timestamp: u64::from(ntp_mid) << 16,
        rtp_timestamp: 90_000,
        sender_packet_count: 10,
        sender_octet_count: 1_880,
        report_blocks: vec![],
    }
    .encode()
    .unwrap()
}

/// Sends `datagram` from a fresh socket on `from` to the client's `port`.
fn send_from(from: &str, port: u16, datagram: &[u8]) {
    UdpSocket::bind((from, 0))
        .unwrap()
        .send_to(datagram, (SERVER, port))
        .unwrap();
}

/// `transport`'s RTCP statistics once `done` holds for them.
fn rtcp_stats_when(transport: &RtpRecvTransport, done: impl Fn(&RtcpStats) -> bool) -> RtcpStats {
    wait_for(scaled(Duration::from_secs(5)), || {
        Some(transport.rtcp_stats()).filter(&done)
    })
}

/// RFC 3550 §6.4.1: the server's sender report on the session's RTCP port
/// reaches the transport's statistics, with its NTP timestamp's middle 32
/// bits as the anchor.
#[test]
fn a_udp_sessions_sender_reports_are_counted() {
    let server = rtcp_server("");
    let (_client, transport, (_, rtcp_port)) = played(&server);
    server
        .rtcp
        .send_to(
            &sender_report(0x5150_0001, 0xAB12_CD34),
            (SERVER, rtcp_port),
        )
        .unwrap();
    let stats = rtcp_stats_when(&transport, |s| s.sr_packets_received >= 1);
    assert_eq!(stats.sr_packets_received, 1);
    let anchor = stats.last_sr_anchor.expect("the sender report's anchor");
    assert_eq!(anchor.last_sr_ntp_mid, 0xAB12_CD34);
    assert_eq!(stats.source_rejected, 0);
}

/// A datagram on the RTCP port from another address than the session's
/// media source is dropped and counted; the source's own is taken.
#[cfg(target_os = "linux")]
#[test]
fn rtcp_from_another_ip_is_dropped_and_counted() {
    let server = rtcp_server("");
    let (_client, transport, (_, rtcp_port)) = played(&server);
    send_from(OTHER_HOST, rtcp_port, &sender_report(0x5150_0002, 1));
    server
        .rtcp
        .send_to(&sender_report(0x5150_0001, 2), (SERVER, rtcp_port))
        .unwrap();
    // Read in order: the other host's came first.
    let stats = rtcp_stats_when(&transport, |s| s.sr_packets_received >= 1);
    assert_eq!(stats.source_rejected, 1);
    assert_eq!(stats.sr_packets_received, 1);
    assert_eq!(stats.last_sr_anchor.map(|a| a.last_sr_ntp_mid), Some(2));
}

/// Without a media source pin the session's RTCP is taken from any
/// address, as its media is.
#[cfg(target_os = "linux")]
#[test]
fn with_any_media_source_rtcp_from_another_ip_is_read() {
    let server = rtcp_server("");
    let (mut client, session, (_, rtcp_port)) =
        set_up_with(&server, |b| b.media_source(RtspMediaSource::Any));
    let transport = session.into_recv_transport();
    client.play().unwrap();
    send_from(OTHER_HOST, rtcp_port, &sender_report(0x5150_0002, 7));
    let stats = rtcp_stats_when(&transport, |s| s.sr_packets_received >= 1);
    assert_eq!(stats.source_rejected, 0);
    assert_eq!(stats.last_sr_anchor.map(|a| a.last_sr_ntp_mid), Some(7));
}

/// Abuse: a flood on the RTCP port does not keep the client's thread from
/// its control connection. The flood runs from before the PAUSE until its
/// reply, faster than one thread can read it, in compound datagrams that
/// each cost the reader several reports.
#[test]
fn an_rtcp_flood_does_not_delay_a_control_reply() {
    const FLOODERS: usize = 4;
    let server = rtcp_server("");
    let (mut client, session, (_, rtcp_port)) = set_up_with(&server, |b| {
        b.request_timeout(Some(scaled(Duration::from_secs(3))))
    });
    let transport = session.into_recv_transport();
    client.play().unwrap();
    // Twenty sender reports of four report blocks each, about 1.1 KB.
    let datagram: Vec<u8> = (0..20u32)
        .flat_map(|i| {
            SenderReport {
                ssrc: 0x5150_0100 + i,
                ntp_timestamp: u64::from(i) << 16,
                rtp_timestamp: i,
                sender_packet_count: i,
                sender_octet_count: i,
                report_blocks: (0..4)
                    .map(|b| tst_rtp::ReportBlock {
                        ssrc: b,
                        fraction_lost: 0,
                        cumulative_lost: 0,
                        extended_highest_seq: 0,
                        jitter: 0,
                        last_sr: 0,
                        delay_since_last_sr: 0,
                    })
                    .collect(),
            }
            .encode()
            .unwrap()
        })
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    let sent = Arc::new(AtomicU64::new(0));
    let flooders: Vec<_> = (0..FLOODERS)
        .map(|_| {
            let (stop, sent, datagram) = (stop.clone(), sent.clone(), datagram.clone());
            let sock = UdpSocket::bind((SERVER, 0)).unwrap();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if sock.send_to(&datagram, (SERVER, rtcp_port)).is_ok() {
                        sent.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        })
        .collect();
    // The flood is on the client's thread before the PAUSE goes out.
    rtcp_stats_when(&transport, |s| s.sr_packets_received >= 1_000);
    // On a thread of its own: a client's thread that never comes back to
    // its control connection never reports the request written either.
    let started = Instant::now();
    let (paused_tx, paused_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = paused_tx.send(client.pause());
        client
    });
    let paused = paused_rx.recv_timeout(scaled(Duration::from_secs(3)));
    let took = started.elapsed();
    if paused.is_ok() {
        // The flood goes on past the reply until it has sent 10 000.
        let flooded = sent.load(Ordering::Relaxed);
        wait_for(scaled(Duration::from_secs(5)), || {
            (sent.load(Ordering::Relaxed) >= flooded.max(10_000)).then_some(())
        });
    }
    stop.store(true, Ordering::Relaxed);
    for f in flooders {
        f.join().unwrap();
    }
    assert!(
        matches!(paused, Ok(Ok(()))),
        "the PAUSE under the flood: {paused:?} after {took:?}"
    );
    eprintln!(
        "PAUSE under the flood took {took:?}; {} datagrams sent",
        sent.load(Ordering::Relaxed)
    );
}

/// RFC 3550 §6.4.1: an NTP timestamp is its sender's own clock, so the
/// anchor stays with the first sender whose report the session reads; a
/// second sender's report from the same address is counted and moves
/// nothing.
#[test]
fn a_second_sr_sender_does_not_move_the_udp_sessions_anchor() {
    let server = rtcp_server("");
    let (_client, transport, (_, rtcp_port)) = played(&server);
    for (ssrc, mid) in [(0x5150_0001, 0x1111), (0x5150_0002, 0x2222)] {
        server
            .rtcp
            .send_to(&sender_report(ssrc, mid), (SERVER, rtcp_port))
            .unwrap();
    }
    let stats = rtcp_stats_when(&transport, |s| s.sr_packets_received >= 2);
    assert_eq!(stats.sr_packets_received, 2);
    assert_eq!(
        stats.last_sr_anchor.map(|a| a.last_sr_ntp_mid),
        Some(0x1111)
    );
}

/// The anchor follows the source the session's receiver takes: once it has
/// taken a sender's media, that sender's reports move the anchor, although
/// another sender's report came first.
#[test]
fn the_udp_sessions_anchor_follows_the_ssrc_its_receiver_takes() {
    let server = rtcp_server("");
    let (_client, mut transport, (rtp_port, rtcp_port)) = played(&server);
    server
        .rtcp
        .send_to(&sender_report(0x5150_0001, 0x1111), (SERVER, rtcp_port))
        .unwrap();
    rtcp_stats_when(&transport, |s| s.sr_packets_received >= 1);
    let mut ts = [0u8; 188];
    ts[0] = 0x47;
    UdpSocket::bind((SERVER, 0))
        .unwrap()
        .send_to(
            &build_rtp_packet(1, 90_000, 0x5150_0002, 33, false, &ts),
            (SERVER, rtp_port),
        )
        .unwrap();
    let mut buf = vec![0u8; transport.max_payload()];
    assert_eq!(transport.recv_bytes(&mut buf).unwrap(), 188);
    server
        .rtcp
        .send_to(&sender_report(0x5150_0002, 0x2222), (SERVER, rtcp_port))
        .unwrap();
    let stats = rtcp_stats_when(&transport, |s| s.sr_packets_received >= 2);
    assert_eq!(
        stats.last_sr_anchor.map(|a| a.last_sr_ntp_mid),
        Some(0x2222)
    );
}

/// The client's thread holds the session's RTCP socket until the client
/// ends: after `close()` its port can be bound again. The session is kept
/// unconverted, so nothing but the client holds that socket.
#[test]
fn the_rtcp_socket_is_released_when_the_client_ends() {
    let server = rtcp_server("");
    let (client, _session, (_, rtcp_port)) = set_up_with(&server, |b| b);
    client.close().unwrap();
    wait_for(scaled(Duration::from_secs(5)), || {
        UdpSocket::bind(("0.0.0.0", rtcp_port)).ok()
    });
}

/// One RTP packet of `ssrc` and sequence number `seq`: one TS packet
/// (payload type 33), or with `h264` one NAL unit that is a whole access
/// unit (payload type 96, the marker set).
fn media_packet(ssrc: u32, seq: u16, h264: bool) -> Vec<u8> {
    let mut payload = [0u8; 188];
    payload[0] = if h264 { 0x65 } else { 0x47 };
    let pt = if h264 { 96 } else { 33 };
    build_rtp_packet(seq, u32::from(seq) * 3_000, ssrc, pt, h264, &payload)
}

/// Hands out `n` TS packets from `transport`.
fn read_ts(transport: &mut RtpRecvTransport, n: usize) {
    let mut buf = vec![0u8; transport.max_payload()];
    for _ in 0..n {
        assert_eq!(transport.recv_bytes(&mut buf).unwrap(), 188);
    }
}

/// The next compound RTCP packet the client sends to `socket` within
/// `within`, read as its receiver report and its SDES, and its source.
/// Datagrams already waiting are dropped first: the report returned was
/// sent after the caller's steps before the call.
fn next_report(socket: &UdpSocket, within: Duration) -> (ReceiverReport, SdesPacket, SocketAddr) {
    let mut buf = [0u8; 2048];
    socket.set_nonblocking(true).unwrap();
    while socket.recv_from(&mut buf).is_ok() {}
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(within)).unwrap();
    let (n, from) = socket
        .recv_from(&mut buf)
        .unwrap_or_else(|e| panic!("no receiver report within {within:?}: {e}"));
    let (rr, rr_len) = ReceiverReport::decode(&buf[..n]).expect("a receiver report first");
    let (sdes, _) = SdesPacket::decode(&buf[rr_len..n]).expect("an SDES behind it");
    (rr, sdes, from)
}

/// RFC 3550 §6.1, §6.4.2: once its receiver hands out media, the session
/// sends the server's RTCP port a compound packet from its own: a receiver
/// report with one block about the source it receives (its SSRC, the
/// highest sequence number, the loss, the last sender report's middle NTP
/// bits and the time since it), then an SDES with a CNAME. A packet the
/// receiver does not hand out counts for nothing: one of another SSRC
/// (the one-SSRC latch drops it) and, on Linux, one from another address
/// (the pin drops it).
#[test]
fn a_udp_session_sends_receiver_reports() {
    let server = rtcp_server("");
    let (_client, mut transport, (rtp_port, rtcp_port)) = played(&server);
    for seq in 1..=3 {
        send_from(SERVER, rtp_port, &media_packet(MEDIA_SSRC, seq, false));
    }
    #[cfg(target_os = "linux")]
    send_from(OTHER_HOST, rtp_port, &media_packet(MEDIA_SSRC, 900, false));
    send_from(SERVER, rtp_port, &media_packet(0x5150_00BB, 500, false));
    send_from(SERVER, rtp_port, &media_packet(MEDIA_SSRC, 4, false));
    read_ts(&mut transport, 4);
    server
        .rtcp
        .send_to(&sender_report(MEDIA_SSRC, 0xAB12_CD34), (SERVER, rtcp_port))
        .unwrap();
    rtcp_stats_when(&transport, |s| s.sr_packets_received >= 1);
    let (rr, sdes, from) = next_report(&server.rtcp, scaled(Duration::from_secs(10)));
    assert_eq!(from.port(), rtcp_port);
    let [block] = rr.report_blocks[..] else {
        panic!("one report block: {rr:?}")
    };
    assert_eq!(block.ssrc, MEDIA_SSRC);
    assert_eq!(block.extended_highest_seq, 4);
    assert_eq!((block.cumulative_lost, block.fraction_lost), (0, 0));
    assert_eq!(block.last_sr, 0xAB12_CD34);
    assert!(block.delay_since_last_sr > 0, "{block:?}");
    assert_eq!(sdes.ssrc, rr.ssrc);
    assert!(!sdes.cname.is_empty());
}

/// Abuse: reports go to the control connection's address at the RTCP port
/// the reply names, never to another address the reply names (`source=`,
/// `destination=`): a server can only make the client send to itself.
#[cfg(target_os = "linux")]
#[test]
fn receiver_reports_go_only_to_the_servers_ip() {
    let server = rtcp_server(";source=127.0.0.2;destination=127.0.0.3");
    let port = server.rtcp.local_addr().unwrap().port();
    let decoys: Vec<UdpSocket> = [OTHER_HOST, THIRD_HOST]
        .into_iter()
        .map(|host| UdpSocket::bind((host, port)).unwrap())
        .collect();
    let (_client, mut transport, (rtp_port, _)) = played(&server);
    for seq in 1..=2 {
        send_from(SERVER, rtp_port, &media_packet(MEDIA_SSRC, seq, false));
    }
    read_ts(&mut transport, 2);
    next_report(&server.rtcp, scaled(Duration::from_secs(10)));
    for decoy in decoys {
        decoy.set_nonblocking(true).unwrap();
        let got = decoy.recv_from(&mut [0u8; 2048]).map_err(|e| e.kind());
        assert!(
            matches!(got, Err(std::io::ErrorKind::WouldBlock)),
            "{:?} got {got:?}",
            decoy.local_addr()
        );
    }
}

/// A SETUP reply without a `Transport` header names no RTCP port of the
/// server: the session sends no report (not even to itself), and reads the
/// server's RTCP all the same. The first report would be due within 3.75 s
/// of the SETUP.
#[test]
fn no_receiver_report_without_a_server_port() {
    let server = rtcp_server_replying(None);
    let (_client, mut transport, (rtp_port, rtcp_port)) = played(&server);
    for seq in 1..=2 {
        send_from(SERVER, rtp_port, &media_packet(MEDIA_SSRC, seq, false));
    }
    read_ts(&mut transport, 2);
    server
        .rtcp
        .send_to(&sender_report(MEDIA_SSRC, 1), (SERVER, rtcp_port))
        .unwrap();
    rtcp_stats_when(&transport, |s| s.sr_packets_received >= 1);
    server
        .rtcp
        .set_read_timeout(Some(scaled(Duration::from_secs(4))))
        .unwrap();
    let got = server.rtcp.recv_from(&mut [0u8; 2048]);
    assert!(got.is_err(), "a report: {got:?}");
    assert_eq!(transport.rtcp_stats().rr_packets_received, 0);
}

/// A session that ends (here its TEARDOWN is accepted) sends no more
/// reports: the client's thread closes the session's RTCP socket, whose
/// port can then be bound again.
#[test]
fn receiver_reports_stop_when_the_session_ends() {
    let server = rtcp_server("");
    let (mut client, mut transport, (rtp_port, rtcp_port)) = played(&server);
    for seq in 1..=2 {
        send_from(SERVER, rtp_port, &media_packet(MEDIA_SSRC, seq, false));
    }
    read_ts(&mut transport, 2);
    next_report(&server.rtcp, scaled(Duration::from_secs(10)));
    client.teardown().unwrap();
    wait_for(scaled(Duration::from_secs(5)), || {
        UdpSocket::bind(("0.0.0.0", rtcp_port)).ok()
    });
}

/// A report sent to a port nobody listens on comes back as a reset on
/// some systems (on Windows the socket's next read fails with
/// `WSAECONNRESET`): the session goes on reading its RTCP. The reply names
/// an RTCP port that is closed from before the SETUP, so every report goes
/// there; the server's sender report comes from another of its ports (the
/// pin compares addresses only) after the first report was due (3.75 s
/// after the SETUP at the latest, the source being valid by then).
#[test]
fn a_report_to_a_closed_port_does_not_stop_the_rtcp_reads() {
    let mut server = rtcp_server("");
    drop(std::mem::replace(
        &mut server.rtcp,
        UdpSocket::bind((SERVER, 0)).unwrap(),
    ));
    let (_client, mut transport, (rtp_port, rtcp_port)) = played(&server);
    let set_up = Instant::now();
    for seq in 1..=2 {
        send_from(SERVER, rtp_port, &media_packet(MEDIA_SSRC, seq, false));
    }
    read_ts(&mut transport, 2);
    // No event says a report went out: wait out the first one's latest time.
    let first_report_due = set_up + scaled(Duration::from_millis(4_000));
    while let Some(left) = first_report_due.checked_duration_since(Instant::now()) {
        std::thread::sleep(left);
    }
    server
        .rtcp
        .send_to(&sender_report(MEDIA_SSRC, 0x77), (SERVER, rtcp_port))
        .unwrap();
    let stats = rtcp_stats_when(&transport, |s| s.sr_packets_received >= 1);
    assert_eq!(stats.last_sr_anchor.map(|a| a.last_sr_ntp_mid), Some(0x77));
}

/// The report is about the source whose packets the receiver hands out:
/// with `RtspMediaSource::Any` every SSRC is handed out, and the
/// statistics start over at each new one as at a new source
/// (RFC 3550 A.1), so the report is about the last.
#[test]
fn a_receiver_report_is_about_the_ssrc_the_receiver_hands_out_last() {
    let server = rtcp_server("");
    let (mut client, session, (rtp_port, _)) =
        set_up_with(&server, |b| b.media_source(RtspMediaSource::Any));
    let mut transport = session.into_recv_transport();
    client.play().unwrap();
    let last = 0x5150_00CC;
    for (ssrc, seq) in [
        (MEDIA_SSRC, 1),
        (MEDIA_SSRC, 2),
        (MEDIA_SSRC, 3),
        (last, 700),
        (last, 701),
    ] {
        send_from(SERVER, rtp_port, &media_packet(ssrc, seq, false));
    }
    read_ts(&mut transport, 5);
    let (rr, _, _) = next_report(&server.rtcp, scaled(Duration::from_secs(10)));
    let [block] = rr.report_blocks[..] else {
        panic!("one report block: {rr:?}")
    };
    assert_eq!(block.ssrc, last);
    assert_eq!(
        (block.extended_highest_seq, block.cumulative_lost),
        (701, 0)
    );
}

/// The H.264 receiver of a UDP session feeds the statistics too: the
/// session reports the source of the access units it hands out.
#[test]
fn an_h264_udp_session_sends_receiver_reports() {
    let server = rtcp_server("");
    let url = format!("rtsp://{SERVER}:{}/live?transport=udp", server.port);
    let mut client = RtspClient::connect(&url).unwrap();
    let (session, config) = client
        .setup_h264_auto(&Sdp::parse(H264_SDP).unwrap())
        .unwrap();
    let (rtp_port, _) = server
        .client_ports
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    let mut receiver = session.into_h264_receiver(config);
    client.play().unwrap();
    for seq in 1..=3 {
        send_from(SERVER, rtp_port, &media_packet(MEDIA_SSRC, seq, true));
    }
    for _ in 1..=3 {
        receiver
            .recv_au_timeout(scaled(Duration::from_secs(5)))
            .unwrap()
            .expect("an access unit");
    }
    let (rr, _, _) = next_report(&server.rtcp, scaled(Duration::from_secs(10)));
    let [block] = rr.report_blocks[..] else {
        panic!("one report block: {rr:?}")
    };
    assert_eq!((block.ssrc, block.extended_highest_seq), (MEDIA_SSRC, 3));
}
