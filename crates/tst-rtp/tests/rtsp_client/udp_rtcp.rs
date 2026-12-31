//! An RTSP session over UDP and its RTCP port: the client's thread reads
//! the server's sender reports there, from the session's media source only
//! (RFC 2326 §12.39: the media, and so its RTCP, comes from the server's
//! address or the one its SETUP reply names), into the statistics the
//! session's receiver reports. The scripted server answers a UDP SETUP with
//! the ports of two sockets of its own; the test sends RTCP from them, and
//! from a second host, `127.0.0.2` (Linux only: there the whole
//! `127.0.0.0/8` is local).

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use tst_core::transport::RecvTransport;
use tst_rtp::{
    ReceiverReport, ReportBlock, RtcpStats, RtpRecvTransport, RtspClient, RtspClientBuilder,
    RtspMediaSource, RtspSession, SdesPacket, Sdp, SenderReport,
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
    /// The client's RTP and RTCP ports, from each SETUP's `client_port=`.
    client_ports: mpsc::Receiver<(u16, u16)>,
    /// The socket the first SETUP reply names as the server's RTCP port.
    rtcp: UdpSocket,
    /// The ones the later SETUP replies name, one per media.
    more_rtcp: Vec<UdpSocket>,
}

/// What the scripted server's SETUP reply says of the transport.
enum SetupReply {
    /// The client's own ports, `server_port=` naming two sockets the
    /// server holds for the media, and this text behind them.
    Unicast(&'static str),
    /// No `Transport` header.
    WithoutTransport,
    /// The media moved to this group and port pair (RFC 2326 §12.39), no
    /// `server_port`.
    Multicast(Ipv4Addr, u16),
}

/// A scripted RTSP server on `127.0.0.1`: it answers a UDP SETUP with the
/// client's own ports, `server_port=` naming two sockets it holds, and
/// `extra` behind them, under session `RTCP1`, and every other request with
/// `200`; it ends when the client goes.
fn rtcp_server(extra: &'static str) -> RtcpServer {
    rtcp_server_with(1, SetupReply::Unicast(extra), "200 OK")
}

/// The scripted server of [`rtcp_server`] for `medias` medias, the n-th
/// SETUP's reply naming the n-th pair of sockets (the last for every later
/// one), as `reply` says, and a TEARDOWN answered with `teardown`.
fn rtcp_server_with(medias: usize, reply: SetupReply, teardown: &'static str) -> RtcpServer {
    let listener = TcpListener::bind((SERVER, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let pairs: Vec<(UdpSocket, UdpSocket)> = (0..medias)
        .map(|_| {
            // A port pair is written lower port first.
            let (rtp, rtcp) = (
                UdpSocket::bind((SERVER, 0)).unwrap(),
                UdpSocket::bind((SERVER, 0)).unwrap(),
            );
            if rtcp.local_addr().unwrap().port() < rtp.local_addr().unwrap().port() {
                (rtcp, rtp)
            } else {
                (rtp, rtcp)
            }
        })
        .collect();
    let server_ports: Vec<(u16, u16)> = pairs
        .iter()
        .map(|(rtp, rtcp)| {
            (
                rtp.local_addr().unwrap().port(),
                rtcp.local_addr().unwrap().port(),
            )
        })
        .collect();
    let (rtps, mut rtcps): (Vec<UdpSocket>, Vec<UdpSocket>) = pairs.into_iter().unzip();
    let (ports_tx, client_ports) = mpsc::channel();
    std::thread::spawn(move || {
        let _rtps = rtps;
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        let mut setups = 0;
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
                    let (rtp, rtcp) = server_ports[setups.min(server_ports.len() - 1)];
                    setups += 1;
                    let transport = match &reply {
                        SetupReply::Unicast(extra) => format!(
                            "Transport: RTP/AVP;unicast;client_port={client};\
                             server_port={rtp}-{rtcp}{extra}\r\n"
                        ),
                        SetupReply::WithoutTransport => String::new(),
                        SetupReply::Multicast(group, port) => format!(
                            "Transport: RTP/AVP;multicast;destination={group};port={port}-{};\
                             ttl=1\r\n",
                            port + 1
                        ),
                    };
                    format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: RTCP1;timeout=60\r\n\
                         {transport}\r\n"
                    )
                }
                "TEARDOWN" => format!("RTSP/1.0 {teardown}\r\nCSeq: {cseq}\r\n\r\n"),
                _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: RTCP1\r\n\r\n"),
            };
            if sock.write_all(reply.as_bytes()).is_err() {
                return;
            }
        }
    });
    let rtcp = rtcps.remove(0);
    RtcpServer {
        port,
        client_ports,
        rtcp,
        more_rtcp: rtcps,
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
#[track_caller]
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
    first_report(socket, within)
}

