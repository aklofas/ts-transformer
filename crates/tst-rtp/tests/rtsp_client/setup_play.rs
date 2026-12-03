use crate::fixtures::rtsp_loopback_server::*;

#[test]
fn setup_play_udp_succeeds() {
    let h = FixtureHandle::spawn(FixtureConfig::default());
    let url = format!("rtsp://127.0.0.1:{}/test", h.port);
    let mut client = tst_rtp::RtspClient::connect(&url).unwrap();
    let opts = client.options().unwrap();
    assert!(opts.public_methods.contains(&"PLAY".to_string()));
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    assert_eq!(session.transport_kind(), tst_rtp::RtspTransportKind::Udp);
    let info = client.play().unwrap();
    assert_eq!(info.seq, Some(1234));
    client.teardown().unwrap();
    drop(client);
    drop(h);
}

#[test]
fn setup_play_tcp_interleaved_succeeds() {
    let h = FixtureHandle::spawn(FixtureConfig::default());
    let url = format!("rtsp://127.0.0.1:{}/test?transport=tcp", h.port);
    let mut client = tst_rtp::RtspClient::connect(&url).unwrap();
    let _opts = client.options().unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    assert_eq!(
        session.transport_kind(),
        tst_rtp::RtspTransportKind::TcpInterleaved
    );
    client.play().unwrap();
    client.teardown().unwrap();
    drop(client);
    drop(h);
}

/// A server answering DESCRIBE with a malformed SDP body (the smallest input
/// known to make an SDP parser assert internally) yields `BadSdp` on the
/// caller's thread rather than a panic.
#[test]
fn malformed_describe_sdp_is_bad_sdp() {
    let cfg = FixtureConfig {
        sdp_body: b"v=0\n\xff\n\0=".to_vec(),
        ..FixtureConfig::default()
    };
    let h = FixtureHandle::spawn(cfg);
    let url = format!("rtsp://127.0.0.1:{}/test", h.port);
    let mut client = tst_rtp::RtspClient::connect(&url).unwrap();
    let res = client.describe();
    assert!(
        matches!(res, Err(tst_rtp::RtspError::BadSdp { .. })),
        "expected BadSdp, got {res:?}"
    );
    drop(client);
    drop(h);
}

/// A request on a TCP-interleaved session with no media flowing is written
/// and answered at once: nothing holds it behind a read waiting for data,
/// whatever `read_timeout` is configured to.
#[test]
// Pins what the deprecated `read_timeout` does not bound.
#[allow(deprecated)]
fn a_request_on_a_quiet_interleaved_session_does_not_wait_for_a_read() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    use crate::fixtures::raw_rtsp::scaled;
    use crate::fixtures::raw_rtsp_server::{
        answer_describe_and_setup, cseq_of, method_of, read_request,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        answer_describe_and_setup(
            &mut sock,
            &mut leftover,
            "RTP/AVP/TCP;unicast;interleaved=0-1",
        );
        // Answer PLAY and PAUSE, send no media.
        for expected in ["PLAY", "PAUSE"] {
            let req = read_request(&mut sock, &mut leftover);
            assert_eq!(method_of(&req), expected, "unexpected request: {req}");
            let cseq = cseq_of(&req);
            sock.write_all(
                format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: DEADBEEF\r\n\r\n").as_bytes(),
            )
            .unwrap();
        }
        // Hold the connection until the client hangs up.
        let _ = sock.read_to_end(&mut Vec::new());
    });

    let url = format!("rtsp://127.0.0.1:{port}/test?transport=tcp");
    let mut client = tst_rtp::RtspClientBuilder::new(&url)
        .unwrap()
        .no_auto_keepalive(true)
        .read_timeout(Duration::from_secs(2))
        .connect()
        .unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    client.play().unwrap();

    let t0 = Instant::now();
    client.pause().unwrap();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < scaled(Duration::from_secs(1)),
        "PAUSE on a quiet interleaved session took {elapsed:?}"
    );

    drop(session);
    drop(client);
    peer.join().unwrap();
}

