//! An RTSP session over UDP and its RTCP port: the client's thread reads
//! the server's sender reports there, from the session's media source only
//! (RFC 2326 §12.39: the media, and so its RTCP, comes from the server's
//! address or the one its SETUP reply names), into the statistics the
//! session's receiver reports. The scripted server answers a UDP SETUP with
//! the ports of two sockets of its own; the test sends RTCP from them, and
//! from a second host, `127.0.0.2` (Linux only: there the whole
//! `127.0.0.0/8` is local).

use std::io::Write;
use std::net::{TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use tst_core::transport::RecvTransport;
use tst_rtp::{
    RtcpStats, RtpRecvTransport, RtspClient, RtspClientBuilder, RtspSession, Sdp, SenderReport,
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
                    format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: RTCP1;timeout=60\r\n\
                         Transport: RTP/AVP;unicast;client_port={client};\
                         server_port={}-{}{extra}\r\n\r\n",
                        server_ports.0, server_ports.1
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
#[cfg(target_os = "linux")]
fn send_rtcp_from(from: &str, port: u16, datagram: &[u8]) {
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
    send_rtcp_from(OTHER_HOST, rtcp_port, &sender_report(0x5150_0002, 1));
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
    use tst_rtp::RtspMediaSource;
    let server = rtcp_server("");
    let (mut client, session, (_, rtcp_port)) =
        set_up_with(&server, |b| b.media_source(RtspMediaSource::Any));
    let transport = session.into_recv_transport();
    client.play().unwrap();
    send_rtcp_from(OTHER_HOST, rtcp_port, &sender_report(0x5150_0002, 7));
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
