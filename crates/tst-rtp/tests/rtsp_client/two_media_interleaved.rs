//! A pull of several media over TCP-interleaved: each media's SETUP asks
//! for a channel pair of its own (RFC 2326 §10.12, "interleaved=" names
//! the channels of one stream), and each receiver gets its own media. A
//! scripted peer answers each SETUP as the test says and, after a PLAY,
//! sends each media of the PLAY's session on the channel pair its reply
//! named.

use std::io::Write;
use std::net::TcpListener;
use std::sync::mpsc;

use tst_core::transport::RecvTransport;
use tst_rtp::{RtpRecvTransport, RtspClient, RtspError, RtspSession, Sdp};

use crate::fixtures::raw_rtsp::try_header;
use crate::fixtures::raw_rtsp_server::{cseq_of, method_of};
use crate::fixtures::rtp_packets::build_rtp_packet;
use crate::setup_reply::next_request;

/// Five MPEG-TS media, `trackID=0` to `trackID=4`.
const SDP: &[u8] = b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\n\
    m=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n\
    m=video 0 RTP/AVP 33\r\na=control:trackID=1\r\n\
    m=video 0 RTP/AVP 33\r\na=control:trackID=2\r\n\
    m=video 0 RTP/AVP 33\r\na=control:trackID=3\r\n\
    m=video 0 RTP/AVP 33\r\na=control:trackID=4\r\n";

/// How the peer answers one SETUP.
#[derive(Clone, Copy)]
struct Answer {
    /// The channel pair the reply names; `None`: the pair asked for.
    pair: Option<(u8, u8)>,
    session: &'static str,
}

/// The pair asked for, in session `S1`.
const AS_ASKED: Answer = Answer {
    pair: None,
    session: "S1",
};

/// What the peer tells the test.
struct Peer {
    port: u16,
    /// Every request the peer reads, in order.
    requests: mpsc::Receiver<String>,
}

impl Peer {
    /// The `interleaved=` pair of every SETUP read so far, in order.
    fn setups_asked(&self) -> Vec<String> {
        self.requests
            .try_iter()
            .filter(|r| method_of(r) == "SETUP")
            .map(|r| {
                try_header(&r, "transport")
                    .and_then(|t| t.split(';').find_map(|p| p.strip_prefix("interleaved=")))
                    .unwrap_or("none")
                    .to_string()
            })
            .collect()
    }
}

/// The marker byte of media `trackID=N` in `uri`: `b'0' + N`.
fn marker_of(uri: &str) -> u8 {
    let n = uri.rsplit("trackID=").next().unwrap();
    b'0' + n.parse::<u8>().unwrap()
}

/// A peer that answers the n-th SETUP with `answers[n]` (the last one for
/// every later SETUP) and with `Transport: RTP/AVP/TCP;unicast;interleaved=`
/// that answer's pair, the n-th TEARDOWN with `teardowns[n]` (the last one
/// for every later TEARDOWN), and every other request `200 OK`. After each
/// PLAY it sends three RTP packets of each media of the PLAY's session, on
/// the RTP channel its SETUP reply named: one TS packet each, whose second
/// byte is the media's marker ([`marker_of`]), its SSRC the marker too.
fn peer(answers: Vec<Answer>, teardowns: Vec<&'static str>) -> Peer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (req_tx, requests) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        // (session, RTP channel, marker) of each SETUP answered.
        let mut media: Vec<(&str, u8, u8)> = Vec::new();
        let (mut setups, mut teardowns_read) = (0, 0);
        while let Some(req) = next_request(&mut sock, &mut leftover) {
            let cseq = cseq_of(&req);
            let method = method_of(&req).to_string();
            let mut out = match method.as_str() {
                "SETUP" => {
                    let answer = answers[setups.min(answers.len() - 1)];
                    setups += 1;
                    let asked = try_header(&req, "transport")
                        .and_then(|t| t.split(';').find_map(|p| p.strip_prefix("interleaved=")))
                        .and_then(|p| p.split_once('-'))
                        .map(|(a, b)| (a.parse::<u8>().unwrap(), b.parse::<u8>().unwrap()))
                        .expect("a SETUP over TCP names its channel pair");
                    let (rtp, rtcp) = answer.pair.unwrap_or(asked);
                    let uri = req.split_whitespace().nth(1).unwrap();
                    media.push((answer.session, rtp, marker_of(uri)));
                    format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: {};timeout=60\r\n\
                         Transport: RTP/AVP/TCP;unicast;interleaved={rtp}-{rtcp}\r\n\r\n",
                        answer.session
                    )
                }
                "TEARDOWN" => {
                    let status = teardowns[teardowns_read.min(teardowns.len() - 1)];
                    teardowns_read += 1;
                    format!("RTSP/1.0 {status}\r\nCSeq: {cseq}\r\n\r\n")
                }
                _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n"),
            }
            .into_bytes();
            if method == "PLAY" {
                let session = try_header(&req, "session").unwrap_or_default().to_string();
                for seq in 1..=3u16 {
                    for (_, channel, marker) in media.iter().filter(|(s, ..)| *s == session) {
                        let mut ts = [0u8; 188];
                        ts[0] = 0x47;
                        ts[1] = *marker;
                        let packet = build_rtp_packet(
                            seq,
                            u32::from(seq) * 3000,
                            u32::from(*marker),
                            33,
                            false,
                            &ts,
                        );
                        out.extend_from_slice(&[b'$', *channel]);
                        out.extend_from_slice(&(packet.len() as u16).to_be_bytes());
                        out.extend_from_slice(&packet);
                    }
                }
            }
            let _ = req_tx.send(req);
            if sock.write_all(&out).is_err() {
                return;
            }
        }
    });
    Peer { port, requests }
}