/// A scripted peer that records each request head, answers the first
/// DESCRIBE without credentials with a Digest challenge, then DESCRIBE,
/// SETUP (TCP-interleaved), PLAY and TEARDOWN, and returns the heads when
/// the TEARDOWN is answered.
fn recording_peer() -> (u16, std::thread::JoinHandle<Vec<String>>) {
    use std::io::Write;

    use crate::fixtures::raw_rtsp_server::{SDP_BODY, cseq_of, method_of, read_request};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        let mut heads = Vec::new();
        loop {
            let req = read_request(&mut sock, &mut leftover);
            let cseq = cseq_of(&req);
            let method = method_of(&req).to_string();
            let authorized = req.to_ascii_lowercase().contains("\r\nauthorization:");
            heads.push(req);
            let reply = match method.as_str() {
                "DESCRIBE" if !authorized => format!(
                    "RTSP/1.0 401 Unauthorized\r\nCSeq: {cseq}\r\n\
                     WWW-Authenticate: Digest realm=\"R\", nonce=\"n1\"\r\n\r\n"
                ),
                "DESCRIBE" => format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: application/sdp\r\n\
                     Content-Length: {}\r\n\r\n{}",
                    SDP_BODY.len(),
                    String::from_utf8_lossy(SDP_BODY)
                ),
                "SETUP" => format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: DEADBEEF;timeout=60\r\n\
                     Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
                ),
                _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: DEADBEEF\r\n\r\n"),
            };
            sock.write_all(reply.as_bytes()).unwrap();
            if method == "TEARDOWN" {
                return heads;
            }
        }
    });
    (port, peer)
}

/// The request line of a recorded head.
fn request_line(head: &str) -> &str {
    head.lines().next().unwrap_or_default()
}

/// RFC 7826 §4.2: the query "is, from the requester's perspective, an opaque
/// string": the server's keys travel in every request line and in the Digest
/// `uri=`, which a server compares with the request line; the client's own
/// key (`transport`) is taken out. The media's control is joined behind the
/// query, as FFmpeg does.
#[test]
fn every_request_line_carries_the_resource_query() {
    use crate::fixtures::raw_rtsp_server::digest_param;

    let (port, peer) = recording_peer();
    let url =
        format!("rtsp://admin:pw@127.0.0.1:{port}/cam?channel=1&transport=tcp&subtype=0#main");
    let mut client = tst_rtp::RtspClientBuilder::new(&url)
        .unwrap()
        .no_auto_keepalive(true)
        .connect()
        .unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    client.play().unwrap();
    client.teardown().unwrap();
    drop(session);
    drop(client);

    let heads = peer.join().unwrap();
    let lines: Vec<&str> = heads.iter().map(|h| request_line(h)).collect();
    let uri = format!("rtsp://127.0.0.1:{port}/cam?channel=1&subtype=0");
    assert_eq!(
        lines,
        [
            format!("DESCRIBE {uri} RTSP/1.0"),
            format!("DESCRIBE {uri} RTSP/1.0"),
            format!("SETUP {uri}/trackID=0 RTSP/1.0"),
            format!("PLAY {uri} RTSP/1.0"),
            format!("TEARDOWN {uri} RTSP/1.0"),
        ]
    );
    for (head, want) in heads[1..].iter().zip([
        uri.clone(),
        format!("{uri}/trackID=0"),
        uri.clone(),
        uri.clone(),
    ]) {
        let authorization = head
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
            .unwrap_or_else(|| panic!("no Authorization in {head}"));
        assert_eq!(digest_param(authorization, "uri"), want, "{head}");
    }
}

