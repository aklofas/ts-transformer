//! Verifies the client's keepalive emits OPTIONS pings on
//! the control TCP within `session_timeout / 2` (or the explicit
//! override), and that dropping the client then ends cleanly.
//!
//! Uses a hand-rolled TCP `accept()` loop instead of a full RTSP server
//! — we only care about observing the wire format the keepalive emits.

use std::io::{Read, Write};
use std::net::TcpListener;

#[test]
fn keepalive_pings_within_session_timeout() {
    // Bind a loopback listener and capture the port for the URL.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    // Background server: accept one connection, expect the keepalive's
    // OPTIONS ping within ~10 s, then reply 200 OK under its CSeq. The
    // client sends nothing else, so any OPTIONS is the ping.
    let h = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(std::time::Duration::from_millis(500)))
            .ok();
        let mut buf = vec![0u8; 4096];
        let mut total = String::new();
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(10) {
            let n = match sock.read(&mut buf) {
                Ok(n) => n,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(_) => break,
            };
            if n == 0 {
                break;
            }
            total.push_str(std::str::from_utf8(&buf[..n]).unwrap_or(""));
            // The encoder canonicalizes header names via per-segment
            // first-letter capitalization — `cseq` renders as `Cseq:`
            // (not `CSeq:`). Match either spelling case-insensitively
            // since RTSP headers are case-insensitive per RFC 2326 §12.
            let lower = total.to_ascii_lowercase();
            if lower.starts_with("options") && lower.contains("\r\n\r\n") {
                let cseq = lower
                    .lines()
                    .find_map(|l| l.strip_prefix("cseq:").map(|v| v.trim().to_string()))
                    .expect("the ping carries a CSeq header");
                // Reply 200 OK under the ping's CSeq and return.
                let _ =
                    sock.write_all(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n").as_bytes());
                return;
            }
        }
        panic!("no OPTIONS ping seen within 10 s; got: {total}");
    });

    // Build the client and drive the keepalive via the lower-level
    // `spawn_keepalive_if_needed` helper directly.
    let url = format!("rtsp://127.0.0.1:{port}/test");
    let mut client = tst_rtp::RtspClient::connect(&url).unwrap();
    client
        .spawn_keepalive_if_needed(Some(std::time::Duration::from_secs(2)))
        .unwrap();

    // Hold the client for 5 s — at a 2 s cadence the keepalive
    // emits its first ping at ~t+2 s, well inside the 10 s budget.
    std::thread::sleep(std::time::Duration::from_secs(5));
    drop(client);
    h.join().unwrap();
}

/// A 200 OK whose CSeq answers no request and no ping in flight can
/// arrive ahead of a request's reply, on a UDP session
/// or before SETUP too. It must be dropped by its CSeq — returning it
/// would misattribute it as the response to whatever request the caller
/// just sent. Here the stale keepalive 200
/// carries no `Public:` header, so a misattributing `options()` would return an empty
/// method list from the wrong response.
#[test]
fn stale_keepalive_response_not_misattributed_without_interleaving() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let h = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        // Unsolicited 200 under a CSeq the client never sent — lands in
        // the client's socket buffer before its OPTIONS request's real
        // response.
        sock.write_all(b"RTSP/1.0 200 OK\r\nCseq: 1000005\r\n\r\n")
            .unwrap();
        // Read the client's OPTIONS request, echo its CSeq back.
        sock.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let mut buf = vec![0u8; 4096];
        let mut total = String::new();
        while !total.contains("\r\n\r\n") {
            let n = sock.read(&mut buf).unwrap();
            assert!(n > 0, "client hung up before sending OPTIONS");
            total.push_str(std::str::from_utf8(&buf[..n]).unwrap_or(""));
        }
        let cseq = total
            .to_ascii_lowercase()
            .lines()
            .find_map(|l| l.strip_prefix("cseq:").map(|v| v.trim().to_string()))
            .expect("client request carries a CSeq header");
        sock.write_all(
            format!("RTSP/1.0 200 OK\r\nCseq: {cseq}\r\nPublic: OPTIONS, DESCRIBE\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
        // Hold the socket open until the client is done reading.
        let _ = sock.read(&mut buf);
    });

    let url = format!("rtsp://127.0.0.1:{port}/test");
    let mut client = tst_rtp::RtspClient::connect(&url).unwrap();
    let opts = client.options().unwrap();
    drop(client);
    h.join().unwrap();
    assert!(
        opts.public_methods.iter().any(|m| m == "DESCRIBE"),
        "options() must return the response matching its own CSeq, not the \
         stale keepalive 200 sitting ahead of it (got Public: {:?})",
        opts.public_methods
    );
}

