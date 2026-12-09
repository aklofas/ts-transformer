//! Session keepalive interaction.
//!
//! The keepalive contract under test: a client may emit additional
//! `OPTIONS` requests on the control TCP after SETUP to refresh the
//! server-side session timeout, and the server must continue to answer
//! 200 OK for those pings without corrupting per-session state.
//!
//! These tests use manual `client.options()` calls rather than the
//! automatic [`RtspClient::spawn_keepalive_if_needed`] background
//! thread — the background variant is already covered by
//! `rtsp_client/keepalive.rs`. The point here is the *server* side:
//! it accepts repeated OPTIONS across the lifetime of a session.

use crate::fixtures::raw_rtsp::make_muxer_cfg;
use crate::fixtures::wait_for;
use std::time::{Duration, Instant};
use tst_rtp::{
    RtspClient, RtspClientBuilder, RtspServer, RtspServerBuilder, RtspSession, RtspTransportPref,
};

/// The session timeout the server advertises here. The server reaps a
/// session that sent nothing for `timeout + max(timeout / 2, 2 s)`: 4 s.
const TIMEOUT: Duration = Duration::from_secs(2);
const IDLE_BOUND: Duration = Duration::from_secs(4);

/// A server advertising [`TIMEOUT`] with a `/live` mount, and a client with
/// its own keepalive off that has set `/live` up over TCP-interleaved and
/// played it. Nothing is pushed to the mount, and the client sends no RTCP
/// over TCP, so only the client's own requests are traffic on the
/// connection. The session is returned so its media queue lives as long as
/// the test.
fn playing_without_keepalive() -> (RtspServer, RtspClient, RtspSession) {
    let mut b = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
    b.session_timeout(TIMEOUT);
    let server = b.build().unwrap();
    let _mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let mut client = RtspClientBuilder::new(&format!("rtsp://127.0.0.1:{port}/live"))
        .unwrap()
        .no_auto_keepalive(true)
        .transport_preference(RtspTransportPref::ForceTcp)
        .connect()
        .unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    client.play().unwrap();
    assert_eq!(server.stats().active_sessions, 1);
    (server, client, session)
}

/// Manual OPTIONS pings 1 s apart, kept up for longer than the server's
/// idle bound, keep the session: a PAUSE after them is answered. Without
/// the pings the server reaps it inside that time
/// (`session_without_pings_is_reaped`).
#[test]
fn manual_keepalive_pings_keep_session_alive() {
    let (server, mut client, _session) = playing_without_keepalive();
    let start = Instant::now();
    while start.elapsed() < IDLE_BOUND + Duration::from_secs(2) {
        std::thread::sleep(Duration::from_secs(1));
        client.options().unwrap();
    }
    assert!(client.is_session_alive(), "the server ended the session");
    client.pause().expect("PAUSE after the pings");
    assert_eq!(server.stats().active_sessions, 1);
    server.stop().ok();
}

/// The same session with no ping is reaped: the server closes the
/// connection after the idle bound, never before the advertised timeout.
#[test]
fn session_without_pings_is_reaped() {
    let (server, mut client, _session) = playing_without_keepalive();
    let start = Instant::now();
    wait_for(IDLE_BOUND * 5, || {
        (!client.is_session_alive()).then_some(())
    });
    let reaped_after = start.elapsed();
    assert!(
        reaped_after >= TIMEOUT,
        "reaped {reaped_after:?} after PLAY, before the advertised {TIMEOUT:?}"
    );
    wait_for(IDLE_BOUND, || {
        (server.stats().active_sessions == 0).then_some(())
    });
    assert!(
        client.pause().is_err(),
        "PAUSE answered on a reaped session"
    );
    server.stop().ok();
}

/// Repeated OPTIONS pings don't corrupt server state: after several
/// pings, a fresh DESCRIBE against the same mount still returns a
/// valid SDP.
#[test]
fn options_pings_dont_corrupt_state() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let _mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let url = format!("rtsp://127.0.0.1:{port}/live");

    let mut client = RtspClient::connect(&url).unwrap();
    for _ in 0..3 {
        client.options().unwrap();
    }
    let sdp = client.describe().unwrap();
    assert!(
        !sdp.media.is_empty(),
        "DESCRIBE after repeated OPTIONS should still return media lines"
    );

    server.stop().ok();
}
