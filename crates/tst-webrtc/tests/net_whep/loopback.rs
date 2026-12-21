//! A server on loopback played by str0m viewers: media and KLV delivery,
//! one shared media port, keyframe gating, the reaper, and every answer
//! the WHEP endpoint gives.

use std::collections::HashSet;
use std::io::Write;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tst_core::mpegts::common::Pts90khz;
use tst_webrtc::url::WhepUrl;
use tst_webrtc::{
    KlvCarriage, ManualClock, MountConfig, MountHandle, MountKind, PushError, VideoCodec,
    WhepServer, WhepServerError,
};

use crate::fixtures::ts::{FIRST_PTS, TICKS_PER_FRAME, build_ts, record};
use crate::fixtures::{
    TestViewer, connect_all, eventually, h264_gop, http, join, klv_record, pump_all, read_response,
    whep_post,
};
#[cfg(feature = "test-hooks")]
use crate::fixtures::{answered, binding_request};

const CONNECT: Duration = Duration::from_secs(5);
const DELIVER: Duration = Duration::from_secs(10);

fn pts(i: usize) -> Pts90khz {
    Pts90khz::new(i as i64 * 3000)
}

/// `true` when the access unit (4-byte start codes, as str0m and the
/// fixture frame it) holds an IDR slice.
fn has_idr(au: &[u8]) -> bool {
    au.windows(5)
        .any(|w| w[..4] == [0, 0, 0, 1] && w[4] & 0x1f == 5)
}

/// Pumps `v` until the server shows the data channel of the mount's one
/// session open. The server's channel opens one round trip after the
/// viewer's (on the viewer's acknowledgement), and a record pushed before
/// then is not sent on it.
fn wait_for_the_servers_channel(m: &MountHandle, v: &mut TestViewer) {
    let deadline = Instant::now() + CONNECT;
    while !m.sessions().first().is_some_and(|s| s.data_channel_open) {
        assert!(
            Instant::now() < deadline,
            "the server's data channel never opened: {} {:?}",
            v.trace(),
            m.sessions()
        );
        v.pump(|_| false, Duration::from_millis(20));
    }
}

#[test]
fn one_viewer_gets_sei_and_data_channel_klv_frame_locked() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    let offer = v.offer(true);
    let (status, headers, answer) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 201, "{answer}");
    assert_eq!(headers["content-type"], "application/sdp");
    assert!(headers["location"].starts_with("/cam/sessions/"));
    v.accept_answer(&answer);
    // The viewer created no `klv` channel of its own: `dc_open` is the
    // server's DCEP open, received by label.
    assert!(
        v.pump(|v| v.connected && v.dc_open, CONNECT),
        "{}",
        v.trace()
    );
    wait_for_the_servers_channel(&m, &mut v);

    let aus = h264_gop();
    assert_eq!(aus.len(), 30);
    for (i, (au, key)) in aus.iter().enumerate() {
        m.push_klv(&klv_record(i as u8), pts(i), 0).unwrap();
        m.push_video(au, pts(i), *key).unwrap();
    }
    let done = v.pump(|v| v.frames.len() >= 30 && v.dc_msgs.len() >= 30, DELIVER);
    assert!(done, "{} {:?}", v.trace(), m.stats());
    assert_eq!(v.frames.len(), 30);
    assert_eq!(v.dc_msgs.len(), 30);
    for (i, (rtp_ts, au)) in v.frames.iter().enumerate() {
        let seis = tst_webrtc::sei::extract_klv_seis(au, VideoCodec::H264);
        assert_eq!(seis.len(), 1, "frame {i}");
        assert_eq!(seis[0].klv, klv_record(i as u8));
        assert_eq!(seis[0].klv_pts_90k, i as u64 * 3000);
        let dc = &v.dc_msgs[i];
        assert_eq!(dc[0], 1, "message {i}: format version");
        assert_eq!(u32::from_be_bytes(dc[1..5].try_into().unwrap()), *rtp_ts);
        assert_eq!(
            u64::from_be_bytes(dc[5..13].try_into().unwrap()),
            i as u64 * 3000
        );
        assert_eq!(&dc[13..], &klv_record(i as u8)[..]);
    }
    assert!(has_idr(&v.frames[0].1));
    let s = srv.stats();
    assert_eq!((s.mounts, s.active_sessions, s.sessions_total), (1, 1, 1));
    assert!(s.rtp_packets_sent >= 30);
    let ms = srv.mount_stats("/cam").unwrap();
    assert_eq!(ms.klv_sei_inserted, 30);
    assert_eq!(ms.klv_dc_messages_sent, 30);
    assert_eq!(ms.klv_dc_dropped_viewer, 0);
    assert_eq!(ms.klv_dc_skipped_unopened, 0);
    assert_eq!(ms.viewers, 1);
}

#[test]
fn ten_viewers_on_one_socket_share_payload_bytes_with_distinct_ssrcs() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut viewers: Vec<TestViewer> = (0..10).map(|_| TestViewer::new()).collect();
    for v in &mut viewers {
        join(srv.local_addr(), "/cam", v, false);
    }
    connect_all(&m, &mut viewers);

    let aus = h264_gop();
    for (i, (au, key)) in aus.iter().take(10).enumerate() {
        m.push_video(au, pts(i), *key).unwrap();
    }
    let ok = pump_all(
        &mut viewers,
        |vs| vs.iter().all(|v| v.frames.len() >= 10),
        DELIVER,
    );
    let traces: Vec<String> = viewers.iter().map(TestViewer::trace).collect();
    assert!(ok, "{traces:?}");

    let first = viewers[0].frames.clone();
    let mut ssrcs = HashSet::new();
    for v in &mut viewers {
        assert_eq!(v.frames.len(), 10);
        // Each viewer gets the same access units and RTP timestamps.
        assert_eq!(v.frames, first);
        // Every datagram came from the one media socket.
        assert_eq!(v.sources, HashSet::from([srv.media_addr()]));
        ssrcs.insert(v.video_ssrc().expect("a receive stream"));
    }
    assert_eq!(ssrcs.len(), 10, "one SSRC per viewer: {ssrcs:?}");
    assert_eq!(srv.stats().active_sessions, 10);
}

#[test]
fn mid_gop_joiner_waits_for_the_next_keyframe() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let aus = h264_gop();
    let mut a = TestViewer::new();
    join(srv.local_addr(), "/cam", &mut a, false);
    connect_all(&m, std::slice::from_mut(&mut a));

    // IDR + 5 P frames reach A alone.
    for (i, (au, key)) in aus.iter().take(6).enumerate() {
        m.push_video(au, pts(i), *key).unwrap();
    }
    assert!(a.pump(|a| a.frames.len() >= 6, DELIVER), "{}", a.trace());

    let mut b = TestViewer::new();
    join(srv.local_addr(), "/cam", &mut b, false);
    let mut both = [a, b];
    connect_all(&m, &mut both);
    // 4 more P frames, then an IDR and 2 P frames.
    let rest = aus[6..10].iter().chain([&aus[0], &aus[1], &aus[2]]);
    for (k, (au, key)) in rest.enumerate() {
        m.push_video(au, pts(6 + k), *key).unwrap();
    }
    let ok = pump_all(
        &mut both,
        |vs| vs[0].frames.len() >= 13 && vs[1].frames.len() >= 3,
        DELIVER,
    );
    let [a, b] = &both;
    assert!(ok, "{} / {}", a.trace(), b.trace());
    assert_eq!(a.frames.len(), 13);
    assert_eq!(b.frames.len(), 3);
    assert!(has_idr(&b.frames[0].1), "B starts at the second IDR");
    assert_eq!(b.frames[0], a.frames[10]);
    assert_eq!(m.stats().viewers_waiting_keyframe, 0);
}

#[test]
fn klv_goes_to_the_server_opened_channel_whatever_the_viewer_calls_its_own() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    // The viewer's own channel in the offer is called `klv` too.
    let offer = v.offer_with_channel_label("klv");
    let (status, _, answer) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 201, "{answer}");
    v.accept_answer(&answer);
    assert!(
        v.pump(|v| v.connected && v.dc_open, CONNECT),
        "{}",
        v.trace()
    );
    wait_for_the_servers_channel(&m, &mut v);
    // And a second one, opened after the server's: the server must not
    // take it for its own.
    v.open_channel("klv");
    let srv_sessions = || m.sessions().into_iter().next().expect("one session");
    assert!(
        eventually(|| srv_sessions().remote_addr.is_some(), CONNECT),
        "{}",
        v.trace()
    );
    // Let the second open reach the server before the first frame.
    v.pump(|_| false, Duration::from_millis(200));

    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        m.push_klv(&klv_record(i as u8), pts(i), 0).unwrap();
        m.push_video(au, pts(i), *key).unwrap();
    }
    let done = v.pump(|v| v.frames.len() >= 5 && v.dc_msgs.len() >= 5, DELIVER);
    assert!(done, "{}", v.trace());
    assert_eq!(v.dc_msgs.len(), 5);
    assert_eq!(v.own_channel_msgs, 0, "{}", v.trace());
    assert_eq!(m.stats().klv_dc_dropped_viewer, 0);
    assert_eq!(m.stats().klv_dc_skipped_unopened, 0);
    // A session's counters are published at most every 100 ms.
    assert!(
        eventually(|| srv_sessions().dc_messages == 5, DELIVER),
        "{:?}",
        srv_sessions()
    );
}

