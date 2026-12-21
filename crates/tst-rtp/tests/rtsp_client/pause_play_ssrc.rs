//! A pull resumed by PAUSE then PLAY loses no media to the MPEG-TS
//! receiver's one-source-at-a-time latch.
//!
//! - Our server keeps one SSRC per reader session across every PLAY
//!   (RFC 3550 §8: a source's SSRC changes only on a collision or a
//!   restart).
//! - Each PLAY our client sends arms one SSRC switch in its receivers, so a
//!   server that draws a new SSRC at every PLAY loses nothing either.
//! - A UDP session's receiver takes one SSRC at a time while it is pinned
//!   to its server's address (the default); there a PLAY's switch is taken
//!   only by a packet whose sequence number is in a small window from the
//!   `seq=` the PLAY reply's `RTP-Info` names, so another stream from the
//!   server's address cannot take the session at a resume; with
//!   `RtspMediaSource::Any` it takes every SSRC.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::fixtures::raw_rtsp::scaled;
use crate::fixtures::raw_rtsp_server::{SDP_BODY, cseq_of, method_of, read_request};
use crate::fixtures::rtp_packets::build_rtp_packet;
use crate::fixtures::rtsp_loopback_server::extract_client_port;
use tst_rtp::{
    RtpRecvTransport, RtpStats, RtpStatsHandle, RtspClient, RtspClientBuilder, RtspMediaSource,
};

/// Read `t` on a thread until `stop` is set; send the instant of every
/// bundle it hands out, with the bundle's fifth byte (the scripted peer
/// writes its SSRC's low byte there). While `reading` is clear the thread
/// calls no receive (an application that stopped consuming).
fn arrivals(
    mut t: RtpRecvTransport,
    stop: Arc<AtomicBool>,
    reading: Arc<AtomicBool>,
) -> (mpsc::Receiver<(Instant, u8)>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut buf = vec![0u8; 65_536];
        while !stop.load(Ordering::Relaxed) {
            if !reading.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            if let Ok(Some(_)) = t.recv_timeout(&mut buf, Duration::from_millis(50)) {
                let _ = tx.send((Instant::now(), buf[4]));
            }
        }
    });
    (rx, reader)
}

/// With media flowing to `client`'s session: PAUSE, 100 ms, PLAY. Returns
/// how long after the resume the first bundle arrived.
fn resume_delay(client: &mut RtspClient, arrivals: &mpsc::Receiver<(Instant, u8)>) -> Duration {
    arrivals
        .recv_timeout(scaled(Duration::from_secs(5)))
        .expect("media before the pause");
    client.pause().unwrap();
    // The pause is the condition under test, not a synchronisation.
    std::thread::sleep(Duration::from_millis(100));
    let resume = Instant::now();
    client.play().unwrap();
    let deadline = resume + scaled(Duration::from_secs(5));
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("no media within 5 s of the resume");
        let (at, _) = arrivals
            .recv_timeout(left)
            .expect("no media within 5 s of the resume");
        if at >= resume {
            return at - resume;
        }
    }
}

#[track_caller]
fn assert_resumed_whole(delay: Duration, stats: &RtpStatsHandle) {
    assert!(
        delay < scaled(Duration::from_millis(200)),
        "the first media after the resume came {delay:?} later"
    );
    assert_eq!(
        stats.stats().ssrc_rejected,
        0,
        "no packet may be refused after the resume"
    );
}

