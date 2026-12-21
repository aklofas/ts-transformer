//! The addresses a session takes datagrams from: the address that
//! carried the handshake is pinned, and before that at most 16
//! distinct sources are admitted. The extra sources send STUN binding
//! requests built with the session's own ICE credentials, so only the
//! source rules stop them: before the pin str0m takes them for the
//! session, and once it is set the session takes only its pinned address.

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use str0m::Candidate;
use str0m::Rtc;
use str0m::media::KeyframeRequestKind;
use tst_core::mpegts::common::Pts90khz;
use tst_webrtc::{MountConfig, WhepServer};

use crate::fixtures::{
    TestViewer, answered, binding_request, connect_all, eventually, h264_gop, whep_post,
};

const WAIT: Duration = Duration::from_secs(5);

/// A socket on loopback with a short read timeout.
fn extra_socket() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").expect("bind a socket");
    s.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
    s
}

/// Whether `s` has a datagram from `from` waiting.
fn got_datagram(s: &UdpSocket, from: SocketAddr) -> bool {
    let mut buf = [0u8; 1500];
    matches!(s.recv_from(&mut buf), Ok((_, src)) if src == from)
}

#[test]
fn a_connected_session_ignores_a_second_source() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    let offer = v.offer(false);
    let (status, _, answer) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 201, "{answer}");
    v.accept_answer(&answer);
    connect_all(&m, std::slice::from_mut(&mut v));
    let viewer_addr = v.sock.local_addr().unwrap();
    let session = m.sessions().pop().expect("one session");
    assert_eq!(session.remote_addr, Some(viewer_addr));

    let unrouted = srv.stats().datagrams_unrouted;
    let forged = extra_socket();
    forged
        .send_to(&binding_request(&offer, &answer), srv.media_addr())
        .unwrap();
    assert!(
        eventually(|| srv.stats().datagrams_unrouted == unrouted + 1, WAIT),
        "the second source's request was not counted unrouted"
    );

    // Media still reaches the viewer, so the send address did not move.
    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        m.push_video(au, Pts90khz::new(i as i64 * 3000), *key)
            .unwrap();
    }
    assert!(v.pump(|v| v.frames.len() >= 5, WAIT), "{}", v.trace());
    let session = m.sessions().pop().expect("one session");
    assert_eq!(session.remote_addr, Some(viewer_addr));
    assert!(!got_datagram(&forged, srv.media_addr()));
}

#[test]
fn a_seventeenth_source_before_the_handshake_is_dropped() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let _m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    let offer = v.offer(false);
    let (status, _, answer) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 201, "{answer}");
    let request = binding_request(&offer, &answer);
    let media = srv.media_addr();

    // Sixteen sources are admitted: each gets the server's binding response.
    let admitted: Vec<UdpSocket> = (0..16).map(|_| extra_socket()).collect();
    for s in &admitted {
        s.send_to(&request, media).unwrap();
        assert!(
            eventually(|| got_datagram(s, media), WAIT),
            "an admitted source got no response"
        );
    }
    assert_eq!(srv.stats().datagrams_unrouted, 0);

    let seventeenth = extra_socket();
    seventeenth.send_to(&request, media).unwrap();
    assert!(
        eventually(|| srv.stats().datagrams_unrouted == 1, WAIT),
        "the seventeenth source was not counted unrouted"
    );
    assert!(!got_datagram(&seventeenth, media));
    // An admitted source is still served.
    admitted[0].send_to(&request, media).unwrap();
    assert!(eventually(|| got_datagram(&admitted[0], media), WAIT));
    assert_eq!(srv.stats().datagrams_unrouted, 1);
}

#[test]
fn a_handshake_finished_from_a_second_address_pins_nothing_there() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    let offer = v.offer(false);
    let (status, _, answer) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 201, "{answer}");
    v.accept_answer(&answer);

    // The viewer's DTLS records after the first leave from a second address,
    // which the session has also seen a valid STUN check from. The test
    // relies on the viewer's own address winning nomination: the second
    // address's check has a lower priority than the viewer's host candidate.
    let second = extra_socket();
    v.alt_dtls_sock = Some(second.try_clone().unwrap());
    second
        .send_to(&binding_request(&offer, &answer), srv.media_addr())
        .unwrap();
    let _ = v.pump(|v| v.connected, Duration::from_secs(1));
    assert!(!v.connected, "the handshake finished from a second address");
    assert!(
        eventually(|| srv.stats().datagrams_unrouted >= 1, WAIT),
        "the later DTLS record was not counted unrouted"
    );

    let session = m.sessions().pop().expect("one session");
    assert_eq!(session.connected_for, None, "the session connected");
    assert_ne!(session.remote_addr, second.local_addr().ok());
}

#[test]
fn a_stun_check_from_a_second_source_does_not_block_the_handshake() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    let offer = v.offer(false);
    let (status, _, answer) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 201, "{answer}");
    v.accept_answer(&answer);

    let second = extra_socket();
    second
        .send_to(&binding_request(&offer, &answer), srv.media_addr())
        .unwrap();
    connect_all(&m, std::slice::from_mut(&mut v));
    let session = m.sessions().pop().expect("one session");
    assert_eq!(session.remote_addr, Some(v.sock.local_addr().unwrap()));
}