#[test]
fn viewer_without_data_channel_still_gets_sei() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    // No data-channel section in the offer: the server has no SCTP
    // association to open its channel on.
    let offer = v.offer(false);
    assert!(!offer.contains("m=application"), "{offer}");
    let (status, _, answer) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 201, "{answer}");
    assert!(!answer.contains("m=application"), "{answer}");
    v.accept_answer(&answer);
    connect_all(&m, std::slice::from_mut(&mut v));

    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        m.push_klv(&klv_record(i as u8), pts(i), 0).unwrap();
        m.push_video(au, pts(i), *key).unwrap();
    }
    assert!(v.pump(|v| v.frames.len() >= 5, DELIVER), "{}", v.trace());
    for (i, (_, au)) in v.frames.iter().enumerate() {
        let seis = tst_webrtc::sei::extract_klv_seis(au, VideoCodec::H264);
        assert_eq!(seis.len(), 1, "frame {i}");
        assert_eq!(seis[0].klv, klv_record(i as u8));
    }
    assert!(v.dc_msgs.is_empty());
    assert!(!v.dc_open);
    assert_eq!(v.error, None);
    assert_eq!(srv.stats().active_sessions, 1);
    // A viewer that never opened the channel is not a refused write.
    assert_eq!(m.stats().klv_dc_dropped_viewer, 0);
    let sessions = m.sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].dc_messages_dropped, 0);
}

#[test]
fn stalled_viewer_is_dropped_and_others_continue() {
    let clock = Arc::new(ManualClock::new());
    let url = WhepUrl::parse("whep://127.0.0.1:0").unwrap();
    let srv = WhepServer::bind_with_clock(url, clock.clone()).unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut viewers = [TestViewer::new(), TestViewer::new()];
    for v in &mut viewers {
        join(srv.local_addr(), "/cam", v, false);
    }
    connect_all(&m, &mut viewers);
    let [a, _b] = &mut viewers;

    // B stops: no consent checks reach the server any more. A keeps
    // answering. Each 10 s step is followed by two consent responses to A,
    // so at least one of A's checks reached the server after the clock
    // moved and A's consent stays fresh (an ice-lite server keeps a pair
    // 15 s after its last check). B's pair lapses, B is disconnected, and
    // 30 s later the reaper closes it.
    let mut steps = 0;
    while srv.stats().sessions_reaped_disconnected == 0 {
        steps += 1;
        assert!(steps <= 8, "B was never reaped: {:?}", m.sessions());
        clock.advance(Duration::from_secs(10));
        let seen = a.stun_responses;
        assert!(
            a.pump(|a| a.stun_responses >= seen + 2, CONNECT),
            "A's consent checks went unanswered: {}",
            a.trace()
        );
    }
    let s = srv.stats();
    assert_eq!(s.sessions_reaped_disconnected, 1);
    assert_eq!(s.sessions_reaped_ice_timeout, 0);
    assert_eq!(s.active_sessions, 1);

    for (i, (au, key)) in h264_gop().iter().take(3).enumerate() {
        m.push_video(au, pts(i), *key).unwrap();
    }
    assert!(a.pump(|a| a.frames.len() >= 3, DELIVER), "{}", a.trace());
}

#[test]
fn a_full_data_channel_drops_klv_and_keeps_the_video() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    // Data channel only: the frames stay small, so a viewer that stops
    // reading does not overflow its own socket buffer with video.
    let mut cfg = MountConfig::default();
    cfg.klv = KlvCarriage::DataChannelOnly;
    let m = srv.add_mount("/cam", cfg).unwrap();
    let mut v = TestViewer::new();
    join(srv.local_addr(), "/cam", &mut v, true);
    assert!(
        v.pump(|v| v.connected && v.dc_open, CONNECT),
        "{}",
        v.trace()
    );
    wait_for_the_servers_channel(&m, &mut v);

    // The viewer stops reading, so nothing acknowledges the data channel.
    // Five 100 000-byte records fill the 512 KiB send buffer; the rest are
    // refused and dropped, while the frames carrying them still go out.
    let record = vec![0x5a; 100_000];
    let aus = h264_gop();
    for (i, (au, key)) in aus.iter().take(8).enumerate() {
        m.push_klv(&record, pts(i), 0).unwrap();
        m.push_video(au, pts(i), *key).unwrap();
    }
    let dropped = eventually(
        || {
            let ms = m.stats();
            ms.klv_dc_messages_sent + ms.klv_dc_dropped_viewer == 8
        },
        DELIVER,
    );
    let ms = m.stats();
    assert!(dropped, "{ms:?}");
    assert!(ms.klv_dc_dropped_viewer >= 3, "{ms:?}");
    assert_eq!(ms.klv_dc_skipped_unopened, 0, "{ms:?}");
    // A session's counters are published at most every 100 ms.
    let session = || m.sessions().pop().expect("the session");
    assert!(
        eventually(
            || session().dc_messages_dropped == ms.klv_dc_dropped_viewer,
            DELIVER
        ),
        "{:?} {ms:?}",
        session()
    );

    // Reading again, the viewer gets every frame and every message the
    // channel took.
    let sent = ms.klv_dc_messages_sent as usize;
    let caught_up = v.pump(|v| v.frames.len() >= 8 && v.dc_msgs.len() >= sent, DELIVER);
    assert!(caught_up, "{}", v.trace());
    assert_eq!(v.frames.len(), 8);
    assert_eq!(v.dc_msgs.len(), sent);
}

#[test]
fn codec_mismatch_is_406_and_leaks_nothing() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let mut cfg = MountConfig::default();
    cfg.video = VideoCodec::H265;
    srv.add_mount("/cam", cfg).unwrap();
    let mut v = TestViewer::h264_only();
    let offer = v.offer(true);
    let (status, _, _) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 406);
    let s = srv.stats();
    assert_eq!((s.sessions_total, s.active_sessions), (0, 0));
    assert_eq!(s.sessions_rejected_codec, 1);
}

#[test]
fn viewer_cap_is_503_with_retry_after() {
    let srv = WhepServer::bind("whep://127.0.0.1:0?max_viewers=1").unwrap();
    srv.add_mount("/cam", MountConfig::default()).unwrap();
    let (first, _, _) = whep_post(
        srv.local_addr(),
        "/cam",
        &TestViewer::new().offer(true),
        None,
    );
    assert_eq!(first, 201);
    let (second, headers, _) = whep_post(
        srv.local_addr(),
        "/cam",
        &TestViewer::new().offer(true),
        None,
    );
    assert_eq!(second, 503);
    assert_eq!(headers["retry-after"], "5");
    let s = srv.stats();
    assert_eq!((s.active_sessions, s.sessions_rejected_cap), (1, 1));
}

#[test]
fn bearer_token_is_enforced() {
    const CHALLENGE: &str = r#"Bearer realm="whep""#;
    let srv = WhepServer::bind("whep://127.0.0.1:0?token=abc").unwrap();
    srv.add_mount("/cam", MountConfig::default()).unwrap();
    let offer = TestViewer::new().offer(true);
    let (none, headers, _) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(none, 401);
    assert_eq!(headers["www-authenticate"], CHALLENGE);
    let (wrong, headers, _) = whep_post(srv.local_addr(), "/cam", &offer, Some("abd"));
    assert_eq!(wrong, 401);
    assert_eq!(headers["www-authenticate"], CHALLENGE);
    let (right, headers, _) = whep_post(srv.local_addr(), "/cam", &offer, Some("abc"));
    assert_eq!(right, 201);
    // Ending the session needs the token too.
    let location = &headers["location"];
    let (delete, headers, _) = http(srv.local_addr(), "DELETE", location, &[], b"");
    assert_eq!(delete, 401);
    assert_eq!(headers["www-authenticate"], CHALLENGE);
    let auth = [("Authorization", "Bearer abc")];
    let (delete, _, _) = http(srv.local_addr(), "DELETE", location, &auth, b"");
    assert_eq!(delete, 200);
    assert_eq!(srv.stats().sessions_rejected_auth, 3);
}

