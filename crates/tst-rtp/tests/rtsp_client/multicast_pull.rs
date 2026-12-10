//! A pull whose SETUP reply moves the media to a multicast group (RFC 2326
//! §12.39 `destination=`, `port=`): the session's receivers join the group
//! on the loopback interface and take its media from the server's
//! address, one SSRC at a time, after the client's first PLAY; TEARDOWN
//! leaves the group, and so does a SETUP after the server ended the
//! session. A scripted peer answers SETUP with the group; the
//! test sends the group's datagrams itself. Each test has a group and port
//! of its own. A host without loopback multicast skips (the MULTICAST
//! capability), as the `rtp://` multicast tests do; the tests that send
//! from a second host (`127.0.0.2`) or read the kernel's membership table
//! run on Linux only.

use std::io::Write;
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tst_rtp::{
    RtspClient, RtspClientBuilder, RtspError, RtspMediaSource, RtspSession, RtspTransportKind, Sdp,
};
use tst_test_helpers::capability::skip_unless_required;
use tst_test_helpers::timing::scaled;

use crate::fixtures::raw_rtsp_server::{cseq_of, method_of};
use crate::fixtures::rtp_packets::build_rtp_packet;
use crate::setup_reply::next_request;
use crate::udp_session::{next_marker, ts_packet};

const MP2T_SDP: &[u8] =
    b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n";

const H264_SDP: &[u8] = b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\n\
    m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1\r\n\
    a=control:trackID=0\r\n";

/// What the scripted peer tells the test.
struct Peer {
    port: u16,
    /// Every request the peer reads, in order.
    requests: mpsc::Receiver<String>,
}

/// A scripted RTSP server on 127.0.0.1 that answers SETUP with
/// `Transport: RTP/AVP;multicast;destination=<group>;port=<port>-<port+1>;ttl=1`
/// and `extra` (`;ssrc=…`) under session `MC1`, PLAY with an `RTP-Info`
/// whose `seq=0` names no packet of the group's stream (as this library's
/// server writes it), and every other request `200 OK`.
fn multicast_peer(group: Ipv4Addr, port: u16, extra: &str) -> Peer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let control = listener.local_addr().unwrap().port();
    let (req_tx, requests) = mpsc::channel();
    let extra = extra.to_string();
    std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        while let Some(req) = next_request(&mut sock, &mut leftover) {
            let cseq = cseq_of(&req);
            let reply = match method_of(&req) {
                "SETUP" => format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: MC1;timeout=60\r\n\
                     Transport: RTP/AVP;multicast;destination={group};port={port}-{};ttl=1{extra}\r\n\r\n",
                    port + 1
                ),
                "PLAY" => format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: MC1\r\n\
                     RTP-Info: url=rtsp://127.0.0.1/live;seq=0;rtptime=0\r\n\r\n"
                ),
                _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n"),
            };
            let _ = req_tx.send(req);
            if sock.write_all(reply.as_bytes()).is_err() {
                return;
            }
        }
    });
    Peer {
        port: control,
        requests,
    }
}

/// A client of `peer` over UDP, with `source` set, if any.
fn client_of(peer: &Peer, source: Option<RtspMediaSource>) -> RtspClient {
    let url = format!(
        "rtsp://127.0.0.1:{}/live?transport=udp&recv_timeout=2000",
        peer.port
    );
    let mut builder = RtspClientBuilder::new(&url).unwrap();
    if let Some(source) = source {
        builder = builder.media_source(source);
    }
    builder.connect().unwrap()
}

/// The session of `sdp`'s one MPEG-TS media, or `None` (the capability
/// skip recorded) when this host cannot join a group on the loopback.
fn joined(client: &mut RtspClient, sdp: &[u8]) -> Option<RtspSession> {
    let sdp = Sdp::parse(sdp).unwrap();
    match client.setup(&sdp.media[0]) {
        Ok(session) => Some(session),
        Err(RtspError::Io(kind)) => {
            skip_unless_required(
                "MULTICAST",
                format_args!("joining a group on the loopback failed: {kind:?}"),
            );
            None
        }
        Err(e) => panic!("{e:?}"),
    }
}

/// A socket on `from` that sends to groups over the loopback.
fn group_sender(from: Ipv4Addr) -> UdpSocket {
    let sock = UdpSocket::bind((from, 0)).unwrap();
    tst_core::net::udp_socket::set_multicast_if_v4(&sock, Ipv4Addr::LOCALHOST).unwrap();
    sock
}

