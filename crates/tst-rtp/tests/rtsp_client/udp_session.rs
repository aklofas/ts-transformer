//! An RTSP session over UDP: which senders its media is taken from, and
//! how its media sockets are bound. The scripted peer answers SETUP for the
//! client's own request; the test sends the media itself, from the
//! server's address and from a second host, `127.0.0.2` (Linux only: there
//! the whole `127.0.0.0/8` is local).

#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, TcpListener, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use tst_core::transport::RecvTransport;
use tst_rtp::{
    RtpRecvTransport, RtspClient, RtspClientBuilder, RtspError, RtspMediaSource, RtspSession,
    RtspTransportKind, Sdp,
};
use tst_test_helpers::timing::scaled;

use crate::fixtures::raw_rtsp::try_header;
use crate::fixtures::raw_rtsp_server::{cseq_of, method_of};
use crate::fixtures::rtp_packets::build_rtp_packet;
use crate::setup_reply::next_request;

const MP2T_SDP: &[u8] =
    b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n";

const H264_SDP: &[u8] = b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\n\
    m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1\r\n\
    a=control:trackID=0\r\n";

const SERVER: &str = "127.0.0.1";
const OTHER_HOST: &str = "127.0.0.2";
const THIRD_HOST: &str = "127.0.0.3";

/// What the scripted peer tells the test.
struct Peer {
    port: u16,
    /// The client's RTP port, from its SETUP.
    rtp_port: mpsc::Receiver<u16>,
    /// Every request the peer reads, in order.
    requests: mpsc::Receiver<String>,
}

/// A scripted RTSP server on `control_ip`: it answers the client's n-th
/// UDP SETUP with its own `client_port`, `server_port=6970-6971` and
/// `reply_extras[n]` (`;source=…`; the last one for every later SETUP)
/// under session `PIN1`, and every other request `200 OK`.
fn udp_peer(control_ip: &str, reply_extras: Vec<String>) -> Peer {
    udp_peer_with(control_ip, reply_extras, &["200 OK"])
}

/// [`udp_peer`] whose n-th PLAY is answered with `play_statuses[n]` (the
/// last one for every later PLAY).
fn udp_peer_with(
    control_ip: &str,
    reply_extras: Vec<String>,
    play_statuses: &'static [&'static str],
) -> Peer {
    let listener = TcpListener::bind((control_ip, 0)).unwrap();
    udp_peer_on(listener, reply_extras, play_statuses)
}

/// [`udp_peer_with`] on `listener`. A SETUP that asks for TCP-interleaved
/// is answered on channels 0-1, and one RTP packet (TS marker `T`) follows
/// the reply on channel 0.
fn udp_peer_on(
    listener: TcpListener,
    reply_extras: Vec<String>,
    play_statuses: &'static [&'static str],
) -> Peer {
    let port = listener.local_addr().unwrap().port();
    let (port_tx, rtp_port) = mpsc::channel();
    let (req_tx, requests) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        let (mut setups, mut plays) = (0, 0);
        while let Some(req) = next_request(&mut sock, &mut leftover) {
            let cseq = cseq_of(&req);
            let interleaved =
                try_header(&req, "transport").is_some_and(|t| t.contains("interleaved="));
            let reply = if method_of(&req) == "SETUP" && interleaved {
                let packet = ts_packet(1, 0x7C9, b'T');
                let mut reply = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: PIN1;timeout=60\r\n\
                     Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n$\0"
                )
                .into_bytes();
                reply.extend_from_slice(&(packet.len() as u16).to_be_bytes());
                reply.extend_from_slice(&packet);
                let _ = req_tx.send(req);
                if sock.write_all(&reply).is_err() {
                    return;
                }
                continue;
            } else if method_of(&req) == "SETUP" {
                let reply_extra = &reply_extras[setups.min(reply_extras.len() - 1)];
                setups += 1;
                let ports = try_header(&req, "transport")
                    .and_then(|t| {
                        t.split(';')
                            .find_map(|p| p.trim().strip_prefix("client_port="))
                    })
                    .expect("a UDP SETUP names its client_port")
                    .to_string();
                let _ = port_tx.send(ports.split('-').next().unwrap().parse::<u16>().unwrap());
                format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: PIN1;timeout=60\r\n\
                     Transport: RTP/AVP;unicast;client_port={ports};server_port=6970-6971{reply_extra}\r\n\r\n"
                )
            } else if method_of(&req) == "PLAY" {
                let status = play_statuses[plays.min(play_statuses.len() - 1)];
                plays += 1;
                format!("RTSP/1.0 {status}\r\nCSeq: {cseq}\r\n\r\n")
            } else {
                format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n")
            };
            let _ = req_tx.send(req);
            if sock.write_all(reply.as_bytes()).is_err() {
                return;
            }
        }
    });
    Peer {
        port,
        rtp_port,
        requests,
    }
}

/// A client of `peer` on `control_ip` with `source` set, if any.
fn client_of(control_ip: &str, peer: &Peer, source: Option<RtspMediaSource>) -> RtspClient {
    let url = format!(
        "rtsp://{control_ip}:{}/live?transport=udp&recv_timeout=5000",
        peer.port
    );
    let mut builder = RtspClientBuilder::new(&url).unwrap();
    if let Some(source) = source {
        builder = builder.media_source(source);
    }
    builder.connect().unwrap()
}