/// A mount of our server that a thread feeds one IDR access unit every
/// 5 ms (a live source's pace) until `stop` is set.
#[cfg(feature = "rtsp-server")]
fn fed_server(stop: Arc<AtomicBool>) -> (tst_rtp::RtspServer, u16, JoinHandle<()>) {
    use crate::fixtures::raw_rtsp::make_muxer_cfg;
    use tst_core::mpegts::common::Pts90khz;

    let server = tst_rtp::RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let pusher = std::thread::spawn(move || {
        let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 0xAA];
        let mut i = 0;
        while !stop.load(Ordering::Relaxed) {
            let _ = mount.push_video(&nal, Pts90khz::new(i * 3000), true);
            i += 1;
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    (server, port, pusher)
}

#[cfg(feature = "rtsp-server")]
fn pause_and_play_against_our_server(transport: &str) {
    let stop = Arc::new(AtomicBool::new(false));
    let (server, port, pusher) = fed_server(stop.clone());
    let url = format!("rtsp://127.0.0.1:{port}/live?transport={transport}");
    let mut client = RtspClient::connect(&url).unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    let t = session.into_recv_transport();
    let stats = t.stats_handle();
    client.play().unwrap();
    let (rx, reader) = arrivals(t, stop.clone(), Arc::new(AtomicBool::new(true)));
    let delay = resume_delay(&mut client, &rx);
    stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    pusher.join().unwrap();
    assert_resumed_whole(delay, &stats);
    drop(client);
    server.stop().ok();
}

/// Our client pulls our server over TCP-interleaved, pauses and plays
/// again: the media is back at once and nothing is refused.
#[cfg(feature = "rtsp-server")]
#[test]
fn a_resumed_interleaved_pull_from_our_server_loses_nothing() {
    pause_and_play_against_our_server("tcp");
}

/// The same over UDP.
#[cfg(feature = "rtsp-server")]
#[test]
fn a_resumed_udp_pull_from_our_server_loses_nothing() {
    pause_and_play_against_our_server("udp");
}

/// One request head out of `leftover`, if a whole one is there.
fn take_request(leftover: &mut Vec<u8>) -> Option<String> {
    let pos = leftover.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head: Vec<u8> = leftover.drain(..pos + 4).collect();
    Some(String::from_utf8_lossy(&head).into_owned())
}

/// A scripted server that draws a new SSRC at every PLAY (as our 0.10.0
/// server did): after DESCRIBE and SETUP it sends one RTP packet of one TS
/// packet every 5 ms while playing, interleaved on the control connection
/// or by UDP to the client's port, and answers PLAY, PAUSE and every other
/// request with `200`; it ends at TEARDOWN or the connection's end, and
/// says on standard error which write or read ended it otherwise. The TS
/// packet's fifth byte is the SSRC's low byte. A PLAY that arrives while
/// it plays gets one more packet of the old SSRC before its reply (the old
/// source's last packet, sent after the client wrote its PLAY). Over UDP a
/// PLAY's reply names the new source's first sequence number in
/// `RTP-Info` (RFC 2326 §12.33); over TCP-interleaved it names none.
fn spawn_ssrc_per_play_peer(udp: bool) -> (u16, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = std::thread::spawn(move || {
        let (mut sock, _): (TcpStream, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        let req = read_request(&mut sock, &mut leftover);
        assert_eq!(method_of(&req), "DESCRIBE", "unexpected request: {req}");
        let mut describe = format!(
            "RTSP/1.0 200 OK\r\nCSeq: {}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n",
            cseq_of(&req),
            SDP_BODY.len()
        )
        .into_bytes();
        describe.extend_from_slice(SDP_BODY);
        sock.write_all(&describe).unwrap();
        let req = read_request(&mut sock, &mut leftover);
        assert_eq!(method_of(&req), "SETUP", "unexpected request: {req}");
        let media = if udp {
            let client_port = extract_client_port(&req).expect("SETUP carries client_port=");
            sock.write_all(
                format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: DEADBEEF;timeout=60\r\n\
                     Transport: RTP/AVP;unicast;client_port={client_port}-{};server_port=6970-6971\r\n\r\n",
                    cseq_of(&req),
                    client_port + 1
                )
                .as_bytes(),
            )
            .unwrap();
            Some((UdpSocket::bind("127.0.0.1:0").unwrap(), client_port))
        } else {
            sock.write_all(
                format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: DEADBEEF;timeout=60\r\n\
                     Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n",
                    cseq_of(&req)
                )
                .as_bytes(),
            )
            .unwrap();
            None
        };
        sock.set_read_timeout(Some(Duration::from_millis(5)))
            .unwrap();
        let mut ts = [0xFFu8; 188];
        ts[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
        let (mut playing, mut ssrc, mut seq) = (false, 0x5EED_1000u32, 0u16);
        let mut chunk = [0u8; 4096];
        loop {
            if playing {
                seq = seq.wrapping_add(1);
                ts[4] = ssrc as u8;
                let pkt = build_rtp_packet(seq, u32::from(seq) * 3000, ssrc, 33, false, &ts);
                match &media {
                    Some((udp_sock, client_port)) => {
                        let _ = udp_sock.send_to(&pkt, ("127.0.0.1", *client_port));
                    }
                    None => {
                        let mut frame = vec![b'$', 0];
                        frame.extend_from_slice(&(pkt.len() as u16).to_be_bytes());
                        frame.extend_from_slice(&pkt);
                        if let Err(e) = sock.write_all(&frame) {
                            eprintln!("the scripted server ends: a media write failed: {e}");
                            return;
                        }
                    }
                }
            }
            match sock.read(&mut chunk) {
                Ok(0) => {
                    eprintln!("the scripted server ends: the client closed");
                    return;
                }
                Ok(n) => leftover.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => {
                    eprintln!("the scripted server ends: a read failed: {e}");
                    return;
                }
            }
            while let Some(req) = take_request(&mut leftover) {
                let method = method_of(&req).to_owned();
                if method == "PLAY" && playing && media.is_none() {
                    seq = seq.wrapping_add(1);
                    ts[4] = ssrc as u8;
                    let pkt = build_rtp_packet(seq, u32::from(seq) * 3000, ssrc, 33, false, &ts);
                    let mut frame = vec![b'$', 0];
                    frame.extend_from_slice(&(pkt.len() as u16).to_be_bytes());
                    frame.extend_from_slice(&pkt);
                    if let Err(e) = sock.write_all(&frame) {
                        eprintln!("the scripted server ends: a media write failed: {e}");
                        return;
                    }
                }
                // Over UDP a PLAY's reply names the new source's first
                // sequence number, which a UDP session's switch needs.
                let rtp_info = if method == "PLAY" && media.is_some() {
                    format!(
                        "RTP-Info: url=rtsp://127.0.0.1:{port}/test/trackID=0;seq={}\r\n",
                        seq.wrapping_add(1)
                    )
                } else {
                    String::new()
                };
                if let Err(e) = sock.write_all(
                    format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: DEADBEEF\r\n{rtp_info}\r\n",
                        cseq_of(&req)
                    )
                    .as_bytes(),
                ) {
                    eprintln!("the scripted server ends: the reply to {method} failed: {e}");
                    return;
                }
                match method.as_str() {
                    "PLAY" => {
                        // A new SSRC at every PLAY, as the server once did.
                        ssrc = ssrc.wrapping_add(1);
                        playing = true;
                    }
                    "PAUSE" => playing = false,
                    "TEARDOWN" => return,
                    _ => {}
                }
            }
        }
    });
    (port, peer)
}

fn pause_and_play_against_a_server_that_changes_ssrc_at_play(udp: bool) {
    let (port, peer) = spawn_ssrc_per_play_peer(udp);
    let transport = if udp { "udp" } else { "tcp" };
    let url = format!("rtsp://127.0.0.1:{port}/test?transport={transport}");
    let mut client = RtspClient::connect(&url).unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    let t = session.into_recv_transport();
    let stats = t.stats_handle();
    client.play().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let (rx, reader) = arrivals(t, stop.clone(), Arc::new(AtomicBool::new(true)));
    let delay = resume_delay(&mut client, &rx);
    stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    assert_resumed_whole(delay, &stats);
    drop(client);
    peer.join().unwrap();
}

/// A server that draws a new SSRC at every PLAY: the PLAY arms one switch
/// in our client's receiver, so the resumed interleaved stream is taken at
/// once.
#[test]
fn a_server_that_changes_ssrc_at_play_loses_nothing_interleaved() {
    pause_and_play_against_a_server_that_changes_ssrc_at_play(false);
}

/// The same over UDP.
#[test]
fn a_server_that_changes_ssrc_at_play_loses_nothing_over_udp() {
    pause_and_play_against_a_server_that_changes_ssrc_at_play(true);
}

/// A second PLAY while the stream plays, to a server that starts a new
/// source at every PLAY and sends one packet of the old source after it has
/// the PLAY: that packet is taken (the old source still sends), and the new
/// source is taken as soon as the PLAY is accepted, not after the old one's
/// quiet second.
#[test]
fn a_second_play_while_playing_takes_the_new_source_at_once() {
    let (port, peer) = spawn_ssrc_per_play_peer(false);
    let url = format!("rtsp://127.0.0.1:{port}/test?transport=tcp");
    let mut client = RtspClient::connect(&url).unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    let t = session.into_recv_transport();
    client.play().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let (rx, reader) = arrivals(t, stop.clone(), Arc::new(AtomicBool::new(true)));
    let (_, first_tag) = rx
        .recv_timeout(scaled(Duration::from_secs(5)))
        .expect("media after the first PLAY");
    let new_tag = first_tag.wrapping_add(1);
    let second_play = Instant::now();
    client.play().unwrap();
    let deadline = second_play + scaled(Duration::from_secs(5));
    let delay = loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("the new source never arrived");
        let (at, tag) = rx.recv_timeout(left).expect("the new source never arrived");
        if tag == new_tag {
            break at - second_play;
        }
    };
    stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    assert!(
        delay < scaled(Duration::from_millis(200)),
        "the new source was taken {delay:?} after the second PLAY"
    );
    drop(client);
    peer.join().unwrap();
}