/// The group's stream after the client's first PLAY: the first packet is
/// handed out at once, whatever `seq=` the PLAY reply names (a client's
/// PLAY does not start a group's stream).
#[test]
fn a_multicast_session_plays_the_group_from_its_first_play() {
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 55, 56, 1);
    let peer = multicast_peer(GROUP, 55120, "");
    let mut client = client_of(&peer, None);
    let Some(session) = joined(&mut client, MP2T_SDP) else {
        return;
    };
    assert_eq!(session.transport_kind(), RtspTransportKind::Udp);
    let mut transport = session.into_recv_transport();
    client.play().unwrap();
    let sender = group_sender(Ipv4Addr::LOCALHOST);
    let at = Instant::now();
    sender
        .send_to(&ts_packet(4711, 0x5150, b'A'), (GROUP, 55120))
        .unwrap();
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    assert!(
        at.elapsed() < scaled(Duration::from_millis(500)),
        "{:?}",
        at.elapsed()
    );
    // The reply was taken: no TEARDOWN went out for its session.
    let methods: Vec<String> = peer
        .requests
        .try_iter()
        .map(|r| method_of(&r).to_string())
        .collect();
    assert_eq!(methods, ["SETUP", "PLAY"]);
}

/// Nothing is handed out before the client's first PLAY: the group's
/// datagrams are dropped and counted. The stream that flows before the
/// PLAY is the session's own (a group's sender does not start at this
/// client's PLAY), so a caller that read it then is handed its first
/// packet after the PLAY at once, and the stream for as long as it lasts,
/// across a PAUSE and a PLAY.
#[test]
fn a_multicast_session_takes_nothing_before_the_first_play() {
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 55, 56, 2);
    let peer = multicast_peer(GROUP, 55122, "");
    let mut client = client_of(&peer, None);
    let Some(session) = joined(&mut client, MP2T_SDP) else {
        return;
    };
    let mut transport = session.into_recv_transport();
    transport.set_recv_timeout(Some(Duration::from_millis(200)));
    let sender = group_sender(Ipv4Addr::LOCALHOST);
    let mut seq = 1u16;
    let mut send = |marker: u8| {
        sender
            .send_to(&ts_packet(seq, 0x5150, marker), (GROUP, 55122))
            .unwrap();
        seq += 1;
    };
    send(b'X');
    // Read until the datagram was dropped and counted: how soon the
    // loopback hands it to the socket is not this test's to assume.
    let give_up = Instant::now() + scaled(Duration::from_secs(10));
    while transport.rtp_stats().ssrc_rejected == 0 {
        assert_eq!(next_marker(&mut transport), None);
        assert!(
            Instant::now() < give_up,
            "the group's datagram did not arrive before the first PLAY: {:?}",
            transport.rtp_stats()
        );
    }
    assert_eq!(next_marker(&mut transport), None);
    assert_eq!(transport.rtp_stats().ssrc_rejected, 1);
    // From here on each read waits for a packet the test has sent.
    transport.set_recv_timeout(Some(scaled(Duration::from_secs(5))));
    client.play().unwrap();
    // One packet: a stream held against the session at its first PLAY
    // would have it refused, and nothing else would come.
    send(b'A');
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    assert_eq!(transport.rtp_stats().ssrc_rejected, 1);
    client.pause().unwrap();
    send(b'B');
    assert_eq!(next_marker(&mut transport), Some(b'B'));
    client.play().unwrap();
    send(b'C');
    assert_eq!(next_marker(&mut transport), Some(b'C'));
}

/// The H.264 receiver of a multicast session plays the group too.
#[test]
fn the_h264_receiver_of_a_multicast_session_plays_the_group() {
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 55, 56, 3);
    let peer = multicast_peer(GROUP, 55124, "");
    let mut client = client_of(&peer, None);
    let (session, config) = match client.setup_h264_auto(&Sdp::parse(H264_SDP).unwrap()) {
        Ok(set_up) => set_up,
        Err(RtspError::Io(kind)) => {
            skip_unless_required(
                "MULTICAST",
                format_args!("joining a group on the loopback failed: {kind:?}"),
            );
            return;
        }
        Err(e) => panic!("{e:?}"),
    };
    client.play().unwrap();
    let mut receiver = session.into_h264_receiver(config);
    let sender = group_sender(Ipv4Addr::LOCALHOST);
    // One IDR slice per access unit, marker set.
    let au = build_rtp_packet(1, 3000, 0x2640, 96, true, &[0x65, 0x01, 0xAA]);
    sender.send_to(&au, (GROUP, 55124)).unwrap();
    let got = receiver
        .recv_au_timeout(scaled(Duration::from_secs(5)))
        .unwrap()
        .expect("an access unit");
    assert!(
        got.annexb.ends_with(&[0x65, 0x01, 0xAA]),
        "{:?}",
        got.annexb
    );
}