/// A client of a fresh peer on `control_ip`, its MPEG-TS media set up over
/// UDP, and the session's RTP port.
fn udp_session(
    control_ip: &str,
    reply_extra: &str,
    source: Option<RtspMediaSource>,
) -> (RtspClient, RtspSession, u16) {
    let peer = udp_peer(control_ip, vec![reply_extra.to_string()]);
    let mut client = client_of(control_ip, &peer, source);
    let session = client
        .setup_mp2t_auto(&Sdp::parse(MP2T_SDP).unwrap())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    let rtp_port = peer
        .rtp_port
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    (client, session, rtp_port)
}

/// [`udp_session`] after the client's PLAY: the session takes media only
/// from then on.
fn played_udp_session(
    control_ip: &str,
    reply_extra: &str,
    source: Option<RtspMediaSource>,
) -> (RtspClient, RtspSession, u16) {
    let (mut client, session, rtp_port) = udp_session(control_ip, reply_extra, source);
    client.play().unwrap();
    (client, session, rtp_port)
}

/// One MPEG-TS packet in one RTP packet of SSRC `ssrc`; the TS packet's
/// second byte is `marker`.
fn ts_packet(seq: u16, ssrc: u32, marker: u8) -> Vec<u8> {
    let mut ts = [0u8; 188];
    ts[0] = 0x47;
    ts[1] = marker;
    build_rtp_packet(seq, 90_000 + u32::from(seq) * 3000, ssrc, 33, false, &ts)
}

/// Sends `packet` from a fresh socket on `from` to the client's RTP port.
fn send_from(from: &str, rtp_port: u16, packet: &[u8]) {
    send_between(from, SERVER, rtp_port, packet);
}

/// Sends `packet` from a fresh socket on `from` to `to`'s `port`.
fn send_between(from: &str, to: &str, port: u16, packet: &[u8]) {
    let sock = UdpSocket::bind((from, 0)).unwrap();
    sock.send_to(packet, (to, port)).unwrap();
}

/// The marker of the next TS packet `transport` hands out, or `None` when
/// none comes within its receive timeout.
fn next_marker(transport: &mut RtpRecvTransport) -> Option<u8> {
    let mut buf = vec![0u8; transport.max_payload()];
    match transport.recv_bytes(&mut buf) {
        Ok(188) => Some(buf[1]),
        Ok(n) => panic!("unexpected payload of {n} bytes"),
        Err(_) => None,
    }
}

/// Media from `first` (marker `A`) then from `then` (marker `B`), one
/// packet each and one SSRC: the markers of the first `n` packets the
/// session hands out, and its rejected count after them.
fn deliver(
    session: RtspSession,
    rtp_port: u16,
    first: &str,
    then: &str,
    n: usize,
) -> (Vec<u8>, u64) {
    let mut transport = session.into_recv_transport();
    send_from(first, rtp_port, &ts_packet(1, 0x5150, b'A'));
    send_from(then, rtp_port, &ts_packet(2, 0x5150, b'B'));
    let markers: Vec<u8> = std::iter::from_fn(|| next_marker(&mut transport))
        .take(n)
        .collect();
    (markers, transport.rtp_stats().source_rejected)
}

/// A `source=` written with a port after the address (or an IPv6 one in
/// brackets) names that address: its media is taken.
#[cfg(target_os = "linux")]
#[test]
fn a_source_with_a_port_names_its_address() {
    let (_client, session, rtp_port) = played_udp_session(SERVER, ";source=127.0.0.2:554", None);
    let (markers, rejected) = deliver(session, rtp_port, OTHER_HOST, SERVER, 2);
    assert_eq!((markers, rejected), (b"AB".to_vec(), 0));
}

/// RFC 2326 §12.39: without `source=` the media comes from the RTSP
/// server's address; another host's datagrams are dropped and counted.
#[cfg(target_os = "linux")]
#[test]
fn a_udp_session_drops_rtp_from_another_ip() {
    let (_client, session, rtp_port) = played_udp_session(SERVER, "", None);
    let (markers, rejected) = deliver(session, rtp_port, OTHER_HOST, SERVER, 1);
    assert_eq!(markers, b"B");
    assert_eq!(rejected, 1);
}

/// The media comes from the address the reply names in `source=` and from
/// the server's own address (both are the server's as far as the client
/// can know); a third address is dropped and counted.
#[cfg(target_os = "linux")]
#[test]
fn media_comes_from_the_reply_source_and_from_the_server() {
    let (_client, session, rtp_port) =
        played_udp_session(SERVER, &format!(";source={OTHER_HOST}"), None);
    let mut transport = session.into_recv_transport();
    send_from(THIRD_HOST, rtp_port, &ts_packet(1, 0x5150, b'X'));
    send_from(OTHER_HOST, rtp_port, &ts_packet(2, 0x5150, b'A'));
    send_from(SERVER, rtp_port, &ts_packet(3, 0x5150, b'B'));
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    assert_eq!(next_marker(&mut transport), Some(b'B'));
    assert_eq!(transport.rtp_stats().source_rejected, 1);
}

/// A server behind a translated address (NAT, a container's port mapping)
/// names its own private address in `source=`, one no datagram comes from:
/// its media, from the address the client connected to, still plays.
#[test]
fn a_server_naming_an_address_it_does_not_send_from_still_plays() {
    let (_client, session, rtp_port) = played_udp_session(SERVER, ";source=172.17.0.2", None);
    let (markers, rejected) = deliver(session, rtp_port, SERVER, SERVER, 2);
    assert_eq!(markers, b"AB");
    assert_eq!(rejected, 0);
}

