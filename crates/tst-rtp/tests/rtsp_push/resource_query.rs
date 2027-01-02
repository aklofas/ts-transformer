//! A push URL's query is the server's: it travels in ANNOUNCE, SETUP and
//! RECORD as written, and this library's server reads a track's control
//! joined behind it.

use std::io::{Read, Write};
use std::net::TcpListener;

use tst_core::mpegts::common::Pts90khz;
use tst_rtp::{PushDescription, RtspClientBuilder, RtspPush};

use crate::common::*;
use crate::fixtures::raw_rtsp_server::{cseq_of, method_of, read_request};

/// A scripted publish peer: it answers ANNOUNCE, each SETUP (on the channel
/// pair asked for), RECORD and TEARDOWN with `200`, and returns the request
/// lines once the TEARDOWN is answered.
fn recording_publish_peer() -> (u16, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut leftover = Vec::new();
        let mut lines = Vec::new();
        loop {
            let req = read_request(&mut sock, &mut leftover);
            // An interleaved frame ahead of a request would show here.
            assert!(req.starts_with(|c: char| c.is_ascii_uppercase()), "{req}");
            let body: usize = req
                .lines()
                .find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap_or(0);
            while leftover.len() < body {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).unwrap();
                assert!(n > 0, "the client closed inside a body");
                leftover.extend_from_slice(&buf[..n]);
            }
            leftover.drain(..body);
            let cseq = cseq_of(&req);
            let method = method_of(&req).to_string();
            let transport = req
                .lines()
                .find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.eq_ignore_ascii_case("transport")
                        .then(|| format!("Transport: {}\r\n", value.trim()))
                })
                .unwrap_or_default();
            lines.push(req.lines().next().unwrap_or_default().to_string());
            let reply =
                format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: PUSH1\r\n{transport}\r\n");
            sock.write_all(reply.as_bytes()).unwrap();
            if method == "TEARDOWN" {
                return lines;
            }
        }
    });
    (port, peer)
}

/// RFC 7826 §4.2: the query is the server's, opaque to the requester. A
/// track's SETUP joins its control behind the query, the form FFmpeg sends
/// and mediamtx takes.
#[test]
fn a_push_url_keeps_its_resource_query() {
    let (port, peer) = recording_publish_peer();
    let url = format!("rtsp://127.0.0.1:{port}/publish?key=abc&transport=tcp#x");
    let builder = RtspClientBuilder::new(&url)
        .unwrap()
        .no_auto_keepalive(true);
    let push = RtspPush::connect(builder, &elementary(true)).unwrap();
    push.close().unwrap();

    let uri = format!("rtsp://127.0.0.1:{port}/publish?key=abc");
    assert_eq!(
        peer.join().unwrap(),
        [
            format!("ANNOUNCE {uri} RTSP/1.0"),
            format!("SETUP {uri}/streamid=0 RTSP/1.0"),
            format!("SETUP {uri}/streamid=1 RTSP/1.0"),
            format!("RECORD {uri} RTSP/1.0"),
            format!("TEARDOWN {uri} RTSP/1.0"),
        ]
    );
}

/// The same push against this library's server: the mount is found without
/// the query, and each track by the control behind it.
#[test]
fn an_elementary_push_with_a_resource_query_reaches_our_own_publish_mount() {
    let s = Served::ending_on_exit();
    let url = format!("{}?key=abc&token=a/b", s.url());
    let mut push =
        RtspPush::connect(RtspClientBuilder::new(&url).unwrap(), &elementary(true)).unwrap();
    let mut au = Vec::new();
    for nal in [sps(), pps(), vec![0x65, 1, 2, 3]] {
        au.extend_from_slice(&[0, 0, 0, 1]);
        au.extend_from_slice(&nal);
    }
    for i in 0..3 {
        let pts = Pts90khz::new(i * AU_STEP);
        push.send_video(&au, pts).unwrap();
        push.send_klv(&[0x06, 0x0E, 0x2B, 0x34, i as u8], pts)
            .unwrap();
    }
    // The last unit of each track is held until the next one starts.
    let stats = s.stats_when("two access units and two KLV units", |st| {
        st.aus_emitted >= 2 && st.klv_units_emitted >= 2
    });
    assert_eq!(stats.malformed_packets, 0);
    push.close().unwrap();
}