/// How the resume after a backlog is asked for.
#[derive(Clone, Copy)]
enum Resume {
    /// PAUSE, 1 s, PLAY.
    PauseThenPlay,
    /// A second PLAY while the stream plays.
    SecondPlay,
}

/// The application stops reading for 300 ms while the old source sends (its
/// packets queue up), then the stream is resumed as `resume` says, then the
/// application reads again. Against a server that starts a new source at
/// every PLAY, the queued old-source packets are handed out first and the
/// new source is taken at its first packet: it arrives within 200 ms of the
/// resume, and nothing is refused.
fn a_backlog_then(resume: Resume, udp: bool) {
    let (port, peer) = spawn_ssrc_per_play_peer(udp);
    let transport = if udp { "udp" } else { "tcp" };
    let url = format!("rtsp://127.0.0.1:{port}/test?transport={transport}");
    let mut client = RtspClient::connect(&url).unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    let t = session.into_recv_transport();
    let stats = t.stats_handle();
    client.play().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let reading = Arc::new(AtomicBool::new(true));
    let (rx, reader) = arrivals(t, stop.clone(), reading.clone());
    let (_, first_tag) = rx
        .recv_timeout(scaled(Duration::from_secs(5)))
        .expect("media after the first PLAY");
    let new_tag = first_tag.wrapping_add(1);
    // The stall and the pause are the conditions under test.
    reading.store(false, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(300));
    if let Resume::PauseThenPlay = resume {
        client.pause().unwrap();
        std::thread::sleep(Duration::from_secs(1));
    }
    let resumed = Instant::now();
    client.play().unwrap();
    reading.store(true, Ordering::Relaxed);
    let deadline = resumed + scaled(Duration::from_secs(5));
    let delay = loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("the new source never arrived");
        let (at, tag) = rx.recv_timeout(left).expect("the new source never arrived");
        if tag == new_tag {
            break at - resumed;
        }
    };
    stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    assert!(
        delay < scaled(Duration::from_millis(200)),
        "the new source arrived {delay:?} after the resume"
    );
    assert_eq!(stats.stats().ssrc_rejected, 0, "nothing may be refused");
    drop(client);
    peer.join().unwrap();
}