#[test]
fn delete_ends_the_session() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    let location = join(srv.local_addr(), "/cam", &mut v, true);
    assert_eq!(srv.stats().active_sessions, 1);
    let (status, _, _) = http(srv.local_addr(), "DELETE", &location, &[], b"");
    assert_eq!(status, 200);
    // The delete is answered by the media thread after the session is
    // gone, so the next read sees it.
    assert_eq!(srv.stats().active_sessions, 0);
    assert_eq!(srv.mount_stats("/cam").unwrap().viewers, 0);
    let (again, _, _) = http(srv.local_addr(), "DELETE", &location, &[], b"");
    assert_eq!(again, 404);
    let id = location.rsplit('/').next().unwrap();
    let (other, _, _) = http(
        srv.local_addr(),
        "DELETE",
        &format!("/nope/sessions/{id}"),
        &[],
        b"",
    );
    assert_eq!(other, 404);
}

/// The statistics readers show a session from its `201` on and stop showing
/// it from its DELETE's `200` on, read at once, with no wait between.
#[test]
fn a_session_shows_in_both_readers_from_its_201_until_its_delete() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    for round in 0..5 {
        let offer = TestViewer::new().offer(true);
        let (status, headers, _) = whep_post(srv.local_addr(), "/cam", &offer, None);
        assert_eq!(status, 201, "round {round}");
        let location = &headers["location"];
        let sessions = m.sessions();
        assert_eq!(srv.stats().active_sessions, 1, "round {round}");
        assert_eq!(sessions.len(), 1, "round {round}");
        assert!(location.ends_with(&sessions[0].id), "round {round}");
        let (status, _, _) = http(srv.local_addr(), "DELETE", location, &[], b"");
        assert_eq!(status, 200, "round {round}");
        assert!(m.sessions().is_empty(), "round {round}");
        assert_eq!(srv.stats().active_sessions, 0, "round {round}");
    }
    assert_eq!(srv.stats().sessions_total, 5);
}

/// After `stop` the readers show the media thread's final state at once: no
/// session, and the counters it kept.
#[test]
fn after_stop_the_readers_show_no_session() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    join(srv.local_addr(), "/cam", &mut v, false);
    connect_all(&m, std::slice::from_mut(&mut v));
    assert_eq!(srv.stats().active_sessions, 1);
    srv.stop();
    let s = srv.stats();
    assert_eq!((s.active_sessions, s.sessions_total), (0, 1));
    assert!(m.sessions().is_empty());
}

/// The media thread's test hook: a datagram starting with these bytes makes
/// it sleep for 3 s.
#[cfg(feature = "test-hooks")]
pub(crate) const STALL_MARKER: &[u8] = b"\x80tsthookstall";

/// A stalled media thread does not hold up a statistics read, and the read
/// still shows the connected viewer.
#[cfg(feature = "test-hooks")]
#[test]
fn stats_answer_while_the_media_thread_is_stalled() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    join(srv.local_addr(), "/cam", &mut v, false);
    connect_all(&m, std::slice::from_mut(&mut v));
    assert!(
        eventually(
            || m.sessions().len() == 1 && srv.stats().active_sessions == 1,
            CONNECT
        ),
        "{:?}",
        srv.stats()
    );

    let poke = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    poke.send_to(STALL_MARKER, srv.media_addr()).unwrap();
    assert!(
        eventually(|| srv.stall_for_test().0.is_some(), CONNECT),
        "the media thread never stalled"
    );
    let t = Instant::now();
    let sessions = m.sessions();
    let sessions_took = t.elapsed();
    let t = Instant::now();
    let stats = srv.stats();
    let stats_took = t.elapsed();
    let returned = Instant::now();
    let (_, woke) = srv.stall_for_test();

    // 500 ms, not microseconds: under ThreadSanitizer a run's first events
    // can stall for seconds.
    let bound = Duration::from_millis(500);
    let seen = format!(
        "sessions() took {sessions_took:?} and read {} sessions; stats() took {stats_took:?} \
         and read {} active",
        sessions.len(),
        stats.active_sessions
    );
    assert!(sessions_took < bound && stats_took < bound, "{seen}");
    assert_eq!((sessions.len(), stats.active_sessions), (1, 1), "{seen}");
    assert!(
        woke.is_none_or(|w| returned < w),
        "the reads waited for the media thread to wake"
    );
}

/// A trickle-ICE fragment as a WHEP player sends it.
const SDP_FRAG: &[u8] = b"a=ice-ufrag:0000\r\na=ice-pwd:00000000000000000000000000\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:0\r\n\
a=candidate:1 1 UDP 2122252543 192.0.2.1 50000 typ host\r\n";

/// An ICE-restart fragment: new credentials, sent with `If-Match: *`.
const ICE_RESTART_FRAG: &[u8] = b"a=ice-ufrag:1111\r\na=ice-pwd:11111111111111111111111111\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:0\r\n";

/// Neither trickle ICE nor ICE restart is supported, so a session resource
/// refuses PATCH whatever it carries, and the refusal leaves the session
/// as it was.
#[test]
fn patch_on_a_live_session_is_405_and_the_session_survives() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    let location = join(srv.local_addr(), "/cam", &mut v, true);
    for (headers, body) in [
        (
            &[("Content-Type", "application/trickle-ice-sdpfrag")][..],
            SDP_FRAG,
        ),
        (
            &[("Content-Type", "text/plain")][..],
            &b"\x00not a fragment"[..],
        ),
        (
            &[
                ("Content-Type", "application/trickle-ice-sdpfrag"),
                ("If-Match", "*"),
            ][..],
            ICE_RESTART_FRAG,
        ),
    ] {
        let (status, resp_headers, _) = http(srv.local_addr(), "PATCH", &location, headers, body);
        assert_eq!(status, 405);
        assert_eq!(resp_headers["allow"], "DELETE, OPTIONS");
        assert_eq!(srv.stats().active_sessions, 1);
    }
    connect_all(&m, std::slice::from_mut(&mut v));
    for (i, (au, key)) in h264_gop().iter().take(3).enumerate() {
        m.push_video(au, pts(i), *key).unwrap();
    }
    assert!(v.pump(|v| v.frames.len() >= 3, DELIVER), "{}", v.trace());
}

/// The method check comes before the bearer check: a PATCH is refused for
/// what it is, and does not count as a failed authentication.
#[test]
fn a_method_the_target_does_not_take_is_refused_before_auth() {
    let srv = WhepServer::bind("whep://127.0.0.1:0?token=abc").unwrap();
    srv.add_mount("/cam", MountConfig::default()).unwrap();
    let offer = TestViewer::new().offer(true);
    let (status, headers, _) = whep_post(srv.local_addr(), "/cam", &offer, Some("abc"));
    assert_eq!(status, 201);
    let location = &headers["location"];
    for (method, target, body, allow) in [
        ("PATCH", location.as_str(), SDP_FRAG, "DELETE, OPTIONS"),
        (
            "POST",
            location.as_str(),
            offer.as_bytes(),
            "DELETE, OPTIONS",
        ),
        ("DELETE", "/cam", &b""[..], "POST, OPTIONS"),
    ] {
        let (status, headers, _) = http(srv.local_addr(), method, target, &[], body);
        assert_eq!(status, 405, "{method} {target}");
        assert_eq!(headers["allow"], allow, "{method} {target}");
    }
    assert_eq!(srv.stats().sessions_rejected_auth, 0);
    assert_eq!(srv.stats().active_sessions, 1);
}

#[test]
fn delete_on_another_mount_is_404() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    srv.add_mount("/cam", MountConfig::default()).unwrap();
    srv.add_mount("/other", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    let location = join(srv.local_addr(), "/cam", &mut v, true);
    let id = location.rsplit('/').next().unwrap();
    // The other mount exists, but the session is not one of its own.
    let (status, _, _) = http(
        srv.local_addr(),
        "DELETE",
        &format!("/other/sessions/{id}"),
        &[],
        b"",
    );
    assert_eq!(status, 404);
    assert_eq!(srv.stats().active_sessions, 1);
    assert_eq!(srv.mount_stats("/cam").unwrap().viewers, 1);
    let (own, _, _) = http(srv.local_addr(), "DELETE", &location, &[], b"");
    assert_eq!(own, 200);
    assert_eq!(srv.stats().active_sessions, 0);
}