/// A sub-200 ms `keepalive_interval` override must be honored, not
/// silently quantized up to the thread's cancel-poll granularity. The
/// keepalive loop used to sleep a fixed 200 ms per cancel check, so any
/// requested cadence below that floor degraded to ~200 ms: in that
/// regime NO two pings can ever reach the wire less than 200 ms apart.
/// Honoring a 25 ms interval puts consecutive pings tens of ms apart.
///
/// The discriminator is therefore the SHORTEST inter-arrival gap the
/// server observes, not a ping count over a wall-clock window. A count
/// (`≥10 in 1.5 s`) flaked twice on macOS runners, which stretch short
/// sleeps under load (saw 9 — a 25 ms request averaging 167 ms); a
/// stretched sleeper still produces plenty of sub-150 ms gaps, whereas
/// the quantized regime cannot produce even one. Only reads that carry
/// exactly one ping bound a gap: a read holding several pings says only
/// that the reader fell behind, so it breaks the chain instead of
/// counting as evidence either way.
#[test]
fn keepalive_honors_sub_200ms_interval() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    // Record (arrival instant, pings in that read) per read until the
    // client drops (read returns EOF). No responses are written — the
    // keepalive is write-only and the arrivals are the only observable
    // this test needs.
    let h = std::thread::spawn(move || -> Vec<(std::time::Instant, usize)> {
        let (mut sock, _) = listener.accept().unwrap();
        let mut buf = vec![0u8; 4096];
        let mut reads = Vec::new();
        loop {
            match sock.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let at = std::time::Instant::now();
                    let pings = std::str::from_utf8(&buf[..n])
                        .unwrap_or("")
                        .matches("OPTIONS rtsp")
                        .count();
                    reads.push((at, pings));
                }
            }
        }
        reads
    });

    let url = format!("rtsp://127.0.0.1:{port}/test");
    let mut client = tst_rtp::RtspClient::connect(&url).unwrap();
    client
        .spawn_keepalive_if_needed(Some(std::time::Duration::from_millis(25)))
        .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(1500));
    drop(client);
    let reads = h.join().unwrap();
    let pings: usize = reads.iter().map(|(_, n)| n).sum();
    // Gaps between consecutive single-ping reads only (see the doc).
    let gaps: Vec<std::time::Duration> = reads
        .windows(2)
        .filter(|w| w[0].1 == 1 && w[1].1 == 1)
        .map(|w| w[1].0.duration_since(w[0].0))
        .collect();
    let shortest = gaps.iter().min().copied();
    assert!(
        shortest.is_some_and(|g| g < std::time::Duration::from_millis(150)),
        "expected consecutive OPTIONS pings under 150 ms apart at a 25 ms interval \
         (the quantized 200 ms regime cannot produce one); saw {pings} pings, \
         shortest single-ping gap {shortest:?}, gaps {gaps:?}"
    );
}

/// The pings stop once TEARDOWN is sent: the peer sees pings flowing,
/// answers the TEARDOWN, and then reads no OPTIONS for three intervals
/// while the client is still alive.
#[test]
fn teardown_ends_the_pings() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use crate::fixtures::raw_rtsp_server::{
        answer_describe_and_setup, cseq_of, method_of, read_request,
    };

    const INTERVAL: Duration = Duration::from_millis(50);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (pinging_tx, pinging_rx) = mpsc::channel::<()>();
    let (after_tx, after_rx) = mpsc::channel::<String>();
    let peer = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        answer_describe_and_setup(
            &mut sock,
            &mut leftover,
            "RTP/AVP/TCP;unicast;interleaved=0-1",
        );
        let mut pings = 0;
        loop {
            let req = read_request(&mut sock, &mut leftover);
            let cseq = cseq_of(&req);
            sock.write_all(
                format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: DEADBEEF\r\n\r\n").as_bytes(),
            )
            .unwrap();
            match method_of(&req) {
                "OPTIONS" => {
                    pings += 1;
                    if pings == 2 {
                        let _ = pinging_tx.send(());
                    }
                }
                "TEARDOWN" => break,
                other => panic!("unexpected request: {other}"),
            }
        }
        // Everything the client writes for three intervals after the reply.
        let mut after = leftover;
        let end = Instant::now() + INTERVAL * 3;
        let mut buf = [0u8; 4096];
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            sock.set_read_timeout(Some(left)).unwrap();
            match sock.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => after.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }
        let _ = after_tx.send(String::from_utf8_lossy(&after).into_owned());
    });

    let url = format!("rtsp://127.0.0.1:{port}/test?transport=tcp");
    let mut client = tst_rtp::RtspClientBuilder::new(&url)
        .unwrap()
        .no_auto_keepalive(true)
        .connect()
        .unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    client.spawn_keepalive_if_needed(Some(INTERVAL)).unwrap();
    pinging_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the peer saw two pings");
    client.teardown().unwrap();
    let after = after_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the peer's report");
    assert!(
        !after.contains("OPTIONS"),
        "a ping followed the TEARDOWN: {after:?}"
    );

    drop(session);
    drop(client);
    peer.join().unwrap();
}

