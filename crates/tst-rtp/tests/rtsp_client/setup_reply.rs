//! How the client reads a SETUP reply's `Transport`, against a scripted
//! peer that answers SETUP as told and reports every request it reads.

use std::io::Write;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::mpsc;
use std::time::Duration;

use tst_rtp::{RtspClient, RtspError, RtspTransportKind, Sdp};
use tst_test_helpers::timing::scaled;

use crate::fixtures::raw_rtsp_server::{cseq_of, method_of};

const SDP: &[u8] =
    b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n";

/// A peer on a fresh loopback port: it answers the first request (the
/// client's SETUP) with `200 OK`, `Session: <session>` and `headers`, then
/// answers every later request `200 OK`. Each request it reads is sent on
/// the returned channel; the connection is handed to `after_setup` once
/// the SETUP reply is written.
fn scripted_peer(
    session: &'static str,
    headers: String,
    after_setup: impl FnOnce(&mut TcpStream, &str) + Send + 'static,
) -> (u16, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(scaled(Duration::from_secs(10))))
            .ok();
        let mut leftover = Vec::new();
        let Some(setup) = next_request(&mut sock, &mut leftover) else {
            return;
        };
        let cseq = cseq_of(&setup);
        sock.write_all(
            format!(
                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: {session};timeout=60\r\n{headers}\r\n"
            )
            .as_bytes(),
        )
        .unwrap();
        after_setup(&mut sock, &setup);
        let _ = tx.send(setup);
        while let Some(req) = next_request(&mut sock, &mut leftover) {
            let cseq = cseq_of(&req);
            let _ = sock.write_all(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n").as_bytes());
            if tx.send(req).is_err() {
                return;
            }
        }
    });
    (port, rx)
}

/// The next request from `sock`, or `None` once the client has gone.
pub(crate) fn next_request(sock: &mut TcpStream, leftover: &mut Vec<u8>) -> Option<String> {
    use std::io::Read;
    loop {
        if let Some(at) = leftover.windows(4).position(|w| w == b"\r\n\r\n") {
            let req = String::from_utf8_lossy(&leftover[..at + 4]).into_owned();
            leftover.drain(..at + 4);
            return Some(req);
        }
        let mut buf = [0u8; 4096];
        match sock.read(&mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(n) => leftover.extend_from_slice(&buf[..n]),
        }
    }
}

/// Sets up the SDP's one media on a fresh client of `url`.
fn set_up(url: &str) -> (RtspClient, Result<tst_rtp::RtspSession, RtspError>) {
    let mut client = RtspClient::connect(url).unwrap();
    let sdp = Sdp::parse(SDP).unwrap();
    let r = client.setup_mp2t_auto(&sdp);
    (client, r)
}

/// The requests the peer reads after the SETUP, until one is a TEARDOWN.
fn teardown_after_setup(rx: &mpsc::Receiver<String>) -> String {
    let setup = rx.recv_timeout(scaled(Duration::from_secs(10))).unwrap();
    assert_eq!(method_of(&setup), "SETUP", "{setup}");
    loop {
        let req = rx
            .recv_timeout(scaled(Duration::from_secs(5)))
            .expect("the client tears down the session it refused");
        if method_of(&req) == "TEARDOWN" {
            return req;
        }
    }
}

/// The client asks for `RTP/AVP`: a server answering with the secure
/// profile `RTP/SAVP` made a session the client cannot play, so the SETUP
/// fails and that session is torn down (RFC 7826 §13.7).
#[test]
fn a_savp_reply_is_refused_and_its_session_torn_down() {
    let (port, rx) = scripted_peer(
        "SAVP1",
        "Transport: RTP/SAVP;unicast;client_port=5004-5005;server_port=6970-6971\r\n".into(),
        |_, _| {},
    );
    let (_client, r) = set_up(&format!("rtsp://127.0.0.1:{port}/live?transport=udp"));
    assert!(
        matches!(r, Err(RtspError::UnsupportedTransport)),
        "{:?}",
        r.as_ref().err()
    );
    let teardown = teardown_after_setup(&rx);
    assert!(
        teardown.starts_with(&format!(
            "TEARDOWN rtsp://127.0.0.1:{port}/live/trackID=0 RTSP/1.0\r\n"
        )),
        "{teardown}"
    );
    assert_eq!(header_of(&teardown, "session").as_deref(), Some("SAVP1"));
}

/// A multicast delivery is played from the group its reply names (RFC
/// 2326 §12.39): one that names no group the client can join (no
/// multicast `destination=` of the control connection's family, or no
/// `port=` that parses) is refused, and the session the reply made torn
/// down.
#[test]
fn a_multicast_reply_naming_no_usable_group_is_refused() {
    for transport in [
        "RTP/AVP;multicast;destination=10.0.0.5;port=5004-5005;ttl=4",
        "RTP/AVP;multicast;destination=ff15::9;port=5004-5005;ttl=4",
        "RTP/AVP;multicast;destination=group.example;port=5004-5005",
        "RTP/AVP;multicast;port=5004-5005;ttl=4",
        "RTP/AVP;multicast;destination=239.255.0.9;ttl=4",
        "RTP/AVP;multicast;destination=239.255.0.9;port=0-1",
        "RTP/AVP;multicast;destination=239.255.0.9;port=x",
    ] {
        let (port, rx) = scripted_peer("MC1", format!("Transport: {transport}\r\n"), |_, _| {});
        let (_client, r) = set_up(&format!("rtsp://127.0.0.1:{port}/live?transport=udp"));
        assert!(
            matches!(r, Err(RtspError::UnsupportedTransport)),
            "{transport}: {:?}",
            r.as_ref().err()
        );
        let teardown = teardown_after_setup(&rx);
        assert_eq!(
            header_of(&teardown, "session").as_deref(),
            Some("MC1"),
            "{transport}"
        );
    }
}

