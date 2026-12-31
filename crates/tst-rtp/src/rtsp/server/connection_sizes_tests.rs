//! The socket buffer sizes of a connection: small until a role carries media
//! over it, and small again when the role ends.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::RtspServer;
use super::builder::RtspServerBuilder;
use super::mount_rules::{MountPolicy, MountRule, RefuseStatus};
use super::socket::Side;
use super::socket::tests::TAKES_SIZE;
use super::test_support::{
    AT_THE_START, START, Sizes, WAIT, assert_open, assert_sizes, builder, built, busy, fixtures,
    paused, reads, sizes, started,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::test_support::{ask_until_blocked, queues};
use fixtures::raw_rtsp::{header, in_session, request, scaled, session_id};
use fixtures::raw_rtsp_publisher::{
    RawPublisher, SDP_H264_KLV, SDP_MP2T, frame, rtp_wrap, ts_fixture_packets,
};
use fixtures::tcp_reader::{connect, connect_with, play, playing, read_out};
use fixtures::wait_for;

const OPTIONS: &str = "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n";

fn plain() -> RtspServerBuilder {
    builder("rtsp://127.0.0.1:0", Duration::from_secs(30))
}

/// A server with a publish mount at `path`.
fn publishable(b: RtspServerBuilder, path: &str) -> (RtspServer, u16) {
    let server = b.build().unwrap();
    server.add_publish_mount(path).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    (server, port)
}

/// ANNOUNCE, with a header that makes it `pad` bytes longer, SETUP and
/// RECORD over `s`; the session's id.
fn record<S: Read + Write>(s: &mut S, port: u16, path: &str, pad: usize) -> String {
    let url = format!("rtsp://127.0.0.1:{port}{path}");
    let announced = request(
        s,
        &format!(
            "ANNOUNCE {url} RTSP/1.0\r\nCSeq: 1\r\nX-Pad: {}\r\n\
             Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{SDP_MP2T}",
            "p".repeat(pad),
            SDP_MP2T.len()
        ),
    );
    assert!(announced.contains(" 200 "), "{announced}");
    let setup = request(
        s,
        &format!(
            "SETUP {url}/streamid=0 RTSP/1.0\r\nCSeq: 2\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record\r\n\r\n"
        ),
    );
    assert!(setup.contains(" 200 "), "{setup}");
    assert!(header(&setup, "Transport").contains("interleaved=0-1"));
    let sid = session_id(&setup);
    let recording = in_session(s, port, "RECORD", path, 3, &sid);
    assert!(recording.contains(" 200 "), "{recording}");
    sid
}

/// How long a peer without a session sends frames, and how long it waits for
/// room. As with [`stranger`], each system lets an unset receive side grow for
/// a form of its own; with the other's what is received and not read stays
/// small whatever the server does.
const SENDS_FOR: Duration = Duration::from_secs(if cfg!(target_os = "macos") { 1 } else { 5 });
const WAITS_FOR_ROOM: Duration =
    Duration::from_millis(if cfg!(target_os = "macos") { 1 } else { 3 });

/// Frames that belong to no session, then requests whose replies `peer` does
/// not read.
fn holds_little(tcp: &TcpStream, mut peer: impl Read + Write) {
    // Without an exchange first the kernel sometimes never begins to let the
    // server's receive side grow.
    assert!(request(&mut peer, OPTIONS).contains(" 200 "));
    let frames = frame(0, &[0; 1400]).repeat(40);
    tcp.set_nonblocking(true).unwrap();
    let (began, mut at) = (Instant::now(), 0);
    // The last frames whole: requests follow.
    while began.elapsed() < SENDS_FOR || at != 0 {
        match peer.write(&frames[at..]) {
            Ok(n) => at = (at + n) % frames.len(),
            // The kernel lets the server's receive side grow for what comes
            // in bursts; a peer that waits for room sends evenly.
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(WAITS_FOR_ROOM);
            }
            Err(e) => panic!("the row's precondition is not met: {e}"),
        }
    }
    println!("frames for {:?}", began.elapsed());
    ask(tcp, peer);
    assert_holds_little(tcp);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ask(tcp: &TcpStream, peer: impl Write) {
    tcp.set_nonblocking(false).unwrap();
    // Large writes: small segments fill the server's memory with overhead.
    ask_until_blocked(tcp, peer, &OPTIONS.repeat(16));
}

/// Windows takes the bytes of a blocking write whose time is up, and rustls
/// keeps the error to itself and sends them again. So no write blocks here: one
/// that finds no room is made again until the time is up, and none is expected
/// to find it.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn ask(_: &TcpStream, mut peer: impl Write) {
    const ASKS_FOR: Duration = Duration::from_secs(1);
    let requests = OPTIONS.repeat(16 * 64);
    let (began, mut at) = (Instant::now(), 0);
    let last = loop {
        let wrote = peer.write(&requests.as_bytes()[at..]);
        match &wrote {
            Ok(n) => at = (at + n) % requests.len(),
            Err(e) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(WAITS_FOR_ROOM),
            Err(e) => panic!("the row's precondition is not met: {e}"),
        }
        if began.elapsed() >= ASKS_FOR {
            break wrote;
        }
    };
    println!("requests for {:?}, then {last:?}", began.elapsed());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_holds_little(tcp: &TcpStream) {
    let (unread, unacknowledged) = queues(tcp);
    println!("received and not read {unread}, not acknowledged {unacknowledged}");
    assert!(
        unacknowledged > 0,
        "the row's precondition is not met: no reply waits"
    );
    #[cfg(target_os = "linux")]
    let holds_little = unread + unacknowledged <= 400_000;
    // A side set to the start size grows to 0.6 MB there, an unset one to
    // 4 MB.
    #[cfg(target_os = "macos")]
    let holds_little = unread <= 1_000_000;
    assert!(
        holds_little,
        "{unread} received and not read, {unacknowledged} not acknowledged"
    );
}

/// Elsewhere what a connection holds does not tell the server's sizes from the
/// system's own: Windows holds 0.4 to 0.6 MB with those.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn assert_holds_little(tcp: &TcpStream) {
    assert_sizes(tcp, AT_THE_START, "after frames and requests");
}