#[test]
fn preflight_patch_and_unknown_mount() {
    let srv = WhepServer::bind("whep://127.0.0.1:0?cors_origin=https://ops.example").unwrap();
    srv.add_mount("/cam", MountConfig::default()).unwrap();
    let addr = srv.local_addr();

    let (status, headers, _) = http(addr, "OPTIONS", "/cam", &[], b"");
    assert_eq!(status, 204);
    assert_eq!(
        headers["access-control-allow-origin"],
        "https://ops.example"
    );
    assert_eq!(
        headers["access-control-allow-methods"],
        "POST, DELETE, OPTIONS"
    );
    // mediamtx-style players send the trickle PATCH with `If-Match`, so a
    // cross-origin preflight must allow it.
    assert_eq!(
        headers["access-control-allow-headers"],
        "Authorization, Content-Type, If-Match"
    );
    assert_eq!(headers["access-control-expose-headers"], "Location");

    // A 405 on the endpoint lists the endpoint's own methods.
    for method in ["PATCH", "GET"] {
        let (status, headers, _) = http(addr, method, "/cam", &[], b"");
        assert_eq!(status, 405, "{method}");
        assert_eq!(headers["allow"], "POST, OPTIONS");
    }
    let offer = TestViewer::new().offer(true);
    let (status, _, _) = whep_post(addr, "/nope", &offer, None);
    assert_eq!(status, 404);
    let (status, _, _) = whep_post(addr, "/", &offer, None);
    assert_eq!(status, 404);
    let (status, _, _) = whep_post(addr, "/cam", "v=0 this is no offer", None);
    assert_eq!(status, 400);
    assert_eq!(srv.stats().sessions_total, 0);
}

/// A `recvonly` offer whose `rtx` payload 125 names both VP8 and VP9 as
/// its `apt`: two formats would claim one payload number.
const SHARED_RTX_OFFER: &str = "v=0\r\n\
o=- 1 0 IN IP4 0.0.0.0\r\n\
s=-\r\n\
t=0 0\r\n\
a=fingerprint:sha-256 AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 120 121 125\r\n\
c=IN IP4 0.0.0.0\r\n\
a=recvonly\r\n\
a=mid:0\r\n\
a=ice-ufrag:00000000\r\n\
a=ice-pwd:00000000000000000000000000000000\r\n\
a=setup:actpass\r\n\
a=rtcp-mux\r\n\
a=rtpmap:120 VP8/90000\r\n\
a=rtpmap:121 VP9/90000\r\n\
a=rtpmap:125 rtx/90000\r\n\
a=fmtp:125 apt=120\r\n\
a=fmtp:125 apt=121\r\n";

#[test]
fn an_offer_mapping_one_payload_type_to_two_formats_is_400_and_the_server_keeps_serving() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    srv.add_mount("/cam", MountConfig::default()).unwrap();
    let (status, _, _) = whep_post(srv.local_addr(), "/cam", SHARED_RTX_OFFER, None);
    assert_eq!(status, 400);
    let (status, _, _) = whep_post(
        srv.local_addr(),
        "/cam",
        &TestViewer::new().offer(true),
        None,
    );
    assert_eq!(status, 201);
    assert_eq!(srv.stats().sessions_total, 1);
}

/// Chrome's offer with a one-entry BUNDLE group and no `a=mid` on its
/// second section.
fn mid_less_section_offer() -> String {
    let chrome = include_str!("../fixtures/offers/chrome-155.sdp");
    let cut = chrome.replace("a=group:BUNDLE 0 1", "a=group:BUNDLE 0");
    assert!(cut.contains("a=mid:1"));
    cut.lines()
        .filter(|l| l.trim_end() != "a=mid:1")
        .map(|l| format!("{l}\r\n"))
        .collect()
}

/// str0m 0.24 rejects a media section without `a=mid` while parsing the
/// offer, so it never reaches the code that would panic on it. This pins
/// that: if a str0m bump stops rejecting it at parse, this test fails,
/// and the panic containment around `accept_offer` in the media thread is
/// what keeps every other viewer alive.
#[test]
fn an_offer_with_a_mid_less_media_line_is_400_and_the_server_keeps_serving() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    srv.add_mount("/cam", MountConfig::default()).unwrap();
    let (status, _, _) = whep_post(srv.local_addr(), "/cam", &mid_less_section_offer(), None);
    assert_eq!(status, 400);
    let (status, _, _) = whep_post(
        srv.local_addr(),
        "/cam",
        &TestViewer::new().offer(true),
        None,
    );
    assert_eq!(status, 201);
    assert_eq!(srv.stats().sessions_total, 1);
}

/// Chrome's offer with its audio section first, the order a player that
/// adds audio before video sends.
const AUDIO_FIRST_OFFER: &str = include_str!("../fixtures/offers/chrome-157-audio-first.sdp");

/// On a mount that drops audio the audio section is rejected, so the
/// answer's candidates must sit on the first section of its BUNDLE group:
/// a browser checks no candidate of a rejected section.
#[test]
fn an_audio_first_offer_on_a_dropping_mount_gets_its_candidates_on_the_bundle_tag() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    srv.add_mount("/cam", MountConfig::default()).unwrap();
    let (status, _, answer) = whep_post(srv.local_addr(), "/cam", AUDIO_FIRST_OFFER, None);
    assert_eq!(status, 201, "{answer}");
    let tag = answer
        .lines()
        .find_map(|l| l.strip_prefix("a=group:BUNDLE "))
        .and_then(|mids| mids.split_whitespace().next())
        .expect("a BUNDLE group")
        .to_string();
    let mut tagged = 0;
    for section in answer.split("\r\nm=").skip(1) {
        let mid = section
            .lines()
            .find_map(|l| l.strip_prefix("a=mid:"))
            .expect("a mid")
            .trim_end();
        let candidates = section
            .lines()
            .filter(|l| l.starts_with("a=candidate:"))
            .count();
        if section.starts_with("audio 0 ") {
            assert_eq!(candidates, 0, "the rejected audio section:\nm={section}");
        }
        if mid == tag {
            assert!(candidates > 0, "the BUNDLE tag {tag}:\nm={section}");
            tagged += 1;
        }
    }
    assert_eq!(tagged, 1, "{answer}");
}

/// A panic while a session is being initialised, after str0m accepted the
/// offer, refuses that offer with 500 and leaves the media thread, its
/// connected viewers and the session count alone.
#[cfg(feature = "test-hooks")]
#[test]
fn a_panic_while_initialising_a_session_is_500_and_viewers_keep_playing() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut a = TestViewer::new();
    join(srv.local_addr(), "/cam", &mut a, false);
    connect_all(&m, std::slice::from_mut(&mut a));
    let sessions = srv.stats().sessions_total;

    let offer = TestViewer::new().offer(true);
    let poisoned = offer.replacen("a=ice-ufrag:", "a=ice-ufrag:tsthookpanic", 1);
    assert_ne!(poisoned, offer);
    let (status, _, _) = whep_post(srv.local_addr(), "/cam", &poisoned, None);
    assert_eq!(status, 500);
    assert_eq!(srv.stats().sessions_total, sessions);

    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        m.push_video(au, pts(i), *key).unwrap();
    }
    assert!(a.pump(|v| v.frames.len() >= 5, DELIVER), "{}", a.trace());
    let (status, _, _) = whep_post(
        srv.local_addr(),
        "/cam",
        &TestViewer::new().offer(true),
        None,
    );
    assert_eq!(status, 201);
    assert_eq!(srv.stats().sessions_total, sessions + 1);
}

/// The viewer limit changes while the server runs: 0 refuses the next offer
/// and keeps the connected viewer playing, raising it admits again, and it
/// takes 0 to 64.
#[test]
fn the_viewer_limit_changes_while_running() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut a = TestViewer::new();
    join(srv.local_addr(), "/cam", &mut a, false);
    connect_all(&m, std::slice::from_mut(&mut a));

    srv.set_max_viewers(0).unwrap();
    let offer = TestViewer::new().offer(true);
    let (status, headers, _) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 503);
    assert_eq!(headers.get("retry-after").map(String::as_str), Some("5"));
    let s = srv.stats();
    assert_eq!(
        (s.sessions_rejected_cap, s.active_sessions),
        (1, 1),
        "{s:?}"
    );
    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        m.push_video(au, pts(i), *key).unwrap();
    }
    assert!(a.pump(|v| v.frames.len() >= 5, DELIVER), "{}", a.trace());

    srv.set_max_viewers(2).unwrap();
    let offer = TestViewer::new().offer(true);
    let (status, _, _) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 201);
    assert_eq!(srv.stats().active_sessions, 2);

    assert!(matches!(
        srv.set_max_viewers(65),
        Err(WhepServerError::InvalidServerConfig { .. })
    ));
    srv.set_max_viewers(64).unwrap();
    srv.stop();
    assert!(matches!(
        srv.set_max_viewers(1),
        Err(WhepServerError::Shutdown)
    ));
}

