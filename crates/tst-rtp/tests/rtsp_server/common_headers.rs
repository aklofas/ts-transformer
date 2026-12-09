//! The request headers the server reads on every method: `Require` and
//! `Proxy-Require` (RFC 2326 §12.32 / §12.27), `Timestamp` (§12.38),
//! `Connection` (RFC 7826 §18.11) and `Session` (RFC 2326 §12.37), over
//! raw sockets.

use std::io::{ErrorKind, Read};
use std::net::TcpStream;
use std::time::Duration;

use secrecy::SecretString;
use tst_rtp::{AuthScheme, MountCredential, MountPolicy, MountRule, RtspServer};

use crate::fixtures::raw_rtsp::{
    header, in_session, make_muxer_cfg, request, scaled, session_id, try_header,
};
use crate::fixtures::raw_rtsp_publisher::{RawPublisher, SDP_MP2T};

/// A started server with one muxer-backed mount at `/live`.
fn live_server() -> (RtspServer, u16) {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    (server, port)
}

fn connect(port: u16) -> TcpStream {
    let t = TcpStream::connect(("127.0.0.1", port)).unwrap();
    t.set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    t
}

fn status(resp: &str) -> u16 {
    resp.split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// A reader's TCP-interleaved SETUP of `/live`; returns its session id.
fn setup_reader(tcp: &mut TcpStream, port: u16, cseq: u32, auth: &str) -> String {
    let r = request(
        tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live/trackID=0 RTSP/1.0\r\nCSeq: {cseq}\r\n{auth}\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert_eq!(status(&r), 200, "{r}");
    session_id(&r)
}

/// Whether the server closes `tcp` before its read timeout, discarding
/// whatever it sends meanwhile.
fn closed_by_server(tcp: &mut TcpStream) -> bool {
    let mut buf = [0u8; 256];
    loop {
        match tcp.read(&mut buf) {
            Ok(0) => return true,
            Ok(_) => {}
            // Windows reports the server's close as an abort.
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::BrokenPipe
                ) =>
            {
                return true;
            }
            Err(_) => return false,
        }
    }
}

/// Every option tag a `Require` header names is refused with `551` and
/// listed in `Unsupported`, on any method, OPTIONS included: the server
/// supports none (RFC 2326 §12.32, RFC 7826 §18.43). Repeated header lines
/// are one list.
#[test]
fn require_is_answered_551_listing_every_tag() {
    let (server, port) = live_server();
    let mut tcp = connect(port);
    let r = request(
        &mut tcp,
        &format!(
            "OPTIONS rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\nRequire: funky-feature\r\n\r\n"
        ),
    );
    assert!(
        r.starts_with("RTSP/1.0 551 Option not supported\r\n"),
        "{r}"
    );
    assert_eq!(header(&r, "CSeq"), "1");
    assert_eq!(header(&r, "Unsupported"), "funky-feature");

    let r = request(
        &mut tcp,
        &format!(
            "DESCRIBE rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 2\r\n\
             Require: play.basic ,  com.example.x\r\nRequire: setup.rtp.rtcp.mux\r\n\r\n"
        ),
    );
    assert_eq!(status(&r), 551, "{r}");
    assert_eq!(
        header(&r, "Unsupported"),
        "play.basic, com.example.x, setup.rtp.rtcp.mux"
    );
    assert!(try_header(&r, "Content-Base").is_none(), "{r}");

    // A refused SETUP set nothing up.
    let r = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live/trackID=0 RTSP/1.0\r\nCSeq: 3\r\nRequire: x\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert_eq!(status(&r), 551, "{r}");
    assert!(try_header(&r, "Session").is_none(), "{r}");
    assert_eq!(server.stats().active_sessions, 1);
    let r = in_session(&mut tcp, port, "PLAY", "/live", 4, "x");
    assert_eq!(status(&r), 454, "the refused SETUP made a session: {r}");
    server.stop().ok();
}

/// `Proxy-Require` is for proxies (RFC 7826 §18.38): an origin server
/// ignores it.
#[test]
fn proxy_require_is_ignored() {
    let (server, port) = live_server();
    let mut tcp = connect(port);
    let r = request(
        &mut tcp,
        &format!(
            "OPTIONS rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\nProxy-Require: funky-feature\r\n\r\n"
        ),
    );
    assert_eq!(status(&r), 200, "{r}");
    assert!(try_header(&r, "Unsupported").is_none(), "{r}");
    server.stop().ok();
}

/// `Timestamp` comes back byte for byte on every reply to a request the
/// server parsed, a success or a refusal (RFC 2326 §12.38: "MUST echo the
/// exact same value"); a request it could not parse is answered without
/// it.
#[test]
fn timestamp_is_echoed_on_every_reply() {
    let (server, port) = live_server();
    let mut tcp = connect(port);
    let ts = "3.25e2  0.5";
    let ask = |tcp: &mut TcpStream, line: &str, extra: &str| {
        request(
            tcp,
            &format!("{line} RTSP/1.0\r\nCSeq: 9\r\nTimestamp: {ts}\r\n{extra}\r\n"),
        )
    };
    let url = format!("rtsp://127.0.0.1:{port}");
    for (line, extra, want) in [
        (format!("OPTIONS {url}/live"), "", 200),
        (format!("DESCRIBE {url}/none"), "", 404),
        (format!("OPTIONS {url}/live"), "Require: x\r\n", 551),
        (format!("PLAY {url}/live"), "Session: nobody\r\n", 454),
        (format!("PAUSE {url}/live"), "", 454),
    ] {
        let r = ask(&mut tcp, &line, extra);
        assert_eq!(status(&r), want, "{line}: {r}");
        assert_eq!(try_header(&r, "Timestamp"), Some(ts), "{line}: {r}");
    }
    let sid = setup_reader(&mut tcp, port, 10, "");
    let r = ask(
        &mut tcp,
        &format!("PLAY {url}/live"),
        &format!("Session: {sid}\r\n"),
    );
    assert_eq!(status(&r), 200, "{r}");
    assert_eq!(try_header(&r, "Timestamp"), Some(ts), "{r}");

    // A method the server does not implement is no parsed request.
    let r = ask(&mut tcp, &format!("SET_PARAMETER {url}/live"), "");
    assert_eq!(status(&r), 501, "{r}");
    assert!(try_header(&r, "Timestamp").is_none(), "{r}");
    server.stop().ok();
}

/// `Connection: close` (the token in any case, anywhere in the list): the
/// reply is written, then the connection is closed. Without the token the
/// connection stays.
#[test]
fn connection_close_ends_the_connection_after_the_reply() {
    let (server, port) = live_server();
    let mut tcp = connect(port);
    let r = request(
        &mut tcp,
        &format!(
            "OPTIONS rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\nConnection: keep-alive\r\n\r\n"
        ),
    );
    assert_eq!(status(&r), 200, "{r}");
    let r = request(
        &mut tcp,
        &format!(
            "OPTIONS rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 2\r\nConnection: Keep-Alive , CLOSE\r\n\r\n"
        ),
    );
    assert_eq!(status(&r), 200, "the reply comes first: {r}");
    assert!(
        closed_by_server(&mut tcp),
        "the connection is still open after a reply to Connection: close"
    );

    // A reader's PLAY with the token: answered, then closed.
    let mut tcp = connect(port);
    let sid = setup_reader(&mut tcp, port, 1, "");
    let r = request(
        &mut tcp,
        &format!(
            "PLAY rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 2\r\nSession: {sid}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(status(&r), 200, "{r}");
    assert!(
        closed_by_server(&mut tcp),
        "still open after the PLAY reply"
    );
    server.stop().ok();
}

/// A `Session` header that names another session than the connection's is
/// `454 Session Not Found` on PLAY, PAUSE, GET_PARAMETER and TEARDOWN, and
/// the refused request leaves the real session as it was: a refused
/// TEARDOWN neither ends the session nor closes the connection.
#[test]
fn a_wrong_session_id_is_454_and_leaves_the_session() {
    let (server, port) = live_server();
    let mut tcp = connect(port);
    let sid = setup_reader(&mut tcp, port, 1, "");
    for (cseq, method) in [
        (2, "PLAY"),
        (3, "PAUSE"),
        (4, "GET_PARAMETER"),
        (5, "TEARDOWN"),
    ] {
        let r = in_session(&mut tcp, port, method, "/live", cseq, "wrongwrongwrong");
        assert!(
            r.starts_with("RTSP/1.0 454 Session Not Found\r\n"),
            "{method}: {r}"
        );
        assert!(try_header(&r, "Session").is_none(), "{method}: {r}");
    }
    // The id before `;`, trimmed, is what is compared.
    let r = in_session(
        &mut tcp,
        port,
        "PLAY",
        "/live",
        6,
        &format!("{sid}x;timeout=60"),
    );
    assert_eq!(status(&r), 454, "{r}");
    // The session is still there, and still this connection's.
    let r = in_session(
        &mut tcp,
        port,
        "PLAY",
        "/live",
        7,
        &format!("{sid} ;timeout=60"),
    );
    assert_eq!(status(&r), 200, "{r}");
    assert_eq!(session_id(&r), sid);
    let r = in_session(&mut tcp, port, "TEARDOWN", "/live", 8, &sid);
    assert_eq!(status(&r), 200, "{r}");
    assert!(closed_by_server(&mut tcp), "TEARDOWN still closes");
    server.stop().ok();
}

/// A request without a `Session` header still names the connection's
/// session (RFC 2326 leaves the header to the client): PLAY, PAUSE,
/// GET_PARAMETER and TEARDOWN are answered `200` without one.
#[test]
fn a_missing_session_header_stays_accepted() {
    let (server, port) = live_server();
    let mut tcp = connect(port);
    let sid = setup_reader(&mut tcp, port, 1, "");
    for (cseq, method) in [
        (2, "PLAY"),
        (3, "PAUSE"),
        (4, "GET_PARAMETER"),
        (5, "TEARDOWN"),
    ] {
        let r = request(
            &mut tcp,
            &format!("{method} rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n"),
        );
        assert_eq!(status(&r), 200, "{method}: {r}");
        if method == "GET_PARAMETER" {
            assert_eq!(session_id(&r), sid, "GET_PARAMETER names the session");
        }
    }
    // A TEARDOWN without a session on a connection that has none is a 200.
    let mut tcp = connect(port);
    let r = request(
        &mut tcp,
        &format!("TEARDOWN rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\n\r\n"),
    );
    assert_eq!(status(&r), 200, "{r}");
    server.stop().ok();
}

/// GET_PARAMETER names the connection's session, never the request's:
/// on a connection with no session a `Session` header is a `454`, and the
/// unknown id is not sent back.
#[test]
fn get_parameter_never_echoes_the_requests_session() {
    let (server, port) = live_server();
    let mut tcp = connect(port);
    let r = in_session(&mut tcp, port, "GET_PARAMETER", "/live", 1, "deadbeef");
    assert_eq!(status(&r), 454, "{r}");
    assert!(try_header(&r, "Session").is_none(), "{r}");
    let r = in_session(&mut tcp, port, "TEARDOWN", "/live", 2, "deadbeef");
    assert_eq!(status(&r), 454, "{r}");
    let r = request(
        &mut tcp,
        &format!("GET_PARAMETER rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 3\r\n\r\n"),
    );
    assert_eq!(status(&r), 200, "{r}");
    assert!(try_header(&r, "Session").is_none(), "{r}");
    server.stop().ok();
}

/// A publisher's RECORD that names another session is a `454`, before its
/// SETUP and after; the right id (with its `;timeout=`) records.
#[test]
fn a_record_with_a_wrong_session_id_is_454() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let _mount = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let mut p = RawPublisher::connect(port);
    assert_eq!(p.announce("/pub", SDP_MP2T), 200);
    // Before SETUP the connection has no session to name.
    p.write_raw(
        format!(
            "RECORD {} RTSP/1.0\r\nCSeq: 90\r\nSession: early\r\nRange: npt=0-\r\n\r\n",
            p.uri("/pub")
        )
        .as_bytes(),
    );
    assert_eq!(status(&p.read_responses(1)), 454);
    assert_eq!(p.setup_interleaved("/pub", "streamid=0").0, 200);
    p.write_raw(
        format!(
            "RECORD {} RTSP/1.0\r\nCSeq: 91\r\nSession: {}0\r\nRange: npt=0-\r\n\r\n",
            p.uri("/pub"),
            p.session_id()
        )
        .as_bytes(),
    );
    assert_eq!(status(&p.read_responses(1)), 454);
    p.write_raw(
        format!(
            "RECORD {} RTSP/1.0\r\nCSeq: 92\r\nSession: {};timeout=60\r\nRange: npt=0-\r\n\r\n",
            p.uri("/pub"),
            p.session_id()
        )
        .as_bytes(),
    );
    assert_eq!(status(&p.read_responses(1)), 200);
    server.stop().ok();
}

/// A server whose `/live` reads only with the Basic credential `viewer:pw`.
fn gated_server() -> (RtspServer, u16) {
    let (server, port) = live_server();
    let rules = server.mount_rules();
    rules
        .set(
            "/live",
            MountRule::both(MountPolicy::Require(vec![MountCredential::new(
                "viewer",
                SecretString::new("pw".into()),
            )])),
        )
        .unwrap();
    rules.set_challenge(AuthScheme::Basic, "lab").unwrap();
    (server, port)
}

/// "Authorization: Basic" for `viewer:pw`.
const VIEWER: &str = "Authorization: Basic dmlld2VyOnB3\r\n";

/// Admission comes first: on a gated mount a `Require` without a
/// credential is challenged (`401`), never `551`; with the credential it is
/// a `551`. OPTIONS is never gated, so its `Require` is a `551` either way.
#[test]
fn a_gated_request_is_admitted_before_its_require_is_refused() {
    let (server, port) = gated_server();
    let mut tcp = connect(port);
    let describe = |tcp: &mut TcpStream, cseq: u32, auth: &str| {
        request(
            tcp,
            &format!(
                "DESCRIBE rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: {cseq}\r\n{auth}Require: x\r\n\r\n"
            ),
        )
    };
    let r = describe(&mut tcp, 1, "");
    assert_eq!(status(&r), 401, "{r}");
    assert!(try_header(&r, "Unsupported").is_none(), "{r}");
    let r = describe(&mut tcp, 2, VIEWER);
    assert_eq!(status(&r), 551, "{r}");
    assert_eq!(header(&r, "Unsupported"), "x");
    let r = request(
        &mut tcp,
        &format!("OPTIONS rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 3\r\nRequire: x\r\n\r\n"),
    );
    assert_eq!(status(&r), 551, "{r}");
    // A wrong Session from a peer without a credential is challenged too.
    let sid = setup_reader(&mut tcp, port, 4, VIEWER);
    let r = in_session(&mut tcp, port, "PLAY", "/live", 5, "nobody");
    assert_eq!(status(&r), 401, "{r}");
    let r = request(
        &mut tcp,
        &format!(
            "PLAY rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 6\r\n{VIEWER}Session: {sid}\r\n\r\n"
        ),
    );
    assert_eq!(status(&r), 200, "{r}");
    server.stop().ok();
}

/// A `551` and a `454` refuse no credential: neither is counted on the
/// rule, and neither is a strike of the connection (three of each and the
/// connection still answers).
#[test]
fn a_551_and_a_454_count_no_refused_credential() {
    let (server, port) = gated_server();
    let rules = server.mount_rules();
    let mut tcp = connect(port);
    let sid = setup_reader(&mut tcp, port, 1, VIEWER);
    for cseq in 2..5 {
        let r = request(
            &mut tcp,
            &format!(
                "PLAY rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: {cseq}\r\n{VIEWER}Require: x\r\n\r\n"
            ),
        );
        assert_eq!(status(&r), 551, "{r}");
    }
    for cseq in 5..8 {
        let r = request(
            &mut tcp,
            &format!(
                "PAUSE rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: {cseq}\r\n{VIEWER}Session: {sid}0\r\n\r\n"
            ),
        );
        assert_eq!(status(&r), 454, "{r}");
    }
    let counts = rules.auth_failures("/live").unwrap();
    assert_eq!((counts.read, counts.publish), (0, 0));
    assert_eq!(rules.default_auth_failures().read, 0);
    let r = request(
        &mut tcp,
        &format!(
            "PLAY rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 8\r\n{VIEWER}Session: {sid}\r\n\r\n"
        ),
    );
    assert_eq!(status(&r), 200, "the connection was struck: {r}");
    server.stop().ok();
}
