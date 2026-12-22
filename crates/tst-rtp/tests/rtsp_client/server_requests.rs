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

/// Notes whether a log line written anywhere in this process shows one of
/// [`SECRETS`]. Every level is taken.
struct SecretWatch;

/// What a redirect's location can carry that no text form may show: the
/// password and two query values, one under a key no redaction list names.
const SECRETS: [&str; 3] = ["pa55", "s3cret", "v4lue"];
static SECRET_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LINES_WATCHED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl tracing::field::Visit for SecretWatch {
    fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let text = format!("{value:?}");
        if SECRETS.iter().any(|secret| text.contains(secret)) {
            SECRET_LOGGED.store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

impl tracing::Subscriber for SecretWatch {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        LINES_WATCHED.fetch_add(1, std::sync::atomic::Ordering::Release);
        event.record(&mut SecretWatch);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// The location a server redirects to can carry a password and tokens under
/// any key. The caller reads it from the end reason, to connect to it: its
/// path and query whole, without the user name and password. No text form
/// shows more than the names of its keys: not the reason's `Debug`, not the
/// client's, not a log line.
#[test]
fn a_redirects_location_is_whole_for_the_caller_and_shown_nowhere() {
    use std::sync::atomic::Ordering;

    // The first subscriber of the process is the one that stays; no other
    // test of this binary sets one.
    tracing::subscriber::set_global_default(SecretWatch).expect("the log watch is installed");
    tracing::info!("the watch sees this line");
    assert!(LINES_WATCHED.load(Ordering::Acquire) > 0);

    const ANSWER: &str = "RTSP/1.0 200 OK\r\nCSeq: 3\r\n\r\n";
    let (url, peer) = scripted(|sock| {
        let mut leftover = Vec::new();
        answer_describe_and_setup(sock, &mut leftover, "RTP/AVP/TCP;unicast;interleaved=0-1");
        let play = read_request(sock, &mut leftover);
        answer_ok(sock, &play);
        sock.write_all(
            b"REDIRECT rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 3\r\n\
              Location: rtsp://u5er:pa55@other.example/x?channel=s3cret&key=v4lue\r\n\r\n",
        )
        .unwrap();
        let answer = read_reply(sock, ANSWER.len());
        // Reset under the client, so its thread logs a failed read too.
        crate::fixtures::raw_rtsp_server::force_reset(sock.try_clone().unwrap());
        answer
    });
    let mut client = RtspClient::connect(&url).unwrap();
    let sdp = client.describe().unwrap();
    let mut media = client.setup_mp2t_auto(&sdp).unwrap().into_recv_transport();
    media.set_recv_timeout(Some(scaled(Duration::from_secs(5))));
    client.play().unwrap();
    let mut buf = [0u8; 2048];
    let _ = media.recv_bytes(&mut buf);
    assert_eq!(peer.join().unwrap(), ANSWER);

    let reason = media.end_reason().expect("the redirect ended the session");
    assert_eq!(
        reason,
        EndReason::Redirected {
            location: Some("rtsp://other.example/x?channel=s3cret&key=v4lue".to_string())
        }
    );
    let shown = [
        format!("{reason:?}"),
        format!("{reason:#?}"),
        format!("{client:?}"),
    ];
    assert!(shown[0].contains("other.example"), "{}", shown[0]);
    assert!(shown[0].contains("channel="), "{}", shown[0]);
    for text in &shown {
        for secret in SECRETS {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }
    drop(client);
    drop(media);
    assert!(
        !SECRET_LOGGED.load(Ordering::Acquire),
        "a log line shows part of the location"
    );
}

/// How a UDP session ends for the client in [`rtcp_closed_after`].
#[derive(Clone, Copy)]
enum Ending {
    /// The server sends this request on the control connection.
    ServerRequest(&'static [u8]),
    /// The server answers the next keepalive ping `454`.
    PingAnswered454,
    /// The client sends TEARDOWN, which the server answers with this
    /// status.
    Teardown(&'static str),
}

/// What [`rtcp_closed_after`] found once the session's RTCP socket was
/// closed.
struct Ended {
    /// The receiver's end reason.
    reason: Option<EndReason>,
    /// The client's TEARDOWN result, for [`Ending::Teardown`].
    torn_down: Option<Result<(), tst_rtp::RtspError>>,
    /// Whether the receiver still handed out a packet sent after the end.
    media_after: bool,
}

/// What the scripted server of [`rtcp_closed_after`] did, read only when
/// the first receiver report does not come. Times count from the start of
/// the function.
#[derive(Default)]
struct ServerRecord {
    pings_answered: u32,
    last_ping: Option<Duration>,
    /// Why and when it returned, and so closed the control connection.
    returned: Option<(String, Duration)>,
}

/// Why [`rtcp_closed_after`] saw no first receiver report, as far as the
/// test can tell: whether the session or its control connection ended,
/// whether the client still holds its RTCP port, and whether a report comes
/// later. `ports` are the client's and the server's RTP and RTCP ports.
fn missing_report(
    media: &tst_rtp::RtpRecvTransport,
    server: &JoinHandle<()>,
    record: &std::sync::Mutex<ServerRecord>,
    server_rtcp: &std::net::UdpSocket,
    ports: [(u16, u16); 2],
) -> String {
    let [client_ports, server_ports] = ports;
    let end_reason = media.end_reason();
    let port_holder = match std::net::UdpSocket::bind(("0.0.0.0", client_ports.1)) {
        Ok(_) => "free: the client no longer holds it".to_string(),
        Err(e) => format!("not free: {e:?}"),
    };
    // The report after a missed one is due at most 11.25 s after the SETUP:
    // one that comes now says that a single report was lost.
    let later = std::time::Instant::now();
    server_rtcp
        .set_read_timeout(Some(Duration::from_millis(1_500)))
        .unwrap();
    let late_report = match server_rtcp.recv_from(&mut [0u8; 2048]) {
        Ok((len, from)) => format!("{len} bytes from {from} after {:?}", later.elapsed()),
        Err(e) => format!("none in {:?}: {e:?}", later.elapsed()),
    };
    let server_finished = server.is_finished();
    let record = record.lock().unwrap();
    let returned = match &record.returned {
        Some((why, at)) => format!("returned at {at:?}: {why}"),
        None if server_finished => "panicked".to_string(),
        None => "still running".to_string(),
    };
    format!(
        "end reason: {end_reason:?}\n\
         scripted server: {returned}; {} pings answered, the last at {:?}\n\
         client's RTCP port: {port_holder}\n\
         a later report: {late_report}\n\
         receiver reports the client read: {}\n\
         ports (RTP, RTCP): client {client_ports:?}, server {server_ports:?}",
        record.pings_answered,
        record.last_ping,
        media.rtcp_stats().rr_packets_received,
    )
}

/// A UDP session against a scripted server, ended as `ending` says once
/// the session's first receiver report has arrived.
///
/// The report first: it shows that the session was sending them. The
/// closed socket after: the port the client named for RTCP can be bound
/// again, and a closed socket reads no sender report and sends no receiver
/// report, however long one waits. Then one more media packet is sent: a
/// UDP session's receiver reads its own socket, which none of this closes.
fn rtcp_closed_after(ending: Ending) -> Ended {
    use std::net::UdpSocket;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use crate::fixtures::rtp_packets::build_rtp_packet;
    use crate::fixtures::wait_for;

    const ANSWER: &[u8] = b"RTSP/1.0 200 OK\r\nCSeq: 5\r\n\r\n";
    let begun = Instant::now();
    // A port pair is written lower port first.
    let (a, b) = (
        UdpSocket::bind("127.0.0.1:0").unwrap(),
        UdpSocket::bind("127.0.0.1:0").unwrap(),
    );
    let (server_rtp, server_rtcp) =
        if a.local_addr().unwrap().port() < b.local_addr().unwrap().port() {
            (a, b)
        } else {
            (b, a)
        };
    let server_ports = (
        server_rtp.local_addr().unwrap().port(),
        server_rtcp.local_addr().unwrap().port(),
    );
    let (ports_tx, client_ports) = std::sync::mpsc::channel::<(u16, u16)>();
    let (end_tx, end_now) = std::sync::mpsc::channel::<()>();
    let (request, expire, teardown) = match ending {
        Ending::ServerRequest(request) => (Some(request), false, "200 OK"),
        Ending::PingAnswered454 => (None, true, "200 OK"),
        Ending::Teardown(status) => (None, false, status),
    };
    let record = Arc::new(Mutex::new(ServerRecord::default()));
    let server_record = Arc::clone(&record);
    let (url, peer) = scripted(move |sock| {
        let returns = |why: String| {
            server_record.lock().unwrap().returned = Some((why, begun.elapsed()));
        };
        // Each message of the client, in order: its requests, and its one
        // reply to the server's request.
        let mut buf = Vec::new();
        let mut ending = false;
        sock.set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        loop {
            if !ending && end_now.try_recv().is_ok() {
                ending = true;
                if let Some(request) = request {
                    sock.write_all(request).unwrap();
                }
            }
            let end = match buf.windows(4).position(|w| w == b"\r\n\r\n") {
                Some(at) => at + 4,
                None => {
                    let mut chunk = [0u8; 4096];
                    match sock.read(&mut chunk) {
                        Ok(0) => return returns("the client closed".to_string()),
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(e) => return returns(format!("read: {e:?}")),
                    }
                    continue;
                }
            };
            let message: Vec<u8> = buf.drain(..end).collect();
            if message.starts_with(b"RTSP/") {
                assert_eq!(message, ANSWER, "{}", String::from_utf8_lossy(&message));
                continue;
            }
            let req = String::from_utf8_lossy(&message).into_owned();
            let cseq = cseq_of(&req);
            let reply = match method_of(&req) {
                "DESCRIBE" => format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{}",
                    SDP_BODY.len(),
                    String::from_utf8_lossy(SDP_BODY)
                ),
                "SETUP" => {
                    let client = req
                        .split("client_port=")
                        .nth(1)
                        .and_then(|p| p.split([';', '\r']).next())
                        .expect("a UDP SETUP names its client_port")
                        .to_string();
                    let (rtp, rtcp) = client.split_once('-').unwrap();
                    ports_tx
                        .send((rtp.parse().unwrap(), rtcp.parse().unwrap()))
                        .unwrap();
                    format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: DEADBEEF;timeout=60\r\n\
                         Transport: RTP/AVP;unicast;client_port={client};server_port={}-{}\r\n\r\n",
                        server_ports.0, server_ports.1
                    )
                }
                "TEARDOWN" => format!("RTSP/1.0 {teardown}\r\nCSeq: {cseq}\r\n\r\n"),
                "OPTIONS" | "GET_PARAMETER" if expire && ending => {
                    format!("RTSP/1.0 454 Session Not Found\r\nCSeq: {cseq}\r\n\r\n")
                }
                _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n"),
            };
            if let Err(e) = sock.write_all(reply.as_bytes()) {
                return returns(format!("write: {e:?}"));
            }
            if matches!(method_of(&req), "OPTIONS" | "GET_PARAMETER") {
                let mut record = server_record.lock().unwrap();
                record.pings_answered += 1;
                record.last_ping = Some(begun.elapsed());
            }
        }
    });
    let mut client =
        tst_rtp::RtspClientBuilder::new(&url.replace("transport=tcp", "transport=udp"))
            .unwrap()
            .keepalive_interval(Duration::from_millis(100))
            .connect()
            .unwrap();
    let sdp = client.describe().unwrap();
    let mut media = client.setup_mp2t_auto(&sdp).unwrap().into_recv_transport();
    media.set_recv_timeout(Some(scaled(Duration::from_secs(5))));
    client.play().unwrap();
    let (rtp_port, rtcp_port) = client_ports
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    // Media the receiver hands out: the session reports about its source.
    let mut buf = vec![0u8; 2048];
    let mut hand_out = |seq: u16, media: &mut tst_rtp::RtpRecvTransport| {
        let mut payload = [0u8; 188];
        payload[0] = 0x47;
        let packet = build_rtp_packet(
            seq,
            u32::from(seq) * 3_000,
            0x5150_00AA,
            33,
            false,
            &payload,
        );
        server_rtp
            .send_to(&packet, ("127.0.0.1", rtp_port))
            .unwrap();
        matches!(media.recv_bytes(&mut buf), Ok(188))
    };
    for seq in 1..=2 {
        assert!(hand_out(seq, &mut media));
    }
    server_rtcp
        .set_read_timeout(Some(scaled(Duration::from_secs(10))))
        .unwrap();
    let (_, from) = server_rtcp.recv_from(&mut [0u8; 2048]).unwrap_or_else(|e| {
        let failed_at = begun.elapsed();
        let why = missing_report(
            &media,
            &peer,
            &record,
            &server_rtcp,
            [(rtp_port, rtcp_port), server_ports],
        );
        panic!("the session's first receiver report: {e:?} at {failed_at:?}\n{why}")
    });
    assert_eq!(from.port(), rtcp_port);

    let torn_down = match ending {
        Ending::Teardown(_) => Some(client.teardown()),
        _ => {
            end_tx.send(()).unwrap();
            None
        }
    };
    let _held = wait_for(scaled(Duration::from_secs(5)), || {
        UdpSocket::bind(("0.0.0.0", rtcp_port)).ok()
    });
    let reason = media.end_reason();
    let media_after = hand_out(3, &mut media);
    drop(client);
    peer.join().unwrap();
    Ended {
        reason,
        torn_down,
        media_after,
    }
}

/// A `REDIRECT` ends a UDP session's RTCP with the session: the client's
/// thread closes the socket it read the server's reports on and sent its
/// receiver reports from.
#[test]
fn a_redirect_stops_a_udp_sessions_rtcp() {
    let ended = rtcp_closed_after(Ending::ServerRequest(
        b"REDIRECT rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 5\r\n\
          Location: rtsp://other.invalid/test\r\n\r\n",
    ));
    assert_eq!(
        ended.reason,
        Some(EndReason::Redirected {
            location: Some("rtsp://other.invalid/test".to_string())
        })
    );
}

/// The server's teardown notice does the same, on a connection the server
/// keeps open.
#[test]
fn a_teardown_notice_stops_a_udp_sessions_rtcp() {
    let ended = rtcp_closed_after(Ending::ServerRequest(
        b"ANNOUNCE rtsp://127.0.0.1/test RTSP/1.0\r\nCSeq: 5\r\n\
          Notice: 5402 \"Server-Initiated TEARDOWN\"\r\nSession: DEADBEEF\r\n\r\n",
    ));
    assert_eq!(ended.reason, Some(EndReason::CleanTeardown));
}

/// A session the server expired sends it no more receiver reports: the
/// ping's `454` closes the session's RTCP socket. The media socket is the
/// receiver's own and stays: a packet that still comes is handed out.
#[test]
fn a_pings_454_stops_a_udp_sessions_rtcp_and_leaves_its_media() {
    let ended = rtcp_closed_after(Ending::PingAnswered454);
    assert_eq!(ended.reason, Some(EndReason::SessionExpired));
    assert!(ended.media_after);
}

/// A TEARDOWN ends the session for the client whatever the server answers:
/// after a refused one no receiver report goes out for a session the
/// client can no longer name.
#[test]
fn a_refused_teardown_stops_a_udp_sessions_rtcp() {
    let ended = rtcp_closed_after(Ending::Teardown("500 Internal Server Error"));
    assert!(
        matches!(
            &ended.torn_down,
            Some(Err(tst_rtp::RtspError::Protocol { code: 500, .. }))
        ),
        "{:?}",
        ended.torn_down
    );
    assert_eq!(ended.reason, None);
    assert!(ended.media_after);
}