/// Ending one mount's sessions closes exactly those: the other mount's
/// viewer keeps playing, the ended sessions' resources are gone, and the
/// mount admits new viewers.
#[test]
fn ending_one_mounts_sessions_leaves_the_other_mount_playing() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let ma = srv.add_mount("/a", MountConfig::default()).unwrap();
    let mb = srv.add_mount("/b", MountConfig::default()).unwrap();
    let mut on_a = [TestViewer::new(), TestViewer::new()];
    let ended: Vec<String> = on_a
        .iter_mut()
        .map(|v| join(srv.local_addr(), "/a", v, false))
        .collect();
    connect_all(&ma, &mut on_a);
    let mut b = TestViewer::new();
    join(srv.local_addr(), "/b", &mut b, false);
    connect_all(&mb, std::slice::from_mut(&mut b));

    assert_eq!(srv.end_sessions("/a").unwrap(), 2);
    assert!(ma.sessions().is_empty(), "{:?}", ma.sessions());
    assert_eq!(mb.sessions().len(), 1);
    assert_eq!(srv.stats().active_sessions, 1);
    assert_eq!(srv.end_sessions("/a").unwrap(), 0);

    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        mb.push_video(au, pts(i), *key).unwrap();
    }
    assert!(b.pump(|v| v.frames.len() >= 5, DELIVER), "{}", b.trace());
    for location in &ended {
        let (status, _, _) = http(srv.local_addr(), "DELETE", location, &[], b"");
        assert_eq!(status, 404, "{location}");
    }
    let offer = TestViewer::new().offer(true);
    let (status, _, _) = whep_post(srv.local_addr(), "/a", &offer, None);
    assert_eq!(status, 201);
    assert_eq!(ma.sessions().len(), 1);

    match srv.end_sessions("/nowhere") {
        Err(WhepServerError::MountNotFound { path }) => assert_eq!(path, "/nowhere"),
        other => panic!("{other:?}"),
    }
    srv.stop();
    assert!(matches!(
        srv.end_sessions("/a"),
        Err(WhepServerError::Shutdown)
    ));
}

/// A media thread held past the request's bound makes `end_sessions` a
/// `Timeout`, never `Ok(0)`; once the thread wakes it does what was asked.
#[cfg(feature = "test-hooks")]
#[test]
fn ending_sessions_while_the_media_thread_is_stalled_is_a_timeout() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let poke = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    // The stall lasts 3 s and the request's bound is 2 s: a call that
    // starts more than 1 s into the stall may be answered, which says
    // nothing; such a round is run again.
    for round in 0..3 {
        let mut v = TestViewer::new();
        join(srv.local_addr(), "/cam", &mut v, false);
        connect_all(&m, std::slice::from_mut(&mut v));
        let before = srv.stall_for_test().0;
        poke.send_to(STALL_MARKER, srv.media_addr()).unwrap();
        assert!(
            eventually(|| srv.stall_for_test().0 != before, CONNECT),
            "round {round}: the media thread never stalled"
        );
        let began = srv.stall_for_test().0.expect("the stall began");
        let called = Instant::now();
        let got = srv.end_sessions("/cam");
        let into_stall = called.saturating_duration_since(began);
        match got {
            Err(WhepServerError::Timeout) => {
                assert!(
                    eventually(
                        || m.sessions().is_empty() && srv.stats().active_sessions == 0,
                        CONNECT
                    ),
                    "round {round}: the sessions were not ended after the stall: {:?}",
                    m.sessions()
                );
                assert!(srv.stall_for_test().1.is_some());
                return;
            }
            Ok(_) if into_stall > Duration::from_millis(900) => {}
            other => panic!("round {round}: {other:?}, called {into_stall:?} into the stall"),
        }
    }
    panic!("every call started too late into the stall to judge");
}

/// The media thread's test hooks: a datagram starting with the first
/// panics while it is classified, from any source; one starting with the
/// second panics in the step of the session that accepted it.
#[cfg(feature = "test-hooks")]
const CLASSIFY_PANIC_MARKER: &[u8] = b"\x80tsthookclassify";
#[cfg(feature = "test-hooks")]
const SESSION_PANIC_MARKER: &[u8] = b"\x80tsthooksession";

/// A panic in one session's own step ends that session only: the other
/// viewer on the mount keeps playing, the count says why, and the ended
/// session's resource is gone.
#[cfg(feature = "test-hooks")]
#[test]
fn a_panic_in_one_session_ends_only_that_session() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut viewers = [TestViewer::new(), TestViewer::new()];
    let ended = join(srv.local_addr(), "/cam", &mut viewers[0], false);
    join(srv.local_addr(), "/cam", &mut viewers[1], false);
    connect_all(&m, &mut viewers);
    let [a, b] = &mut viewers;

    // From the viewer's own socket, so its session accepts the datagram.
    a.sock
        .send_to(SESSION_PANIC_MARKER, srv.media_addr())
        .unwrap();
    assert!(
        eventually(|| srv.stats().sessions_ended_panic == 1, CONNECT),
        "the panicked session is still open: {:?} {:?}",
        srv.stats(),
        m.sessions()
    );
    let s = srv.stats();
    assert_eq!((s.active_sessions, s.datagrams_panicked), (1, 0), "{s:?}");
    let left = m.sessions();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(!ended.ends_with(&left[0].id), "{ended} {left:?}");

    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        m.push_video(au, pts(i), *key).unwrap();
    }
    assert!(b.pump(|v| v.frames.len() >= 5, DELIVER), "{}", b.trace());
    let (status, _, _) = http(srv.local_addr(), "DELETE", &ended, &[], b"");
    assert_eq!(status, 404);
    assert_eq!(srv.stats().sessions_ended_panic, 1);
}

/// A panic while a datagram is classified, before any session owns it,
/// drops the datagram and closes no session: anyone can send one.
#[cfg(feature = "test-hooks")]
#[test]
fn a_panic_classifying_a_datagram_closes_no_session() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut viewers = [TestViewer::new(), TestViewer::new()];
    join(srv.local_addr(), "/cam", &mut viewers[0], false);
    join(srv.local_addr(), "/cam", &mut viewers[1], false);
    connect_all(&m, &mut viewers);
    let unrouted = srv.stats().datagrams_unrouted;

    let stranger = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    stranger
        .send_to(CLASSIFY_PANIC_MARKER, srv.media_addr())
        .unwrap();
    assert!(
        eventually(|| srv.stats().datagrams_panicked == 1, CONNECT),
        "{:?}",
        srv.stats()
    );
    let s = srv.stats();
    assert_eq!(
        (
            s.active_sessions,
            s.sessions_ended_panic,
            s.datagrams_unrouted
        ),
        (2, 0, unrouted),
        "{s:?}"
    );
    assert_eq!(m.sessions().len(), 2);

    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        m.push_video(au, pts(i), *key).unwrap();
    }
    assert!(
        pump_all(
            &mut viewers,
            |vs| vs.iter().all(|v| v.frames.len() >= 5),
            DELIVER
        ),
        "{:?}",
        viewers.iter().map(TestViewer::trace).collect::<Vec<_>>()
    );
}

/// More of the media thread's test hooks, each sent from a viewer's own
/// socket so its session accepts the datagram. The first holds that
/// session's step until the next control request is queued (at most
/// [`HOLD_LIMIT`]), then panics there, so the request is read in the same
/// pass, while the panicked session is still in the table; the pass then
/// holds again before that session is removed, until the next request.
/// The second panics, and so does every later step of that session.
#[cfg(feature = "test-hooks")]
const HOLD_THEN_PANIC_MARKER: &[u8] = b"\x80tsthookholdpanic";
#[cfg(feature = "test-hooks")]
const HOLD_LIMIT: Duration = Duration::from_millis(1500);
#[cfg(feature = "test-hooks")]
const BROKEN_SESSION_MARKER: &[u8] = b"\x80tsthookbroken";

/// A server with one mount and two connected viewers; the first one's
/// session is first in the media thread's table.
#[cfg(feature = "test-hooks")]
fn two_viewers(url: &str) -> (WhepServer, MountHandle, [TestViewer; 2], String) {
    let srv = WhepServer::bind(url).unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut viewers = [TestViewer::new(), TestViewer::new()];
    let first = join(srv.local_addr(), "/cam", &mut viewers[0], false);
    join(srv.local_addr(), "/cam", &mut viewers[1], false);
    connect_all(&m, &mut viewers);
    (srv, m, viewers, first)
}