/// A client of `peer` over TCP-interleaved, and the SDP's five media.
fn client_of(peer: &Peer) -> (RtspClient, Sdp) {
    let client = RtspClient::connect(&format!(
        "rtsp://127.0.0.1:{}/live?transport=tcp&recv_timeout=5000",
        peer.port
    ))
    .unwrap();
    (client, Sdp::parse(SDP).unwrap())
}

/// Sets up media `n` of `sdp`.
fn set_up(client: &mut RtspClient, sdp: &Sdp, n: usize) -> Result<RtspSession, RtspError> {
    client.setup(&sdp.media[n])
}

/// The markers of the next `n` TS packets `transport` hands out (`b'?'`
/// for one that does not come within its receive timeout).
fn markers(transport: &mut RtpRecvTransport, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; transport.max_payload()];
    (0..n)
        .map(|_| match transport.recv_bytes(&mut buf) {
            Ok(188) => buf[1],
            Ok(len) => panic!("unexpected payload of {len} bytes"),
            Err(_) => b'?',
        })
        .collect()
}

/// A video and a second track over one connection: the SETUPs ask for
/// `interleaved=0-1` and `interleaved=2-3`, and after one aggregate PLAY
/// each receiver gets its own media.
#[test]
fn a_two_media_pull_over_tcp_receives_both() {
    let peer = peer(vec![AS_ASKED], vec!["200 OK"]);
    let (mut client, sdp) = client_of(&peer);
    let mut first = set_up(&mut client, &sdp, 0).unwrap().into_recv_transport();
    let mut second = set_up(&mut client, &sdp, 1).unwrap().into_recv_transport();
    client.play().unwrap();
    assert_eq!(markers(&mut first, 3), b"000");
    assert_eq!(markers(&mut second, 3), b"111");
    assert_eq!(peer.setups_asked(), ["0-1", "2-3"]);
}

/// A second SETUP of a media asks for its own pair again, and the reply
/// replaces the route: the new session object receives.
#[test]
fn a_second_setup_of_the_same_media_replaces_its_route() {
    let peer = peer(vec![AS_ASKED], vec!["200 OK"]);
    let (mut client, sdp) = client_of(&peer);
    let _first = set_up(&mut client, &sdp, 0).unwrap();
    let mut second = set_up(&mut client, &sdp, 1).unwrap().into_recv_transport();
    let mut again = set_up(&mut client, &sdp, 0).unwrap().into_recv_transport();
    client.play().unwrap();
    assert_eq!(markers(&mut again, 3), b"000");
    assert_eq!(markers(&mut second, 3), b"111");
    assert_eq!(peer.setups_asked(), ["0-1", "2-3", "0-1"]);
}