/// This library's server lists GET_PARAMETER in `Public` and ends a session
/// that sends it nothing for its timeout and half again (at least 2 s
/// more). A playing client's pings are then GET_PARAMETER (RFC 2326
/// section 10.8) to the URI its PLAY went to, under the session, and they
/// keep the session past that bound.
#[cfg(feature = "rtsp-server")]
#[test]
fn a_session_against_our_server_is_kept_alive_by_get_parameter_pings() {
    use std::time::Duration;

    use crate::fixtures::raw_rtsp::{make_muxer_cfg, scaled};
    use crate::fixtures::tcp_relay::TcpRelay;
    use crate::fixtures::wait_for;

    let mut b = tst_rtp::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
    b.session_timeout(Duration::from_secs(2));
    let server = b.build().unwrap();
    let _mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let relay = TcpRelay::to(server.local_addr().unwrap());

    let url = format!("rtsp://127.0.0.1:{}/live?transport=tcp", relay.port());
    let mut client = tst_rtp::RtspClientBuilder::new(&url)
        .unwrap()
        .connect()
        .unwrap();
    client.options().unwrap();
    let sdp = client.describe().unwrap();
    let _session = client.setup_mp2t_auto(&sdp).unwrap();
    client.play().unwrap();

    // The advertised timeout is 2 s, so a ping goes out every second:
    // five of them span more than the 4 s the server gives a silent session.
    let requests = wait_for(scaled(Duration::from_secs(12)), || {
        let sent = String::from_utf8_lossy(&relay.upstream()).into_owned();
        let requests: Vec<String> = sent.split("\r\n\r\n").map(str::to_string).collect();
        let pings = requests
            .iter()
            .filter(|r| r.starts_with("GET_PARAMETER "))
            .count();
        (pings >= 5).then_some(requests)
    });
    assert!(client.is_session_alive());
    client
        .pause()
        .expect("the session outlived the server's timeout");
    drop(client);
    server.stop().ok();

    let line = |r: &String| r.split("\r\n").next().unwrap().to_string();
    let play = requests.iter().find(|r| r.starts_with("PLAY ")).unwrap();
    let ping = requests
        .iter()
        .find(|r| r.starts_with("GET_PARAMETER "))
        .unwrap();
    assert_eq!(
        line(ping),
        line(play).replacen("PLAY ", "GET_PARAMETER ", 1),
        "the ping goes where the PLAY went"
    );
    assert!(
        ping.to_ascii_lowercase().contains("\r\nsession: "),
        "{ping}"
    );
    // The caller's own OPTIONS is the only one: no ping was OPTIONS.
    let options = requests
        .iter()
        .filter(|r| r.starts_with("OPTIONS "))
        .count();
    assert_eq!(options, 1, "{requests:?}");
}

// --- A session the server expired: a keepalive ping answered `454` ---

mod expired_session {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::Duration;

    use tst_rtp::{RtspClient, RtspClientBuilder, RtspError, RtspSession, Sdp};

    use crate::fixtures::raw_rtsp::scaled;
    use crate::fixtures::raw_rtsp_server::{SDP_BODY, cseq_of, method_of};
    use crate::fixtures::wait_for;