/// A backlog of the old source, then PAUSE and PLAY, interleaved.
#[test]
fn a_backlog_then_pause_and_play_takes_the_new_source_interleaved() {
    a_backlog_then(Resume::PauseThenPlay, false);
}

/// The same over UDP.
#[test]
fn a_backlog_then_pause_and_play_takes_the_new_source_over_udp() {
    a_backlog_then(Resume::PauseThenPlay, true);
}

/// A backlog of the old source, then a second PLAY, interleaved.
#[test]
fn a_backlog_then_a_second_play_takes_the_new_source_interleaved() {
    a_backlog_then(Resume::SecondPlay, false);
}

/// The same over UDP.
#[test]
fn a_backlog_then_a_second_play_takes_the_new_source_over_udp() {
    a_backlog_then(Resume::SecondPlay, true);
}

/// The SSRC of the second sender of [`with_another_sender`]; its low byte
/// (the tag its TS packets carry) is not one the scripted server's SSRCs
/// reach there.
const ANOTHER_HOSTS_SSRC: u32 = 0x0BAD_F00D;

/// A socket of another host on this machine: bound to 127.0.0.2 on Linux;
/// elsewhere, where only 127.0.0.1 answers by default, another socket of
/// 127.0.0.1 (still a sender the session did not set up).
fn another_host() -> UdpSocket {
    let addr = if cfg!(target_os = "linux") {
        "127.0.0.2:0"
    } else {
        "127.0.0.1:0"
    };
    UdpSocket::bind(addr).unwrap_or_else(|e| panic!("bind {addr}: {e}"))
}

