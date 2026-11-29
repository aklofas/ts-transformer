//! Which URI each request of a session goes to: SETUP to the media's
//! control under the DESCRIBE answer's base, PLAY, PAUSE and TEARDOWN to
//! the session's aggregate URI, against a scripted peer that records every
//! request; and what a DESCRIBE answer must be to be read as a description.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;

use tst_rtp::{RtspClient, RtspClientBuilder, RtspError};

use crate::fixtures::raw_rtsp_server::{cseq_of, digest_param, method_of};

/// How a scripted peer answers DESCRIBE.
struct Described {
    /// Header lines for the answer, each ending in CR LF (`{port}` is
    /// replaced by the peer's port).
    headers: &'static str,
    /// The description's session-level control, if it has one.
    session_control: Option<&'static str>,
    /// The one media's control, if it has one.
    media_control: Option<&'static str>,
}

/// The common camera: no `Content-Base`, a session control `*`, a
/// relative media control.
const PLAIN: Described = Described {
    headers: "Content-Type: application/sdp\r\n",
    session_control: Some("*"),
    media_control: Some("trackID=0"),
};

/// The next request head on `sock`, or `None` once the client hung up.
fn next_request(sock: &mut TcpStream, leftover: &mut Vec<u8>) -> Option<String> {
    loop {
        if let Some(pos) = leftover.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&leftover[..pos + 4]).into_owned();
            leftover.drain(..pos + 4);
            return Some(head);
        }
        let mut buf = [0u8; 4096];
        match sock.read(&mut buf) {
            Ok(n) if n > 0 => leftover.extend_from_slice(&buf[..n]),
            _ => return None,
        }
    }
}

/// A peer that challenges the first DESCRIBE (Digest), then answers
/// DESCRIBE as `described` says, SETUP over TCP-interleaved, PLAY with an
/// `RTP-Info` that lists a stream nobody set up and then each stream that
/// was, in SETUP order (`seq` 3, 13, 23, ...), and every other request
/// with `200`. It returns the request heads once it answered `teardowns`
/// TEARDOWNs or the client hung up.
fn peer(described: Described, teardowns: usize) -> (u16, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let thread = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let fill = |text: &str| text.replace("{port}", &port.to_string());
        let mut sdp = String::from("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\n");
        if let Some(control) = described.session_control {
            sdp += &fill(&format!("a=control:{control}\r\n"));
        }
        sdp += "m=video 0 RTP/AVP 33\r\n";
        if let Some(control) = described.media_control {
            sdp += &fill(&format!("a=control:{control}\r\n"));
        }
        let (mut leftover, mut heads) = (Vec::new(), Vec::new());
        let mut rtp_info = String::from("url=rtsp://192.0.2.9/another;seq=1;rtptime=2");
        let (mut set_up, mut torn_down) = (0, 0);
        while let Some(req) = next_request(&mut sock, &mut leftover) {
            let cseq = cseq_of(&req);
            let method = method_of(&req).to_string();
            let authorized = req.to_ascii_lowercase().contains("\r\nauthorization:");
            if method == "SETUP" {
                let uri = req.split(' ').nth(1).unwrap_or_default();
                rtp_info += &format!(",url={uri};seq={};rtptime=4", 3 + 10 * set_up);
                set_up += 1;
            }
            heads.push(req);
            let reply = match method.as_str() {
                "DESCRIBE" if !authorized => format!(
                    "RTSP/1.0 401 Unauthorized\r\nCSeq: {cseq}\r\n\
                     WWW-Authenticate: Digest realm=\"R\", nonce=\"n1\"\r\n\r\n"
                ),
                "DESCRIBE" => format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{}Content-Length: {}\r\n\r\n{sdp}",
                    fill(described.headers),
                    sdp.len()
                ),
                "SETUP" => format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: DEADBEEF;timeout=60\r\n\
                     Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
                ),
                "PLAY" => format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: DEADBEEF\r\n\
                     RTP-Info: {rtp_info}\r\n\r\n"
                ),
                _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: DEADBEEF\r\n\r\n"),
            };
            // A dropped client does not wait for the TEARDOWN's answer.
            let _ = sock.write_all(reply.as_bytes());
            torn_down += usize::from(method == "TEARDOWN");
            if torn_down == teardowns {
                break;
            }
        }
        heads
    });
    (port, thread)
}

/// How a session is ended: each way writes the one TEARDOWN.
#[derive(Clone, Copy, Debug)]
enum End {
    Teardown,
    Close,
    Drop,
}