/// The first compound RTCP packet `socket` holds or receives within
/// `within`, read as [`next_report`] reads it.
fn first_report(socket: &UdpSocket, within: Duration) -> (ReceiverReport, SdesPacket, SocketAddr) {
    let mut buf = [0u8; 2048];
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
/// server: the session has no address to report to (the client's unit test
/// `a_reply_without_a_server_port_gives_no_report_address` reads that
/// state), and it reads the server's RTCP all the same.
#[test]
fn without_a_server_port_a_udp_session_still_reads_its_rtcp() {
    let server = rtcp_server_with(1, SetupReply::WithoutTransport, "200 OK");
    let (_client, mut transport, (rtp_port, rtcp_port)) = played(&server);
    for seq in 1..=2 {
        send_from(SERVER, rtp_port, &media_packet(MEDIA_SSRC, seq, false));
    }
    read_ts(&mut transport, 2);
    server
        .rtcp
        .send_to(&sender_report(MEDIA_SSRC, 1), (SERVER, rtcp_port))
        .unwrap();
    let stats = rtcp_stats_when(&transport, |s| s.sr_packets_received >= 1);
    assert_eq!(stats.last_sr_anchor.map(|a| a.last_sr_ntp_mid), Some(1));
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

/// The block of the first receiver report `socket` receives within
/// `within` that is about `ssrc` and names `last_sr` as that source's last
/// sender report. A report made before the client's thread had read the
/// sender report is passed over; at the deadline the last block read is
/// returned, for the caller to fail on.
fn report_naming(socket: &UdpSocket, within: Duration, ssrc: u32, last_sr: u32) -> ReportBlock {
    let deadline = Instant::now() + within;
    let mut last = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return last.unwrap_or_else(|| panic!("no receiver report within {within:?}"));
        }
        let mut buf = [0u8; 2048];
        socket.set_read_timeout(Some(left)).unwrap();
        let Ok((n, _)) = socket.recv_from(&mut buf) else {
            continue;
        };
        let (rr, _) = ReceiverReport::decode(&buf[..n]).expect("a receiver report first");
        let [block] = rr.report_blocks[..] else {
            panic!("one report block: {rr:?}")
        };
        if (block.ssrc, block.last_sr) == (ssrc, last_sr) {
            return block;
        }
        last = Some(block);
    }
}