/// A peer that sends in small bursts and reads nothing. Linux lets the
/// server's receive side grow for one with a small send buffer, macOS only
/// for one whose buffers the system sizes.
fn stranger(port: u16) -> TcpStream {
    let tcp = if cfg!(target_os = "macos") {
        let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
        tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
            .unwrap();
        tcp
    } else {
        connect_with(port, 4096, 64 * 1024)
    };
    tcp.set_nodelay(true).unwrap();
    tcp
}

#[test]
fn a_connection_without_a_session_holds_little_loopback() {
    let (_rig, port) = started(plain());
    let peer = stranger(port);
    holds_little(&peer, &peer);
}

#[cfg(feature = "rtsp-server-tls")]
#[test]
fn an_rtsps_connection_without_a_session_holds_little_loopback() {
    let certs = fixtures::tls_certs::SelfSignedCert::generate();
    let mut b = builder("rtsps://127.0.0.1:0", Duration::from_secs(30));
    b.tls_cert(certs.cert_path.clone(), certs.key_path.clone());
    let (_rig, port) = started(b);
    let tcp = stranger(port);
    let tls = fixtures::tcp_reader::tls_client(&certs);
    // Not a clone: on Windows one need not follow what is set on the other.
    let peer = rustls::StreamOwned::new(tls, &tcp);
    holds_little(&tcp, peer);
}

#[track_caller]
fn until_at_the_start(client: &TcpStream) {
    let mut last = None;
    wait_for(scaled(WAIT), || {
        let now = sizes(client);
        let line = format!("{now:?}");
        if last.as_ref() != Some(&line) {
            println!("{line}");
            last = Some(line);
        }
        now.are(AT_THE_START).then_some(())
    });
}

