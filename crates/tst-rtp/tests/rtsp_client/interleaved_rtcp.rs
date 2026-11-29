//! A sender report the server writes on interleaved channel 1 reaches
//! `RtpRecvTransport::rtcp_stats()`: the client's thread counts the frame into
//! the statistics cell the transport reports. The anchor follows the source
//! the application receives: the SSRC the receiver has taken, and before it
//! has taken one, the first sender's since the last PLAY.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tst_rtp::{RtpRecvTransport, RtspClient, SenderReport};

use crate::fixtures::raw_rtsp::scaled;
use crate::fixtures::raw_rtsp_server::{
    answer_describe_and_setup, cseq_of, method_of, read_request,
};
use crate::fixtures::rtp_packets::build_rtp_packet;

#[test]
fn a_sender_report_on_channel_1_reaches_rtcp_stats() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        answer_describe_and_setup(
            &mut sock,
            &mut leftover,
            "RTP/AVP/TCP;unicast;interleaved=0-1",
        );
        let req = read_request(&mut sock, &mut leftover);
        assert_eq!(method_of(&req), "PLAY", "unexpected request: {req}");
        let cseq = cseq_of(&req);
        sock.write_all(
            format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: DEADBEEF\r\n\r\n").as_bytes(),
        )
        .unwrap();
        let sr = SenderReport {
            ssrc: 0x1234_5678,
            ntp_timestamp: 0xE000_0000_8000_0000,
            rtp_timestamp: 90_000,
            sender_packet_count: 10,
            sender_octet_count: 1_880,
            report_blocks: vec![],
        }
        .encode()
        .unwrap();
        let mut frame = vec![b'$', 1];
        frame.extend_from_slice(&(sr.len() as u16).to_be_bytes());
        frame.extend_from_slice(&sr);
        sock.write_all(&frame).unwrap();
        // Hold the connection open until the client has read the frame.
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });

    let url = format!("rtsp://127.0.0.1:{port}/test?transport=tcp");
    let mut client = RtspClient::connect(&url).unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    let rx = session.into_recv_transport();
    client.play().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while rx.rtcp_stats().sr_packets_received == 0 {
        assert!(
            Instant::now() < deadline,
            "the channel-1 sender report never reached rtcp_stats()"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(rx.rtcp_stats().sr_packets_received, 1);
    done_tx.send(()).unwrap();
    drop(client);
    server.join().unwrap();
}

/// The SSRC the reporting server's first source sends from; each later
/// source's is one more.
const FIRST_SOURCE: u32 = 0x5EED_3000;

/// When the reporting server starts a new source.
enum NewSource {
    /// At every PLAY after the first (a server that draws a new SSRC at
    /// each PLAY).
    AtEveryPlay,
    /// When the test sends on this channel, with no request in between (a
    /// source that restarts mid-session).
    OnRestart(mpsc::Receiver<()>),
}

/// `data` as a `$` frame on interleaved channel `channel`.
fn interleaved(channel: u8, data: &[u8]) -> Vec<u8> {
    let mut frame = vec![b'$', channel];
    frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    frame.extend_from_slice(data);
    frame
}

/// A scripted server of one MPEG-TS track over TCP-interleaved. After
/// DESCRIBE and SETUP, while it plays, it sends one RTP packet of one TS
/// packet every 5 ms on channel 0, the TS packet's fifth byte the SSRC's low
/// byte, and behind every fifth packet a sender report of the same SSRC on
/// channel 1 whose NTP timestamp's middle 32 bits are that SSRC, so an
/// anchor names its source. It answers every request with `200` and ends at
/// TEARDOWN or the connection's end.
fn spawn_reporting_peer(new_source: NewSource) -> (u16, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = std::thread::spawn(move || {
        let (mut sock, _): (TcpStream, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        answer_describe_and_setup(
            &mut sock,
            &mut leftover,
            "RTP/AVP/TCP;unicast;interleaved=0-1",
        );
        sock.set_read_timeout(Some(Duration::from_millis(5)))
            .unwrap();
        let mut ts = [0xFFu8; 188];
        ts[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
        let (mut playing, mut plays, mut ssrc) = (false, 0u32, FIRST_SOURCE);
        let (mut seq, mut sent) = (0u16, 0u32);
        let mut chunk = [0u8; 4096];
        loop {
            if let NewSource::OnRestart(restart) = &new_source
                && restart.try_recv().is_ok()
            {
                ssrc += 1;
            }
            if playing {
                seq = seq.wrapping_add(1);
                sent += 1;
                ts[4] = ssrc as u8;
                let rtp_time = u32::from(seq) * 450;
                let rtp = build_rtp_packet(seq, rtp_time, ssrc, 33, false, &ts);
                let mut out = interleaved(0, &rtp);
                if sent % 5 == 0 {
                    let sr = SenderReport {
                        ssrc,
                        ntp_timestamp: u64::from(ssrc) << 16,
                        rtp_timestamp: rtp_time,
                        sender_packet_count: sent,
                        sender_octet_count: sent * 188,
                        report_blocks: vec![],
                    }
                    .encode()
                    .unwrap();
                    out.extend(interleaved(1, &sr));
                }
                if sock.write_all(&out).is_err() {
                    return;
                }
            }
            match sock.read(&mut chunk) {
                Ok(0) => return,
                Ok(n) => leftover.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return,
            }
            while let Some(pos) = leftover.windows(4).position(|w| w == b"\r\n\r\n") {
                let head: Vec<u8> = leftover.drain(..pos + 4).collect();
                let req = String::from_utf8_lossy(&head).into_owned();
                let method = method_of(&req).to_owned();
                if method == "PLAY" {
                    plays += 1;
                    if plays > 1 && matches!(new_source, NewSource::AtEveryPlay) {
                        ssrc += 1;
                    }
                }
                let reply = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: DEADBEEF\r\n\r\n",
                    cseq_of(&req)
                );
                if sock.write_all(reply.as_bytes()).is_err() {
                    return;
                }
                match method.as_str() {
                    "PLAY" => playing = true,
                    "PAUSE" => playing = false,
                    "TEARDOWN" => return,
                    _ => {}
                }
            }
        }
    });
    (port, peer)
}

/// Our client, set up on the reporting server at `port` over
/// TCP-interleaved and playing, and the session's MPEG-TS receiver.
fn playing_session(port: u16) -> (RtspClient, RtpRecvTransport) {
    let url = format!("rtsp://127.0.0.1:{port}/test?transport=tcp");
    let mut client = RtspClient::connect(&url).unwrap();
    let sdp = client.describe().unwrap();
    let t = client.setup_mp2t_auto(&sdp).unwrap().into_recv_transport();
    client.play().unwrap();
    (client, t)
}

/// The source the receiver's sender-report anchor names.
fn anchored(t: &RtpRecvTransport) -> Option<u32> {
    t.rtcp_stats().last_sr_anchor.map(|a| a.last_sr_ntp_mid)
}

/// Read `t` until `done` holds, given the tag of the bundle just read (the
/// SSRC's low byte; `None` when a read handed out nothing), within 5 s.
#[track_caller]
fn read_until(
    t: &mut RtpRecvTransport,
    what: &str,
    mut done: impl FnMut(&RtpRecvTransport, Option<u8>) -> bool,
) {
    let mut buf = vec![0u8; 65_536];
    let deadline = Instant::now() + scaled(Duration::from_secs(5));
    loop {
        let tag = match t.recv_timeout(&mut buf, Duration::from_millis(20)) {
            Ok(Some(_)) => Some(buf[4]),
            _ => None,
        };
        if done(t, tag) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "within 5 s: {what}; the anchor names {:x?}, {:?}",
            anchored(t),
            t.rtcp_stats()
        );
    }
}

/// Once the receiver has taken a source, the next sender report of that
/// source anchors. The report the client's thread was reading while the
/// receiver took it may have been weighed before, so two are awaited.
#[track_caller]
fn the_anchor_moves_to(t: &mut RtpRecvTransport, source: u32) {
    read_until(t, "the receiver takes the new source", |_, tag| {
        tag == Some(source as u8)
    });
    let reports = t.rtcp_stats().sr_packets_received;
    read_until(t, "two more sender reports", |t, _| {
        t.rtcp_stats().sr_packets_received >= reports + 2
    });
    assert_eq!(
        anchored(t),
        Some(source),
        "the anchor must name the new source"
    );
}

/// A server that starts a new source at a PLAY after a PAUSE: the anchor
/// moves to the new source with the data, instead of staying on the first
/// sender for the rest of the session.
#[test]
fn the_sender_report_anchor_moves_to_the_source_a_play_starts() {
    let (port, peer) = spawn_reporting_peer(NewSource::AtEveryPlay);
    let (mut client, mut t) = playing_session(port);
    read_until(&mut t, "the first source anchors", |t, _| {
        anchored(t) == Some(FIRST_SOURCE)
    });
    client.pause().unwrap();
    // The pause is the condition under test, not a synchronisation.
    std::thread::sleep(Duration::from_millis(100));
    client.play().unwrap();
    the_anchor_moves_to(&mut t, FIRST_SOURCE + 1);
    drop(client);
    peer.join().unwrap();
}

/// A source that restarts under a new SSRC with no PLAY: once the receiver
/// has taken the new source (after the old one's quiet second), the anchor
/// moves to it.
#[test]
fn the_sender_report_anchor_follows_a_restarted_source_once_the_receiver_takes_it() {
    let (restart, restarts) = mpsc::channel();
    let (port, peer) = spawn_reporting_peer(NewSource::OnRestart(restarts));
    let (client, mut t) = playing_session(port);
    read_until(&mut t, "the first source anchors", |t, _| {
        anchored(t) == Some(FIRST_SOURCE)
    });
    restart.send(()).unwrap();
    the_anchor_moves_to(&mut t, FIRST_SOURCE + 1);
    drop(client);
    peer.join().unwrap();
}

/// Before the receiver has taken any source, a PLAY lets the next sender
/// report anchor: against a server that starts a new source at the PLAY
/// after a PAUSE, the first report after the PLAY is the new source's and
/// anchors, though nothing has been read.
#[test]
fn a_play_lets_the_next_sender_report_anchor_before_the_receiver_has_read() {
    let (port, peer) = spawn_reporting_peer(NewSource::AtEveryPlay);
    let (mut client, t) = playing_session(port);
    let wait_for = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + scaled(Duration::from_secs(5));
        while !done() {
            assert!(
                Instant::now() < deadline,
                "within 5 s: {what}; the anchor names {:x?}, {:?}",
                anchored(&t),
                t.rtcp_stats()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait_for("the first source anchors", &|| {
        anchored(&t) == Some(FIRST_SOURCE)
    });
    client.pause().unwrap();
    client.play().unwrap();
    // Every report the server sent before the PAUSE's reply was counted
    // before `pause()` returned; the next one is the new source's.
    let reports = t.rtcp_stats().sr_packets_received;
    wait_for("one more sender report", &|| {
        t.rtcp_stats().sr_packets_received > reports
    });
    assert_eq!(
        anchored(&t),
        Some(FIRST_SOURCE + 1),
        "the first report after the PLAY must anchor"
    );
    drop(client);
    peer.join().unwrap();
}