/// RFC 3550 §6.4.1: LSR and DLSR are about the reported source's last
/// sender report. The H.264 receiver of a UDP session tells the client's
/// thread whose packets it hands out, as the MPEG-TS receiver does: a
/// sender report of another source that came first does not keep the
/// anchor, and the report about the source the receiver hands out names
/// that source's sender report and the time since it.
#[test]
fn an_h264_udp_sessions_report_names_the_sender_report_of_the_source_it_hands_out() {
    const OTHER: u32 = 0x5150_0001;
    let server = rtcp_server("");
    let url = format!("rtsp://{SERVER}:{}/live?transport=udp", server.port);
    let mut client = RtspClient::connect(&url).unwrap();
    let (session, config) = client
        .setup_h264_auto(&Sdp::parse(H264_SDP).unwrap())
        .unwrap();
    let (rtp_port, rtcp_port) = server
        .client_ports
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    let mut receiver = session.into_h264_receiver(config);
    client.play().unwrap();
    // Another source's report first, on the same path as the media
    // source's below, so it is read first.
    server
        .rtcp
        .send_to(&sender_report(OTHER, 0x1111), (SERVER, rtcp_port))
        .unwrap();
    for seq in 1..=3 {
        send_from(SERVER, rtp_port, &media_packet(MEDIA_SSRC, seq, true));
    }
    for _ in 1..=3 {
        receiver
            .recv_au_timeout(scaled(Duration::from_secs(5)))
            .unwrap()
            .expect("an access unit");
    }
    server
        .rtcp
        .send_to(&sender_report(MEDIA_SSRC, 0x2222), (SERVER, rtcp_port))
        .unwrap();
    let block = report_naming(
        &server.rtcp,
        scaled(Duration::from_secs(10)),
        MEDIA_SSRC,
        0x2222,
    );
    assert_eq!(
        (block.ssrc, block.last_sr),
        (MEDIA_SSRC, 0x2222),
        "{block:?}"
    );
    assert!(block.delay_since_last_sr > 0, "{block:?}");
}

/// The same on the path without the one-SSRC latch: with
/// `RtspMediaSource::Any` the MPEG-TS receiver hands out every SSRC, and
/// when the stream moves to another source the anchor moves with the
/// reports: the new source's sender report is the anchor, where the first
/// source's was before, and the report about the new source names it.
#[test]
fn with_any_media_source_the_reports_timing_follows_a_source_change() {
    const NEXT: u32 = 0x5150_00CC;
    let server = rtcp_server("");
    let (mut client, session, (rtp_port, rtcp_port)) =
        set_up_with(&server, |b| b.media_source(RtspMediaSource::Any));
    let mut transport = session.into_recv_transport();
    client.play().unwrap();
    for (n, (ssrc, mid)) in [(MEDIA_SSRC, 0x1111), (NEXT, 0x2222)]
        .into_iter()
        .enumerate()
    {
        for seq in 1..=2 {
            send_from(SERVER, rtp_port, &media_packet(ssrc, seq, false));
        }
        read_ts(&mut transport, 2);
        server
            .rtcp
            .send_to(&sender_report(ssrc, mid), (SERVER, rtcp_port))
            .unwrap();
        let stats = rtcp_stats_when(&transport, |s| s.sr_packets_received > n as u64);
        assert_eq!(stats.last_sr_anchor.map(|a| a.last_sr_ntp_mid), Some(mid));
    }
    let (rr, _, _) = next_report(&server.rtcp, scaled(Duration::from_secs(10)));
    let [block] = rr.report_blocks[..] else {
        panic!("one report block: {rr:?}")
    };
    assert_eq!((block.ssrc, block.last_sr), (NEXT, 0x2222), "{block:?}");
    assert!(block.delay_since_last_sr > 0, "{block:?}");
}

/// An SDP of `n` MPEG-TS medias, `trackID=0` to `n - 1`.
fn mp2t_medias(n: usize) -> Sdp {
    let sdp = (0..n).fold(
        "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\n".to_string(),
        |sdp, n| sdp + &format!("m=video 0 RTP/AVP 33\r\na=control:trackID={n}\r\n"),
    );
    Sdp::parse(sdp.as_bytes()).unwrap()
}