/// The client sends nothing: over `rtsps://` the handshake has not begun.
fn starts_small(b: RtspServerBuilder) {
    let (rig, port) = started(b);
    let client = connect(port);
    // A search for a socket the server does not have yet may not end on
    // Windows.
    wait_for(scaled(WAIT), || {
        (rig.server.stats().active_sessions == 1).then_some(())
    });
    until_at_the_start(&client);
    // Nothing has arrived for which macOS would let it grow.
    assert_eq!(sizes(&client).receive, START);
    #[cfg(windows)]
    {
        use super::test_support::tcp_receive_buffer;
        let used = fixtures::own_socket::on_servers_side(&client, |s| tcp_receive_buffer(&s));
        assert_eq!(used, START, "what TCP uses");
    }
}

#[test]
fn an_accepted_connection_has_the_start_sizes() {
    starts_small(plain());
}

#[cfg(feature = "rtsp-server-tls")]
#[test]
fn an_accepted_rtsps_connection_has_the_start_sizes() {
    let certs = fixtures::tls_certs::SelfSignedCert::generate();
    let mut b = builder("rtsps://127.0.0.1:0", Duration::from_secs(30));
    b.tls_cert(certs.cert_path.clone(), certs.key_path.clone());
    starts_small(b);
}

#[test]
fn a_session_that_never_plays_keeps_the_start_sizes() {
    let (_rig, port) = started(plain());
    let mut reader = connect(port);
    let setup = request(
        &mut reader,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert!(setup.contains(" 200 "), "{setup}");
    let sid = session_id(&setup);
    let refused = request(
        &mut reader,
        &format!(
            "PLAY rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 2\r\nSession: {sid}\r\n\
             Require: no-such-option\r\n\r\n"
        ),
    );
    assert!(refused.contains(" 551 "), "{refused}");
    assert_sizes(&reader, AT_THE_START, "a reader");
}

/// The other side stays as it was.
#[test]
fn record_opens_the_receive_side_and_play_the_send_side() {
    let (_rig, port) = started(plain());
    assert_open(&playing(port), Side::Send, "a reader");

    let (_server, port) = publishable(plain(), "/pub");
    let mut publisher = connect(port);
    record(&mut publisher, port, "/pub", 0);
    assert_open(&publisher, Side::Receive, "a publisher");
}

#[cfg(feature = "rtsp-server-tls")]
#[test]
fn play_over_rtsps_opens_the_send_side() {
    let certs = fixtures::tls_certs::SelfSignedCert::generate();
    let mut b = builder("rtsps://127.0.0.1:0", Duration::from_secs(30));
    b.tls_cert(certs.cert_path.clone(), certs.key_path.clone());
    let (_rig, port) = started(b);
    let reader = fixtures::tcp_reader::playing_tls(&certs, port);
    assert_open(&reader.sock, Side::Send, "a reader");
}

#[test]
fn a_pause_and_a_second_play_leave_the_side_open() {
    let (_rig, port) = started(plain());
    let mut reader = connect(port);
    let sid = play(&mut reader, port);
    for (cseq, method) in [(3, "PAUSE"), (4, "PLAY"), (5, "PLAY")] {
        let reply = in_session(&mut reader, port, method, "/live", cseq, &sid);
        assert!(reply.contains(" 200 "), "{reply}");
        // Once the next request is answered, the one before is done with.
        assert!(request(&mut reader, OPTIONS).contains(" 200 "));
        assert_open(&reader, Side::Send, method);
    }
}

/// On macOS the publisher's half shows only that the setting is not ignored: a
/// receive side that was never opened can have grown into the range that
/// passes. That a role opens its side is pinned by the rows with
/// [`assert_open`].
#[test]
fn the_two_settings_cap_the_roles() {
    let capped = || {
        let mut b = plain();
        b.publisher_recv_buffer(96 * 1024);
        b.reader_send_buffer(160 * 1024);
        b
    };
    let (_rig, port) = started(capped());
    let expected = Sizes {
        send: Sizes::granted(160 * 1024).send,
        ..AT_THE_START
    };
    assert_sizes(&playing(port), expected, "a reader");

    let (_server, port) = publishable(capped(), "/pub");
    let mut publisher = connect(port);
    record(&mut publisher, port, "/pub", 0);
    let expected = Sizes {
        receive: Sizes::granted(96 * 1024).receive,
        ..AT_THE_START
    };
    assert_sizes(&publisher, expected, "a publisher");
}

/// Two readers and two publishers of one server. On macOS the publishers'
/// sizes show as little as in [`the_two_settings_cap_the_roles`].
#[test]
fn a_server_warns_once_of_each_setting_the_system_cuts() {
    const CUT: usize = 128 * 1024;
    TAKES_SIZE.set(|size| Ok(size.min(CUT)));
    let mut b = plain();
    b.publisher_recv_buffer(1024 * 1024);
    b.reader_send_buffer(1024 * 1024);
    let rig = built(b);
    let paths = ["/a", "/b"];
    for path in paths {
        rig.server.add_publish_mount(path).unwrap();
    }
    paused(rig, async |server| {
        let port = server.port;
        let _clients = busy(move || {
            let readers = [playing(port), playing(port)];
            let publishers = paths.map(|path| {
                let mut publisher = connect(port);
                record(&mut publisher, port, path, 0);
                publisher
            });
            for reader in &readers {
                let cut = Sizes {
                    send: reads(CUT),
                    ..AT_THE_START
                };
                assert_sizes(reader, cut, "a reader");
            }
            for publisher in &publishers {
                let cut = Sizes {
                    receive: reads(CUT),
                    ..AT_THE_START
                };
                assert_sizes(publisher, cut, "a publisher");
            }
            (readers, publishers)
        })
        .await;
        let warnings = server.lines.warnings();
        let [reader, publisher] = &warnings[..] else {
            panic!("{warnings:#?}")
        };
        assert!(reader.contains("reader_send_buffer"), "{reader}");
        assert!(publisher.contains("publisher_recv_buffer"), "{publisher}");
    });
}

/// Its media does not pass over the connection.
#[test]
fn a_udp_session_opens_nothing() {
    let (_rig, port) = started(plain());
    let mut reader = connect(port);
    let setup = request(
        &mut reader,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP;unicast;client_port=50000-50001\r\n\r\n"
        ),
    );
    let sid = session_id(&setup);
    let play = in_session(&mut reader, port, "PLAY", "/live", 2, &sid);
    assert!(play.contains(" 200 "), "{play}");
    assert_sizes(&reader, AT_THE_START, "a reader");

    let (_server, port) = publishable(plain(), "/pub");
    let mut publisher = RawPublisher::connect(port);
    assert_eq!(publisher.announce("/pub", SDP_MP2T), 200);
    assert_eq!(publisher.setup_udp("/pub", "streamid=0", 50000).0, 200);
    assert_eq!(publisher.record("/pub"), 200);
    let publisher = publisher.into_tcp();
    assert_sizes(&publisher, AT_THE_START, "a publisher");
}