/// A `source=` that can name no sender of this session (unspecified,
/// multicast, broadcast, or of the other address family) is ignored: the
/// server's address is pinned.
#[cfg(target_os = "linux")]
#[test]
fn an_unusable_source_pins_the_control_peer() {
    for source in ["0.0.0.0", "239.1.1.1", "255.255.255.255", "::1"] {
        let (_client, session, rtp_port) =
            played_udp_session(SERVER, &format!(";source={source}"), None);
        let (markers, rejected) = deliver(session, rtp_port, OTHER_HOST, SERVER, 1);
        assert_eq!(markers, b"B", "source={source}");
        assert_eq!(rejected, 1, "source={source}");
    }
}

/// A host name is resolved at SETUP, and its first address in the control
/// connection's family is taken from, beside the server's. The control
/// connection is on the other host, so a name that went unresolved would
/// leave only that host.
#[cfg(target_os = "linux")]
#[test]
fn a_hostname_source_is_resolved_once() {
    let localhost: Vec<IpAddr> = match ("localhost", 0).to_socket_addrs() {
        Ok(addrs) => addrs.map(|a| a.ip()).collect(),
        Err(e) => {
            eprintln!("skipped: localhost does not resolve here ({e})");
            return;
        }
    };
    if !localhost.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)) {
        eprintln!("skipped: localhost resolves to {localhost:?}, not 127.0.0.1");
        return;
    }
    let (_client, session, rtp_port) = played_udp_session(OTHER_HOST, ";source=localhost", None);
    let (markers, rejected) = deliver(session, rtp_port, THIRD_HOST, SERVER, 1);
    assert_eq!(markers, b"B");
    assert_eq!(rejected, 1);
}

/// RFC 2606 reserves `.invalid`: the name never resolves, so the client
/// cannot know where the media comes from. The SETUP fails and the session
/// the reply made is torn down; no receiver is handed out.
#[cfg(target_os = "linux")]
#[test]
fn an_unresolvable_source_host_fails_the_setup_and_tears_the_session_down() {
    if let Ok(mut addrs) = ("media.invalid", 0).to_socket_addrs()
        && let Some(a) = addrs.next()
    {
        eprintln!("skipped: this host's resolver answers media.invalid with {a}");
        return;
    }
    let peer = udp_peer(SERVER, vec![";source=media.invalid".to_string()]);
    let mut client = client_of(SERVER, &peer, None);
    let r = client.setup_mp2t_auto(&Sdp::parse(MP2T_SDP).unwrap());
    match &r {
        // The text, which every binding passes on, names the way out.
        Err(RtspError::BadResponse { detail }) => {
            assert!(detail.contains("media source of any"), "{detail}");
        }
        other => panic!("{:?}", other.as_ref().err()),
    }
    let wait = scaled(Duration::from_secs(5));
    let setup = peer.requests.recv_timeout(wait).unwrap();
    assert_eq!(method_of(&setup), "SETUP", "{setup}");
    let teardown = peer
        .requests
        .recv_timeout(wait)
        .expect("the client tears down the session the reply made");
    assert_eq!(method_of(&teardown), "TEARDOWN", "{teardown}");
    assert_eq!(try_header(&teardown, "session"), Some("PIN1"));
    let setup_uri = setup.split_whitespace().nth(1).unwrap();
    assert_eq!(teardown.split_whitespace().nth(1), Some(setup_uri));
}

/// A further media's SETUP whose reply names the session the client holds
/// fails on its `source=` alone: the session is the first media's, so it is
/// not torn down, and the client goes on in it.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_source_for_a_held_session_keeps_the_session() {
    if let Ok(mut addrs) = ("media.invalid", 0).to_socket_addrs()
        && let Some(a) = addrs.next()
    {
        eprintln!("skipped: this host's resolver answers media.invalid with {a}");
        return;
    }
    let peer = udp_peer(
        SERVER,
        vec![String::new(), ";source=media.invalid".to_string()],
    );
    let mut client = client_of(SERVER, &peer, None);
    let sdp = Sdp::parse(MP2T_SDP).unwrap();
    let first = client.setup_mp2t_auto(&sdp);
    assert!(first.is_ok(), "{:?}", first.as_ref().err());
    let second = client.setup_mp2t_auto(&sdp);
    assert!(
        matches!(second, Err(RtspError::BadResponse { .. })),
        "{:?}",
        second.as_ref().err()
    );
    client.play().unwrap();
    let methods: Vec<String> = peer
        .requests
        .try_iter()
        .map(|r| method_of(&r).to_string())
        .collect();
    assert_eq!(methods, ["SETUP", "SETUP", "PLAY"]);
}

#[cfg(target_os = "linux")]
#[test]
fn media_source_ip_overrides_the_reply() {
    let pin = RtspMediaSource::Ip(OTHER_HOST.parse().unwrap());
    let (_client, session, rtp_port) =
        played_udp_session(SERVER, &format!(";source={SERVER}"), Some(pin));
    let (markers, rejected) = deliver(session, rtp_port, SERVER, OTHER_HOST, 1);
    assert_eq!(markers, b"B");
    assert_eq!(rejected, 1);
}

