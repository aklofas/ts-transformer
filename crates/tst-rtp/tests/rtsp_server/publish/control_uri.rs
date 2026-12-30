//! Which media a publisher's SETUP URI names when its URL carries a query.
//!
//! A client that resolves a media's control against a base without the
//! query puts it in the path, before the query (`/pub/stream=0?token=…`);
//! one that joins it onto its whole URL puts it behind the query
//! (`/pub?token=…/stream=0`: FFmpeg, and this library's client). A query
//! may hold a `/` of its own (a token, a path), so the path's last segment
//! is read first, and the text behind the query's last `/` only when that
//! segment is no control the publisher announced.

use tst_rtp::RtspServer;

use crate::fixtures::raw_rtsp_publisher::*;

/// A started server and a publisher that has announced `sdp` on `/pub`.
fn announced(sdp: &str) -> (RtspServer, RawPublisher) {
    announced_on("/pub", sdp)
}

/// [`announced`] on the mount `mount`.
fn announced_on(mount: &str, sdp: &str) -> (RtspServer, RawPublisher) {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    server.add_publish_mount(mount).unwrap();
    server.start().unwrap();
    let mut p = RawPublisher::connect(server.local_addr().unwrap().port());
    assert_eq!(p.announce(mount, sdp), 200);
    (server, p)
}

/// [`SDP_H264_KLV`] with controls that have none of the known prefixes.
fn sdp_with_named_controls() -> String {
    SDP_H264_KLV
        .replace("a=control:stream=1", "a=control:klv")
        .replace("a=control:stream=0", "a=control:video")
}

/// SETUP of `/pub` + `tail` for each tail, then RECORD, which the server
/// takes only once every announced track is set up.
fn sets_up_both_tracks(sdp: &str, tails: [&str; 2]) {
    let (server, mut p) = announced(sdp);
    for tail in tails {
        let (mount, control) = tail.rsplit_once('/').unwrap();
        let (status, _) = p.setup_interleaved_pair(&format!("/pub{mount}"), control);
        assert_eq!(status, 200, "SETUP /pub{tail}");
    }
    assert_eq!(p.record("/pub"), 200, "RECORD after {tails:?}");
    server.stop().ok();
}

/// The control in the path, with no query, with a plain one and with one
/// that holds a `/`: the URIs the server took before it read a control
/// behind a query.
#[test]
fn a_control_in_the_path_is_found_whatever_the_query_holds() {
    for query in [
        "",
        "?key=abc",
        "?ref=a/b",
        "?token=YS9i/Yw==",
        "?next=/other/stream=7",
    ] {
        sets_up_both_tracks(
            SDP_H264_KLV,
            [&format!("/stream=1{query}"), &format!("/stream=0{query}")],
        );
        sets_up_both_tracks(
            &sdp_with_named_controls(),
            [&format!("/klv{query}"), &format!("/video{query}")],
        );
    }
}

/// The control joined behind the query, also one that holds a `/` itself.
#[test]
fn a_control_joined_behind_the_query_is_found() {
    for query in ["?key=abc", "?ref=a/b"] {
        sets_up_both_tracks(
            SDP_H264_KLV,
            [&format!("{query}/stream=1"), &format!("{query}/stream=0")],
        );
        sets_up_both_tracks(
            &sdp_with_named_controls(),
            [&format!("{query}/klv"), &format!("{query}/video")],
        );
    }
}

/// A URI that names one announced control in its path and another behind
/// its query sets up the path's: the other track is still free.
#[test]
fn the_control_in_the_path_is_read_before_one_behind_the_query() {
    let (server, mut p) = announced(SDP_H264_KLV);
    let (status, _) = p.setup_interleaved_pair("/pub", "stream=0?next=/pub/stream=1");
    assert_eq!(status, 200, "SETUP /pub/stream=0?next=/pub/stream=1");
    let (status, _) = p.setup_interleaved_pair("/pub", "stream=1");
    assert_eq!(status, 200, "SETUP of the track the query named");
    assert_eq!(p.record("/pub"), 200);
    server.stop().ok();
}

/// A control may be spelled like the mount's last segment. In the path it
/// is the control when the path before it is the mount; behind the query
/// it is the control, and the whole path is the mount's.
#[test]
fn a_control_spelled_like_the_mounts_last_segment_is_found_in_both_places() {
    let sdp = SDP_MP2T.replace("a=control:streamid=0", "a=control:cam");
    for (mount, control) in [("/pub/cam", "cam?ref=a/b"), ("/pub/cam?ref=a/b", "cam")] {
        let (server, mut p) = announced_on("/pub/cam", &sdp);
        let (status, _) = p.setup_interleaved_pair(mount, control);
        assert_eq!(status, 200, "SETUP {mount}/{control}");
        assert_eq!(p.record("/pub/cam"), 200);
        server.stop().ok();
    }
    // Without a query the mount's own URI reads as that control on the
    // mount one segment up, which is not this publisher's.
    let (server, mut p) = announced_on("/pub/cam", &sdp);
    let (status, _) = p.setup_interleaved_pair("/pub", "cam");
    assert_eq!(status, 404, "SETUP /pub/cam");
    server.stop().ok();
}