/// An MPEG-TS push has one track, which the server finds whatever the
/// query holds.
#[test]
fn an_mpeg_ts_push_with_a_resource_query_reaches_our_own_publish_mount() {
    let s = Served::new();
    let mut app = s.app();
    let url = format!("{}?key=abc", s.url());
    let mut push = RtspPush::connect(
        RtspClientBuilder::new(&url).unwrap(),
        &PushDescription::Mp2t,
    )
    .unwrap();
    let sent = ts_packets(7, 0x5A);
    push.send_ts(&sent).unwrap();
    assert_eq!(read_ts(&mut app, sent.len()), sent);
    push.close().unwrap();
}

/// A track's control may be spelled like the mount's last segment: behind
/// a query it is still the control, and the mount keeps its whole path.
#[test]
fn a_control_spelled_like_the_mounts_last_segment_is_found_behind_a_query() {
    use tst_rtp::{PublishMountConfig, RtspServer};

    use crate::fixtures::raw_rtsp_publisher::{RawPublisher, SDP_MP2T};

    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let _mount = server
        .add_publish_mount_with("/pub/cam", PublishMountConfig::new())
        .unwrap();
    server.start().unwrap();
    let mut publisher = RawPublisher::connect(server.local_addr().unwrap().port());
    let sdp = SDP_MP2T.replace("a=control:streamid=0", "a=control:cam");
    assert_ne!(sdp, SDP_MP2T);
    assert_eq!(publisher.announce("/pub/cam?key=abc", &sdp), 200);
    assert_eq!(
        publisher.setup_interleaved("/pub/cam?key=abc", "cam").0,
        200
    );
    assert_eq!(publisher.record("/pub/cam?key=abc"), 200);
    assert_eq!(publisher.teardown("/pub/cam?key=abc"), 200);
    server.stop().ok();
}

/// A push URL with a query and no path: the request lines this library's
/// client sends.
#[test]
fn a_push_url_without_a_path_sends_its_control_behind_the_query() {
    let (port, peer) = recording_publish_peer();
    let url = format!("rtsp://127.0.0.1:{port}?token=abc");
    let builder = RtspClientBuilder::new(&url)
        .unwrap()
        .no_auto_keepalive(true);
    let push = RtspPush::connect(builder, &PushDescription::Mp2t).unwrap();
    push.close().unwrap();
    let uri = format!("rtsp://127.0.0.1:{port}?token=abc");
    assert_eq!(
        peer.join().unwrap(),
        [
            format!("ANNOUNCE {uri} RTSP/1.0"),
            format!("SETUP {uri}/streamid=0 RTSP/1.0"),
            format!("RECORD {uri} RTSP/1.0"),
            format!("TEARDOWN {uri} RTSP/1.0"),
        ]
    );
}

/// What a push to the mount at `/` of this library's server gives for
/// `rtsp://<server><tail>`.
fn push_to_the_root_mount(tail: &str, desc: &PushDescription) -> Result<(), String> {
    use tst_rtp::RtspServer;

    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    server.add_publish_mount("/").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let url = format!("rtsp://127.0.0.1:{port}{tail}");
    let pushed = RtspPush::connect(RtspClientBuilder::new(&url).unwrap(), desc)
        .map_err(|e| format!("{e:?}"))
        .and_then(|push| push.close().map_err(|e| format!("close: {e:?}")));
    server.stop().ok();
    pushed
}

/// The URLs that reach the mount at `/` with the path's `/` written.
#[test]
fn a_push_with_a_query_behind_the_root_path_reaches_the_root_mount() {
    for tail in ["", "/", "/?token=abc", "/?token=a/b"] {
        let got = push_to_the_root_mount(tail, &PushDescription::Mp2t);
        assert_eq!(got, Ok(()), "push to rtsp://host{tail}");
    }
}

/// The same mount, the URL's path left out: the query is no part of the
/// path, and each media's control is found behind it.
#[test]
fn a_push_with_a_query_and_no_path_reaches_the_root_mount() {
    for desc in [PushDescription::Mp2t, elementary(true)] {
        let got = push_to_the_root_mount("?token=abc", &desc);
        assert_eq!(got, Ok(()), "push of {desc:?} to rtsp://host?token=abc");
    }
}

/// A query that holds a `/` of its own, behind no path.
#[test]
fn a_push_with_a_slash_in_its_query_and_no_path_reaches_the_root_mount() {
    let got = push_to_the_root_mount("?token=a/b", &PushDescription::Mp2t);
    assert_eq!(got, Ok(()), "push to rtsp://host?token=a/b");
}
