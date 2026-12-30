//! UDP loopback round-trip test.
//!
//! Our [`RtspClient`] against our [`RtspServer`] over plain UDP. The
//! tests exercise the full client-driven OPTIONS → DESCRIBE → SETUP →
//! PLAY handshake against the real server runtime and check that
//! `MountHandle::stats` + `ServerStats` reflect the activity.
//!
//! Full RTP byte-flow assertion (push_video → DemuxReceiver yields the
//! same frame) is NOT covered here — `spawn_peer_fanout` for the
//! Unicast UDP variant runs on the server runtime; this test verifies
//! the handshake + control-plane wire-up only.

use crate::fixtures::raw_rtsp::{make_muxer_cfg, scaled};
use std::time::Duration;
use tst_core::mpegts::common::Pts90khz;
use tst_rtp::{RtspClient, RtspServer};

/// Sanity: server bind + add_mount + start + client.connect + describe
/// returns a valid SDP advertising the MP2T payload type.
#[test]
fn client_describes_server_mount_returns_mp2t_sdp() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let _mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let url = format!("rtsp://127.0.0.1:{port}/live");

    let mut client = RtspClient::connect(&url).unwrap();
    client.options().unwrap();
    let sdp = client.describe().unwrap();
    // SDP should advertise the canonical MP2T media line.
    assert!(
        sdp.media.iter().any(|m| m.payload_types.contains(&33)),
        "expected PT=33 in SDP, got media: {:?}",
        sdp.media
    );

    server.stop().ok();
}

/// SETUP succeeds; PLAY succeeds — full handshake round-trip against
/// our own server runtime over plain UDP.
///
/// The client's `setup_mp2t_auto` appends the SDP `a=control:trackID=0`
/// attribute to the mount URL, producing a SETUP request URI of
/// `rtsp://host:port/live/trackID=0`. The server's `extract_mount_path`
/// (see `crates/tst-rtp/src/rtsp/server/handlers.rs`) strips the trailing
/// `trackID=N` segment before the mount lookup; without that the lookup
/// misses → 404 Not Found. The per-handler unit tests in
/// `handlers.rs::setup_with_udp_transport_returns_200_with_server_port`
/// hand-craft the URI as the bare `/live`, so only this test covers that
/// integration seam.
#[test]
fn client_setup_play_against_server_returns_200() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let url = format!("rtsp://127.0.0.1:{port}/live");

    let mut client = RtspClient::connect(&url).unwrap();
    client.options().unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    assert_eq!(session.transport_kind(), tst_rtp::RtspTransportKind::Udp);
    client.play().unwrap();

    drop(client); // best-effort TEARDOWN via Drop
    let _ = mount; // keep mount alive until after the client tears down
    server.stop().ok();
}

/// `MountHandle::stats` reflects push activity (bytes_pushed +
/// packets_pushed both increment after a push_video call).
#[test]
fn mount_stats_tick_after_push() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();

    let initial = mount.stats();
    assert_eq!(initial.bytes_pushed, 0);
    assert_eq!(initial.packets_pushed, 0);

    // Minimal NAL — a 4-byte start code followed by a NAL header +
    // RBSP payload. Muxer doesn't parse the payload; only the leading
    // start-code shape matters for `push_video`.
    let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 0xBB];
    mount.push_video(&nal, Pts90khz::new(0), true).unwrap();

    let after = mount.stats();
    assert!(after.bytes_pushed > 0, "bytes_pushed should tick");
    assert!(after.packets_pushed > 0, "packets_pushed should tick");

    server.stop().ok();
}

