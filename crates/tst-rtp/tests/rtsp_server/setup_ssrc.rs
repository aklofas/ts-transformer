//! The server names its reader session's RTP source in the SETUP reply
//! (`ssrc=`, RFC 2326 §12.39: "the RTP SSRC value that should be (request)
//! or will be (response) used by the media server"), so a client can take
//! that source and no other from the first packet on.

use std::io::{Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tst_core::mpegts::common::Pts90khz;
use tst_core::transport::RecvTransport;
use tst_rtp::{MountHandle, RtspClient, RtspServer};

use crate::fixtures::raw_rtsp::{header, make_muxer_cfg, request, scaled, session_id};
use crate::fixtures::rtp_packets::build_rtp_packet;

/// A started server with a mount on `/live`.
fn served() -> (RtspServer, MountHandle, u16) {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    (server, mount, port)
}

/// The SSRC a SETUP reply's `Transport` names: its last parameter, eight
/// upper-case hex digits.
fn reply_ssrc(setup: &str) -> u32 {
    let transport = header(setup, "Transport");
    let (_, digits) = transport
        .rsplit_once(";ssrc=")
        .unwrap_or_else(|| panic!("no ssrc= at the end of {transport}"));
    assert!(
        digits.len() == 8
            && digits
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b)),
        "{transport}"
    );
    u32::from_str_radix(digits, 16).unwrap()
}

/// Push one access unit into `mount`; the PTS moves on.
fn push(mount: &MountHandle, pts: &mut i64) {
    let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 1, 2, 3];
    mount.push_video(&nal, Pts90khz::new(*pts), true).unwrap();
    *pts += 3000;
}

/// The SSRC of an RTP packet.
fn ssrc_of(rtp: &[u8]) -> u32 {
    u32::from_be_bytes(rtp[8..12].try_into().unwrap())
}

/// Over UDP: the reply's `ssrc=` is the SSRC of the RTP that follows the
/// first PLAY and of the RTP that follows a PAUSE and a second PLAY.
#[test]
fn a_udp_setup_reply_names_the_ssrc_of_the_rtp_that_follows() {
    let (server, mount, port) = served();
    // A free even/odd pair for the reader: RTCP is expected on RTP + 1.
    let (rtp, _rtcp) = loop {
        let rtp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let next = rtp.local_addr().unwrap().port().checked_add(1);
        if let Some(Ok(rtcp)) = next.map(|p| UdpSocket::bind(("127.0.0.1", p))) {
            break (rtp, rtcp);
        }
    };
    let rtp_port = rtp.local_addr().unwrap().port();
    rtp.set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();

    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    let setup = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP;unicast;client_port={rtp_port}-{}\r\n\r\n",
            rtp_port + 1
        ),
    );
    assert!(setup.starts_with("RTSP/1.0 200"), "{setup}");
    let named = reply_ssrc(&setup);
    let transport = header(&setup, "Transport");
    assert!(
        transport.starts_with(&format!(
            "RTP/AVP;unicast;client_port={rtp_port}-{};server_port=",
            rtp_port + 1
        )),
        "{transport}"
    );
    let sid = session_id(&setup);

    let mut pts = 0;
    let mut buf = [0u8; 2048];
    for (cseq, round) in [(2, "the first PLAY"), (4, "the PLAY after a PAUSE")] {
        let play = request(
            &mut tcp,
            &format!(
                "PLAY rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {sid}\r\n\r\n"
            ),
        );
        assert!(play.starts_with("RTSP/1.0 200"), "{play}");
        // The fanout starts at PLAY: push until its first packet arrives.
        let give_up = Instant::now() + scaled(Duration::from_secs(10));
        let got = loop {
            push(&mount, &mut pts);
            if let Ok(n) = rtp.recv(&mut buf) {
                break n;
            }
            assert!(Instant::now() < give_up, "no RTP after {round}");
        };
        assert_eq!(ssrc_of(&buf[..got]), named, "after {round}");
        let pause = request(
            &mut tcp,
            &format!(
                "PAUSE rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: {}\r\nSession: {sid}\r\n\r\n",
                cseq + 1
            ),
        );
        assert!(pause.starts_with("RTSP/1.0 200"), "{pause}");
        // What was sent before the PAUSE took effect is the same source.
        while let Ok(n) = rtp.recv(&mut buf) {
            assert_eq!(ssrc_of(&buf[..n]), named, "before the PAUSE of {round}");
        }
    }
    let _ = server.stop();
}