/// `Any` takes every sender's media.
#[cfg(target_os = "linux")]
#[test]
fn media_source_any_accepts_every_sender() {
    let (_client, session, rtp_port) = udp_session(SERVER, "", Some(RtspMediaSource::Any));
    let (markers, rejected) = deliver(session, rtp_port, OTHER_HOST, SERVER, 2);
    assert_eq!(markers, b"AB");
    assert_eq!(rejected, 0);
}

/// Each PLAY lets the next packet of a new SSRC take the session at once
/// (a server may start a new source at a PLAY). Over UDP the pin keeps
/// that for the server's address: another host's SSRC right after a PLAY
/// is dropped and counted, never handed out.
#[cfg(target_os = "linux")]
#[test]
fn a_second_host_cannot_take_the_session_across_a_play() {
    let (mut client, session, rtp_port) = udp_session(SERVER, "", None);
    let mut transport = session.into_recv_transport();
    client.play().unwrap();
    send_from(SERVER, rtp_port, &ts_packet(1, 0x5150, b'A'));
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    client.play().unwrap();
    send_from(OTHER_HOST, rtp_port, &ts_packet(900, 0x0BAD, b'X'));
    send_from(SERVER, rtp_port, &ts_packet(2, 0x5150, b'B'));
    assert_eq!(next_marker(&mut transport), Some(b'B'));
    assert_eq!(transport.rtp_stats().source_rejected, 1);
}

/// A PLAY the server refuses arms the same switch (the PLAY is counted
/// before it is sent): another host's SSRC after it is still dropped and
/// counted, and the server's own packets still come.
#[cfg(target_os = "linux")]
#[test]
fn a_second_host_cannot_take_the_session_after_a_refused_play() {
    let peer = udp_peer_with(
        SERVER,
        vec![String::new()],
        &["200 OK", "455 Method Not Valid in This State"],
    );
    let mut client = client_of(SERVER, &peer, None);
    let session = client
        .setup_mp2t_auto(&Sdp::parse(MP2T_SDP).unwrap())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    let rtp_port = peer
        .rtp_port
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    let mut transport = session.into_recv_transport();
    client.play().unwrap();
    send_from(SERVER, rtp_port, &ts_packet(1, 0x5150, b'A'));
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    let refused = client.play();
    assert!(
        matches!(refused, Err(RtspError::Protocol { code: 455, .. })),
        "{refused:?}"
    );
    send_from(OTHER_HOST, rtp_port, &ts_packet(900, 0x0BAD, b'X'));
    send_from(SERVER, rtp_port, &ts_packet(2, 0x5150, b'B'));
    assert_eq!(next_marker(&mut transport), Some(b'B'));
    assert_eq!(transport.rtp_stats().source_rejected, 1);
}

/// The H.264 receiver a UDP session becomes is pinned as the MPEG-TS
/// transport is.
#[cfg(target_os = "linux")]
#[test]
fn the_h264_receiver_of_a_udp_session_is_pinned_too() {
    let peer = udp_peer(SERVER, vec![String::new()]);
    let mut client = client_of(SERVER, &peer, None);
    let (session, config) = client
        .setup_h264_auto(&Sdp::parse(H264_SDP).unwrap())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    let rtp_port = peer
        .rtp_port
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    client.play().unwrap();
    let mut receiver = session.into_h264_receiver(config);
    // One IDR slice per access unit, marker set: the other host's first,
    // then the server's.
    let au = |seq: u16, ts: u32, tag: u8| {
        build_rtp_packet(seq, ts, 0x2640, 96, true, &[0x65, tag, 0xAA])
    };
    send_from(OTHER_HOST, rtp_port, &au(1, 3000, 0x02));
    send_from(SERVER, rtp_port, &au(2, 6000, 0x01));
    let got = receiver
        .recv_au_timeout(scaled(Duration::from_secs(5)))
        .unwrap()
        .expect("an access unit");
    assert!(
        got.annexb.ends_with(&[0x65, 0x01, 0xAA]),
        "{:?}",
        got.annexb
    );
    assert_eq!(receiver.rtp_stats().source_rejected, 1);
}

/// The H.264 receiver of a UDP session whose SETUP reply named `ssrc=`
/// takes that SSRC alone, as the MPEG-TS receiver does: another stream
/// from the server's address is dropped and counted in `ssrc_rejected`.
#[test]
fn the_h264_receiver_of_a_udp_session_takes_only_the_named_ssrc() {
    let peer = udp_peer(SERVER, vec![";ssrc=00002640".to_string()]);
    let mut client = client_of(SERVER, &peer, None);
    let (session, config) = client
        .setup_h264_auto(&Sdp::parse(H264_SDP).unwrap())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    let rtp_port = peer
        .rtp_port
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    client.play().unwrap();
    let mut receiver = session.into_h264_receiver(config);
    // One IDR slice per access unit, marker set: another SSRC's first,
    // then the named one's.
    let au = |seq: u16, ts: u32, ssrc: u32, tag: u8| {
        build_rtp_packet(seq, ts, ssrc, 96, true, &[0x65, tag, 0xAA])
    };
    send_from(SERVER, rtp_port, &au(900, 3000, 0x0BAD, 0x02));
    send_from(SERVER, rtp_port, &au(1, 6000, 0x2640, 0x01));
    let got = receiver
        .recv_au_timeout(scaled(Duration::from_secs(5)))
        .unwrap()
        .expect("an access unit");
    assert!(
        got.annexb.ends_with(&[0x65, 0x01, 0xAA]),
        "{:?}",
        got.annexb
    );
    let stats = receiver.rtp_stats();
    assert_eq!((stats.ssrc_rejected, stats.source_rejected), (1, 0));
}