/// A percent-encoded control byte in the server's query is sent as written;
/// a raw one never reaches the wire, like one in the path.
#[test]
fn a_resource_query_with_a_control_byte_never_reaches_the_wire() {
    use std::io::{Read, Write};

    use crate::fixtures::raw_rtsp_server::{cseq_of, read_request};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = std::thread::spawn(move || {
        let mut seen = Vec::new();
        let (mut sock, _) = listener.accept().unwrap();
        let req = read_request(&mut sock, &mut Vec::new());
        let reply = format!("RTSP/1.0 200 OK\r\nCSeq: {}\r\n\r\n", cseq_of(&req));
        sock.write_all(reply.as_bytes()).unwrap();
        seen.push(req);
        // The second client writes nothing before it hangs up.
        let (mut sock, _) = listener.accept().unwrap();
        let mut rest = Vec::new();
        let _ = sock.read_to_end(&mut rest);
        seen.push(String::from_utf8_lossy(&rest).into_owned());
        seen
    });

    let connect = |query: &str| {
        tst_rtp::RtspClientBuilder::new(&format!("rtsp://127.0.0.1:{port}/cam?{query}"))
            .unwrap()
            .no_auto_keepalive(true)
            .connect()
            .unwrap()
    };
    let mut encoded = connect("name=a%0D%0AX-Injected:%20y");
    encoded.options().unwrap();
    drop(encoded);
    let mut raw = connect("name=a\u{7}b");
    let e = raw.options().unwrap_err();
    assert!(
        matches!(e, tst_rtp::RtspError::InvalidHeader { .. }),
        "{e:?}"
    );
    drop(raw);

    let seen = peer.join().unwrap();
    assert_eq!(
        request_line(&seen[0]),
        format!("OPTIONS rtsp://127.0.0.1:{port}/cam?name=a%0D%0AX-Injected:%20y RTSP/1.0")
    );
    assert_eq!(seen[1], "", "a raw control byte produced request bytes");
}

/// A camera-style query against this library's own server, which checks a
/// Digest answer's `uri=` against the request line: every request of a
/// session is accepted with the query in both, over TCP-interleaved and
/// over UDP, and media arrives.
#[cfg(feature = "rtsp-server")]
#[test]
fn a_query_url_plays_against_this_librarys_server_with_digest() {
    use std::time::{Duration, Instant};

    use secrecy::SecretString;
    use tst_core::mpegts::common::Pts90khz;
    use tst_core::transport::RecvTransport;

    use crate::fixtures::raw_rtsp::{make_muxer_cfg, scaled};

    for transport in ["tcp", "udp"] {
        let mut b = tst_rtp::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        b.auth_digest_md5("test-realm", "admin", SecretString::new("secret".into()));
        let server = b.build().unwrap();
        let mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
        server.start().unwrap();
        let port = server.local_addr().unwrap().port();

        let url = format!(
            "rtsp://admin:secret@127.0.0.1:{port}/live?channel=1&transport={transport}&subtype=0"
        );
        let mut client = tst_rtp::RtspClient::connect(&url).unwrap();
        client.options().unwrap();
        let sdp = client.describe().unwrap();
        let session = client.setup_mp2t_auto(&sdp).unwrap();
        let mut media = session.into_recv_transport();
        media.set_recv_timeout(Some(Duration::from_millis(50)));
        client.play().unwrap();

        let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 1, 2, 3];
        let give_up = Instant::now() + scaled(Duration::from_secs(10));
        let mut buf = vec![0u8; 65536];
        let mut pts = 0;
        // The fanout is registered at PLAY: push until a payload arrives.
        loop {
            mount.push_video(&nal, Pts90khz::new(pts), true).unwrap();
            pts += 3000;
            if matches!(media.recv_bytes(&mut buf), Ok(n) if n > 0) {
                break;
            }
            assert!(Instant::now() < give_up, "{transport}: no media arrived");
        }
        client.pause().unwrap();
        client.teardown().unwrap();
        drop(media);
        drop(client);
        server.stop().ok();
    }
}

/// Words that must appear in no text a session produces: the values of
/// the keys its URL carries for the server.
#[cfg(feature = "rtsp-server")]
const QUERY_VALUES: [&str; 3] = ["T0KEN-A", "T0KEN-B", "CHAN-C"];

/// Set by [`QueryValueWatch`] to the first event that showed one of
/// [`QUERY_VALUES`].
#[cfg(feature = "rtsp-server")]
static LOGGED_QUERY_VALUE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Whether [`QueryValueWatch`] reads events: only while its test runs, so
/// the other tests of the process pay one load per event.
#[cfg(feature = "rtsp-server")]
static WATCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A subscriber for the whole process (the client's thread and the
/// server's tasks log too) that keeps the first event showing a query
/// value, and nothing else.
#[cfg(feature = "rtsp-server")]
struct QueryValueWatch;

#[cfg(feature = "rtsp-server")]
impl tracing::field::Visit for QueryValueWatch {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let text = format!("{}={value:?}", field.name());
        if QUERY_VALUES.iter().any(|word| text.contains(word)) {
            LOGGED_QUERY_VALUE.lock().unwrap().get_or_insert(text);
        }
    }
}