/// What a TCP-interleaved reader reads next: an RTSP reply, or a `$` frame.
enum Item {
    Reply(String),
    Frame(u8, Vec<u8>),
}

/// The next reply or interleaved frame on `tcp`; `buf` holds what was read
/// beyond the last one.
fn next_item(tcp: &mut TcpStream, buf: &mut Vec<u8>) -> Item {
    loop {
        if buf.first() == Some(&b'$') && buf.len() >= 4 {
            let len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
            if buf.len() >= 4 + len {
                let frame: Vec<u8> = buf.drain(..4 + len).collect();
                return Item::Frame(frame[1], frame[4..].to_vec());
            }
        } else if buf.first().is_some_and(|b| *b != b'$')
            && let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let reply: Vec<u8> = buf.drain(..end + 4).collect();
            return Item::Reply(String::from_utf8_lossy(&reply).into_owned());
        }
        let mut chunk = [0u8; 4096];
        let n = tcp.read(&mut chunk).expect("the server answers in time");
        assert!(n > 0, "the server closed the connection");
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Over TCP-interleaved: the same, read off the RTP channel's frames.
#[test]
fn a_tcp_setup_reply_names_the_ssrc_of_the_rtp_that_follows() {
    let (server, mount, port) = served();
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    let setup = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert!(setup.starts_with("RTSP/1.0 200"), "{setup}");
    let named = reply_ssrc(&setup);
    let transport = header(&setup, "Transport");
    let channels = transport
        .strip_prefix("RTP/AVP/TCP;unicast;interleaved=")
        .unwrap_or_else(|| panic!("{transport}"));
    let rtp_channel: u8 = channels.split('-').next().unwrap().parse().unwrap();
    let sid = session_id(&setup);

    let (mut pts, mut buf) = (0, Vec::new());
    for (cseq, round) in [(2, "the first PLAY"), (4, "the PLAY after a PAUSE")] {
        for (method, cseq) in [("PLAY", cseq), ("PAUSE", cseq + 1)] {
            let req = format!(
                "{method} rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {sid}\r\n\r\n"
            );
            tcp.write_all(req.as_bytes()).unwrap();
            let mut media = 0;
            // Frames of the session's source, then the reply. After PLAY's
            // reply, media is pushed until a frame of it is read; a PAUSE
            // is answered behind whatever was sent before it took effect.
            let mut answered = false;
            let give_up = Instant::now() + scaled(Duration::from_secs(10));
            while !answered || (method == "PLAY" && media == 0) {
                if answered {
                    push(&mount, &mut pts);
                }
                match next_item(&mut tcp, &mut buf) {
                    Item::Reply(reply) => {
                        assert!(reply.starts_with("RTSP/1.0 200"), "{reply}");
                        answered = true;
                        // Read only frames from here on: a push comes first.
                        if method == "PLAY" {
                            push(&mount, &mut pts);
                        }
                    }
                    Item::Frame(channel, payload) if channel == rtp_channel => {
                        assert_eq!(ssrc_of(&payload), named, "{method} of {round}");
                        media += 1;
                    }
                    Item::Frame(..) => {}
                }
                assert!(Instant::now() < give_up, "{method} of {round}");
            }
        }
    }
    let _ = server.stop();
}

/// A TS packet no muxer writes: a null packet (PID 0x1FFF) filled with
/// `0xEE`, which marks a payload as the other stream's.
fn foreign_ts() -> [u8; 188] {
    let mut ts = [0xEE; 188];
    ts[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
    ts
}

/// This library's client against this library's server over UDP, with a
/// second stream arriving from the server's own address on the session's
/// port pair (an earlier session the server has not stopped yet looks like
/// this): the client takes the source the reply named and nothing of the
/// other stream, before the first PLAY, after it, and across a PAUSE.
#[test]
fn a_client_of_this_server_takes_only_the_source_the_reply_named() {
    let (server, mount, port) = served();
    let mut client =
        RtspClient::connect(&format!("rtsp://127.0.0.1:{port}/live?transport=udp")).unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    let mut media = session.into_recv_transport();
    media.set_recv_timeout(Some(Duration::from_millis(20)));
    let rtp_port = media.local_addr().expect("a UDP session").port();

    // The other stream: its own SSRC, from the server's address, all along.
    let stop = Arc::new(AtomicBool::new(false));
    let sent = Arc::new(AtomicU64::new(0));
    let other = {
        let (stop, sent) = (stop.clone(), sent.clone());
        std::thread::spawn(move || {
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut seq = 0u16;
            while !stop.load(Ordering::Acquire) {
                let packet =
                    build_rtp_packet(seq, u32::from(seq), 0x5150_0001, 33, false, &foreign_ts());
                let _ = sock.send_to(&packet, ("127.0.0.1", rtp_port));
                seq = seq.wrapping_add(1);
                sent.fetch_add(1, Ordering::Release);
                std::thread::sleep(Duration::from_millis(1));
            }
        })
    };
    let wait_for_the_other_stream = |more: u64| {
        let target = sent.load(Ordering::Acquire) + more;
        let give_up = Instant::now() + scaled(Duration::from_secs(10));
        while sent.load(Ordering::Acquire) < target {
            assert!(Instant::now() < give_up, "the other stream stopped");
            std::thread::sleep(Duration::from_millis(1));
        }
    };

    let (mut pts, mut real, mut foreign) = (0, 0u32, 0u32);
    let mut buf = vec![0u8; 65536];
    for round in ["the first PLAY", "the PLAY after a PAUSE"] {
        // The other stream is in the socket before the PLAY.
        wait_for_the_other_stream(20);
        client.play().unwrap();
        let before = real;
        let give_up = Instant::now() + scaled(Duration::from_secs(10));
        while real < before + 5 {
            push(&mount, &mut pts);
            if let Ok(n) = media.recv_bytes(&mut buf) {
                for ts in buf[..n].chunks(188) {
                    if ts == foreign_ts() {
                        foreign += 1;
                    } else {
                        real += 1;
                    }
                }
            }
            assert!(
                Instant::now() < give_up,
                "no media of the session after {round}"
            );
        }
        client.pause().unwrap();
    }
    stop.store(true, Ordering::Release);
    other.join().unwrap();
    let stats = media.rtp_stats();
    assert_eq!(foreign, 0, "TS packets of the other stream were handed out");
    assert!(stats.ssrc_rejected >= 40, "{stats:?}");
    assert_eq!(stats.source_rejected, 0, "{stats:?}");
    client.teardown().unwrap();
    let _ = server.stop();
}

/// A multicast mount's sender draws its SSRC when it starts and the SETUP
/// handler does not know it, so the reply names none: a client learns the
/// group's source from its first packet.
#[test]
fn a_multicast_setup_reply_names_no_ssrc() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let _mount = server
        .add_multicast_mount("/mc", make_muxer_cfg(), "rtp://239.0.0.1:5004")
        .unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    let setup = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/mc/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP;unicast;client_port=5004-5005\r\n\r\n"
        ),
    );
    assert!(setup.starts_with("RTSP/1.0 200"), "{setup}");
    let transport = header(&setup, "Transport");
    assert!(
        transport.starts_with("RTP/AVP;multicast;destination=239.0.0.1;port=5004-5005;ttl="),
        "{transport}"
    );
    assert!(!transport.contains("ssrc="), "{transport}");
    let _ = server.stop();
}