/// A connection holds four channel pairs: a fifth media over
/// TCP-interleaved is refused before its SETUP is written, and the four
/// play on.
#[test]
fn a_fifth_media_is_refused_before_it_is_written() {
    let peer = peer(vec![AS_ASKED], vec!["200 OK"]);
    let (mut client, sdp) = client_of(&peer);
    let mut sessions: Vec<RtpRecvTransport> = (0..4)
        .map(|n| set_up(&mut client, &sdp, n).unwrap().into_recv_transport())
        .collect();
    let fifth = set_up(&mut client, &sdp, 4);
    assert!(
        matches!(fifth, Err(RtspError::UnsupportedTransport)),
        "{:?}",
        fifth.as_ref().err()
    );
    client.play().unwrap();
    for (n, transport) in sessions.iter_mut().enumerate() {
        assert_eq!(markers(transport, 1), [b'0' + n as u8]);
    }
    assert_eq!(peer.setups_asked(), ["0-1", "2-3", "4-5", "6-7"]);
}

/// A server that answers the second media's SETUP with the first media's
/// channels: the reply is refused, and the first media keeps receiving.
#[test]
fn a_second_media_reply_naming_the_first_channels_is_refused() {
    let peer = peer(
        vec![
            AS_ASKED,
            Answer {
                pair: Some((0, 1)),
                session: "S1",
            },
        ],
        vec!["200 OK"],
    );
    let (mut client, sdp) = client_of(&peer);
    let mut first = set_up(&mut client, &sdp, 0).unwrap().into_recv_transport();
    let second = set_up(&mut client, &sdp, 1);
    assert!(
        matches!(second, Err(RtspError::BadResponse { .. })),
        "{:?}",
        second.as_ref().err()
    );
    client.play().unwrap();
    // The peer sends the second media on channel 0 too, with its own SSRC:
    // the first media's receiver keeps the source it takes first.
    assert_eq!(markers(&mut first, 3), b"000");
}

/// A server that answers the second media's SETUP with another session:
/// the reply is refused, that session is torn down, and the first media
/// plays on in its own.
#[test]
fn a_second_media_reply_naming_another_session_is_refused() {
    let peer = peer(
        vec![
            AS_ASKED,
            Answer {
                pair: None,
                session: "S2",
            },
        ],
        vec!["200 OK"],
    );
    let (mut client, sdp) = client_of(&peer);
    let mut first = set_up(&mut client, &sdp, 0).unwrap().into_recv_transport();
    let second = set_up(&mut client, &sdp, 1);
    assert!(
        matches!(second, Err(RtspError::BadResponse { .. })),
        "{:?}",
        second.as_ref().err()
    );
    client.play().unwrap();
    assert_eq!(markers(&mut first, 3), b"000");
    let methods: Vec<(String, Option<String>)> = peer
        .requests
        .try_iter()
        .map(|r| {
            (
                method_of(&r).to_string(),
                try_header(&r, "session").map(str::to_string),
            )
        })
        .collect();
    let teardown = ("TEARDOWN".to_string(), Some("S2".to_string()));
    let play = ("PLAY".to_string(), Some("S1".to_string()));
    assert!(methods.contains(&teardown), "{methods:?}");
    assert!(methods.contains(&play), "{methods:?}");
}

/// After a TEARDOWN the next session's media are numbered anew: set up in
/// the other order, they ask for `0-1` and `2-3` again, and both receive,
/// also when the server names their pairs the other way round (from a
/// counter of its own). The same when the server refused the TEARDOWN:
/// the client has ended its session all the same.
#[test]
fn a_teardown_then_a_new_two_media_setup_works() {
    for status in ["200 OK", "500 Internal Server Error"] {
        let peer = peer(
            vec![
                AS_ASKED,
                AS_ASKED,
                Answer {
                    pair: Some((2, 3)),
                    session: "S2",
                },
                Answer {
                    pair: Some((0, 1)),
                    session: "S2",
                },
            ],
            vec![status],
        );
        let (mut client, sdp) = client_of(&peer);
        let first = set_up(&mut client, &sdp, 0).unwrap();
        let second = set_up(&mut client, &sdp, 1).unwrap();
        let torn_down = client.teardown();
        assert_eq!(
            torn_down.is_ok(),
            status == "200 OK",
            "{status}: {torn_down:?}"
        );
        drop((first, second));
        let mut one = set_up(&mut client, &sdp, 1)
            .map_err(|e| format!("{status}: {e:?}"))
            .unwrap()
            .into_recv_transport();
        let mut zero = set_up(&mut client, &sdp, 0)
            .map_err(|e| format!("{status}: {e:?}"))
            .unwrap()
            .into_recv_transport();
        client.play().unwrap();
        assert_eq!(markers(&mut one, 3), b"111", "{status}");
        assert_eq!(markers(&mut zero, 3), b"000", "{status}");
        assert_eq!(
            peer.setups_asked(),
            ["0-1", "2-3", "0-1", "2-3"],
            "{status}"
        );
    }
}