/// One of its tracks does.
#[test]
fn a_publisher_with_one_track_over_the_connection_opens_the_receive_side() {
    let (_server, port) = publishable(plain(), "/pub");
    let mut publisher = RawPublisher::connect(port);
    assert_eq!(publisher.announce("/pub", SDP_H264_KLV), 200);
    assert_eq!(publisher.setup_udp("/pub", "stream=1", 50000).0, 200);
    assert_eq!(publisher.setup_interleaved("/pub", "stream=0").0, 200);
    assert_eq!(publisher.record("/pub"), 200);
    assert_open(&publisher.into_tcp(), Side::Receive, "a publisher");
}

/// The window a peer may fill has a limit of its own, which the size does
/// not move and which stays where the start size left it. Linux only: no
/// other system has that limit.
#[cfg(target_os = "linux")]
#[test]
fn a_long_announce_does_not_narrow_the_opened_side() {
    use std::os::fd::AsRawFd;

    use super::test_support::option;

    const SIZE: usize = 1024 * 1024;
    let mut b = plain();
    b.publisher_recv_buffer(SIZE as u64);
    let (_server, port) = publishable(b, "/pub");
    // Several segments, as over a real link: the size of one is settled when
    // the connection is made.
    let mss = 1448;
    let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    // SAFETY: the option takes an `int`.
    let rc = unsafe {
        libc::setsockopt(
            s.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_MAXSEG,
            (&raw const mss).cast(),
            4,
        )
    };
    assert_eq!(rc, 0);
    s.connect(&std::net::SocketAddr::from(([127, 0, 0, 1], port)).into())
        .unwrap();
    let mut publisher = TcpStream::from(s);
    record(&mut publisher, port, "/pub", 3000);
    let segment = option(
        &socket2::SockRef::from(&publisher),
        libc::IPPROTO_TCP,
        libc::TCP_MAXSEG,
    );
    assert!(
        segment <= mss,
        "the row's precondition is not met: segments of {segment} bytes"
    );
    let size = sizes(&publisher).receive;
    let window = fixtures::own_socket::on_servers_side(&publisher, |s| {
        option(&s, libc::IPPROTO_TCP, libc::TCP_WINDOW_CLAMP)
    });
    println!("size {size}, window at most {window}");
    let at_least = SIZE.min(Sizes::granted(SIZE).receive);
    assert!(size >= at_least, "size {size}");
    assert!(window as usize >= at_least, "window {window}");
}