/// DESCRIBE, SETUP, PLAY, PAUSE and the end of a session at `path` against
/// a peer that answers DESCRIBE as `described` says: each request as
/// `METHOD URI`, the first (challenged) DESCRIBE left out. Every request's
/// Digest `uri=` is checked to be its request URI: a server compares them.
/// PLAY must return the `RTP-Info` entry of the stream that was set up.
fn session(path: &str, described: Described, end: End) -> Vec<String> {
    let (port, thread) = peer(described, 1);
    let url = format!("rtsp://admin:pw@127.0.0.1:{port}{path}?transport=tcp");
    let mut client = RtspClientBuilder::new(&url)
        .unwrap()
        .no_auto_keepalive(true)
        .connect()
        .unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup(&sdp.media[0]).unwrap();
    let info = client.play().unwrap();
    assert_eq!((info.seq, info.rtptime), (Some(3), Some(4)), "{info:?}");
    client.pause().unwrap();
    match end {
        End::Teardown => client.teardown().unwrap(),
        End::Close => client.close().unwrap(),
        End::Drop => drop(client),
    }
    drop(session);
    let heads = thread.join().unwrap();
    heads[1..]
        .iter()
        .map(|head| {
            let mut words = head.lines().next().unwrap_or_default().split(' ');
            let (method, uri) = (words.next().unwrap(), words.next().unwrap());
            let authorization = head
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                .unwrap_or_else(|| panic!("no Authorization in {head}"));
            assert_eq!(digest_param(authorization, "uri"), uri, "{head}");
            format!("{method} {uri}").replace(&format!("127.0.0.1:{port}"), "peer")
        })
        .collect()
}

/// RFC 2326 C.1.1: the base is the `Content-Base`, and a session-level
/// control "indicates the URL for aggregate control": SETUP goes to the
/// media's control under the base, PLAY, PAUSE and TEARDOWN to the
/// aggregate, whichever way the session ends.
#[test]
fn content_base_and_session_control_drive_every_request_uri() {
    for end in [End::Teardown, End::Close, End::Drop] {
        let described = Described {
            headers: "Content-Type: application/sdp\r\n\
                      Content-Base: rtsp://127.0.0.1:{port}/other/\r\n",
            session_control: Some("rtsp://127.0.0.1:{port}/agg"),
            media_control: Some("trackID=0"),
        };
        assert_eq!(
            session("/alias", described, end),
            [
                "DESCRIBE rtsp://peer/alias",
                "SETUP rtsp://peer/other/trackID=0",
                "PLAY rtsp://peer/agg",
                "PAUSE rtsp://peer/agg",
                "TEARDOWN rtsp://peer/agg",
            ],
            "{end:?}"
        );
    }
}

/// What FFmpeg and GStreamer send to a server that names a `Content-Base`
/// and a session control `*` (measured against both): the aggregate
/// requests go to the `Content-Base`, with its trailing `/`.
#[test]
fn a_content_base_with_session_star_receives_play_and_teardown() {
    for end in [End::Teardown, End::Close, End::Drop] {
        let described = Described {
            headers: "Content-Base: rtsp://127.0.0.1:{port}/other/\r\n",
            ..PLAIN
        };
        assert_eq!(
            session("/alias", described, end),
            [
                "DESCRIBE rtsp://peer/alias",
                "SETUP rtsp://peer/other/trackID=0",
                "PLAY rtsp://peer/other/",
                "PAUSE rtsp://peer/other/",
                "TEARDOWN rtsp://peer/other/",
            ],
            "{end:?}"
        );
    }
}

/// Without a `Content-Base` the request URL is the base and the aggregate.
#[test]
fn no_content_base_concatenates_onto_the_request_url() {
    assert_eq!(
        session("/live", PLAIN, End::Teardown),
        [
            "DESCRIBE rtsp://peer/live",
            "SETUP rtsp://peer/live/trackID=0",
            "PLAY rtsp://peer/live",
            "PAUSE rtsp://peer/live",
            "TEARDOWN rtsp://peer/live",
        ]
    );
}

/// RFC 2326 C.1.1's second base: a `Content-Location` is the base of the
/// controls when no `Content-Base` is sent; it is no aggregate URI.
#[test]
fn a_content_location_is_the_base_of_the_controls() {
    let described = Described {
        headers: "Content-Location: rtsp://127.0.0.1:{port}/located\r\n",
        ..PLAIN
    };
    assert_eq!(
        session("/alias", described, End::Teardown),
        [
            "DESCRIBE rtsp://peer/alias",
            "SETUP rtsp://peer/located/trackID=0",
            "PLAY rtsp://peer/alias",
            "PAUSE rtsp://peer/alias",
            "TEARDOWN rtsp://peer/alias",
        ]
    );
}

/// A media control `*` is the base itself, and an absolute one is used as
/// it is, whatever the case of its scheme.
#[test]
fn a_star_control_is_the_base_and_an_absolute_control_is_used_as_it_is() {
    let star = Described {
        media_control: Some("*"),
        ..PLAIN
    };
    assert_eq!(
        session("/live", star, End::Teardown)[1],
        "SETUP rtsp://peer/live"
    );
    let absolute = Described {
        media_control: Some("RTSP://127.0.0.1:{port}/elsewhere/t0"),
        ..PLAIN
    };
    assert_eq!(
        session("/live", absolute, End::Teardown)[1],
        "SETUP RTSP://peer/elsewhere/t0"
    );
}

