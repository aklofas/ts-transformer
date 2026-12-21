//! A TCP-interleaved reader's channels: the pair its SETUP asked for, scoped
//! to its own connection (RFC 2326 §10.12, §12.39).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use tst_core::mpegts::common::Pts90khz;
use tst_rtp::{MountHandle, RtspServer};

use crate::fixtures::raw_rtsp::{header, in_session, make_muxer_cfg, request, scaled, session_id};

/// A connection that has set up `/live` with `interleaved` behind the
/// transport's profile, and its session id.
fn set_up(port: u16, interleaved: &str, given: &str) -> (TcpStream, String) {
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    let setup = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP/TCP;unicast{interleaved}\r\n\r\n"
        ),
    );
    assert!(setup.starts_with("RTSP/1.0 200"), "{setup}");
    let transport = header(&setup, "Transport");
    assert!(
        transport.starts_with(&format!("RTP/AVP/TCP;unicast;interleaved={given};")),
        "asked {interleaved:?}: {transport}"
    );
    let sid = session_id(&setup);
    (tcp, sid)
}

/// PLAY, then the channel of the first media frame `mount` sends.
fn first_media_channel(tcp: &mut TcpStream, port: u16, sid: &str, mount: &MountHandle) -> u8 {
    let play = in_session(tcp, port, "PLAY", "/live", 2, sid);
    assert!(play.starts_with("RTSP/1.0 200"), "{play}");
    let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 1, 2, 3];
    // Nothing was pushed before the PLAY reply, so a frame comes next.
    mount.push_video(&nal, Pts90khz::new(0), true).unwrap();
    let mut head = [0u8; 4];
    tcp.read_exact(&mut head).unwrap();
    assert_eq!(head[0], b'$', "{head:?}");
    let mut rtp = vec![0u8; usize::from(u16::from_be_bytes([head[2], head[3]]))];
    tcp.read_exact(&mut rtp).unwrap();
    assert_eq!(rtp[0] >> 6, 2, "an RTP packet");
    head[1]
}

/// Two readers of one server ask for the same pair and each is given it: the
/// reply names it and the media rides on it. A reader's RTCP on the second
/// channel is taken, and the connection answers the next request.
#[test]
fn two_connections_each_play_on_the_pair_they_asked_for() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();

    let (mut a, a_sid) = set_up(port, ";interleaved=6-7", "6-7");
    let (b, _) = set_up(port, ";interleaved=6-7", "6-7");
    let (c, _) = set_up(port, "", "0-1");
    drop((b, c));

    assert_eq!(first_media_channel(&mut a, port, &a_sid, &mount), 6);

    // An empty receiver report: V=2, RC=0, PT=201, one word behind the first.
    a.write_all(&[b'$', 7, 0, 8, 0x80, 201, 0, 1, 0, 0, 0, 9])
        .unwrap();
    a.write_all(
        format!(
            "PAUSE rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 3\r\nSession: {a_sid}\r\n\r\n"
        )
        .as_bytes(),
    )
    .unwrap();
    // The reply may stand behind media frames sent before the PAUSE.
    let mut seen = Vec::new();
    let give_up = Instant::now() + scaled(Duration::from_secs(5));
    while !seen
        .windows(b"RTSP/1.0 200 OK\r\n".len())
        .any(|w| w == b"RTSP/1.0 200 OK\r\n")
    {
        assert!(Instant::now() < give_up, "no reply to the PAUSE");
        let mut chunk = [0u8; 4096];
        let n = a.read(&mut chunk).unwrap();
        assert!(n > 0, "the server closed the connection");
        seen.extend_from_slice(&chunk[..n]);
    }
    server.stop().unwrap();
}