/// The four pairs bound TCP-interleaved only: over UDP a fifth media is
/// set up as any other.
#[test]
fn a_fifth_media_over_udp_is_set_up() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (req_tx, requests) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        while let Some(req) = next_request(&mut sock, &mut leftover) {
            let cseq = cseq_of(&req);
            let reply = if method_of(&req) == "SETUP" {
                let transport = try_header(&req, "transport").unwrap_or_default();
                format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: U1;timeout=60\r\n\
                     Transport: {transport};server_port=6970-6971\r\n\r\n"
                )
            } else {
                format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n")
            };
            let _ = req_tx.send(req);
            if sock.write_all(reply.as_bytes()).is_err() {
                return;
            }
        }
    });
    let mut client =
        RtspClient::connect(&format!("rtsp://127.0.0.1:{port}/live?transport=udp")).unwrap();
    let sdp = Sdp::parse(SDP).unwrap();
    let sessions: Vec<RtspSession> = (0..5)
        .map(|n| {
            client
                .setup(&sdp.media[n])
                .map_err(|e| format!("media {n}: {e:?}"))
                .unwrap()
        })
        .collect();
    assert_eq!(sessions.len(), 5);
    // The peer passes each request on before it answers it.
    let setups = requests
        .try_iter()
        .filter(|r| method_of(r) == "SETUP")
        .count();
    assert_eq!(setups, 5);
}

/// One media's receiver ending, by its close or its drop, is that
/// receiver's own affair: the other media's receiver reads nothing of it,
/// goes on receiving, and at the session's TEARDOWN reads the end of
/// stream a clean teardown is.
#[test]
fn one_medias_receiver_closing_changes_nothing_the_other_reads() {
    use tst_core::transport::{EndReason, TransportError};

    for how in ["drop", "close"] {
        let peer = peer(vec![AS_ASKED], vec!["200 OK"]);
        let (mut client, sdp) = client_of(&peer);
        let mut zero = set_up(&mut client, &sdp, 0).unwrap().into_recv_transport();
        let mut one = set_up(&mut client, &sdp, 1).unwrap().into_recv_transport();
        client.play().unwrap();
        assert_eq!(markers(&mut zero, 1), b"0", "{how}");
        assert_eq!(markers(&mut one, 1), b"1", "{how}");
        let closed = match how {
            "drop" => {
                drop(zero);
                None
            }
            _ => {
                zero.close();
                assert_eq!(zero.end_reason(), Some(EndReason::Cancelled));
                Some(zero)
            }
        };
        assert_eq!(one.end_reason(), None, "{how}");
        assert_eq!(markers(&mut one, 2), b"11", "{how}");

        client.teardown().unwrap();
        let mut buf = vec![0u8; one.max_payload()];
        let end = one.recv_bytes(&mut buf);
        assert!(matches!(end, Err(TransportError::Closed)), "{how}: {end:?}");
        assert_eq!(one.end_reason(), Some(EndReason::CleanTeardown), "{how}");
        // The receiver that closed itself keeps its own reason.
        if let Some(zero) = closed {
            assert_eq!(zero.end_reason(), Some(EndReason::Cancelled), "{how}");
        }
    }
}