/// Another group's datagrams to the same port are not the session's: the
/// socket receives the one group it joined.
#[cfg(target_os = "linux")]
#[test]
fn a_second_group_on_the_port_is_not_taken() {
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 55, 56, 4);
    const OTHER: Ipv4Addr = Ipv4Addr::new(239, 55, 56, 5);
    let peer = multicast_peer(GROUP, 55126, "");
    let mut client = client_of(&peer, None);
    let Some(session) = joined(&mut client, MP2T_SDP) else {
        return;
    };
    // Another member of the other group on this host, so its datagrams
    // reach the host at all.
    let other = tst_core::net::udp_socket::bind_udp_socket_multicast_group(
        OTHER.into(),
        55126,
        Some("127.0.0.1"),
    )
    .unwrap();
    let mut transport = session.into_recv_transport();
    client.play().unwrap();
    let sender = group_sender(Ipv4Addr::LOCALHOST);
    sender
        .send_to(&ts_packet(1, 0x5150, b'X'), (OTHER, 55126))
        .unwrap();
    sender
        .send_to(&ts_packet(2, 0x5150, b'A'), (GROUP, 55126))
        .unwrap();
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    // The other group's datagram did reach the host.
    let mut buf = [0u8; 2048];
    other
        .set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    assert!(other.recv(&mut buf).is_ok());
    assert_eq!(transport.rtp_stats().ssrc_rejected, 0);
    assert_eq!(transport.rtp_stats().source_rejected, 0);
}

/// The group's media is taken from the server's address, as on a unicast
/// session: a second sender to the group (from 127.0.0.2) is dropped and
/// counted; with `Any` it is taken.
#[cfg(target_os = "linux")]
#[test]
fn the_groups_sender_is_pinned_to_the_server() {
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 55, 56, 6);
    for (source, port, expected, rejected) in [
        (None, 55128, b'B', 1),
        (Some(RtspMediaSource::Any), 55130, b'X', 0),
    ] {
        let peer = multicast_peer(GROUP, port, "");
        let mut client = client_of(&peer, source);
        let Some(session) = joined(&mut client, MP2T_SDP) else {
            return;
        };
        let mut transport = session.into_recv_transport();
        client.play().unwrap();
        group_sender(Ipv4Addr::new(127, 0, 0, 2))
            .send_to(&ts_packet(1, 0x5150, b'X'), (GROUP, port))
            .unwrap();
        group_sender(Ipv4Addr::LOCALHOST)
            .send_to(&ts_packet(2, 0x5150, b'B'), (GROUP, port))
            .unwrap();
        assert_eq!(next_marker(&mut transport), Some(expected), "{source:?}");
        assert_eq!(
            transport.rtp_stats().source_rejected,
            rejected,
            "{source:?}"
        );
    }
}

/// An `ssrc=` in the reply is the only SSRC the session takes from the
/// group.
#[test]
fn a_named_ssrc_is_the_only_one_taken_from_the_group() {
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 55, 56, 7);
    let peer = multicast_peer(GROUP, 55132, ";ssrc=00005150");
    let mut client = client_of(&peer, None);
    let Some(session) = joined(&mut client, MP2T_SDP) else {
        return;
    };
    let mut transport = session.into_recv_transport();
    client.play().unwrap();
    let sender = group_sender(Ipv4Addr::LOCALHOST);
    sender
        .send_to(&ts_packet(1, 0x0BAD, b'X'), (GROUP, 55132))
        .unwrap();
    sender
        .send_to(&ts_packet(2, 0x5150, b'A'), (GROUP, 55132))
        .unwrap();
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    assert_eq!(transport.rtp_stats().ssrc_rejected, 1);
}

/// How many sockets on the loopback interface are members of `group`,
/// read from the kernel's table (`/proc/net/igmp`).
#[cfg(target_os = "linux")]
fn loopback_members(group: Ipv4Addr) -> u32 {
    let table = std::fs::read_to_string("/proc/net/igmp").unwrap();
    // The table writes a group as its address's bytes in memory order.
    let hex = format!("{:08X}", u32::from_ne_bytes(group.octets()));
    let mut on_lo = false;
    for line in table.lines().skip(1) {
        if !line.starts_with('\t') {
            on_lo = line.split_whitespace().nth(1) == Some("lo");
            continue;
        }
        let mut fields = line.split_whitespace();
        if on_lo && fields.next() == Some(hex.as_str()) {
            return fields.next().and_then(|u| u.parse().ok()).unwrap_or(0);
        }
    }
    0
}

/// TEARDOWN leaves the group, also when the session's receiver lives on.
#[cfg(target_os = "linux")]
#[test]
fn a_teardown_leaves_the_group() {
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 55, 56, 8);
    let peer = multicast_peer(GROUP, 55134, "");
    let mut client = client_of(&peer, None);
    let Some(session) = joined(&mut client, MP2T_SDP) else {
        return;
    };
    let _transport = session.into_recv_transport();
    assert_eq!(loopback_members(GROUP), 1);
    client.teardown().unwrap();
    assert_eq!(loopback_members(GROUP), 0);
    let methods: Vec<String> = peer
        .requests
        .try_iter()
        .map(|r| method_of(&r).to_string())
        .collect();
    assert_eq!(methods, ["SETUP", "TEARDOWN"]);
}