/// A base that names another host is used as the server wrote it, in
/// requests on the connection the client already has: every request of the
/// session reaches this peer, so none went anywhere else.
#[test]
fn a_content_base_on_another_host_is_used_on_this_connection_only() {
    let described = Described {
        headers: "Content-Base: rtsp://192.0.2.5/x/\r\n",
        ..PLAIN
    };
    assert_eq!(
        session("/alias", described, End::Teardown),
        [
            "DESCRIBE rtsp://peer/alias",
            "SETUP rtsp://192.0.2.5/x/trackID=0",
            "PLAY rtsp://192.0.2.5/x/",
            "PAUSE rtsp://192.0.2.5/x/",
            "TEARDOWN rtsp://192.0.2.5/x/",
        ]
    );
}

/// A TEARDOWN ends the session and what belonged to it: the PLAY of a
/// second session on the same client is answered for ITS first stream,
/// not for the first session's.
#[test]
fn a_second_session_reads_its_own_rtp_info_entry() {
    let (port, thread) = peer(PLAIN, 2);
    let url = format!("rtsp://admin:pw@127.0.0.1:{port}/live?transport=tcp");
    let mut client = RtspClientBuilder::new(&url)
        .unwrap()
        .no_auto_keepalive(true)
        .connect()
        .unwrap();
    let sdp = client.describe().unwrap();
    let first = client.setup(&sdp.media[0]).unwrap();
    assert_eq!(client.play().unwrap().seq, Some(3));
    client.teardown().unwrap();
    drop(first);

    let mut other = sdp.media[0].clone();
    other.control = Some("trackID=1".into());
    let second = client.setup(&other).unwrap();
    assert_eq!(client.play().unwrap().seq, Some(13));
    client.teardown().unwrap();
    drop(second);
    drop(client);

    let heads = thread.join().unwrap();
    let setups: Vec<&str> = heads
        .iter()
        .filter(|h| h.starts_with("SETUP "))
        .map(|h| h.split(' ').nth(1).unwrap())
        .collect();
    assert_eq!(
        setups,
        [
            format!("rtsp://127.0.0.1:{port}/live/trackID=0"),
            format!("rtsp://127.0.0.1:{port}/live/trackID=1"),
        ]
    );
}

/// One DESCRIBE against a peer that answers with `head` (`{cseq}` filled
/// in) and then holds the connection.
fn describe_answered(head: &'static str, body: &'static str) -> Result<tst_rtp::Sdp, RtspError> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let thread = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let req = next_request(&mut sock, &mut Vec::new()).expect("a DESCRIBE");
        let reply = format!(
            "{}Content-Length: {}\r\n\r\n{body}",
            head.replace("{cseq}", &cseq_of(&req)),
            body.len()
        );
        sock.write_all(reply.as_bytes()).unwrap();
        // Hold the connection until the client hangs up.
        let _ = sock.read_to_end(&mut Vec::new());
    });
    let mut client = RtspClient::connect(&format!("rtsp://127.0.0.1:{port}/live")).unwrap();
    let described = client.describe();
    drop(client);
    thread.join().unwrap();
    described
}

const SDP: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\n";

/// A DESCRIBE answer whose body is labelled as something other than an SDP,
/// or as encoded, is not read as one (the client asked for
/// `application/sdp` and sent no `Accept-Encoding`).
#[test]
fn a_non_sdp_describe_body_is_bad_sdp() {
    for (head, sdp) in [
        (
            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: text/html\r\n",
            false,
        ),
        (
            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: application/sdp\r\nContent-Encoding: gzip\r\n",
            false,
        ),
        (
            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Encoding: deflate\r\n",
            false,
        ),
        (
            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: application/sdp; charset=utf-8\r\n",
            true,
        ),
        (
            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: Application/SDP\r\nContent-Encoding: identity\r\n",
            true,
        ),
        ("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n", true),
    ] {
        match describe_answered(head, SDP) {
            Ok(described) if sdp => assert_eq!(described.media.len(), 1, "{head}"),
            Err(RtspError::BadSdp { .. }) if !sdp => {}
            other => panic!("{head}: {other:?}"),
        }
    }
}

/// A `3xx` answer to DESCRIBE is reported with its status; the client
/// opens no connection to the `Location` it names.
#[test]
fn a_redirect_answer_to_describe_is_protocol_and_not_followed() {
    let elsewhere = TcpListener::bind("127.0.0.1:0").unwrap();
    elsewhere.set_nonblocking(true).unwrap();
    let location = format!(
        "RTSP/1.0 302 Found\r\nCSeq: {{cseq}}\r\nLocation: rtsp://127.0.0.1:{}/moved\r\n",
        elsewhere.local_addr().unwrap().port()
    );
    let e = describe_answered(Box::leak(location.into_boxed_str()), "").unwrap_err();
    assert!(matches!(e, RtspError::Protocol { code: 302, .. }), "{e:?}");
    let dialled = elsewhere.accept();
    assert!(
        matches!(&dialled, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "{dialled:?}"
    );
}