/// The H.264 receiver of a UDP session takes nothing before the client's
/// first PLAY either: an access unit that comes then is dropped and
/// counted in `ssrc_rejected`.
#[test]
fn the_h264_receiver_of_a_udp_session_takes_nothing_before_the_first_play() {
    let peer = udp_peer(SERVER, vec![String::new()]);
    let mut client = client_of(SERVER, &peer, None);
    let (session, config) = client
        .setup_h264_auto(&Sdp::parse(H264_SDP).unwrap())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    let rtp_port = peer
        .rtp_port
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    let mut receiver = session.into_h264_receiver(config);
    let au = |seq: u16, ts: u32, tag: u8| {
        build_rtp_packet(seq, ts, 0x2640, 96, true, &[0x65, tag, 0xAA])
    };
    send_from(SERVER, rtp_port, &au(1, 3000, 0x02));
    let early = receiver.recv_au_timeout(Duration::from_millis(200));
    assert!(early.is_err(), "an access unit before PLAY: {early:?}");
    assert_eq!(receiver.rtp_stats().ssrc_rejected, 1);
    client.play().unwrap();
    send_from(SERVER, rtp_port, &au(2, 6000, 0x01));
    let got = receiver
        .recv_au_timeout(scaled(Duration::from_secs(5)))
        .unwrap()
        .expect("an access unit");
    assert!(
        got.annexb.ends_with(&[0x65, 0x01, 0xAA]),
        "{:?}",
        got.annexb
    );
    assert_eq!(receiver.rtp_stats().ssrc_rejected, 1);
}

// --- the session's media sockets ---

/// The server sends a session's media to the address the client connected
/// from: over an IPv6 control connection the media sockets are IPv6.
#[test]
fn udp_setup_over_ipv6_control_binds_ipv6_media_sockets() {
    let listener = match TcpListener::bind("[::1]:0") {
        Ok(l) => l,
        Err(e) => {
            eprintln!("skipped: no IPv6 loopback here ({e})");
            return;
        }
    };
    let peer = udp_peer_on(listener, vec![String::new()], &["200 OK"]);
    let mut client = client_of("[::1]", &peer, None);
    let session = client
        .setup_mp2t_auto(&Sdp::parse(MP2T_SDP).unwrap())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    let rtp_port = peer
        .rtp_port
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    client.play().unwrap();
    let mut transport = session.into_recv_transport();
    let local = transport.local_addr().unwrap();
    assert!(local.is_ipv6(), "{local}");
    send_between("::1", "::1", rtp_port, &ts_packet(1, 0x5150, b'A'));
    assert_eq!(next_marker(&mut transport), Some(b'A'));
}

#[test]
fn udp_setup_over_ipv4_control_binds_ipv4_media_sockets() {
    let (_client, session, rtp_port) = played_udp_session(SERVER, "", None);
    let mut transport = session.into_recv_transport();
    let local = transport.local_addr().unwrap();
    assert!(local.is_ipv4(), "{local}");
    assert_eq!(local.port(), rtp_port);
    send_from(SERVER, rtp_port, &ts_packet(1, 0x5150, b'A'));
    assert_eq!(next_marker(&mut transport), Some(b'A'));
}

/// RFC 3550 §11: "RTP SHOULD use an even destination port number". Sixteen
/// sessions held at once on one host all set up, each on an even RTP port
/// of its own with RTCP on the next.
#[test]
fn sixteen_concurrent_udp_setups_all_bind_even_pairs() {
    let sessions: Vec<_> = (0..16).map(|_| udp_session(SERVER, "", None)).collect();
    let ports: std::collections::BTreeSet<u16> = sessions.iter().map(|(_, _, p)| *p).collect();
    assert_eq!(ports.len(), 16, "{ports:?}");
    assert!(ports.iter().all(|p| p.is_multiple_of(2)), "{ports:?}");
}

/// Twelve sessions of one process set up at the same time, each on its own
/// thread; all of them are held until the last has set up.
#[test]
fn twelve_concurrent_udp_sessions_of_one_process_all_set_up() {
    let threads: Vec<_> = (0..12)
        .map(|_| std::thread::spawn(|| udp_session(SERVER, "", None)))
        .collect();
    let sessions: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    let ports: std::collections::BTreeSet<u16> = sessions.iter().map(|(_, _, p)| *p).collect();
    assert_eq!(ports.len(), 12, "{ports:?}");
}

/// An even port this test holds, so that a range of exactly its pair has
/// no free pair.
fn a_held_even_port() -> UdpSocket {
    for _ in 0..1000 {
        let sock = UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = sock.local_addr().unwrap().port();
        if port.is_multiple_of(2) && port < u16::MAX {
            return sock;
        }
    }
    panic!("no even ephemeral UDP port in 1000 binds");
}

