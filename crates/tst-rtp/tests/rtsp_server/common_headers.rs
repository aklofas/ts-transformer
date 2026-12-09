//! The request headers the server reads on every method: `Require` and
//! `Proxy-Require` (RFC 2326 §12.32 / §12.27), `Timestamp` (§12.38),
//! `Connection` (RFC 7826 §18.11) and `Session` (RFC 2326 §12.37), and the
//! PLAY reply's `RTP-Info` (§12.33) and the DESCRIBE reply's `Content-Base`
//! (§C.1.1), over raw sockets.

use std::io::{ErrorKind, Read};
use std::net::TcpStream;
use std::time::Duration;

use secrecy::SecretString;
use tst_rtp::{
    AuthScheme, MountCredential, MountPolicy, MountRule, RefuseStatus, RtspServer,
    RtspServerBuilder,
};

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

/// Rules on `server` that answer a DESCRIBE of `/gated` without the
/// credential `401` and one of `/busy` `503`, both at admission.
fn gate_and_busy(server: &RtspServer) {
    let rules = server.mount_rules();
    rules
        .set(
            "/gated",
            MountRule::both(MountPolicy::Require(vec![MountCredential::new(
                "viewer",
                SecretString::new("pw".into()),
            )])),
        )
        .unwrap();
    rules
        .set(
            "/busy",
            MountRule::both(MountPolicy::Refuse(RefuseStatus::ServiceUnavailable)),
        )
        .unwrap();
    rules.set_challenge(AuthScheme::Basic, "lab").unwrap();
}

/// `Timestamp` comes back byte for byte on every reply, a success or a
/// refusal (RFC 2326 §12.38: "MUST echo the exact same value"), also on the
/// `501` to a method the server does not implement and the `400` to a start
/// line it cannot read. A request whose head the request parser refuses (a
/// control byte, a line that is no header) is answered without it: nothing
/// of such a request is echoed.
#[test]
fn timestamp_is_echoed_on_every_reply() {
    let (server, port) = live_server();
    gate_and_busy(&server);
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
        (format!("DESCRIBE {url}/gated"), "", 401),
        (format!("DESCRIBE {url}/busy"), "", 503),
        // No `Transport`: the SETUP handler's own 400.
        (format!("SETUP {url}/live/trackID=0"), "", 400),
        (format!("OPTIONS {url}/live"), "Require: x\r\n", 551),
        (format!("PLAY {url}/live"), "Session: nobody\r\n", 454),
        (format!("PAUSE {url}/live"), "", 454),
        // Answered without being parsed: a method the server does not
        // implement, and a start line without a URI.
        (format!("SET_PARAMETER {url}/live"), "", 501),
        ("OPTIONS".to_owned(), "", 400),
    ] {
        let r = ask(&mut tcp, &line, extra);
        assert_eq!(status(&r), want, "{line}: {r}");
        assert_eq!(try_header(&r, "Timestamp"), Some(ts), "{line}: {r}");
    }
    for (line, extra, want) in [
        (format!("OPTIONS {url}/live"), "X-Note: a\x01b\r\n", 400),
        (format!("OPTIONS {url}/live"), "no colon here\r\n", 400),
        (
            format!("SET_PARAMETER {url}/live"),
            "no colon here\r\n",
            501,
        ),
    ] {
        let r = ask(&mut tcp, &line, extra);
        assert_eq!(status(&r), want, "{line} {extra:?}: {r}");
        assert!(try_header(&r, "Timestamp").is_none(), "{extra:?}: {r}");
    }
    let sid = setup_reader(&mut tcp, port, 10, "");
    let r = ask(
        &mut tcp,
        &format!("PLAY {url}/live"),
        &format!("Session: {sid}\r\n"),
    );
    assert_eq!(status(&r), 200, "{r}");
    assert_eq!(try_header(&r, "Timestamp"), Some(ts), "{r}");
    // The accepted TEARDOWN, after which the connection closes.
    let r = ask(
        &mut tcp,
        &format!("TEARDOWN {url}/live"),
        &format!("Session: {sid}\r\n"),
    );
    assert_eq!(status(&r), 200, "{r}");
    assert_eq!(try_header(&r, "Timestamp"), Some(ts), "{r}");
    server.stop().ok();
}