/// Sends the hold-then-panic trigger from `v`'s socket and returns when
/// the first hold began.
#[cfg(feature = "test-hooks")]
fn hold_then_panic(srv: &WhepServer, v: &TestViewer) -> Instant {
    let before = srv.stall_for_test().0;
    v.sock
        .send_to(HOLD_THEN_PANIC_MARKER, srv.media_addr())
        .unwrap();
    assert!(
        eventually(|| srv.stall_for_test().0 != before, CONNECT),
        "the session's step was never held"
    );
    srv.stall_for_test().0.expect("the hold began")
}

/// Waits until the second hold, before the panicked session is removed,
/// has begun, then ends it with a request queued after that.
#[cfg(feature = "test-hooks")]
fn end_the_second_hold(srv: &WhepServer, first: Instant) {
    assert!(
        eventually(|| srv.stall_for_test().0 != Some(first), CONNECT),
        "the pass never held before removing the panicked session"
    );
    assert!(srv.wake_for_test());
}

/// An offer read in the pass of a session panic: the panicked session
/// counts neither against the cap nor in what is published in reply.
#[cfg(feature = "test-hooks")]
#[test]
fn an_offer_in_the_pass_of_a_session_panic_does_not_count_that_session() {
    // A round whose reads end after both holds could have run out says
    // nothing (the session may be gone by then); it is run again.
    for round in 0..3 {
        let (srv, m, mut viewers, ended) = two_viewers("whep://127.0.0.1:0?max_viewers=2");
        let began = hold_then_panic(&srv, &viewers[0]);
        let offer = TestViewer::new().offer(true);
        let (status, headers, answer) = whep_post(srv.local_addr(), "/cam", &offer, None);
        let (stats, listed, gauge) = (srv.stats(), m.sessions(), m.stats().viewers);
        let read_in_time = began.elapsed() < HOLD_LIMIT;
        end_the_second_hold(&srv, began);
        if !read_in_time {
            continue;
        }
        assert_eq!(status, 201, "round {round}: {answer} {stats:?}");
        assert_eq!(
            (stats.active_sessions, stats.sessions_ended_panic),
            (2, 1),
            "round {round}: {stats:?}"
        );
        assert_eq!(listed.len(), 2, "round {round}: {listed:?}");
        assert!(
            !listed.iter().any(|s| ended.ends_with(&s.id)),
            "round {round}: the panicked session is listed: {ended} {listed:?}"
        );
        assert!(
            listed.iter().any(|s| headers["location"].ends_with(&s.id)),
            "round {round}: {listed:?}"
        );
        assert_eq!(gauge, 2, "round {round}");

        let (status, _, _) = http(srv.local_addr(), "DELETE", &ended, &[], b"");
        assert_eq!(status, 404);
        for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
            m.push_video(au, pts(i), *key).unwrap();
        }
        assert!(
            viewers[1].pump(|v| v.frames.len() >= 5, DELIVER),
            "{}",
            viewers[1].trace()
        );
        assert_eq!(srv.stats().sessions_ended_panic, 1);
        return;
    }
    panic!("no round read the replies before the holds ran out");
}

/// `end_sessions` read in the pass of a session panic counts only the
/// sessions that were still open.
#[cfg(feature = "test-hooks")]
#[test]
fn end_sessions_in_the_pass_of_a_session_panic_counts_only_open_sessions() {
    for round in 0..3 {
        let (srv, m, viewers, _) = two_viewers("whep://127.0.0.1:0");
        let began = hold_then_panic(&srv, &viewers[0]);
        let ended = srv.end_sessions("/cam");
        let (stats, listed, gauge) = (srv.stats(), m.sessions(), m.stats().viewers);
        let read_in_time = began.elapsed() < HOLD_LIMIT;
        end_the_second_hold(&srv, began);
        if !read_in_time {
            continue;
        }
        assert_eq!(
            ended.unwrap(),
            1,
            "round {round}: only one session was open"
        );
        assert_eq!(
            (stats.active_sessions, stats.sessions_ended_panic),
            (0, 1),
            "round {round}: {stats:?}"
        );
        assert!(listed.is_empty(), "round {round}: {listed:?}");
        assert_eq!(gauge, 0, "round {round}");
        return;
    }
    panic!("no round read the replies before the holds ran out");
}

/// A panic that leaves a session's state broken, so its every later step
/// would panic too, ends the session once and is counted once.
#[cfg(feature = "test-hooks")]
#[test]
fn a_session_whose_every_step_panics_is_counted_once() {
    let (srv, m, mut viewers, ended) = two_viewers("whep://127.0.0.1:0");
    viewers[0]
        .sock
        .send_to(BROKEN_SESSION_MARKER, srv.media_addr())
        .unwrap();
    assert!(
        eventually(|| srv.stats().sessions_ended_panic >= 1, CONNECT),
        "{:?}",
        srv.stats()
    );
    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        m.push_video(au, pts(i), *key).unwrap();
    }
    assert!(
        viewers[1].pump(|v| v.frames.len() >= 5, DELIVER),
        "{}",
        viewers[1].trace()
    );
    assert!(srv.wake_for_test());
    let s = srv.stats();
    assert_eq!((s.sessions_ended_panic, s.active_sessions), (1, 1), "{s:?}");
    let (status, _, _) = http(srv.local_addr(), "DELETE", &ended, &[], b"");
    assert_eq!(status, 404);
}

/// A test hook sent from a viewer's own socket: from then on, asking that
/// viewer's session whether it accepts a datagram panics.
#[cfg(feature = "test-hooks")]
const ACCEPTS_PANIC_MARKER: &[u8] = b"\x80tsthookacceptspanic";

/// Posts an offer whose ICE ufrag carries a test hook: asking the session
/// it creates whether it accepts a datagram panics, for every datagram.
/// That session never connects, so until the ICE timeout (10 s) reaps it,
/// it is asked about every datagram the sessions before it do not take.
#[cfg(feature = "test-hooks")]
fn post_a_session_whose_check_panics(srv: &WhepServer) {
    let offer = TestViewer::new().offer(false);
    let rigged = offer.replacen("a=ice-ufrag:", "a=ice-ufrag:tsthookcheckpanic", 1);
    assert_ne!(rigged, offer);
    let (status, _, answer) = whep_post(srv.local_addr(), "/cam", &rigged, None);
    assert_eq!(status, 201, "{answer}");
}

/// Posts `v`'s offer and takes the answer; returns (offer, answer).
#[cfg(feature = "test-hooks")]
fn post(srv: &WhepServer, v: &mut TestViewer) -> (String, String) {
    let offer = v.offer(false);
    let (status, _, answer) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 201, "{answer}");
    v.accept_answer(&answer);
    (offer, answer)
}

/// `(datagrams_panicked, datagrams_unrouted)` once they have stopped
/// moving: no datagram sent before the call is still on its way.
#[cfg(feature = "test-hooks")]
fn quiet_counts(srv: &WhepServer) -> (u64, u64) {
    let read = || {
        assert!(srv.wake_for_test());
        let s = srv.stats();
        (s.datagrams_panicked, s.datagrams_unrouted)
    };
    let mut last = read();
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(30));
        let now = read();
        if now == last {
            return now;
        }
        last = now;
    }
    panic!("the datagram counters kept moving: {last:?}");
}

/// A session whose check of a datagram panics is skipped for that datagram
/// only: the sessions after it in the table still connect and take their
/// datagrams, and nothing is closed. The rigged session is still
/// connecting, the only kind of session that is asked.
#[cfg(feature = "test-hooks")]
#[test]
fn a_session_whose_matching_panics_cuts_no_other_session_off() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    post_a_session_whose_check_panics(&srv);
    let mut viewers = [TestViewer::new(), TestViewer::new()];
    let sdp: Vec<(String, String)> = viewers.iter_mut().map(|v| post(&srv, v)).collect();
    connect_all(&m, &mut viewers);
    let (panicked, unrouted) = quiet_counts(&srv);
    assert!(
        panicked >= 1,
        "no datagram met the panic: {:?}",
        srv.stats()
    );

    // One datagram from the second viewer: the rigged session panics, the
    // first viewer's does not take it, the second viewer's answers it. It
    // is counted once, and not as unrouted.
    let check = binding_request(&sdp[1].0, &sdp[1].1);
    assert!(answered(srv.media_addr(), &viewers[1].sock, &check));
    assert_eq!(
        quiet_counts(&srv),
        (panicked + 1, unrouted),
        "{:?}",
        srv.stats()
    );

    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        m.push_video(au, pts(i), *key).unwrap();
    }
    for v in &mut viewers {
        assert!(v.pump(|v| v.frames.len() >= 5, DELIVER), "{}", v.trace());
    }
    let s = srv.stats();
    assert_eq!(
        (
            s.active_sessions,
            s.sessions_ended_panic,
            s.sessions_reaped_ice_timeout
        ),
        (3, 0, 0),
        "{s:?}"
    );
}