/// When no local pair can be bound, the default preference sets up over
/// TCP-interleaved, and the session plays.
#[test]
fn a_failed_local_bind_under_prefer_udp_falls_back_to_tcp() {
    let held = a_held_even_port();
    let p = held.local_addr().unwrap().port();
    let peer = udp_peer(SERVER, vec![String::new()]);
    let mut client = RtspClientBuilder::new(&format!(
        "rtsp://{SERVER}:{}/live?recv_timeout=5000",
        peer.port
    ))
    .unwrap()
    .udp_port_range(p, p + 1)
    .connect()
    .unwrap();
    let session = client
        .setup_mp2t_auto(&Sdp::parse(MP2T_SDP).unwrap())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    assert_eq!(session.transport_kind(), RtspTransportKind::TcpInterleaved);
    let setup = peer
        .requests
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    let asked = try_header(&setup, "transport").unwrap_or_default();
    assert!(asked.starts_with("RTP/AVP/TCP"), "{setup}");
    let mut transport = session.into_recv_transport();
    assert_eq!(next_marker(&mut transport), Some(b'T'));
    drop(held);
}

/// `?transport=udp` takes no fall-back: the SETUP fails before a byte is
/// written.
#[test]
fn force_udp_reports_a_failed_local_bind() {
    let held = a_held_even_port();
    let p = held.local_addr().unwrap().port();
    let peer = udp_peer(SERVER, vec![String::new()]);
    let mut client =
        RtspClientBuilder::new(&format!("rtsp://{SERVER}:{}/live?transport=udp", peer.port))
            .unwrap()
            .udp_port_range(p, p + 1)
            .connect()
            .unwrap();
    let r = client.setup_mp2t_auto(&Sdp::parse(MP2T_SDP).unwrap());
    assert!(
        matches!(r, Err(RtspError::Io(std::io::ErrorKind::AddrInUse))),
        "{:?}",
        r.as_ref().err()
    );
    assert!(peer.requests.try_recv().is_err(), "no request was written");
    drop(held);
}

/// The pair the SETUP names lies inside the range, RTP on an even port.
/// The range is below the ephemeral ports a kernel picks.
#[test]
fn the_port_range_is_honoured() {
    let lo = 20_000 + 32 * (std::process::id() % 300) as u16;
    let hi = lo + 31;
    let peer = udp_peer(SERVER, vec![String::new()]);
    let mut client =
        RtspClientBuilder::new(&format!("rtsp://{SERVER}:{}/live?transport=udp", peer.port))
            .unwrap()
            .udp_port_range(lo, hi)
            .connect()
            .unwrap();
    let _session = client
        .setup_mp2t_auto(&Sdp::parse(MP2T_SDP).unwrap())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    let p = peer
        .rtp_port
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    assert!(
        lo <= p && p < hi && p.is_multiple_of(2),
        "{p} in {lo}..={hi}"
    );
}

// --- one SSRC at a time on a pinned session ---

/// A sender still aiming at the client's RTP port (a server's earlier
/// session to this port, or a hostile host), from another address, with
/// packets queued before the first PLAY: the pin drops each one, so the
/// one-SSRC latch chooses only among the server's packets and takes them.
#[cfg(target_os = "linux")]
#[test]
fn a_stale_sender_on_the_port_from_another_address_takes_nothing() {
    let (mut client, session, rtp_port) = udp_session(SERVER, "", None);
    let mut transport = session.into_recv_transport();
    for seq in 1..=3 {
        send_from(OTHER_HOST, rtp_port, &ts_packet(seq, 0x0BAD, b'X'));
    }
    client.play().unwrap();
    send_from(SERVER, rtp_port, &ts_packet(1, 0x5150, b'A'));
    send_from(OTHER_HOST, rtp_port, &ts_packet(4, 0x0BAD, b'X'));
    send_from(SERVER, rtp_port, &ts_packet(2, 0x5150, b'B'));
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    assert_eq!(next_marker(&mut transport), Some(b'B'));
    let stats = transport.rtp_stats();
    assert_eq!((stats.source_rejected, stats.ssrc_rejected), (4, 0));
}

/// A stale stream from the server's own address (an earlier session the
/// server has not timed out, aimed at this port pair), queued before the
/// first PLAY: the pin cannot tell it apart, but the SETUP reply named the
/// session's SSRC (RFC 2326 §12.39), so only that SSRC is taken and the
/// stale one is refused for the whole session.
#[test]
fn a_stale_stream_of_the_servers_address_is_refused_when_the_reply_named_its_ssrc() {
    let (mut client, session, rtp_port) = udp_session(SERVER, ";ssrc=00005150", None);
    let mut transport = session.into_recv_transport();
    for seq in 1..=3 {
        send_from(SERVER, rtp_port, &ts_packet(seq, 0x0BAD, b'X'));
    }
    client.play().unwrap();
    send_from(SERVER, rtp_port, &ts_packet(1, 0x5150, b'A'));
    send_from(SERVER, rtp_port, &ts_packet(4, 0x0BAD, b'X'));
    send_from(SERVER, rtp_port, &ts_packet(2, 0x5150, b'B'));
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    assert_eq!(next_marker(&mut transport), Some(b'B'));
    let stats = transport.rtp_stats();
    assert_eq!((stats.source_rejected, stats.ssrc_rejected), (0, 4));
}

