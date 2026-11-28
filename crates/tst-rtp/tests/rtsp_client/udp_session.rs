//! An RTSP session over UDP: which senders its media is taken from. The
//! scripted peer answers SETUP for the client's own UDP request; the test
//! sends the media itself, from the server's address and from a second
//! host, `127.0.0.2` (Linux only: there the whole `127.0.0.0/8` is local).

#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, TcpListener, ToSocketAddrs, UdpSocket};
use std::sync::mpsc;
use std::time::Duration;

use tst_core::transport::RecvTransport;
use tst_rtp::{
    RtpRecvTransport, RtspClient, RtspClientBuilder, RtspError, RtspMediaSource, RtspSession, Sdp,
};
use tst_test_helpers::timing::scaled;

use crate::fixtures::raw_rtsp::try_header;
use crate::fixtures::raw_rtsp_server::{cseq_of, method_of};
use crate::fixtures::rtp_packets::build_rtp_packet;
use crate::setup_reply::next_request;

const MP2T_SDP: &[u8] =
    b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n";

const SERVER: &str = "127.0.0.1";
const OTHER_HOST: &str = "127.0.0.2";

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
    let port = listener.local_addr().unwrap().port();
    let (port_tx, rtp_port) = mpsc::channel();
    let (req_tx, requests) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        let (mut setups, mut plays) = (0, 0);
        while let Some(req) = next_request(&mut sock, &mut leftover) {
            let cseq = cseq_of(&req);
            let reply = if method_of(&req) == "SETUP" {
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
    let sock = UdpSocket::bind((from, 0)).unwrap();
    sock.send_to(packet, (SERVER, rtp_port)).unwrap();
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

/// RFC 2326 §12.39: without `source=` the media comes from the RTSP
/// server's address; another host's datagrams are dropped and counted.
#[cfg(target_os = "linux")]
#[test]
fn a_udp_session_drops_rtp_from_another_ip() {
    let (_client, session, rtp_port) = udp_session(SERVER, "", None);
    let (markers, rejected) = deliver(session, rtp_port, OTHER_HOST, SERVER, 1);
    assert_eq!(markers, b"B");
    assert_eq!(rejected, 1);
}

#[cfg(target_os = "linux")]
#[test]
fn the_reply_source_is_pinned() {
    let (_client, session, rtp_port) = udp_session(SERVER, &format!(";source={OTHER_HOST}"), None);
    let (markers, rejected) = deliver(session, rtp_port, SERVER, OTHER_HOST, 1);
    assert_eq!(markers, b"B");
    assert_eq!(rejected, 1);
}

/// A `source=` that can name no sender of this session (unspecified,
/// multicast, broadcast, or of the other address family) is ignored: the
/// server's address is pinned.
#[cfg(target_os = "linux")]
#[test]
fn an_unusable_source_pins_the_control_peer() {
    for source in ["0.0.0.0", "239.1.1.1", "255.255.255.255", "::1"] {
        let (_client, session, rtp_port) = udp_session(SERVER, &format!(";source={source}"), None);
        let (markers, rejected) = deliver(session, rtp_port, OTHER_HOST, SERVER, 1);
        assert_eq!(markers, b"B", "source={source}");
        assert_eq!(rejected, 1, "source={source}");
    }
}

/// A host name is resolved at SETUP, and its first address in the control
/// connection's family is pinned. The control connection is on the other
/// host, so a name that went unresolved would pin that host instead.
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
    let (_client, session, rtp_port) = udp_session(OTHER_HOST, ";source=localhost", None);
    let (markers, rejected) = deliver(session, rtp_port, OTHER_HOST, SERVER, 1);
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
    assert!(
        matches!(r, Err(RtspError::BadResponse { .. })),
        "{:?}",
        r.as_ref().err()
    );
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
    let (_client, session, rtp_port) = udp_session(SERVER, &format!(";source={SERVER}"), Some(pin));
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
    const H264_SDP: &[u8] = b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\n\
        m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1\r\n\
        a=control:trackID=0\r\n";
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