/// The client's own end is every media's: after one receiver has closed
/// itself, dropping the client still reads as the cancel on the other.
#[test]
fn a_dropped_client_reads_as_the_cancel_on_every_media_left() {
    use tst_core::transport::{EndReason, TransportError};

    let peer = peer(vec![AS_ASKED], vec!["200 OK"]);
    let (mut client, sdp) = client_of(&peer);
    let zero = set_up(&mut client, &sdp, 0).unwrap().into_recv_transport();
    let mut one = set_up(&mut client, &sdp, 1).unwrap().into_recv_transport();
    let mut two = set_up(&mut client, &sdp, 2).unwrap().into_recv_transport();
    client.play().unwrap();
    assert_eq!(markers(&mut one, 3), b"111");
    drop(zero);
    drop(client);
    for (name, media) in [("one", &mut one), ("two", &mut two)] {
        let mut buf = vec![0u8; media.max_payload()];
        // What was queued is handed out first.
        let end = loop {
            match media.recv_bytes(&mut buf) {
                Ok(_) => {}
                Err(e) => break e,
            }
        };
        assert!(
            matches!(end, TransportError::ExplicitClose),
            "{name}: {end:?}"
        );
        assert_eq!(media.end_reason(), Some(EndReason::Cancelled), "{name}");
    }
}

/// A session the client has given up, with a TEARDOWN the server refused,
/// leaves its receivers nothing to wait for once the next session starts:
/// at that session's first accepted SETUP the earlier session ends for
/// them as the client's cancel, every media's, also the one whose route
/// the new session does not use. They read the cancel on every call, as
/// after a client's drop, and keep that reason when the client is dropped.
#[test]
fn the_next_sessions_start_ends_the_receivers_of_a_session_given_up_as_a_cancel() {
    use tst_core::transport::{EndReason, TransportError};

    let peer = peer(
        vec![
            AS_ASKED,
            AS_ASKED,
            Answer {
                pair: None,
                session: "S2",
            },
        ],
        vec!["500 Internal Server Error"],
    );
    let (mut client, sdp) = client_of(&peer);
    let mut zero = set_up(&mut client, &sdp, 0).unwrap().into_recv_transport();
    let mut one = set_up(&mut client, &sdp, 1).unwrap().into_recv_transport();
    client.play().unwrap();
    assert_eq!(markers(&mut zero, 3), b"000");
    assert_eq!(markers(&mut one, 3), b"111");
    assert!(client.teardown().is_err());
    assert_eq!(
        zero.end_reason(),
        None,
        "a refused TEARDOWN records nothing"
    );

    // The new session sets up one media, on the first route.
    let mut next = set_up(&mut client, &sdp, 2).unwrap().into_recv_transport();
    for (name, old) in [("zero", &mut zero), ("one", &mut one)] {
        let mut buf = vec![0u8; old.max_payload()];
        for call in 0..2 {
            let end = old.recv_bytes(&mut buf);
            assert!(
                matches!(end, Err(TransportError::ExplicitClose)),
                "{name}, call {call}: {end:?}"
            );
        }
        assert_eq!(old.end_reason(), Some(EndReason::Cancelled), "{name}");
    }
    client.play().unwrap();
    assert_eq!(markers(&mut next, 3), b"222");
    assert_eq!(next.end_reason(), None);
    drop(client);
    assert_eq!(zero.end_reason(), Some(EndReason::Cancelled));
    assert_eq!(one.end_reason(), Some(EndReason::Cancelled));
}

/// One role per connection: a client that held a play session announces
/// nothing afterwards, also once that session is torn down and the server
/// keeps the connection. The ANNOUNCE is refused before it is written, so
/// a publisher's session is always its client's first and only one, and
/// the end reason and liveness a push reads are that session's own.
#[test]
fn a_client_that_played_is_refused_an_announce_also_after_its_teardown() {
    let peer = peer(vec![AS_ASKED], vec!["200 OK"]);
    let (mut client, sdp) = client_of(&peer);
    let played = set_up(&mut client, &sdp, 0).unwrap();
    client.teardown().unwrap();
    drop(played);
    let announced = client.announce(&tst_rtp::PushDescription::Mp2t);
    assert!(
        matches!(&announced, Err(RtspError::NotAllowed { .. })),
        "{announced:?}"
    );
    // The peer answers every request, and has read each one the client
    // has an answer to.
    client.options().unwrap();
    let methods: Vec<String> = peer
        .requests
        .try_iter()
        .map(|r| method_of(&r).to_string())
        .collect();
    assert_eq!(methods, ["SETUP", "TEARDOWN", "OPTIONS"]);
}