/// A stream from the server's address (another SSRC) that reaches the
/// port from before the first PLAY on and keeps sending, from a server
/// that names no `ssrc=` and no `seq=`: every packet of the server's own
/// stream is handed out, none of the other's.
#[test]
fn a_stream_that_was_sending_before_the_first_play_takes_nothing() {
    let (mut client, session, rtp_port) = udp_session(SERVER, "", None);
    let mut transport = session.into_recv_transport();
    let stats = transport.stats_handle();
    let stop = Arc::new(AtomicBool::new(false));
    let other = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let sock = UdpSocket::bind((SERVER, 0)).unwrap();
            let mut seq = 1000u16;
            while !stop.load(Ordering::Relaxed) {
                let _ = sock.send_to(&ts_packet(seq, 0x0BAD, b'X'), (SERVER, rtp_port));
                seq = seq.wrapping_add(1);
                // A live sender's pace.
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    };
    // The other stream reaches the port before the first PLAY.
    let mut buf = vec![0u8; transport.max_payload()];
    let until = Instant::now() + scaled(Duration::from_secs(5));
    while stats.stats().ssrc_rejected == 0 {
        assert!(Instant::now() < until, "the other stream never arrived");
        assert!(
            matches!(
                transport.recv_timeout(&mut buf, Duration::from_millis(20)),
                Ok(None)
            ),
            "a packet handed out before PLAY"
        );
    }
    client.play().unwrap();
    // The server's stream starts after the other one has sent again.
    std::thread::sleep(Duration::from_millis(20));
    for seq in 1..=50 {
        send_from(SERVER, rtp_port, &ts_packet(seq, 0x5150, b'A'));
    }
    let markers: Vec<u8> = std::iter::from_fn(|| next_marker(&mut transport))
        .take(50)
        .collect();
    stop.store(true, Ordering::Relaxed);
    other.join().unwrap();
    assert_eq!(markers, vec![b'A'; 50]);
}

/// Without `ssrc=` in the reply, a pinned session takes the first valid
/// packet's SSRC from its server's address, one at a time (RFC 3550 §3).
#[test]
fn a_pinned_udp_session_takes_one_ssrc_of_its_servers_address() {
    let (_client, session, rtp_port) = played_udp_session(SERVER, "", None);
    let mut transport = session.into_recv_transport();
    send_from(SERVER, rtp_port, &ts_packet(1, 0x5150, b'A'));
    send_from(SERVER, rtp_port, &ts_packet(1, 0x0BAD, b'X'));
    send_from(SERVER, rtp_port, &ts_packet(2, 0x5150, b'B'));
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    assert_eq!(next_marker(&mut transport), Some(b'B'));
    assert_eq!(transport.rtp_stats().ssrc_rejected, 1);
}

/// `Ip` names the sender, so the reply's `ssrc=`, which describes the
/// server's own stream, does not narrow what is taken from it.
#[cfg(target_os = "linux")]
#[test]
fn media_source_ip_takes_its_senders_ssrc_whatever_the_reply_names() {
    let pin = RtspMediaSource::Ip(OTHER_HOST.parse().unwrap());
    let (_client, session, rtp_port) = played_udp_session(SERVER, ";ssrc=00005150", Some(pin));
    let mut transport = session.into_recv_transport();
    send_from(OTHER_HOST, rtp_port, &ts_packet(1, 0x7777, b'A'));
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    assert_eq!(transport.rtp_stats().ssrc_rejected, 0);
}

/// The same when the caller drops the client on the error (as `?` does,
/// and every binding's connect): the TEARDOWN is written before the
/// client's thread stops.
#[cfg(target_os = "linux")]
#[test]
fn a_client_dropped_on_an_unresolvable_source_host_still_tears_the_session_down() {
    if let Ok(mut addrs) = ("media.invalid", 0).to_socket_addrs()
        && let Some(a) = addrs.next()
    {
        eprintln!("skipped: this host's resolver answers media.invalid with {a}");
        return;
    }
    let peer = udp_peer(SERVER, vec![";source=media.invalid".to_string()]);
    let mut client = client_of(SERVER, &peer, None);
    let r = client.setup_mp2t_auto(&Sdp::parse(MP2T_SDP).unwrap());
    assert!(
        matches!(r, Err(RtspError::BadResponse { .. })),
        "{:?}",
        r.as_ref().err()
    );
    drop(r);
    drop(client);
    let wait = scaled(Duration::from_secs(5));
    let setup = peer.requests.recv_timeout(wait).unwrap();
    assert_eq!(method_of(&setup), "SETUP", "{setup}");
    let teardown = peer
        .requests
        .recv_timeout(wait)
        .expect("the TEARDOWN reaches the server although the client was dropped");
    assert_eq!(method_of(&teardown), "TEARDOWN", "{teardown}");
    assert_eq!(try_header(&teardown, "session"), Some("PIN1"));
}

// --- a PLAY's switch on a UDP session follows the reply's RTP-Info seq= ---

/// A session whose server names no `ssrc=`, played once and holding the
/// server's first SSRC; its PLAYs are answered `play_statuses` (as
/// [`udp_peer_with`] says).
fn played_twice(play_statuses: &'static [&'static str]) -> (RtspClient, RtpRecvTransport, u16) {
    let peer = udp_peer_with(SERVER, vec![String::new()], play_statuses);
    let mut client = client_of(SERVER, &peer, None);
    let session = client
        .setup_mp2t_auto(&Sdp::parse(MP2T_SDP).unwrap())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    let rtp_port = peer
        .rtp_port
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    let mut transport = session.into_recv_transport();
    client.play().unwrap();
    send_from(SERVER, rtp_port, &ts_packet(1, 0x5150, b'A'));
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    client.play().unwrap();
    (client, transport, rtp_port)
}