/// After one skipped session, the rest are asked without their own guard:
/// a second session that panics for the same datagram drops it, so one
/// datagram costs at most two panics. A viewer after both cannot connect.
#[cfg(feature = "test-hooks")]
#[test]
fn a_second_session_whose_matching_panics_drops_the_datagram() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    post_a_session_whose_check_panics(&srv);
    post_a_session_whose_check_panics(&srv);
    let mut late = TestViewer::new();
    let (offer, answer) = post(&srv, &mut late);
    // Proving a negative: two seconds of the late viewer's checks.
    assert!(
        !late.pump(|v| v.connected, Duration::from_secs(2)),
        "a datagram reached a session after two that panicked: {:?}",
        srv.stats()
    );

    // One more datagram from the late viewer: dropped at the second panic,
    // counted once, and not as unrouted.
    let (panicked, unrouted) = quiet_counts(&srv);
    let check = binding_request(&offer, &answer);
    assert!(!answered(srv.media_addr(), &late.sock, &check));
    assert_eq!(
        quiet_counts(&srv),
        (panicked + 1, unrouted),
        "{:?}",
        srv.stats()
    );
    let s = srv.stats();
    assert_eq!(
        (
            s.active_sessions,
            s.sessions_ended_panic,
            s.sessions_reaped_ice_timeout
        ),
        (3, 0, 0),
        "{s:?}"
    );
    assert_eq!(m.sessions().len(), 3);
}

/// A connected session is matched by its viewer's address without asking
/// str0m: its datagrams reach it even when asking it would panic, and a
/// stranger's datagram costs no panic either.
#[cfg(feature = "test-hooks")]
#[test]
fn a_connected_session_takes_its_datagrams_without_being_asked() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut viewers = [TestViewer::new(), TestViewer::new()];
    let sdp: Vec<(String, String)> = viewers.iter_mut().map(|v| post(&srv, v)).collect();
    connect_all(&m, &mut viewers);
    // From here asking the first viewer's session panics. The trigger and
    // the check after it leave the same socket, and the server reads its
    // socket in order, so the trigger is in effect for the check.
    viewers[0]
        .sock
        .send_to(ACCEPTS_PANIC_MARKER, srv.media_addr())
        .unwrap();
    let (panicked, unrouted) = quiet_counts(&srv);
    for (v, (offer, answer)) in viewers.iter().zip(&sdp) {
        let check = binding_request(offer, answer);
        assert!(
            answered(srv.media_addr(), &v.sock, &check),
            "{:?}",
            srv.stats()
        );
    }
    let stranger = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    stranger
        .send_to(b"\x80\x60\x00\x01not-for-anyone", srv.media_addr())
        .unwrap();
    assert!(eventually(
        || srv.stats().datagrams_unrouted > unrouted,
        CONNECT
    ));
    assert_eq!(
        quiet_counts(&srv),
        (panicked, unrouted + 1),
        "{:?}",
        srv.stats()
    );

    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        m.push_video(au, pts(i), *key).unwrap();
    }
    for v in &mut viewers {
        assert!(v.pump(|v| v.frames.len() >= 5, DELIVER), "{}", v.trace());
    }
    let s = srv.stats();
    assert_eq!((s.active_sessions, s.sessions_ended_panic), (2, 0), "{s:?}");
}

/// A `recvonly` offer whose `m=` line lists only 120 and that maps 121,
/// a number outside it, twice: str0m claims every `a=rtpmap`, so the
/// second claim of 121 would panic it.
const UNLISTED_PT_MAPPED_TWICE_OFFER: &str = "v=0\r\n\
o=- 1 0 IN IP4 0.0.0.0\r\n\
s=-\r\n\
t=0 0\r\n\
a=fingerprint:sha-256 AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA:AA\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 120\r\n\
c=IN IP4 0.0.0.0\r\n\
a=recvonly\r\n\
a=mid:0\r\n\
a=ice-ufrag:00000000\r\n\
a=ice-pwd:00000000000000000000000000000000\r\n\
a=setup:actpass\r\n\
a=rtcp-mux\r\n\
a=rtpmap:120 H264/90000\r\n\
a=fmtp:120 packetization-mode=1;profile-level-id=42001f\r\n\
a=rtpmap:121 VP8/90000\r\n\
a=rtpmap:121 VP9/90000\r\n";

#[test]
fn an_offer_mapping_an_unlisted_payload_type_twice_is_400_and_viewers_keep_playing() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut a = TestViewer::new();
    join(srv.local_addr(), "/cam", &mut a, false);
    connect_all(&m, std::slice::from_mut(&mut a));

    let (status, _, _) = whep_post(
        srv.local_addr(),
        "/cam",
        UNLISTED_PT_MAPPED_TWICE_OFFER,
        None,
    );
    assert_eq!(status, 400);

    // The media thread is alive: the connected viewer still gets frames,
    // and the next valid offer is answered.
    for (i, (au, key)) in h264_gop().iter().take(5).enumerate() {
        m.push_video(au, pts(i), *key).unwrap();
    }
    assert!(a.pump(|v| v.frames.len() >= 5, DELIVER), "{}", a.trace());
    let (status, _, _) = whep_post(
        srv.local_addr(),
        "/cam",
        &TestViewer::new().offer(true),
        None,
    );
    assert_eq!(status, 201);
    assert_eq!(srv.stats().sessions_total, 2);
}

#[test]
fn malformed_and_oversized_requests_are_refused() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let addr = srv.local_addr();
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(b"POST /cam HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n")
        .unwrap();
    assert_eq!(read_response(&mut s).0, 400);

    let mut s = TcpStream::connect(addr).unwrap();
    let long = format!("POST /cam HTTP/1.1\r\nX-Pad: {}\r\n", "a".repeat(17 * 1024));
    // The server answers once the head passes its limit; it may close
    // before the client has written everything.
    let _ = s.write_all(long.as_bytes());
    assert_eq!(read_response(&mut s).0, 431);
}

#[test]
fn a_request_that_never_completes_is_408() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let mut s = TcpStream::connect(srv.local_addr()).unwrap();
    s.write_all(b"POST /cam HTTP/1.1\r\nContent-Length: 10\r\n")
        .unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(read_response(&mut s).0, 408);
}

#[test]
fn mount_paths_are_checked_and_removal_closes_the_mount() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    for bad in [
        "",
        "cam",
        "/a?b",
        "/a#b",
        "/",
        "/a//b",
        "/a/",
        "/a b",
        "/caf\u{e9}",
        // The URL of session `source` on mount `/cam`.
        "/cam/sessions/source",
    ] {
        assert!(
            matches!(
                srv.add_mount(bad, MountConfig::default()),
                Err(WhepServerError::InvalidMountPath { .. })
            ),
            "{bad:?}"
        );
    }
    for control in ["/a\u{7f}", "/a\nb", "/a\0"] {
        match srv.add_mount(control, MountConfig::default()) {
            Err(WhepServerError::InvalidMountPath { detail }) => {
                assert_eq!(detail, "path contains a control byte");
            }
            other => panic!("{control:?}: {other:?}"),
        }
    }
    let mut cfg = MountConfig::default();
    cfg.video = VideoCodec::Av1;
    assert!(matches!(
        srv.add_mount("/av1", cfg),
        Err(WhepServerError::InvalidConfig { .. })
    ));

    let m = srv
        .add_mount("/site/cam-1", MountConfig::default())
        .unwrap();
    assert_eq!(m.mount_path(), "/site/cam-1");
    assert!(matches!(
        srv.add_mount("/site/cam-1", MountConfig::default()),
        Err(WhepServerError::MountExists { .. })
    ));
    assert_eq!(srv.stats().mounts, 1);
    srv.remove_mount("/site/cam-1").unwrap();
    assert!(matches!(
        m.push_video(&h264_gop()[0].0, pts(0), true),
        Err(PushError::Closed)
    ));
    assert!(srv.mount_stats("/site/cam-1").is_none());
    assert!(matches!(
        srv.remove_mount("/site/cam-1"),
        Err(WhepServerError::MountNotFound { .. })
    ));
    let (status, _, _) = whep_post(
        srv.local_addr(),
        "/site/cam-1",
        &TestViewer::new().offer(false),
        None,
    );
    assert_eq!(status, 404);
    // The path is free again.
    srv.add_mount("/site/cam-1", MountConfig::default())
        .unwrap();
}