/// A second SETUP in a live session keeps the first media's group: only a
/// session that is over leaves its groups.
#[cfg(target_os = "linux")]
#[test]
fn a_second_setup_in_a_live_session_keeps_the_first_medias_group() {
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 55, 56, 11);
    const SECOND_GROUP: Ipv4Addr = Ipv4Addr::new(239, 55, 56, 12);
    const TWO_MEDIA_SDP: &[u8] = b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\n\
        m=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n\
        m=video 0 RTP/AVP 33\r\na=control:trackID=1\r\n";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        let mut groups = [(GROUP, 55142), (SECOND_GROUP, 55144)].into_iter();
        while let Some(req) = next_request(&mut sock, &mut leftover) {
            let cseq = cseq_of(&req);
            let reply = match method_of(&req) {
                "SETUP" => {
                    let (group, media_port) = groups.next().unwrap();
                    format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: MC1;timeout=60\r\n\
                         Transport: RTP/AVP;multicast;destination={group};port={media_port}-{};ttl=1\r\n\r\n",
                        media_port + 1
                    )
                }
                _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n"),
            };
            if sock.write_all(reply.as_bytes()).is_err() {
                return;
            }
        }
    });
    let mut client = RtspClient::connect(&format!(
        "rtsp://127.0.0.1:{port}/live?transport=udp&recv_timeout=2000"
    ))
    .unwrap();
    let Some(first) = joined(&mut client, TWO_MEDIA_SDP) else {
        return;
    };
    let _first = first.into_recv_transport();
    assert_eq!(loopback_members(GROUP), 1);
    let sdp = Sdp::parse(TWO_MEDIA_SDP).unwrap();
    let _second = client.setup(&sdp.media[1]).unwrap().into_recv_transport();
    assert_eq!(loopback_members(SECOND_GROUP), 1);
    assert_eq!(
        loopback_members(GROUP),
        1,
        "the second SETUP of a live session left the first media's group"
    );
    drop(client);
    peer.join().unwrap();
}

/// A SETUP after the server ended the session leaves the ended session's
/// group, also when its receiver lives on: the next session is a whole one,
/// a member of its own group only.
#[cfg(target_os = "linux")]
#[test]
fn a_setup_after_the_server_ended_the_session_leaves_its_group() {
    use crate::fixtures::wait_for;
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 55, 56, 9);
    const NEXT_GROUP: Ipv4Addr = Ipv4Addr::new(239, 55, 56, 10);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (notify_tx, notify) = mpsc::channel::<()>();
    let peer = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        let mut groups = [(GROUP, 55136, "MC1"), (NEXT_GROUP, 55138, "MC2")].into_iter();
        while let Some(req) = next_request(&mut sock, &mut leftover) {
            let cseq = cseq_of(&req);
            let reply = match method_of(&req) {
                "SETUP" => {
                    let (group, media_port, sid) = groups.next().unwrap();
                    format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: {sid};timeout=60\r\n\
                         Transport: RTP/AVP;multicast;destination={group};port={media_port}-{};ttl=1\r\n\r\n",
                        media_port + 1
                    )
                }
                // The client's answer to the notice.
                "RTSP/1.0" => continue,
                _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n"),
            };
            if sock.write_all(reply.as_bytes()).is_err() {
                return;
            }
            if notify.try_recv().is_ok() {
                // Asked for after the first session is set up: the server
                // ends that session with a teardown notice.
                let _ = sock.write_all(
                    b"ANNOUNCE rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 1\r\n\
                      Notice: 5402 \"Server-Initiated TEARDOWN\"\r\nSession: MC1\r\n\r\n",
                );
            }
        }
    });
    let mut client = RtspClient::connect(&format!(
        "rtsp://127.0.0.1:{port}/live?transport=udp&recv_timeout=2000"
    ))
    .unwrap();
    let Some(session) = joined(&mut client, MP2T_SDP) else {
        return;
    };
    let _transport = session.into_recv_transport();
    assert_eq!(loopback_members(GROUP), 1);
    notify_tx.send(()).unwrap();
    // The peer writes the notice behind its answer to this request.
    client.options().unwrap();
    wait_for(scaled(Duration::from_secs(5)), || {
        (!client.is_session_alive()).then_some(())
    });

    let Some(next) = joined(&mut client, MP2T_SDP) else {
        return;
    };
    assert_eq!(loopback_members(GROUP), 0);
    assert_eq!(loopback_members(NEXT_GROUP), 1);
    drop(next);
    drop(client);
    peer.join().unwrap();
}