/// Each media of a session over UDP keeps its own RTCP socket, sender
/// report anchor, reception statistics and report timer: five medias (one
/// more than a TCP-interleaved session can carry) each count their own
/// server's sender report on their own receiver, and send a receiver
/// report about their own source to their own `server_port`.
#[test]
fn every_media_of_a_udp_session_reads_and_reports_its_own_rtcp() {
    const MEDIAS: usize = 5;
    let sdp = mp2t_medias(MEDIAS);
    let server = rtcp_server_with(MEDIAS, SetupReply::Unicast(""), "200 OK");
    let url = format!("rtsp://{SERVER}:{}/live?transport=udp", server.port);
    let mut client = RtspClient::connect(&url).unwrap();
    let mut medias = Vec::new();
    for media in &sdp.media {
        let session = client.setup(media).map_err(|e| format!("{e:?}")).unwrap();
        let ports = server
            .client_ports
            .recv_timeout(scaled(Duration::from_secs(5)))
            .unwrap();
        medias.push((session.into_recv_transport(), ports));
    }
    client.play().unwrap();
    let server_rtcp: Vec<&UdpSocket> = std::iter::once(&server.rtcp)
        .chain(&server.more_rtcp)
        .collect();
    let ssrc = |n: usize| MEDIA_SSRC + n as u32;
    for (n, ((transport, (rtp_port, rtcp_port)), rtcp)) in
        medias.iter_mut().zip(&server_rtcp).enumerate()
    {
        for seq in 1..=2 {
            send_from(SERVER, *rtp_port, &media_packet(ssrc(n), seq, false));
        }
        read_ts(transport, 2);
        rtcp.send_to(
            &sender_report(ssrc(n), 0x1000 + n as u32),
            (SERVER, *rtcp_port),
        )
        .unwrap();
    }
    for (n, ((transport, (_, rtcp_port)), rtcp)) in medias.iter().zip(&server_rtcp).enumerate() {
        let stats = rtcp_stats_when(transport, |s| s.sr_packets_received >= 1);
        assert_eq!(
            (
                stats.sr_packets_received,
                stats.last_sr_anchor.map(|a| a.last_sr_ntp_mid)
            ),
            (1, Some(0x1000 + n as u32)),
            "media {n}"
        );
        let (rr, _, from) = first_report(rtcp, scaled(Duration::from_secs(10)));
        assert_eq!(from.port(), *rtcp_port, "media {n}");
        let [block] = rr.report_blocks[..] else {
            panic!("media {n}: one report block: {rr:?}")
        };
        assert_eq!(
            (block.ssrc, block.extended_highest_seq),
            (ssrc(n), 2),
            "media {n}"
        );
    }
}

/// A session whose SETUP reply moves the media to a multicast group reads
/// no RTCP and sends none: within the first report's latest time nothing
/// reaches the group's RTCP port or the server's, and a sender report sent
/// to the session's own RTCP port is not read. A host without loopback
/// multicast skips (the MULTICAST capability).
#[test]
fn a_multicast_session_reads_no_rtcp_and_sends_none() {
    use tst_test_helpers::capability::skip_unless_required;
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 55, 57, 1);
    const PORT: u16 = 55160;
    let server = rtcp_server_with(1, SetupReply::Multicast(GROUP, PORT), "200 OK");
    let group_rtcp = match tst_core::net::udp_socket::bind_udp_socket_multicast_group(
        IpAddr::V4(GROUP),
        PORT + 1,
        Some("127.0.0.1"),
    ) {
        Ok(socket) => socket,
        Err(e) => {
            skip_unless_required("MULTICAST", format_args!("joining {GROUP} failed: {e}"));
            return;
        }
    };
    let url = format!("rtsp://{SERVER}:{}/live?transport=udp", server.port);
    let mut client = RtspClient::connect(&url).unwrap();
    let session = match client.setup_mp2t_auto(&Sdp::parse(SDP).unwrap()) {
        Ok(session) => session,
        Err(tst_rtp::RtspError::Io(kind)) => {
            skip_unless_required(
                "MULTICAST",
                format_args!("joining {GROUP} failed: {kind:?}"),
            );
            return;
        }
        Err(e) => panic!("{e:?}"),
    };
    let (_, rtcp_port) = server
        .client_ports
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    let mut transport = session.into_recv_transport();
    client.play().unwrap();
    let sender = UdpSocket::bind((SERVER, 0)).unwrap();
    tst_core::net::udp_socket::set_multicast_if_v4(&sender, Ipv4Addr::LOCALHOST).unwrap();
    for seq in 1..=2 {
        sender
            .send_to(&media_packet(MEDIA_SSRC, seq, false), (GROUP, PORT))
            .unwrap();
    }
    read_ts(&mut transport, 2);
    server
        .rtcp
        .send_to(&sender_report(MEDIA_SSRC, 1), (SERVER, rtcp_port))
        .unwrap();
    // The first report of a unicast session would be due within 3.75 s.
    group_rtcp
        .set_read_timeout(Some(scaled(Duration::from_secs(4))))
        .unwrap();
    let got = group_rtcp.recv_from(&mut [0u8; 2048]);
    assert!(got.is_err(), "a datagram on the group's RTCP port: {got:?}");
    server.rtcp.set_nonblocking(true).unwrap();
    let got = server.rtcp.recv_from(&mut [0u8; 2048]);
    assert!(
        got.is_err(),
        "a datagram on the server's RTCP port: {got:?}"
    );
    assert_eq!(transport.rtcp_stats().sr_packets_received, 0);
}