#[test]
fn removing_a_mount_closes_its_sessions() {
    let clock = Arc::new(ManualClock::new());
    let url = WhepUrl::parse("whep://127.0.0.1:0").unwrap();
    let srv = WhepServer::bind_with_clock(url, clock).unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    join(srv.local_addr(), "/cam", &mut v, false);
    connect_all(&m, std::slice::from_mut(&mut v));
    assert!(srv.wake_for_test());
    assert_eq!(m.stats().viewers, 1);
    srv.remove_mount("/cam").unwrap();
    assert!(srv.wake_for_test());
    assert!(
        eventually(|| srv.stats().active_sessions == 0, DELIVER),
        "{:?}",
        srv.stats()
    );
    assert!(m.sessions().is_empty());
    // The retained handle reads no viewers of the removed mount.
    let stats = m.stats();
    assert_eq!((stats.viewers, stats.viewers_waiting_keyframe), (0, 0));
}

#[test]
fn a_hand_edited_url_that_fails_validation_binds_no_port() {
    let mut too_many = WhepUrl::parse("whep://127.0.0.1:0").unwrap();
    too_many.max_viewers = 65;
    let mut plain_with_key = WhepUrl::parse("whep://127.0.0.1:0").unwrap();
    plain_with_key.key = Some("k.pem".into());
    for url in [too_many, plain_with_key] {
        // Hold both ports for the whole call: a bind that got past
        // validation would fail with an I/O error, not `InvalidUrl`.
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        let _udp = std::net::UdpSocket::bind(("127.0.0.1", port));
        let mut url = url;
        url.port = port;
        url.media_port = port;
        match WhepServer::bind_with(url) {
            Err(WhepServerError::InvalidUrl(_)) => {}
            other => panic!("{:?}", other.err()),
        }
    }
}

#[cfg(not(feature = "tls"))]
#[test]
fn wheps_bind_without_the_tls_feature_is_refused() {
    match WhepServer::bind("wheps://127.0.0.1:0?cert=c.pem&key=k.pem") {
        Err(WhepServerError::Tls(detail)) => {
            assert!(detail.contains("built without the tls feature"), "{detail}")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn records_above_64_kib_arrive_whole_on_the_data_channel() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let mut cfg = MountConfig::default();
    cfg.klv = KlvCarriage::DataChannelOnly;
    let m = srv.add_mount("/cam", cfg).unwrap();
    let mut v = TestViewer::new();
    join(srv.local_addr(), "/cam", &mut v, true);
    assert!(
        v.pump(|v| v.connected && v.dc_open, CONNECT),
        "{}",
        v.trace()
    );
    wait_for_the_servers_channel(&m, &mut v);

    // str0m's viewer advertises a 256 KiB max-message-size, as Chrome and
    // Safari do: both records, with their 13-byte header, are within it.
    let records: Vec<Vec<u8>> = [100 * 1024, 250 * 1024]
        .iter()
        .enumerate()
        .map(|(i, &len)| (0..len).map(|b| (b * 7 + i) as u8).collect())
        .collect();
    for (i, (au, key)) in h264_gop().iter().take(2).enumerate() {
        m.push_klv(&records[i], pts(i), 0).unwrap();
        m.push_video(au, pts(i), *key).unwrap();
    }
    let done = v.pump(|v| v.frames.len() >= 2 && v.dc_msgs.len() >= 2, DELIVER);
    assert!(done, "{} {:?}", v.trace(), m.stats());
    for (i, record) in records.iter().enumerate() {
        let dc = &v.dc_msgs[i];
        assert_eq!(dc.len(), 13 + record.len(), "message {i}");
        assert_eq!(
            u32::from_be_bytes(dc[1..5].try_into().unwrap()),
            v.frames[i].0
        );
        assert_eq!(&dc[13..], &record[..], "message {i}");
    }
    let ms = m.stats();
    assert_eq!(
        (
            ms.klv_dc_messages_sent,
            ms.klv_dc_dropped_viewer,
            ms.klv_dc_skipped_unopened
        ),
        (2, 0, 0)
    );
}

#[test]
fn a_record_whose_message_exceeds_the_viewers_max_message_size_is_dropped() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let mut cfg = MountConfig::default();
    cfg.klv = KlvCarriage::DataChannelOnly;
    let m = srv.add_mount("/cam", cfg).unwrap();
    let mut v = TestViewer::new();
    let offer = v.offer(true);
    // str0m's viewer advertises a fixed max-message-size of 262144, as
    // Chrome and Safari do.
    assert!(offer.contains("a=max-message-size:262144"), "{offer}");
    let (status, _, answer) = whep_post(srv.local_addr(), "/cam", &offer, None);
    assert_eq!(status, 201, "{answer}");
    v.accept_answer(&answer);
    assert!(
        v.pump(|v| v.connected && v.dc_open, CONNECT),
        "{}",
        v.trace()
    );
    wait_for_the_servers_channel(&m, &mut v);

    // The larger record goes first, while the send buffer is empty, so the
    // message size alone refuses it: 262 132 + 13 = 262 145 bytes.
    let too_big = vec![0xa5u8; 262_132];
    let largest = vec![0x5au8; 262_131];
    let aus = h264_gop();
    m.push_klv(&too_big, pts(0), 0).unwrap();
    m.push_video(&aus[0].0, pts(0), aus[0].1).unwrap();
    m.push_klv(&largest, pts(1), 0).unwrap();
    m.push_video(&aus[1].0, pts(1), aus[1].1).unwrap();

    let done = v.pump(|v| v.frames.len() >= 2 && !v.dc_msgs.is_empty(), DELIVER);
    assert!(done, "{} {:?}", v.trace(), m.stats());
    assert_eq!(v.dc_msgs.len(), 1);
    assert_eq!(v.dc_msgs[0].len(), 13 + largest.len());
    assert_eq!(&v.dc_msgs[0][13..], &largest[..]);
    let ms = m.stats();
    assert_eq!((ms.klv_dc_messages_sent, ms.klv_dc_dropped_viewer), (1, 1));
    assert_eq!(ms.klv_dc_skipped_unopened, 0);
    // A session's counters are published at most every 100 ms.
    let session = || m.sessions().pop().expect("the session");
    assert!(
        eventually(|| session().dc_messages_dropped == 1, DELIVER),
        "{:?}",
        session()
    );
}

#[test]
fn an_mp2t_mount_delivers_the_ts_frames_with_their_klv_to_a_viewer() {
    const FRAMES: usize = 10;
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let mut cfg = MountConfig::default();
    cfg.kind = MountKind::Mp2t;
    cfg.klv = KlvCarriage::SeiAndDataChannel;
    let m = srv.add_mount("/ts", cfg).unwrap();
    let mut v = TestViewer::new();
    join(srv.local_addr(), "/ts", &mut v, true);
    connect_all(&m, std::slice::from_mut(&mut v));
    assert!(v.pump(|v| v.dc_open, CONNECT), "{}", v.trace());
    wait_for_the_servers_channel(&m, &mut v);

    // One access unit more than asserted: the demuxer emits an access unit
    // when the next one starts.
    for slice in build_ts(FRAMES + 1).chunks(1316) {
        m.push_ts(slice).unwrap();
    }
    let done = v.pump(
        |v| v.frames.len() >= FRAMES && v.dc_msgs.len() >= FRAMES,
        DELIVER,
    );
    assert!(done, "{} {:?}", v.trace(), m.stats());
    assert_eq!(v.frames.len(), FRAMES);
    assert!(has_idr(&v.frames[0].1));
    for (i, (rtp_ts, au)) in v.frames.iter().enumerate() {
        let pts = (FIRST_PTS + i as i64 * TICKS_PER_FRAME) as u64;
        let seis = tst_webrtc::sei::extract_klv_seis(au, VideoCodec::H264);
        assert_eq!(seis.len(), 1, "frame {i}");
        assert_eq!(seis[0].klv, record(i));
        assert_eq!(seis[0].klv_pts_90k, pts);
        let dc = &v.dc_msgs[i];
        assert_eq!(u32::from_be_bytes(dc[1..5].try_into().unwrap()), *rtp_ts);
        assert_eq!(&dc[13..], &record(i)[..]);
    }
    let ms = m.stats();
    assert_eq!(ms.frames_pushed, FRAMES as u64);
    assert_eq!(ms.klv_sei_inserted, FRAMES as u64);
    assert_eq!(ms.klv_dc_skipped_unopened, 0);
    assert_eq!(ms.demux_nonconformant, 0);
}