#[test]
fn a_connection_whose_role_ended_has_the_start_sizes_again() {
    let (rig, port) = started(plain());
    rig.server.add_publish_mount("/pub").unwrap();
    let mut client = connect(port);
    let sid = play(&mut client, port);
    assert_open(&client, Side::Send, "a reader");

    // `remove_mount` would end the session with the mount.
    rig.state().mounts.lock().unwrap().remove("/live");
    let refused = in_session(&mut client, port, "PLAY", "/live", 3, &sid);
    assert!(refused.contains(" 404 "), "{refused}");
    // They go back after the reply.
    until_at_the_start(&client);

    record(&mut client, port, "/pub", 0);
    assert_open(&client, Side::Receive, "a publisher now");
}

/// On Windows only the size the system reports goes back: TCP keeps the
/// larger receive window for as long as the connection lasts.
#[test]
fn a_publisher_its_own_mount_refuses_has_the_start_sizes_again() {
    let (server, port) = publishable(plain(), "/pub");
    let mut publisher = connect(port);
    let sid = record(&mut publisher, port, "/pub", 0);
    assert_open(&publisher, Side::Receive, "a publisher");

    let refuse = MountRule::both(MountPolicy::Refuse(RefuseStatus::Forbidden));
    server.mount_rules().set("/pub", refuse).unwrap();
    let refused = in_session(&mut publisher, port, "RECORD", "/pub", 4, &sid);
    assert!(refused.contains(" 403 "), "{refused}");
    until_at_the_start(&publisher);
}

#[test]
fn a_reader_its_own_mount_refuses_has_the_start_sizes_again() {
    let (rig, port) = started(plain());
    let mut reader = connect(port);
    let sid = play(&mut reader, port);
    assert_open(&reader, Side::Send, "a reader");

    let refuse = MountRule::both(MountPolicy::Refuse(RefuseStatus::Forbidden));
    rig.server.mount_rules().set("/live", refuse).unwrap();
    let refused = in_session(&mut reader, port, "PLAY", "/live", 3, &sid);
    assert!(refused.contains(" 403 "), "{refused}");
    until_at_the_start(&reader);
}