/// `Connection: close` (the token in any case, anywhere in the list): the
/// reply is written, then the connection is closed, whatever the reply: a
/// success, a refusal, the `501` to a method the server does not implement
/// and the `400` to a start line it cannot read. Without the token the
/// connection stays, and so it does after the `400` to a request whose head
/// the request parser refuses (a control byte, a line that is no header),
/// whose `Connection` header is not read.
#[test]
fn connection_close_ends_the_connection_after_the_reply() {
    let (server, port) = live_server();
    gate_and_busy(&server);
    let url = format!("rtsp://127.0.0.1:{port}");
    for (line, extra, want, closed) in [
        (format!("DESCRIBE {url}/none"), "", 404, true),
        (format!("DESCRIBE {url}/gated"), "", 401, true),
        (format!("DESCRIBE {url}/busy"), "", 503, true),
        (format!("SETUP {url}/live/trackID=0"), "", 400, true),
        (format!("OPTIONS {url}/live"), "Require: x\r\n", 551, true),
        (format!("PLAY {url}/live"), "Session: nobody\r\n", 454, true),
        (format!("SET_PARAMETER {url}/live"), "", 501, true),
        ("OPTIONS".to_owned(), "", 400, true),
        (
            format!("OPTIONS {url}/live"),
            "X-Note: a\x01b\r\n",
            400,
            false,
        ),
        (
            format!("OPTIONS {url}/live"),
            "no colon here\r\n",
            400,
            false,
        ),
    ] {
        let mut tcp = connect(port);
        let r = request(
            &mut tcp,
            &format!("{line} RTSP/1.0\r\nCSeq: 1\r\n{extra}Connection: close\r\n\r\n"),
        );
        assert_eq!(status(&r), want, "{line} {extra:?}: {r}");
        if closed {
            assert!(
                closed_by_server(&mut tcp),
                "{line} {extra:?}: still open after the {want}"
            );
        } else {
            let r = request(
                &mut tcp,
                &format!("OPTIONS {url}/live RTSP/1.0\r\nCSeq: 2\r\n\r\n"),
            );
            assert_eq!(status(&r), 200, "{extra:?}: the next request: {r}");
        }
    }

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

/// Three replies close the connection without `Connection: close`: a `453`
/// at the reader cap and the third refused credential, which carry the
/// request's `Timestamp`, and the `413` to a request over the framing caps,
/// whose head the server does not read and which carries none.
#[test]
fn the_replies_that_always_close_carry_the_timestamp_but_the_413() {
    let mut b = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
    b.max_readers(0);
    let server = b.build().unwrap();
    server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    gate_and_busy(&server);
    let port = server.local_addr().unwrap().port();
    let url = format!("rtsp://127.0.0.1:{port}");
    let ts = "8 .25";

    let mut tcp = connect(port);
    let r = request(
        &mut tcp,
        &format!(
            "SETUP {url}/live/trackID=0 RTSP/1.0\r\nCSeq: 1\r\nTimestamp: {ts}\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert_eq!(status(&r), 453, "{r}");
    assert_eq!(try_header(&r, "Timestamp"), Some(ts), "{r}");
    assert!(closed_by_server(&mut tcp), "still open after the 453");

    let mut tcp = connect(port);
    for cseq in 1..=3 {
        // "viewer:x".
        let r = request(
            &mut tcp,
            &format!(
                "DESCRIBE {url}/gated RTSP/1.0\r\nCSeq: {cseq}\r\nTimestamp: {ts}\r\n\
                 Authorization: Basic dmlld2VyOng=\r\n\r\n"
            ),
        );
        assert_eq!(status(&r), 401, "{r}");
        assert_eq!(try_header(&r, "Timestamp"), Some(ts), "{r}");
    }
    assert!(closed_by_server(&mut tcp), "still open after the third 401");

    let mut tcp = connect(port);
    let r = request(
        &mut tcp,
        &format!(
            "OPTIONS {url}/live RTSP/1.0\r\nCSeq: 1\r\nTimestamp: {ts}\r\n\
             Content-Length: 99999999\r\n\r\n"
        ),
    );
    assert_eq!(status(&r), 413, "{r}");
    assert!(try_header(&r, "Timestamp").is_none(), "{r}");
    assert!(closed_by_server(&mut tcp), "still open after the 413");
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

/// A PLAY reply's `RTP-Info` names the stream by the URI of its SETUP
/// (RFC 2326 §12.33; RFC 7826 §18.45: "MUST be the same as used in the
/// SETUP request for this media stream"), whatever URI the PLAY was sent
/// to, with the stream's `seq` and `rtptime`.
#[test]
fn rtp_info_names_the_setup_uri() {
    let (server, port) = live_server();
    let mut tcp = connect(port);
    let sid = setup_reader(&mut tcp, port, 1, "");
    for (cseq, path) in [(2, "/live"), (3, "/live/")] {
        let r = in_session(&mut tcp, port, "PLAY", path, cseq, &sid);
        assert_eq!(status(&r), 200, "{r}");
        let info = header(&r, "RTP-Info");
        let rest = info
            .strip_prefix(&format!("url=rtsp://127.0.0.1:{port}/live/trackID=0;seq="))
            .unwrap_or_else(|| panic!("PLAY {path}: {info}"));
        let (seq, rtptime) = rest.split_once(";rtptime=").unwrap();
        seq.parse::<u16>().unwrap();
        rtptime.parse::<u32>().unwrap();
    }
    server.stop().ok();
}

/// Our client's `play()` takes the `RTP-Info` entry whose `url` is its
/// first SETUP's URI: from our server it reads that entry's `seq` and
/// `rtptime`.
#[test]
fn our_clients_play_reads_the_entry_of_its_setup() {
    let (server, port) = live_server();
    let mut client =
        tst_rtp::RtspClient::connect(&format!("rtsp://127.0.0.1:{port}/live")).unwrap();
    let sdp = client.describe().unwrap();
    let _session = client.setup_mp2t_auto(&sdp).unwrap();
    let info = client.play().unwrap();
    let setup_uri = format!("rtsp://127.0.0.1:{port}/live/trackID=0");
    assert_eq!(info.url.as_deref(), Some(setup_uri.as_str()), "{info:?}");
    assert!(info.seq.is_some() && info.rtptime.is_some(), "{info:?}");
    server.stop().ok();
}

/// A multicast PLAY reply carries no `RTP-Info`: the group's stream did not
/// start at this PLAY, so it has no first packet a `seq` and an `rtptime`
/// could name (RFC 2326 §12.33).
#[test]
fn a_multicast_play_names_no_rtp_info() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    server
        .add_multicast_mount(
            "/mc",
            make_muxer_cfg(),
            "rtp://239.55.56.30:55150?ttl=1&iface=127.0.0.1",
        )
        .unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let mut tcp = connect(port);
    let r = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/mc/trackID=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP;multicast\r\n\r\n"
        ),
    );
    assert_eq!(status(&r), 200, "{r}");
    let sid = session_id(&r);
    let r = in_session(&mut tcp, port, "PLAY", "/mc", 2, &sid);
    assert_eq!(status(&r), 200, "{r}");
    assert_eq!(session_id(&r), sid);
    assert!(try_header(&r, "RTP-Info").is_none(), "{r}");
    server.stop().ok();
}

/// The DESCRIBE reply's `Content-Base` is absolute and holds no query:
/// the mount under the request URI's scheme and host, or under the
/// connection's address for a relative URI, and one `/`. A SETUP resolved
/// against it reaches the mount, and so does one in the form the base had
/// before, with the control behind the query.
#[test]
fn content_base_is_absolute_and_query_free_and_both_setup_forms_play() {
    let (server, port) = live_server();
    let base = format!("rtsp://127.0.0.1:{port}/live/");
    let mut tcp = connect(port);
    for (cseq, uri) in [
        (1, format!("rtsp://127.0.0.1:{port}/live?x=1")),
        (2, "/live?x=1".to_owned()),
    ] {
        let r = request(
            &mut tcp,
            &format!("DESCRIBE {uri} RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n"),
        );
        assert_eq!(status(&r), 200, "{r}");
        assert_eq!(header(&r, "Content-Base"), base, "DESCRIBE {uri}");
    }
    for setup in [
        format!("{base}trackID=0"),
        format!("rtsp://127.0.0.1:{port}/live?x=1/trackID=0"),
    ] {
        let mut tcp = connect(port);
        let r = request(
            &mut tcp,
            &format!(
                "SETUP {setup} RTSP/1.0\r\nCSeq: 1\r\n\
                 Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
            ),
        );
        assert_eq!(status(&r), 200, "SETUP {setup}: {r}");
        let sid = session_id(&r);
        let r = request(
            &mut tcp,
            &format!("PLAY {base} RTSP/1.0\r\nCSeq: 2\r\nSession: {sid}\r\n\r\n"),
        );
        assert_eq!(status(&r), 200, "PLAY after SETUP {setup}: {r}");
    }
    server.stop().ok();
}

/// A started `rtsps://` server with one muxer-backed mount at `/live`,
/// built after `configure`, and a way to open a TLS connection to it.
#[cfg(feature = "rtsp-server-tls")]
fn tls_live_server(
    configure: impl FnOnce(&mut RtspServerBuilder),
) -> (
    RtspServer,
    u16,
    impl Fn() -> rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
) {
    let certs = crate::fixtures::tls_certs::SelfSignedCert::generate();
    let mut b = RtspServerBuilder::new("rtsps://127.0.0.1:0").unwrap();
    b.tls_cert(certs.cert_path.clone(), certs.key_path.clone());
    configure(&mut b);
    let server = b.build().unwrap();
    server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let tls_to_server = move || {
        let roots = tst_core::net::tls::load_root_store(certs.root_pem.as_bytes()).unwrap();
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
        let conn = rustls::ClientConnection::new(std::sync::Arc::new(config), name).unwrap();
        rustls::StreamOwned::new(conn, connect(port))
    };
    (server, port, tls_to_server)
}

/// Over `rtsps://`, the `Content-Base` of a relative request URI is under
/// the server's scheme, `rtsps`.
#[cfg(feature = "rtsp-server-tls")]
#[test]
fn content_base_of_a_relative_uri_over_tls_is_rtsps() {
    let (server, port, tls_to_server) = tls_live_server(|_| {});
    let mut tls = tls_to_server();
    let r = request(&mut tls, "DESCRIBE /live RTSP/1.0\r\nCSeq: 1\r\n\r\n");
    assert_eq!(status(&r), 200, "{r}");
    assert_eq!(
        header(&r, "Content-Base"),
        format!("rtsps://127.0.0.1:{port}/live/")
    );
    server.stop().ok();
}

/// Over `rtsps://` a close after a reply is a clean TLS close, as after a
/// TEARDOWN: the peer reads close_notify, not a TCP end without it (which
/// rustls reports as an error). After a `Connection: close` reply, the
/// `501` to a request with `Connection: close`, a `453` at the reader cap,
/// the third refused credential and a `413`.
#[cfg(feature = "rtsp-server-tls")]
#[test]
fn a_close_after_a_reply_over_tls_sends_close_notify() {
    let (server, port, tls_to_server) = tls_live_server(|b| {
        b.max_readers(0);
    });
    gate_and_busy(&server);
    let url = format!("rtsps://127.0.0.1:{port}");
    let rows = [
        (
            "Connection: close",
            vec![format!(
                "OPTIONS {url}/live RTSP/1.0\r\nCSeq: 1\r\nConnection: close\r\n\r\n"
            )],
            200,
        ),
        (
            "the 501 to Connection: close",
            vec![format!(
                "SET_PARAMETER {url}/live RTSP/1.0\r\nCSeq: 1\r\nConnection: close\r\n\r\n"
            )],
            501,
        ),
        (
            "the 453",
            vec![format!(
                "SETUP {url}/live/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
                 Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
            )],
            453,
        ),
        (
            "the third 401",
            (1..=3)
                .map(|cseq| {
                    // "viewer:x".
                    format!(
                        "DESCRIBE {url}/gated RTSP/1.0\r\nCSeq: {cseq}\r\n\
                         Authorization: Basic dmlld2VyOng=\r\n\r\n"
                    )
                })
                .collect(),
            401,
        ),
        (
            "the 413",
            vec![format!(
                "OPTIONS {url}/live RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 99999999\r\n\r\n"
            )],
            413,
        ),
    ];
    for (what, requests, want) in rows {
        let mut tls = tls_to_server();
        for req in &requests {
            let r = request(&mut tls, req);
            assert_eq!(status(&r), want, "{what}: {r}");
        }
        let end = tls.read_to_end(&mut Vec::new());
        assert!(matches!(end, Ok(0)), "after {what}: {end:?}");
    }
    server.stop().ok();
}