#[test]
fn handshake_flights_go_only_to_the_address_that_started_the_handshake() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    let offer = v.offer(false);
    let (status, _, answer) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 201, "{answer}");
    v.accept_answer(&answer);

    // Every DTLS record, the first included, leaves from a second address
    // while the viewer keeps reading at its own. The server has nominated the
    // viewer's address, but its flights must still go to the address that
    // sent the first record.
    let second = extra_socket();
    v.alt_dtls_sock = Some(second.try_clone().unwrap());
    v.alt_dtls_after = 0;
    second
        .send_to(&binding_request(&offer, &answer), srv.media_addr())
        .unwrap();
    let _ = v.pump(|v| v.connected, Duration::from_secs(1));
    assert!(!v.connected, "the viewer received a handshake flight");
    let session = m.sessions().pop().expect("one session");
    assert_eq!(session.connected_for, None, "the session connected");
    assert_ne!(session.remote_addr, second.local_addr().ok());
}

/// A viewer that has posted its offer and taken the answer: (viewer,
/// offer, answer).
fn posted(srv: &WhepServer, mut v: TestViewer) -> (TestViewer, String, String) {
    let offer = v.offer(false);
    let (status, _, answer) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 201, "{answer}");
    v.accept_answer(&answer);
    (v, offer, answer)
}

#[test]
fn a_connected_session_keeps_taking_checks_and_rtcp_from_its_address() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let (mut v, offer, answer) = posted(&srv, TestViewer::new());
    connect_all(&m, std::slice::from_mut(&mut v));
    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        m.push_video(au, Pts90khz::new(i as i64 * 3000), *key)
            .unwrap();
    }
    assert!(v.pump(|v| v.frames.len() >= 5, WAIT), "{}", v.trace());

    let check = binding_request(&offer, &answer);
    for _ in 0..3 {
        assert!(answered(srv.media_addr(), &v.sock, &check));
    }
    // A keyframe request is RTCP from the viewer's address.
    let mid = v.mid.expect("the video mid");
    v.rtc
        .direct_api()
        .stream_rx_by_mid(mid, None)
        .expect("the video stream")
        .request_keyframe(KeyframeRequestKind::Pli);
    let plis = || m.sessions().pop().map_or(0, |s| s.plis);
    assert!(
        v.pump(|_| plis() >= 1, WAIT),
        "the keyframe request did not reach the session: {:?}",
        m.sessions()
    );
    assert_eq!(srv.stats().datagrams_unrouted, 0);
}

#[test]
fn the_first_datagram_after_the_session_connects_reaches_it() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let (mut v, offer, answer) = posted(&srv, TestViewer::new());
    assert!(v.pump(|v| v.connected, WAIT), "{}", v.trace());
    // The viewer sends nothing more until the check.
    assert!(
        eventually(
            || m.sessions()
                .pop()
                .is_some_and(|s| s.connected_for.is_some()),
            WAIT
        ),
        "the server never reported the session connected"
    );
    assert!(answered(
        srv.media_addr(),
        &v.sock,
        &binding_request(&offer, &answer)
    ));
    assert_eq!(srv.stats().datagrams_unrouted, 0);
}

#[test]
fn a_second_session_from_an_address_a_connected_session_holds_gets_nothing_from_it() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let (mut first, first_offer, first_answer) = posted(&srv, TestViewer::new());
    connect_all(&m, std::slice::from_mut(&mut first));
    let held = first.sock.local_addr().unwrap();

    // A second viewer on the first one's socket, with that address as its
    // only candidate.
    let mut second = TestViewer::new();
    second.sock = first.sock.try_clone().unwrap();
    second.rtc = Rtc::builder().build(Instant::now());
    second
        .rtc
        .add_local_candidate(Candidate::host(held, "udp").unwrap());
    let (mut second, second_offer, second_answer) = posted(&srv, second);
    let unrouted = srv.stats().datagrams_unrouted;

    // Every datagram from the address goes to the connected session, which
    // drops the second viewer's checks.
    assert!(!answered(
        srv.media_addr(),
        &second.sock,
        &binding_request(&second_offer, &second_answer)
    ));
    assert!(!second.pump(|v| v.connected, Duration::from_secs(1)));
    assert_eq!(second.stun_responses, 0, "{}", second.trace());
    assert!(answered(
        srv.media_addr(),
        &first.sock,
        &binding_request(&first_offer, &first_answer)
    ));
    let sessions = m.sessions();
    assert_eq!(sessions.len(), 2);
    assert_eq!(
        sessions
            .iter()
            .filter(|s| s.connected_for.is_some())
            .count(),
        1,
        "{sessions:?}"
    );
    assert_eq!(srv.stats().datagrams_unrouted, unrouted);
}