/// A client that set up a new session holds no RTCP socket of the one
/// before, of any of its medias: a TEARDOWN closes them, also one the
/// server refused (the client forgets the session all the same), so after
/// the first SETUP of a new session the old second media's RTCP port is
/// free.
#[test]
fn a_new_session_closes_the_rtcp_sockets_of_the_one_before() {
    let sdp = mp2t_medias(2);
    let server = rtcp_server_with(2, SetupReply::Unicast(""), "500 Internal Server Error");
    let url = format!("rtsp://{SERVER}:{}/live?transport=udp", server.port);
    let mut client = RtspClient::connect(&url).unwrap();
    let mut old = Vec::new();
    for media in &sdp.media {
        old.push(client.setup(media).map_err(|e| format!("{e:?}")).unwrap());
    }
    let ports: Vec<(u16, u16)> = server.client_ports.try_iter().collect();
    assert_eq!(ports.len(), 2);
    assert!(client.teardown().is_err(), "the TEARDOWN is refused");
    let _new = client
        .setup(&sdp.media[0])
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    wait_for(scaled(Duration::from_secs(5)), || {
        UdpSocket::bind(("0.0.0.0", ports[1].1)).ok()
    });
}

/// A receiver over UDP of a session the client gave up, with a TEARDOWN
/// the server refused, reads the client's cancel as its reason once the
/// next session has started. Its own socket is not touched: a packet that
/// still comes to it is handed out.
#[test]
fn a_udp_receiver_of_a_session_given_up_reads_the_cancel_and_keeps_its_socket() {
    use tst_core::transport::EndReason;

    let sdp = mp2t_medias(2);
    let server = rtcp_server_with(2, SetupReply::Unicast(""), "500 Internal Server Error");
    let url = format!("rtsp://{SERVER}:{}/live?transport=udp", server.port);
    let mut client = RtspClient::connect(&url).unwrap();
    let mut old = client
        .setup(&sdp.media[0])
        .map_err(|e| format!("{e:?}"))
        .unwrap()
        .into_recv_transport();
    let (rtp_port, _) = server
        .client_ports
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    client.play().unwrap();
    send_from(SERVER, rtp_port, &media_packet(MEDIA_SSRC, 1, false));
    read_ts(&mut old, 1);
    assert!(client.teardown().is_err(), "the TEARDOWN is refused");
    assert_eq!(old.end_reason(), None);

    let new = client
        .setup(&sdp.media[1])
        .map_err(|e| format!("{e:?}"))
        .unwrap()
        .into_recv_transport();
    assert_eq!(old.end_reason(), Some(EndReason::Cancelled));
    assert_eq!(new.end_reason(), None);
    send_from(SERVER, rtp_port, &media_packet(MEDIA_SSRC, 2, false));
    read_ts(&mut old, 1);
}