/// A reply behind a full side would otherwise wait until the side has
/// drained to the start size.
#[test]
fn the_sizes_go_back_only_after_the_reply() {
    let mut b = plain();
    // A set size: a side that grew would have room for the reply.
    b.reader_send_buffer(1024 * 1024);
    let (rig, port) = started(b);
    let mut reader = connect(port);
    let sid = play(&mut reader, port);
    rig.fill(&reader);
    let full = sizes(&reader);
    let (in_flight, written) = rig.server.interleaved_write_probe();
    println!("{full:?}; {in_flight} writes wait, {written} frames written");
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    println!("(unread, unacknowledged) {:?}", queues(&reader));
    assert!(
        full.send > START && in_flight == 1,
        "the row's precondition is not met: {full:?}, {in_flight} writes wait"
    );

    let teardown = format!(
        "TEARDOWN rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 3\r\nSession: {sid}\r\n\r\n"
    );
    reader.write_all(teardown.as_bytes()).unwrap();
    wait_for(scaled(WAIT), || {
        (rig.state().active_readers.load(Ordering::Relaxed) == 0).then_some(())
    });
    // Sizes that do not wait for the reply would be back by then.
    std::thread::sleep(scaled(Duration::from_millis(200)));
    let still = Sizes {
        send: full.send,
        ..AT_THE_START
    };
    assert_sizes(&reader, still, "before the reply");

    let (stream, end) = read_out(&reader);
    assert_eq!(end, None, "the server ends the connection in order");
    assert!(
        stream.windows(13).any(|w| w == b"RTSP/1.0 200 "),
        "no reply to the TEARDOWN"
    );
}

/// 50 Mbit/s for 1.7 seconds: as much as a mount's queue can hold, so that a
/// slow reader is no loss.
#[test]
fn a_publisher_and_a_reader_lose_nothing_loopback() {
    const RATE: f64 = 50e6;
    // The longest queue a mount may have, in packets of the full size.
    const PACKETS: usize = super::builder::MAX_FANOUT_CAPACITY;
    let some = ts_fixture_packets(400).concat();
    let some = some.chunks(7 * 188).map(<[u8]>::to_vec);
    let mut sent: Vec<Vec<u8>> = some.cycle().take(PACKETS).collect();
    let mut b = plain();
    // A mount drops frames for a reader that falls behind by more.
    b.fanout_capacity(sent.len());
    let (_server, port) = publishable(b, "/live");
    let mut publisher = TcpStream::connect(("127.0.0.1", port)).unwrap();
    record(&mut publisher, port, "/live", 0);
    let mut reader = TcpStream::connect(("127.0.0.1", port)).unwrap();
    reader
        .set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    play(&mut reader, port);

    // The server passes the bytes on, whatever they say: each packet is told
    // from the same one a round earlier.
    for (i, ts) in sent.iter_mut().enumerate() {
        let end = ts.len();
        ts[end - 4..].copy_from_slice(&(i as u32).to_be_bytes());
    }
    let expected = sent.concat();
    let got = std::thread::scope(|s| {
        let reading = s.spawn(|| {
            let mut got = Vec::new();
            while got.len() < expected.len() {
                let mut head = [0; 4];
                reader.read_exact(&mut head).expect("a frame");
                let mut packet = vec![0; usize::from(u16::from_be_bytes([head[2], head[3]]))];
                reader.read_exact(&mut packet).unwrap();
                if head[1] == 0 {
                    got.extend_from_slice(&packet[12..]);
                }
            }
            got
        });
        let (began, mut bytes) = (Instant::now(), 0);
        for (i, ts) in sent.iter().enumerate() {
            let due = Duration::from_secs_f64(f64::from(bytes) * 8.0 / RATE);
            std::thread::sleep(due.saturating_sub(began.elapsed()));
            let packet = rtp_wrap(i as u16, i as u32 * 20, 0x5EED, 33, ts);
            publisher.write_all(&frame(0, &packet)).unwrap();
            bytes += ts.len() as u32;
        }
        println!("sent {bytes} bytes in {:?}", began.elapsed());
        reading.join().unwrap()
    });
    assert!(got == expected, "the reader's stream differs");
}