/// `port=` is a multicast delivery's (RFC 2326 §12.39): a unicast reply
/// with a stray one that does not parse is set up on its own ports, as
/// before the client read `port=` at all.
#[test]
fn a_unicast_reply_with_a_malformed_port_is_set_up() {
    let (port, _rx) = scripted_peer(
        "U2",
        "Transport: RTP/AVP;unicast;client_port=5004-5005;server_port=6970-6971;port=x\r\n".into(),
        |_, _| {},
    );
    let (_client, r) = set_up(&format!("rtsp://127.0.0.1:{port}/live?transport=udp"));
    let session = r.map_err(|e| format!("{e:?}")).unwrap();
    assert_eq!(session.transport_kind(), RtspTransportKind::Udp);
}

/// A multicast delivery answering a request for TCP-interleaved cannot
/// carry the stream the client asked for: refused, and its session torn
/// down.
#[test]
fn a_multicast_reply_to_a_tcp_request_is_refused() {
    let (port, rx) = scripted_peer(
        "MC2",
        "Transport: RTP/AVP;multicast;destination=239.255.0.9;port=5004-5005;ttl=4\r\n".into(),
        |_, _| {},
    );
    let (_client, r) = set_up(&format!("rtsp://127.0.0.1:{port}/live?transport=tcp"));
    assert!(
        matches!(r, Err(RtspError::UnsupportedTransport)),
        "{:?}",
        r.as_ref().err()
    );
    let teardown = teardown_after_setup(&rx);
    assert_eq!(header_of(&teardown, "session").as_deref(), Some("MC2"));
}

/// RFC 2326 §12.39 makes the reply's `Transport` optional: without one the
/// session is set up on the transport the client asked for, and plays.
#[test]
fn a_reply_without_transport_sets_up_the_requested_transport() {
    let payload = [0x47u8; 188];
    // Over TCP-interleaved: a packet on the requested channel 0.
    let (port, _rx) = scripted_peer("T1", String::new(), move |sock, _| {
        let packet = rtp_packet(&payload);
        let mut frame = vec![b'$', 0];
        frame.extend_from_slice(&(packet.len() as u16).to_be_bytes());
        frame.extend_from_slice(&packet);
        sock.write_all(&frame).unwrap();
    });
    let (_client, r) = set_up(&format!(
        "rtsp://127.0.0.1:{port}/live?transport=tcp&recv_timeout=10000"
    ));
    let session = r.unwrap();
    assert_eq!(session.transport_kind(), RtspTransportKind::TcpInterleaved);
    assert_eq!(receive_one(session), payload);
    // Over UDP: after the PLAY, a datagram to the RTP port the request
    // named.
    let (rtp_port_tx, rtp_port_rx) = mpsc::channel();
    let (port, _rx) = scripted_peer("U1", String::new(), move |_, setup| {
        let transport = header_of(setup, "transport").unwrap();
        let rtp_port: u16 = transport
            .split(';')
            .find_map(|p| p.trim().strip_prefix("client_port="))
            .and_then(|v| v.split('-').next())
            .and_then(|p| p.parse().ok())
            .expect("the request names its client_port");
        rtp_port_tx.send(rtp_port).unwrap();
    });
    let (mut client, r) = set_up(&format!(
        "rtsp://127.0.0.1:{port}/live?transport=udp&recv_timeout=10000"
    ));
    let session = r.unwrap();
    assert_eq!(session.transport_kind(), RtspTransportKind::Udp);
    client.play().unwrap();
    let rtp_port = rtp_port_rx
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    sender
        .send_to(&rtp_packet(&payload), ("127.0.0.1", rtp_port))
        .unwrap();
    assert_eq!(receive_one(session), payload);
}

fn rtp_packet(payload: &[u8]) -> Vec<u8> {
    crate::fixtures::rtp_packets::build_rtp_packet(1, 90_000, 0x1234_5678, 33, false, payload)
}

fn receive_one(session: tst_rtp::RtspSession) -> Vec<u8> {
    use tst_core::transport::RecvTransport;
    let mut transport = session.into_recv_transport();
    let mut buf = vec![0u8; transport.max_payload()];
    let n = transport.recv_bytes(&mut buf).unwrap();
    buf[..n].to_vec()
}

fn header_of(req: &str, name: &str) -> Option<String> {
    crate::fixtures::raw_rtsp::try_header(req, name).map(str::to_owned)
}

/// A caller that drops the client on the refused SETUP's error (as `?`
/// does, and every binding's connect) still has the session the reply made
/// torn down: the TEARDOWN is written before the client's thread stops.
#[test]
fn a_client_dropped_on_a_refused_setup_still_tears_the_session_down() {
    let (port, rx) = scripted_peer(
        "SAVP2",
        "Transport: RTP/SAVP;unicast;client_port=5004-5005;server_port=6970-6971\r\n".into(),
        |_, _| {},
    );
    let (client, r) = set_up(&format!("rtsp://127.0.0.1:{port}/live?transport=udp"));
    assert!(
        matches!(r, Err(RtspError::UnsupportedTransport)),
        "{:?}",
        r.as_ref().err()
    );
    drop(r);
    drop(client);
    let teardown = teardown_after_setup(&rx);
    assert_eq!(header_of(&teardown, "session").as_deref(), Some("SAVP2"));
}