    /// A peer whose `Public` lists GET_PARAMETER, so a session's pings are
    /// GET_PARAMETER and every other request is the caller's. It answers
    /// DESCRIBE with an MP2T description and SETUP with an interleaved
    /// session, `DEADBEEF` the first time and `FRESH` after; it answers
    /// every request that names `DEADBEEF` `454 Session Not Found`, the
    /// first of which is the session's first ping, and everything else
    /// `200`. A SETUP reply names the channel pair the request asked for
    /// (`0-1` when it asked for none), and a PLAY reply's `RTP-Info` lists
    /// every SETUP's URI in order, with `seq=1` for the first. Each request
    /// other than a ping that it reads after its first `454` is reported on
    /// the channel. It ends when the client closes.
    fn expiring_peer() -> (String, mpsc::Receiver<String>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen_tx, seen_rx) = mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut setups: Vec<String> = Vec::new();
            let mut expired = false;
            loop {
                let end = loop {
                    if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break at + 4;
                    }
                    let mut chunk = [0u8; 4096];
                    match sock.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                };
                let req = String::from_utf8_lossy(&buf[..end]).into_owned();
                buf.drain(..end);
                let method = method_of(&req);
                let names_the_dead_session =
                    req.to_ascii_lowercase().contains("\r\nsession: deadbeef");
                // A ping: a GET_PARAMETER, or the OPTIONS naming the session
                // that the client sends before it calls a session expired.
                let ping =
                    method == "GET_PARAMETER" || (method == "OPTIONS" && names_the_dead_session);
                if expired && !ping {
                    let _ = seen_tx.send(req.clone());
                }
                let cseq = cseq_of(&req);
                let reply = if names_the_dead_session {
                    expired = true;
                    format!("RTSP/1.0 454 Session Not Found\r\nCSeq: {cseq}\r\n\r\n")
                } else {
                    match method {
                        "OPTIONS" => format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: OPTIONS, DESCRIBE, SETUP, PLAY, PAUSE, TEARDOWN, GET_PARAMETER\r\n\r\n"
                        ),
                        "DESCRIBE" => format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{}",
                            SDP_BODY.len(),
                            String::from_utf8_lossy(SDP_BODY)
                        ),
                        "SETUP" => {
                            setups.push(req.split(' ').nth(1).unwrap().to_string());
                            let session = if setups.len() == 1 {
                                "DEADBEEF"
                            } else {
                                "FRESH"
                            };
                            let pair = req
                                .split("interleaved=")
                                .nth(1)
                                .map_or("0-1", |p| p.split([';', '\r']).next().unwrap());
                            format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: {session};timeout=60\r\nTransport: RTP/AVP/TCP;unicast;interleaved={pair}\r\n\r\n"
                            )
                        }
                        "PLAY" => {
                            let streams: Vec<String> = (1..)
                                .zip(&setups)
                                .map(|(seq, uri)| format!("url={uri};seq={seq};rtptime=0"))
                                .collect();
                            format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nRTP-Info: {}\r\n\r\n",
                                streams.join(",")
                            )
                        }
                        _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n"),
                    }
                };
                if sock.write_all(reply.as_bytes()).is_err() {
                    return;
                }
            }
        });
        (format!("rtsp://127.0.0.1:{port}/test"), seen_rx, peer)
    }

    /// A client whose session `DEADBEEF` the peer has expired.
    struct Expired {
        client: RtspClient,
        /// The description the session was set up from.
        sdp: Sdp,
        /// The expired session's receiving side, not read here.
        _session: RtspSession,
        /// The caller's requests the peer read after the expiry.
        seen: mpsc::Receiver<String>,
        peer: JoinHandle<()>,
    }

    impl Expired {
        fn end(self) {
            drop(self.client);
            self.peer.join().unwrap();
        }
    }

    fn expired() -> Expired {
        expired_over("")
    }

    /// [`expired`] for a client whose URL ends in `query`.
    fn expired_over(query: &str) -> Expired {
        let (url, seen, peer) = expiring_peer();
        let mut client = RtspClientBuilder::new(&format!("{url}{query}"))
            .unwrap()
            .keepalive_interval(Duration::from_millis(50))
            .connect()
            .unwrap();
        client.options().unwrap();
        let sdp = client.describe().unwrap();
        let session = client.setup_mp2t_auto(&sdp).unwrap();
        wait_for(scaled(Duration::from_secs(5)), || {
            (!client.is_session_alive()).then_some(())
        });
        Expired {
            client,
            sdp,
            _session: session,
            seen,
            peer,
        }
    }

    fn next_seen(seen: &mpsc::Receiver<String>) -> String {
        seen.recv_timeout(scaled(Duration::from_secs(5)))
            .expect("the peer reads a request")
    }

    fn names_a_session(request: &str) -> bool {
        request.to_ascii_lowercase().contains("\r\nsession:")
    }

    /// RFC 2326 section 11.3.5 (`454`): "the RTSP session identifier in
    /// the Session header is missing, invalid, or has timed out". Naming
    /// the session again earns the same answer, so the request that
    /// follows the ping's `454` names none.
    #[test]
    fn after_a_ping_is_answered_454_the_next_options_carries_no_session() {
        let mut x = expired();
        x.client
            .options()
            .expect("an OPTIONS that names no session");
        let request = next_seen(&x.seen);
        assert!(request.starts_with("OPTIONS "), "{request}");
        assert!(!names_a_session(&request), "{request}");
        x.end();
    }

    #[test]
    fn after_a_ping_is_answered_454_the_next_describe_carries_no_session() {
        let mut x = expired();
        x.client
            .describe()
            .expect("a DESCRIBE that names no session");
        let request = next_seen(&x.seen);
        assert!(request.starts_with("DESCRIBE "), "{request}");
        assert!(!names_a_session(&request), "{request}");
        x.end();
    }

    /// PLAY and PAUSE need a session: with the expired one forgotten they
    /// report that there is none, as before a SETUP, and write nothing.
    #[test]
    fn after_a_ping_is_answered_454_play_reports_no_session_without_a_request() {
        for first in ["play", "pause"] {
            let mut x = expired();
            let r = match first {
                "play" => x.client.play().map(|_| ()),
                _ => x.client.pause(),
            };
            match (first, &r) {
                (
                    "play",
                    Err(RtspError::BadResponse {
                        detail: "PLAY before SETUP",
                    }),
                )
                | (
                    "pause",
                    Err(RtspError::BadResponse {
                        detail: "PAUSE before SETUP",
                    }),
                ) => {}
                other => panic!("{other:?}"),
            }
            // With the session forgotten, a TEARDOWN has nothing to tear
            // down.
            x.client.teardown().unwrap();
            // The first request the peer reads after the ping is this one.
            x.client.options().unwrap();
            let request = next_seen(&x.seen);
            assert!(request.starts_with("OPTIONS "), "{first}: {request}");
            assert!(!names_a_session(&request), "{first}: {request}");
            x.end();
        }
    }

    /// Only the session that expired is forgotten: one a later SETUP makes
    /// on the same client is named by the requests that follow it.
    #[test]
    fn a_new_setup_after_an_expired_session_plays_under_its_own_id() {
        let mut x = expired();
        let _second = x.client.setup_mp2t_auto(&x.sdp).unwrap();
        x.client.play().expect("a PLAY in the new session");
        x.client.options().unwrap();
        let setup = next_seen(&x.seen);
        assert!(setup.starts_with("SETUP "), "{setup}");
        assert!(!names_a_session(&setup), "{setup}");
        for method in ["PLAY ", "OPTIONS "] {
            let request = next_seen(&x.seen);
            assert!(request.starts_with(method), "{request}");
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("\r\nsession: fresh\r\n"),
                "{request}"
            );
        }
        x.end();
    }

    /// A session set up after the expiry is a new session in everything the
    /// client keeps of one: its media are numbered from the first again
    /// (over TCP-interleaved the first asks for channels `0-1`), and the
    /// stream its PLAY reports is its own first media, not the expired
    /// session's.
    #[test]
    fn a_new_session_after_an_expired_one_starts_from_its_first_media() {
        let mut x = expired_over("?transport=tcp");
        x.sdp.media[0].control = Some("trackID=7".to_string());
        let _second = x.client.setup_mp2t_auto(&x.sdp).unwrap();
        let setup = next_seen(&x.seen);
        assert!(setup.starts_with("SETUP "), "{setup}");
        assert!(setup.contains("trackID=7 "), "{setup}");
        assert!(setup.contains("interleaved=0-1"), "{setup}");
        let info = x.client.play().expect("a PLAY in the new session");
        assert!(
            info.url
                .as_deref()
                .is_some_and(|url| url.ends_with("trackID=7")),
            "{info:?}"
        );
        assert_eq!(info.seq, Some(2));
        x.end();
    }
}