/// A server that starts a new SSRC at a PLAY and names that stream's first
/// sequence number in `RTP-Info` (RFC 2326 §12.33): the new stream is
/// taken at once.
#[test]
fn a_server_that_changes_ssrc_at_play_and_names_seq_is_taken_at_once() {
    let (_client, mut transport, rtp_port) = played_twice(SEQ_7000);
    let at = std::time::Instant::now();
    send_from(SERVER, rtp_port, &build_new_stream_packet(7000, b'B'));
    assert_eq!(next_marker(&mut transport), Some(b'B'));
    assert!(
        at.elapsed() < scaled(Duration::from_millis(500)),
        "{:?}",
        at.elapsed()
    );
    assert_eq!(transport.rtp_stats().ssrc_rejected, 0);
}

/// The same without `RTP-Info`: nothing tells the new stream from another
/// one, so it is taken only after the old one's quiet second.
#[test]
fn a_server_that_changes_ssrc_at_play_without_rtp_info_is_taken_after_the_quiet_second() {
    let (_client, mut transport, rtp_port) = played_twice(&["200 OK"]);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sender = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut seq = 7000u16;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                send_from(SERVER, rtp_port, &build_new_stream_packet(seq, b'B'));
                seq = seq.wrapping_add(1);
                // A live sender's pace.
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let at = std::time::Instant::now();
    let first = next_marker(&mut transport);
    let took = at.elapsed();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sender.join().unwrap();
    assert_eq!(first, Some(b'B'));
    assert!(took >= Duration::from_millis(900), "taken after {took:?}");
    assert!(transport.rtp_stats().ssrc_rejected > 0);
}

/// A packet of another SSRC whose sequence number is outside the PLAY's
/// window (`seq ..= seq + 255`) is refused; one inside takes the switch.
#[test]
fn a_packet_of_another_ssrc_outside_the_plays_window_is_refused() {
    let (_client, mut transport, rtp_port) = played_twice(SEQ_7000);
    send_from(SERVER, rtp_port, &build_new_stream_packet(9000, b'X'));
    send_from(SERVER, rtp_port, &build_new_stream_packet(7001, b'B'));
    assert_eq!(next_marker(&mut transport), Some(b'B'));
    assert_eq!(transport.rtp_stats().ssrc_rejected, 1);
}

/// After the first PLAY, a stream from the server's address that comes
/// first but outside the window of the reply's `seq=` takes nothing; the
/// stream the reply names is taken.
#[test]
fn a_stream_outside_the_first_plays_window_does_not_take_the_session() {
    let peer = udp_peer_with(
        SERVER,
        vec![String::new()],
        &["200 OK\r\nRTP-Info: url=trackID=0;seq=7000"],
    );
    let mut client = client_of(SERVER, &peer, None);
    let session = client
        .setup_mp2t_auto(&Sdp::parse(MP2T_SDP).unwrap())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    let rtp_port = peer
        .rtp_port
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    let mut transport = session.into_recv_transport();
    client.play().unwrap();
    send_from(SERVER, rtp_port, &ts_packet(9000, 0x0BAD, b'X'));
    send_from(SERVER, rtp_port, &build_new_stream_packet(7000, b'A'));
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    assert_eq!(transport.rtp_stats().ssrc_rejected, 1);
}

/// A refused PLAY names nothing, whatever its reply carries: an
/// `RTP-Info` on it arms no switch, so another stream from the server's
/// address in that header's window is refused and the held one goes on.
#[test]
fn a_refused_plays_rtp_info_arms_no_switch() {
    let peer = udp_peer_with(
        SERVER,
        vec![String::new()],
        &[
            "200 OK",
            "455 Method Not Valid in This State\r\nRTP-Info: url=trackID=0;seq=7000",
        ],
    );
    let mut client = client_of(SERVER, &peer, None);
    let session = client
        .setup_mp2t_auto(&Sdp::parse(MP2T_SDP).unwrap())
        .map_err(|e| format!("{e:?}"))
        .unwrap();
    let rtp_port = peer
        .rtp_port
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    let mut transport = session.into_recv_transport();
    client.play().unwrap();
    send_from(SERVER, rtp_port, &ts_packet(1, 0x5150, b'A'));
    assert_eq!(next_marker(&mut transport), Some(b'A'));
    let refused = client.play();
    assert!(
        matches!(refused, Err(RtspError::Protocol { code: 455, .. })),
        "{refused:?}"
    );
    send_from(SERVER, rtp_port, &build_new_stream_packet(7000, b'X'));
    send_from(SERVER, rtp_port, &ts_packet(2, 0x5150, b'B'));
    assert_eq!(next_marker(&mut transport), Some(b'B'));
    assert_eq!(transport.rtp_stats().ssrc_rejected, 1);
}

/// A first PLAY answered without `RTP-Info`, then one that names the new
/// stream's first sequence number, 7000.
const SEQ_7000: &[&str] = &["200 OK", "200 OK\r\nRTP-Info: url=trackID=0;seq=7000"];

/// A packet of the new stream (SSRC `0x6000`) with sequence number `seq`.
fn build_new_stream_packet(seq: u16, marker: u8) -> Vec<u8> {
    ts_packet(seq, 0x6000, marker)
}