/// A UDP session of the scripted server, played once, with `source` set
/// when given, while [`another_host`] sends packets of
/// [`ANOTHER_HOSTS_SSRC`] to its RTP port: reads until `enough` holds of
/// the bundles of the server and of the other host handed out so far and
/// the session's statistics, or panics after 5 s; returns those counts and
/// statistics.
fn with_another_sender(
    source: Option<RtspMediaSource>,
    enough: impl Fn(u32, u32, &RtpStats) -> bool,
) -> (u32, u32, RtpStats) {
    let (port, peer) = spawn_ssrc_per_play_peer(true);
    let url = format!("rtsp://127.0.0.1:{port}/test?transport=udp");
    let mut builder = RtspClientBuilder::new(&url).unwrap();
    if let Some(source) = source {
        builder = builder.media_source(source);
    }
    let mut client = builder.connect().unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    let mut t = session.into_recv_transport();
    let stats = t.stats_handle();
    let rtp_port = t.local_addr().expect("a UDP session has a socket").port();
    client.play().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let other = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let sock = another_host();
            let mut ts = [0xFFu8; 188];
            ts[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
            ts[4] = ANOTHER_HOSTS_SSRC as u8;
            let mut seq = 0u16;
            while !stop.load(Ordering::Relaxed) {
                seq = seq.wrapping_add(1);
                let pkt = build_rtp_packet(
                    seq,
                    u32::from(seq) * 3000,
                    ANOTHER_HOSTS_SSRC,
                    33,
                    false,
                    &ts,
                );
                let _ = sock.send_to(&pkt, ("127.0.0.1", rtp_port));
                // A live sender's pace.
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    let (mut server_bundles, mut other_bundles) = (0u32, 0u32);
    let mut buf = vec![0u8; 65_536];
    let deadline = Instant::now() + scaled(Duration::from_secs(5));
    while !enough(server_bundles, other_bundles, &stats.stats()) {
        assert!(
            Instant::now() < deadline,
            "within 5 s: {server_bundles} bundles of the server, {other_bundles} of the other \
             host, {:?}",
            stats.stats()
        );
        if let Ok(Some(_)) = t.recv_timeout(&mut buf, Duration::from_millis(50)) {
            if buf[4] == ANOTHER_HOSTS_SSRC as u8 {
                other_bundles += 1;
            } else {
                server_bundles += 1;
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    other.join().unwrap();
    drop(client);
    peer.join().unwrap();
    (server_bundles, other_bundles, stats.stats())
}

/// By default an RTSP UDP session takes media only from its server's
/// address: a second sender on another host reaches its RTP port, and none
/// of its packets is handed out; each is counted in `source_rejected`.
#[cfg(target_os = "linux")]
#[test]
fn an_rtsp_udp_session_takes_only_its_servers_packets() {
    let (server, other, stats) = with_another_sender(None, |server, _, stats| {
        server >= 40 && stats.source_rejected >= 20
    });
    assert_eq!(other, 0, "{stats:?}");
    assert!(stats.source_rejected > 0, "{server} bundles, {stats:?}");
    assert_eq!(stats.ssrc_rejected, 0, "{stats:?}");
}

/// With `RtspMediaSource::Any` nothing constrains who sends to an RTSP UDP
/// session's RTP port, and the MPEG-TS receiver takes every SSRC there: the
/// server's packets and those of a second sender both reach the
/// application, and none is refused.
#[test]
fn an_rtsp_udp_session_with_media_source_any_takes_every_ssrc() {
    let (_, _, stats) = with_another_sender(Some(RtspMediaSource::Any), |server, other, _| {
        server >= 20 && other >= 20
    });
    assert_eq!(stats.ssrc_rejected, 0, "no SSRC may be refused: {stats:?}");
    assert_eq!(stats.source_rejected, 0, "{stats:?}");
}

/// One thing a raw interleaved reader reads: a `$` frame or a reply head.
#[cfg(feature = "rtsp-server")]
enum Item {
    Frame(u8, Vec<u8>),
    Reply(String),
}

/// The next item on `tcp`, reading as needed (every read bounded by the
/// socket's timeout).
#[cfg(feature = "rtsp-server")]
fn next_item(tcp: &mut TcpStream, buf: &mut Vec<u8>) -> Item {
    let mut chunk = [0u8; 4096];
    loop {
        if buf.first() == Some(&b'$') {
            if buf.len() >= 4 {
                let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
                if buf.len() >= 4 + len {
                    let frame: Vec<u8> = buf.drain(..4 + len).collect();
                    return Item::Frame(frame[1], frame[4..].to_vec());
                }
            }
        } else if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head: Vec<u8> = buf.drain(..pos + 4).collect();
            return Item::Reply(String::from_utf8_lossy(&head).into_owned());
        }
        let n = tcp
            .read(&mut chunk)
            .expect("the server answered within the timeout");
        assert!(n > 0, "the server closed the connection");
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// The header fields of one RTP packet a raw reader read.
#[cfg(feature = "rtsp-server")]
#[derive(Clone, Copy, Debug)]
struct RtpHead {
    seq: u16,
    ts: u32,
    ssrc: u32,
}

#[cfg(feature = "rtsp-server")]
fn rtp_head(rtp: &[u8]) -> RtpHead {
    RtpHead {
        seq: u16::from_be_bytes([rtp[2], rtp[3]]),
        ts: u32::from_be_bytes([rtp[4], rtp[5], rtp[6], rtp[7]]),
        ssrc: u32::from_be_bytes([rtp[8], rtp[9], rtp[10], rtp[11]]),
    }
}

/// Send `request`; read items until its reply. Returns the reply and the
/// last RTP packet on `channel` read before it.
#[cfg(feature = "rtsp-server")]
fn exchange(
    tcp: &mut TcpStream,
    buf: &mut Vec<u8>,
    channel: u8,
    request: &str,
) -> (String, Option<RtpHead>) {
    tcp.write_all(request.as_bytes()).unwrap();
    let mut last = None;
    loop {
        match next_item(tcp, buf) {
            Item::Reply(r) => {
                assert!(r.starts_with("RTSP/1.0 200"), "{r}");
                return (r, last);
            }
            Item::Frame(ch, rtp) if ch == channel => last = Some(rtp_head(&rtp)),
            Item::Frame(..) => {}
        }
    }
}

/// The next RTP packet on `channel`.
#[cfg(feature = "rtsp-server")]
fn next_rtp(tcp: &mut TcpStream, buf: &mut Vec<u8>, channel: u8) -> RtpHead {
    loop {
        if let Item::Frame(ch, rtp) = next_item(tcp, buf)
            && ch == channel
        {
            return rtp_head(&rtp);
        }
    }
}

/// A raw TCP-interleaved reader of `/live` on our server, set up and not
/// yet playing: its connection, the RTP channel granted, and a function
/// that writes a request of that session.
#[cfg(feature = "rtsp-server")]
fn raw_reader(port: u16) -> (TcpStream, u8, impl Fn(&str, u32) -> String) {
    use crate::fixtures::raw_rtsp::{request, session_id, try_header};

    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    let r = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert!(r.starts_with("RTSP/1.0 200"), "{r}");
    let channel: u8 = try_header(&r, "Transport")
        .and_then(|t| {
            t.split(';')
                .find_map(|p| p.trim().strip_prefix("interleaved="))
        })
        .and_then(|pair| pair.split('-').next())
        .and_then(|ch| ch.parse().ok())
        .unwrap_or_else(|| panic!("no interleaved pair granted: {r}"));
    let sid = session_id(&r);
    let in_session = move |method: &str, cseq: u32| {
        format!(
            "{method} rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {sid}\r\n\r\n"
        )
    };
    (tcp, channel, in_session)
}

/// Our server keeps a reader session's SSRC across PAUSE and PLAY: a raw
/// interleaved reader reads the SSRC of the RTP after the first PLAY and
/// after the second, and they are equal.
#[cfg(feature = "rtsp-server")]
#[test]
fn our_server_keeps_a_readers_ssrc_across_pause_and_play() {
    let stop = Arc::new(AtomicBool::new(false));
    let (server, port, pusher) = fed_server(stop.clone());
    let (mut tcp, channel, in_session) = raw_reader(port);
    let mut buf = Vec::new();
    exchange(&mut tcp, &mut buf, channel, &in_session("PLAY", 2));
    let first = next_rtp(&mut tcp, &mut buf, channel).ssrc;
    exchange(&mut tcp, &mut buf, channel, &in_session("PAUSE", 3));
    exchange(&mut tcp, &mut buf, channel, &in_session("PLAY", 4));
    let second = next_rtp(&mut tcp, &mut buf, channel).ssrc;
    stop.store(true, Ordering::Relaxed);
    pusher.join().unwrap();
    assert_eq!(
        second, first,
        "the SSRC after the second PLAY must be the first PLAY's"
    );
    drop(tcp);
    server.stop().ok();
}

/// The value of `key` in an RTP-Info header (`url=…;seq=…;rtptime=…`).
#[cfg(feature = "rtsp-server")]
fn rtp_info_value<T: std::str::FromStr>(reply: &str, key: &str) -> T {
    use crate::fixtures::raw_rtsp::try_header;
    let info = try_header(reply, "RTP-Info").unwrap_or_else(|| panic!("no RTP-Info in {reply}"));
    info.split(';')
        .find_map(|p| p.trim().strip_prefix(key)?.strip_prefix('='))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no {key} in RTP-Info {info:?}"))
}

/// Our server continues a reader session's source through a pause (RFC 7826
/// Appendix C: at a resume the RTP time represents the time delivery was
/// halted, and the sequence number is the next one): after a 1 s PAUSE the
/// first packet's RTP time is later than the last one's by about the pause,
/// its sequence number is the next, and the PLAY's RTP-Info names both.
#[cfg(feature = "rtsp-server")]
#[test]
fn our_server_continues_a_readers_rtp_time_and_sequence_after_a_pause() {
    let stop = Arc::new(AtomicBool::new(false));
    let (server, port, pusher) = fed_server(stop.clone());
    let (mut tcp, channel, in_session) = raw_reader(port);
    let mut buf = Vec::new();
    exchange(&mut tcp, &mut buf, channel, &in_session("PLAY", 2));
    let mut last = next_rtp(&mut tcp, &mut buf, channel);
    for _ in 0..3 {
        last = next_rtp(&mut tcp, &mut buf, channel);
    }
    if let (_, Some(seen)) = exchange(&mut tcp, &mut buf, channel, &in_session("PAUSE", 3)) {
        last = seen;
    }
    // The pause is the condition under test.
    std::thread::sleep(Duration::from_secs(1));
    let (reply, seen) = exchange(&mut tcp, &mut buf, channel, &in_session("PLAY", 4));
    if let Some(seen) = seen {
        last = seen;
    }
    let first = next_rtp(&mut tcp, &mut buf, channel);
    stop.store(true, Ordering::Relaxed);
    pusher.join().unwrap();
    assert_eq!(first.ssrc, last.ssrc);
    assert_eq!(
        first.seq,
        last.seq.wrapping_add(1),
        "the sequence number after the resume must be the next one"
    );
    let gap_ms = u64::from(first.ts.wrapping_sub(last.ts)) / 90;
    let slack_ms = u64::try_from(scaled(Duration::from_secs(2)).as_millis()).unwrap();
    assert!(
        (1000..1000 + slack_ms).contains(&gap_ms),
        "RTP time after the resume must be later by about the pause, got {gap_ms} ms \
         ({} after {})",
        first.ts,
        last.ts
    );
    assert_eq!(rtp_info_value::<u16>(&reply, "seq"), first.seq);
    let info_rtptime: u32 = rtp_info_value(&reply, "rtptime");
    let lead_ms = u64::from(first.ts.wrapping_sub(info_rtptime)) / 90;
    assert!(
        lead_ms < 100,
        "RTP-Info's rtptime {info_rtptime} must name the first packet's time {} \
         (it led by {lead_ms} ms)",
        first.ts
    );
    drop(tcp);
    server.stop().ok();
}

/// The tag (a TS packet's fifth byte) of the other stream's packets; our
/// server's TS packets never carry it there (an adaptation field is at
/// most 183 bytes long, and a payload starts with a pointer field or a PES
/// start code).
#[cfg(feature = "rtsp-server")]
const OTHER_STREAMS_TAG: u8 = 0xEE;

/// A sender that claims the server's own address (127.0.0.1, which the
/// session's pin takes) and aims another stream, SSRC `0x0BAD_5EED`, at
/// `rtp_port` every 2 ms until `stop`, its sequence numbers counting on
/// from `seq`.
#[cfg(feature = "rtsp-server")]
fn another_stream_of_the_servers_address(
    rtp_port: u16,
    stop: Arc<AtomicBool>,
    seq: Arc<std::sync::atomic::AtomicU32>,
) -> JoinHandle<()> {
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    std::thread::spawn(move || {
        let mut ts = [0xFFu8; 188];
        ts[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
        ts[4] = OTHER_STREAMS_TAG;
        while !stop.load(Ordering::Relaxed) {
            let s = seq.fetch_add(1, Ordering::Relaxed) as u16;
            let pkt = build_rtp_packet(s, u32::from(s) * 3000, 0x0BAD_5EED, 33, false, &ts);
            let _ = sock.send_to(&pkt, ("127.0.0.1", rtp_port));
            // A live sender's pace.
            std::thread::sleep(Duration::from_millis(2));
        }
    })
}

/// Our server's UDP session, PLAY, PAUSE, PLAY, with another stream from
/// the server's own address on the session's port, started before the
/// first PLAY (`early`, the shape of an earlier session the server still
/// sends to) or after it. Our server names its SSRC in the SETUP reply,
/// so the session takes that SSRC alone: no packet of the other stream is
/// ever handed out, and every packet the server sends is. (The PLAY
/// reply's `seq=` window, for a server that names no `ssrc=`, is pinned
/// by the scripted servers of `udp_session`.)
#[cfg(feature = "rtsp-server")]
fn another_stream_across_pause_and_play(early: bool) {
    let push_stop = Arc::new(AtomicBool::new(false));
    let (server, port, pusher) = fed_server(push_stop.clone());
    let url = format!("rtsp://127.0.0.1:{port}/live?transport=udp");
    let mut client = RtspClient::connect(&url).unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    let t = session.into_recv_transport();
    let stats = t.stats_handle();
    let rtp_port = t.local_addr().expect("a UDP session has a socket").port();
    let reader_stop = Arc::new(AtomicBool::new(false));
    let (rx, reader) = arrivals(t, reader_stop.clone(), Arc::new(AtomicBool::new(true)));
    let other_stop = Arc::new(AtomicBool::new(false));
    let other_seq = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mut other_stream = None;
    let wait = scaled(Duration::from_secs(5));
    if early {
        other_stream = Some(another_stream_of_the_servers_address(
            rtp_port,
            other_stop.clone(),
            other_seq.clone(),
        ));
        // The other stream reaches the session's port before the first
        // PLAY: it is refused there, and counted.
        let until = Instant::now() + wait;
        while stats.stats().ssrc_rejected == 0 {
            assert!(Instant::now() < until, "the other stream never arrived");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    // Reads until `n` of the server's packets are in, or the deadline.
    let deadline = Instant::now() + scaled(Duration::from_secs(10));
    let (mut real, mut other) = (0u64, 0u64);
    let count = |n: u64, real: &mut u64, other: &mut u64| {
        while *real < n && Instant::now() < deadline {
            match rx.recv_timeout(wait) {
                Ok((_, OTHER_STREAMS_TAG)) => *other += 1,
                Ok(_) => *real += 1,
                Err(_) => break,
            }
        }
    };
    let info = client.play().unwrap();
    let seq = info.seq.expect("our server names seq= in RTP-Info");
    other_seq.store(u32::from(seq.wrapping_add(30_000)), Ordering::Relaxed);
    if !early {
        other_stream = Some(another_stream_of_the_servers_address(
            rtp_port,
            other_stop.clone(),
            other_seq.clone(),
        ));
    }
    count(40, &mut real, &mut other);
    client.pause().unwrap();
    let info = client.play().unwrap();
    let seq = info.seq.expect("our server names seq= in RTP-Info");
    other_seq.store(u32::from(seq.wrapping_add(30_000)), Ordering::Relaxed);
    count(real + 80, &mut real, &mut other);
    push_stop.store(true, Ordering::Relaxed);
    pusher.join().unwrap();
    other_stop.store(true, Ordering::Relaxed);
    other_stream.expect("the other stream ran").join().unwrap();
    // The rest of what the server sent: in once nothing more comes.
    let quiet = scaled(Duration::from_millis(500));
    loop {
        match rx.recv_timeout(quiet) {
            Ok((_, OTHER_STREAMS_TAG)) => other += 1,
            Ok(_) => real += 1,
            Err(_) => break,
        }
    }
    let sent = server.stats().total_rtp_packets_sent;
    reader_stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    assert_eq!(
        (other, real),
        (0, sent),
        "(packets of the other stream handed out, the server's packets handed \
         out): every packet the server sent and none of the other stream's"
    );
    drop(client);
    server.stop().ok();
}

#[cfg(feature = "rtsp-server")]
#[test]
fn a_stale_stream_of_the_servers_address_does_not_take_a_resumed_session() {
    another_stream_across_pause_and_play(true);
}

#[cfg(feature = "rtsp-server")]
#[test]
fn a_late_stream_of_the_servers_address_does_not_take_a_resumed_session() {
    another_stream_across_pause_and_play(false);
}
