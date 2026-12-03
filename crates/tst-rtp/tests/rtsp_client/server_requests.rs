//! Requests the server sends on the control connection: the client answers
//! them without handing them to the caller, and two of them end the
//! session, a teardown notice and a `REDIRECT`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;
use std::time::Duration;

use tst_core::transport::{EndReason, RecvTransport, TransportError};
use tst_rtp::RtspClient;

use crate::fixtures::raw_rtsp::scaled;
use crate::fixtures::raw_rtsp_server::{
    SDP_BODY, answer_describe_and_setup, cseq_of, method_of, read_request,
};

/// A peer for one client, run by `script`; the client's URL and the
/// script's result.
fn scripted<T: Send + 'static>(
    script: impl FnOnce(&mut TcpStream) -> T + Send + 'static,
) -> (String, JoinHandle<T>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(scaled(Duration::from_secs(5))))
            .unwrap();
        script(&mut sock)
    });
    (format!("rtsp://127.0.0.1:{port}/test?transport=tcp"), peer)
}

/// Exactly `len` bytes from the client, or what came before its silence.
fn read_reply(sock: &mut TcpStream, len: usize) -> String {
    let mut got = vec![0u8; len];
    let mut at = 0;
    while at < len {
        match sock.read(&mut got[at..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => at += n,
        }
    }
    String::from_utf8_lossy(&got[..at]).into_owned()
}

fn answer_ok(sock: &mut TcpStream, request: &str) {
    sock.write_all(format!("RTSP/1.0 200 OK\r\nCSeq: {}\r\n\r\n", cseq_of(request)).as_bytes())
        .unwrap();
}

/// A server may ask whether the client is there at any time, also ahead of
/// its answer to the client's own request. The client answers it, and its
/// DESCRIBE is answered by the reply that carries its CSeq.
#[test]
fn a_request_before_the_describe_answer_is_answered_inline() {
    const ANSWER: &str = "RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n";
    let (url, peer) = scripted(|sock| {
        let describe = read_request(sock, &mut Vec::new());
        assert_eq!(method_of(&describe), "DESCRIBE");
        sock.write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .unwrap();
        sock.write_all(
            format!(
                "RTSP/1.0 200 OK\r\nCSeq: {}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n",
                cseq_of(&describe),
                SDP_BODY.len()
            )
            .as_bytes(),
        )
        .unwrap();
        sock.write_all(SDP_BODY).unwrap();
        read_reply(sock, ANSWER.len())
    });
    let mut client = RtspClient::connect(&url).unwrap();
    let sdp = client.describe().expect("the DESCRIBE's own reply");
    assert_eq!(sdp.media.len(), 1);
    assert_eq!(peer.join().unwrap(), ANSWER);
}

/// Two hundred requests, each sent when the reply to the one before was
/// read: every one is answered (`501` for a method the client does not
/// implement), none reaches the caller, and the session goes on.
#[test]
fn a_flood_of_server_requests_is_answered_through_the_bounded_writer() {
    let (answered_tx, answered) = std::sync::mpsc::channel();
    let (url, peer) = scripted(move |sock| {
        let mut leftover = Vec::new();
        answer_describe_and_setup(sock, &mut leftover, "RTP/AVP/TCP;unicast;interleaved=0-1");
        let play = read_request(sock, &mut leftover);
        assert_eq!(method_of(&play), "PLAY");
        answer_ok(sock, &play);
        for i in 0..200 {
            sock.write_all(
                format!(
                    "SET_PARAMETER rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: {i}\r\nContent-Length: 6\r\n\r\nx: y\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
            let want = format!("RTSP/1.0 501 Not Implemented\r\nCSeq: {i}\r\n\r\n");
            assert_eq!(read_reply(sock, want.len()), want, "request {i}");
        }
        answered_tx.send(()).unwrap();
        let pause = read_request(sock, &mut leftover);
        assert_eq!(method_of(&pause), "PAUSE");
        answer_ok(sock, &pause);
        // Held open until the client hangs up.
        let _ = sock.read_to_end(&mut Vec::new());
    });
    let mut client = RtspClient::connect(&url).unwrap();
    let sdp = client.describe().unwrap();
    let _session = client.setup_mp2t_auto(&sdp).unwrap();
    client.play().unwrap();
    // The client writes nothing of its own meanwhile: what the peer reads
    // is the replies.
    answered
        .recv_timeout(scaled(Duration::from_secs(10)))
        .expect("two hundred replies");
    client.pause().expect("the session goes on");
    assert!(client.is_session_alive());
    drop(client);
    peer.join().unwrap();
}

/// This library's server announces a session's end at `stop()` and closes
/// the connection without waiting for an answer. Whichever way the notice,
/// the close and the client's reply cross, the client's session ends as a
/// clean teardown and its receiver ends.
#[cfg(feature = "rtsp-server")]
#[test]
fn our_servers_stop_ends_a_clients_session_as_a_clean_teardown() {
    use crate::fixtures::raw_rtsp::make_muxer_cfg;
    use crate::fixtures::wait_for;

    for round in 0..20 {
        let server = tst_rtp::RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let _mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
        server.start().unwrap();
        let port = server.local_addr().unwrap().port();
        let mut client =
            RtspClient::connect(&format!("rtsp://127.0.0.1:{port}/live?transport=tcp")).unwrap();
        let sdp = client.describe().unwrap();
        let mut media = client.setup_mp2t_auto(&sdp).unwrap().into_recv_transport();
        media.set_recv_timeout(Some(scaled(Duration::from_secs(5))));
        client.play().unwrap();

        server.stop().unwrap();
        let reason = wait_for(scaled(Duration::from_secs(5)), || media.end_reason());
        assert_eq!(reason, EndReason::CleanTeardown, "round {round}");
        assert!(!client.is_session_alive(), "round {round}");
        let mut buf = [0u8; 2048];
        let end = media.recv_bytes(&mut buf);
        assert!(
            matches!(end, Ok(0) | Err(TransportError::Closed)),
            "round {round}: {end:?}"
        );
    }
}

/// A `REDIRECT` ends the session at once, though the server keeps the
/// connection: the receiver's stream ends (as a failure once, like every
/// end that is neither a teardown nor a cancel), and the end reason carries
/// the location for the caller to connect to, without the user name and
/// password the server put in it. The client dials nothing.
#[test]
fn a_redirect_ends_the_receiver_while_the_peer_keeps_the_connection() {
    const ANSWER: &str = "RTSP/1.0 200 OK\r\nCSeq: 3\r\n\r\n";
    let (url, peer) = scripted(|sock| {
        let mut leftover = Vec::new();
        answer_describe_and_setup(sock, &mut leftover, "RTP/AVP/TCP;unicast;interleaved=0-1");
        let play = read_request(sock, &mut leftover);
        answer_ok(sock, &play);
        sock.write_all(
            b"REDIRECT rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 3\r\n\
              Location: rtsp://user:pw@other.invalid:8554/test?token=t\r\n\r\n",
        )
        .unwrap();
        let answer = read_reply(sock, ANSWER.len());
        // Held open until the client hangs up.
        let _ = sock.set_read_timeout(None);
        let _ = sock.read_to_end(&mut Vec::new());
        answer
    });
    let mut client = RtspClient::connect(&url).unwrap();
    let sdp = client.describe().unwrap();
    let mut media = client.setup_mp2t_auto(&sdp).unwrap().into_recv_transport();
    media.set_recv_timeout(Some(scaled(Duration::from_secs(5))));
    client.play().unwrap();

    let mut buf = [0u8; 2048];
    let end = media.recv_bytes(&mut buf);
    assert!(matches!(end, Err(TransportError::Broken { .. })), "{end:?}");
    assert_eq!(
        media.end_reason(),
        Some(EndReason::Redirected {
            location: Some("rtsp://other.invalid:8554/test?token=t".to_string())
        })
    );
    assert!(!client.is_session_alive());
    drop(client);
    assert_eq!(peer.join().unwrap(), ANSWER);
}