/// `ServerStats::mounts` reflects the registered mount count; the
/// `active_sessions` counter ticks up when a client connects.
#[test]
fn server_stats_tracks_mounts_and_sessions() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let _m1 = server.add_mount("/a", make_muxer_cfg()).unwrap();
    let _m2 = server.add_mount("/b", make_muxer_cfg()).unwrap();
    server.start().unwrap();

    assert_eq!(server.stats().mounts, 2);
    assert_eq!(server.stats().active_sessions, 0);

    let port = server.local_addr().unwrap().port();
    let _client = RtspClient::connect(&format!("rtsp://127.0.0.1:{port}/a")).unwrap();
    // The listener accepts and spawns the session asynchronously: wait for
    // the count with a deadline.
    let deadline = std::time::Instant::now() + scaled(Duration::from_secs(10));
    while server.stats().active_sessions < 1 {
        assert!(
            std::time::Instant::now() < deadline,
            "expected ≥1 active session after client connect, got {}",
            server.stats().active_sessions
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    server.stop().ok();
}

/// Every RTP packet sent to a UDP reader is counted in `ServerStats`, its
/// 12-byte header included: the totals equal what the reader received.
#[test]
fn the_server_counts_the_rtp_it_sent_over_udp() {
    use crate::fixtures::raw_rtsp::{request, session_id};
    use crate::fixtures::wait_for;
    use std::net::{TcpStream, UdpSocket};

    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let budget = scaled(Duration::from_secs(5));

    let rtp = UdpSocket::bind("127.0.0.1:0").unwrap();
    rtp.set_read_timeout(Some(budget)).unwrap();
    let cp = rtp.local_addr().unwrap().port();
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(budget)).unwrap();
    let r = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP;unicast;client_port={cp}-{}\r\n\r\n",
            cp.saturating_add(1)
        ),
    );
    assert!(r.starts_with("RTSP/1.0 200"), "{r}");
    let sid = session_id(&r);
    let r = request(
        &mut tcp,
        &format!("PLAY rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 2\r\nSession: {sid}\r\n\r\n"),
    );
    assert!(r.starts_with("RTSP/1.0 200"), "{r}");

    let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 0xBB];
    for i in 0..5 {
        mount
            .push_video(&nal, Pts90khz::new(i * 3000), true)
            .unwrap();
    }
    let pushed = mount.stats();
    assert!(pushed.packets_pushed > 0);

    let mut buf = [0u8; 2048];
    let mut received = 0u64;
    for _ in 0..pushed.packets_pushed {
        received += rtp.recv(&mut buf).expect("an RTP datagram") as u64;
    }
    // The fanout adds after its send returned, so the client can be ahead
    // of the counters for a moment: wait for each total.
    wait_for(budget, || {
        (server.stats().total_rtp_packets_sent == pushed.packets_pushed).then_some(())
    });
    wait_for(budget, || {
        (server.stats().total_rtp_bytes_sent == received).then_some(())
    });
    assert_eq!(received, pushed.bytes_pushed + 12 * pushed.packets_pushed);
    server.stop().ok();
}

/// Our client plays `/live` over UDP on a server bound on `bind`, dialled
/// at `dial`: its receive statistics, and the length of the first payload
/// handed out within the deadline, if any.
#[cfg(target_os = "linux")]
fn first_udp_payload(bind: &str, dial: &str) -> (tst_rtp::RtpStats, Option<usize>) {
    use tst_core::transport::RecvTransport;

    let server = RtspServer::bind(&format!("rtsp://{bind}:0")).unwrap();
    let mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pusher = {
        let (mount, stop) = (mount.clone(), stop.clone());
        std::thread::spawn(move || {
            let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 0xBB];
            let mut pts = 0i64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                pts += 3_000;
                let _ = mount.push_video(&nal, Pts90khz::new(pts), true);
                // A live source's pace.
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    };

    let url = format!("rtsp://{dial}:{port}/live?recv_timeout=200");
    let mut client = RtspClient::connect(&url).unwrap();
    let sdp = client.describe().unwrap();
    let session = client.setup_mp2t_auto(&sdp).unwrap();
    assert_eq!(session.transport_kind(), tst_rtp::RtspTransportKind::Udp);
    let mut transport = session.into_recv_transport();
    client.play().unwrap();
    let mut buf = vec![0u8; transport.max_payload()];
    let give_up = std::time::Instant::now() + scaled(Duration::from_secs(10));
    let handed_out = loop {
        if let Ok(n) = transport.recv_bytes(&mut buf) {
            assert_eq!(n % 188, 0);
            assert_eq!(buf[0], 0x47);
            break Some(n);
        }
        if std::time::Instant::now() >= give_up {
            break None;
        }
    };
    let stats = transport.rtp_stats();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    pusher.join().unwrap();
    drop(client);
    server.stop().ok();
    (stats, handed_out)
}

/// A UDP reader's media leaves from the address the reader connected to,
/// also on a server bound to the wildcard address. The client dials
/// `127.0.0.2` and is seen as `127.0.0.1`; media sent to it from a
/// wildcard socket would leave from `127.0.0.1`, an address the client
/// never dialled, and the client takes media only from its server's
/// address. Linux only: there the whole `127.0.0.0/8` answers.
#[cfg(target_os = "linux")]
#[test]
fn a_udp_readers_media_leaves_from_the_address_it_connected_to() {
    let (stats, handed_out) = first_udp_payload("0.0.0.0", "127.0.0.2");
    assert_eq!(
        stats.source_rejected, 0,
        "media came from an address the client did not dial: {stats:?}"
    );
    assert!(handed_out.is_some(), "nothing handed out: {stats:?}");
}

/// An IPv4 UDP reader of a server bound to the IPv6 wildcard address gets
/// its media: its connection's local address is an IPv4-mapped one, and
/// the pair bound on it sends to the reader's mapped address. Linux only:
/// there such a listener takes IPv4 connections by default.
#[cfg(target_os = "linux")]
#[test]
fn an_ipv4_udp_reader_of_a_dual_stack_server_gets_its_media() {
    let (stats, handed_out) = first_udp_payload("[::]", "127.0.0.1");
    assert_eq!(stats.source_rejected, 0, "{stats:?}");
    assert!(handed_out.is_some(), "nothing handed out: {stats:?}");
}