#[cfg(feature = "rtsp-server")]
impl tracing::Subscriber for QueryValueWatch {
    // Asked at every event, so that the switch decides and no callsite is
    // settled as uninteresting before the test starts.
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        WATCHING.load(std::sync::atomic::Ordering::Acquire)
    }
    fn new_span(&self, attributes: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        attributes.record(&mut QueryValueWatch);
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        values.record(&mut QueryValueWatch);
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut QueryValueWatch);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// A URL's query for the server may hold a token. A whole session with
/// such a URL against this library's server, which repeats the query in
/// its `Content-Base`: no `{:?}` of the URL or of the client, no error
/// and no log line of either side shows a value; the names of the keys
/// stay visible.
#[cfg(feature = "rtsp-server")]
#[test]
fn no_text_of_a_session_shows_a_value_of_the_servers_query() {
    use crate::fixtures::raw_rtsp::make_muxer_cfg;

    // It watches every thread of the process while this test runs.
    let _ = tracing::subscriber::set_global_default(QueryValueWatch);
    WATCHING.store(true, std::sync::atomic::Ordering::Release);

    let server = tst_rtp::RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let _mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let query = "token=T0KEN-A&authToken=T0KEN-B&channel=CHAN-C";
    let url = format!("rtsp://127.0.0.1:{port}/live?{query}&transport=tcp");

    let mut texts = vec![format!("{:?}", tst_rtp::RtspUrl::parse(&url).unwrap())];
    let mut client = tst_rtp::RtspClient::connect(&url).unwrap();
    texts.push(format!("{client:?}"));
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    client.play().unwrap();
    client.pause().unwrap();
    // After a DESCRIBE the client holds the server's `Content-Base`, the
    // SETUP URI and the aggregate URI, each with the query.
    texts.push(format!("{client:?}"));
    client.teardown().unwrap();
    texts.push(format!("{client:?}"));
    drop(session);
    drop(client);

    // A session over UDP: the client keeps its SETUP URI for what each
    // PLAY's reply names for the stream.
    let udp = format!("rtsp://127.0.0.1:{port}/live?{query}&transport=udp");
    let mut client = tst_rtp::RtspClient::connect(&udp).unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    assert_eq!(session.transport_kind(), tst_rtp::RtspTransportKind::Udp);
    client.play().unwrap();
    texts.push(format!("{client:?}"));
    client.teardown().unwrap();
    drop(session);
    drop(client);

    // Errors: a mount that does not exist, a request out of order, a URL
    // the parse refuses for one of the client's own keys.
    let missing = format!("rtsp://127.0.0.1:{port}/none?{query}&transport=tcp");
    let mut client = tst_rtp::RtspClient::connect(&missing).unwrap();
    let e = client.describe().unwrap_err();
    texts.push(format!("{e} {e:?}"));
    let e = client.play().unwrap_err();
    texts.push(format!("{e} {e:?}"));
    texts.push(format!("{client:?}"));
    drop(client);
    let e = tst_rtp::RtspClient::connect(&format!("{url}&recv_timeout=0")).expect_err("refused");
    texts.push(format!("{e} {e:?}"));
    server.stop().ok();

    let debug_of_the_url = &texts[0];
    for name in ["token=", "authToken=", "channel="] {
        assert!(
            debug_of_the_url.contains(name),
            "{name}: {debug_of_the_url}"
        );
    }
    for text in &texts {
        for word in QUERY_VALUES {
            assert!(!text.contains(word), "{word} is in {text}");
        }
    }
    WATCHING.store(false, std::sync::atomic::Ordering::Release);
    let logged = LOGGED_QUERY_VALUE.lock().unwrap().clone();
    assert_eq!(logged, None, "a log line shows a value of the query");
}
