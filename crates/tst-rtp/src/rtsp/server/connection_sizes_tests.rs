//! The socket buffer sizes of a connection: small until a role carries media
//! over it, and small again when the role ends. Linux only: the sizes are
//! set there, and the tests read the kernel's options and its table.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use socket2::SockRef;

use super::RtspServer;
use super::builder::RtspServerBuilder;
use super::mount_rules::{MountPolicy, MountRule, RefuseStatus};
use super::send_memory_tests::{busy, paused};
use super::socket::tests::TAKES_SIZE;
use super::stalled_peer_tests::{
    SEND, START, WAIT, ask_until_blocked, builder, built, fixtures, option, started,
};
use fixtures::own_socket::on_servers_side;
use fixtures::raw_rtsp::{header, in_session, request, scaled, session_id};
use fixtures::raw_rtsp_publisher::{
    RawPublisher, SDP_H264_KLV, SDP_MP2T, frame, rtp_wrap, ts_fixture_packets,
};
use fixtures::tcp_reader::{connect, connect_with, play, playing, queues, read_out};
use fixtures::wait_for;

/// `SO_BUF_LOCK`'s bit for the receive side, as [`SEND`] for the send side.
const RECEIVE: i32 = 2;

const OPTIONS: &str = "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n";

/// The options of the server's side of a connection.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Sizes {
    receive: usize,
    send: usize,
    set: i32,
}

const AT_THE_START: Sizes = Sizes {
    receive: START,
    send: START,
    set: SEND | RECEIVE,
};

fn sizes(client: &TcpStream) -> Sizes {
    on_servers_side(client, |s| Sizes {
        receive: s.recv_buffer_size().unwrap(),
        send: s.send_buffer_size().unwrap(),
        set: option(&s, libc::SOL_SOCKET, libc::SO_BUF_LOCK),
    })
}

/// What the kernel gives for a size, which its own limit may cut.
fn granted(size: usize) -> Sizes {
    let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    s.set_recv_buffer_size(size).unwrap();
    s.set_send_buffer_size(size).unwrap();
    Sizes {
        receive: s.recv_buffer_size().unwrap(),
        send: s.send_buffer_size().unwrap(),
        set: SEND | RECEIVE,
    }
}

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
/// RECORD over `s`.
fn record<S: Read + Write>(s: &mut S, port: u16, path: &str, pad: usize) {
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
    let recording = in_session(s, port, "RECORD", path, 3, &session_id(&setup));
    assert!(recording.contains(" 200 "), "{recording}");
}

/// Five seconds of frames that belong to no session, then requests whose
/// replies `peer` does not read.
fn holds_little(port: u16, tcp: &TcpStream, mut peer: impl Read + Write) {
    // Without an exchange first the kernel sometimes never begins to let the
    // server's receive side grow.
    assert!(request(&mut peer, OPTIONS).contains(" 200 "));
    let frames = frame(0, &[0; 1400]).repeat(40);
    tcp.set_nonblocking(true).unwrap();
    let (began, mut at) = (Instant::now(), 0);
    // The last frames whole: requests follow.
    while began.elapsed() < Duration::from_secs(5) || at != 0 {
        match peer.write(&frames[at..]) {
            Ok(n) => at = (at + n) % frames.len(),
            // The kernel lets the server's receive side grow for what comes
            // in bursts; a peer that waits for room sends evenly.
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(3));
            }
            Err(e) => panic!("the row's precondition is not met: {e}"),
        }
    }
    tcp.set_nonblocking(false).unwrap();
    // Large writes: small segments fill the server's memory with overhead.
    ask_until_blocked(tcp, peer, &OPTIONS.repeat(16));
    let (unread, unacknowledged) = queues(port, tcp).expect("the connection is open");
    println!("received and not read {unread}, not acknowledged {unacknowledged}");
    assert!(
        unacknowledged > 0,
        "the row's precondition is not met: no reply waits"
    );
    assert!(
        unread + unacknowledged <= 400_000,
        "{unread} received and not read, {unacknowledged} not acknowledged"
    );
}

/// A peer that sends in small bursts and reads nothing.
fn stranger(port: u16) -> TcpStream {
    let tcp = connect_with(port, 4096, 64 * 1024);
    tcp.set_nodelay(true).unwrap();
    tcp
}

#[test]
fn a_connection_without_a_session_holds_little_loopback() {
    let (_rig, port) = started(plain());
    let peer = stranger(port);
    holds_little(port, &peer, &peer);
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
    let peer = rustls::StreamOwned::new(tls, tcp.try_clone().unwrap());
    holds_little(port, &tcp, peer);
}

fn until_at_the_start(client: &TcpStream) {
    let mut last = None;
    wait_for(scaled(WAIT), || {
        let now = sizes(client);
        if last.replace(now) != Some(now) {
            println!("{now:?}");
        }
        (now == AT_THE_START).then_some(())
    });
}

/// The client sends nothing: over `rtsps://` the handshake has not begun.
fn starts_small(b: RtspServerBuilder) {
    let (_rig, port) = started(b);
    until_at_the_start(&connect(port));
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
    assert_eq!(sizes(&reader), AT_THE_START);
}

/// The other side stays as it was.
#[test]
fn record_opens_the_receive_side_and_play_the_send_side() {
    let (_rig, port) = started(plain());
    let opened = sizes(&playing(port));
    assert_eq!((opened.set, opened.receive), (RECEIVE, START), "a reader");

    let (_server, port) = publishable(plain(), "/pub");
    let mut publisher = connect(port);
    record(&mut publisher, port, "/pub", 0);
    let opened = sizes(&publisher);
    assert_eq!((opened.set, opened.send), (SEND, START), "a publisher");
}

#[cfg(feature = "rtsp-server-tls")]
#[test]
fn play_over_rtsps_opens_the_send_side() {
    let certs = fixtures::tls_certs::SelfSignedCert::generate();
    let mut b = builder("rtsps://127.0.0.1:0", Duration::from_secs(30));
    b.tls_cert(certs.cert_path.clone(), certs.key_path.clone());
    let (_rig, port) = started(b);
    let opened = sizes(&fixtures::tcp_reader::playing_tls(&certs, port).sock);
    assert_eq!((opened.set, opened.receive), (RECEIVE, START));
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
        let now = sizes(&reader);
        assert_eq!((now.set, now.receive), (RECEIVE, START), "{method}");
    }
}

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
        send: granted(160 * 1024).send,
        ..AT_THE_START
    };
    assert_eq!(sizes(&playing(port)), expected, "a reader");

    let (_server, port) = publishable(capped(), "/pub");
    let mut publisher = connect(port);
    record(&mut publisher, port, "/pub", 0);
    let expected = Sizes {
        receive: granted(96 * 1024).receive,
        ..AT_THE_START
    };
    assert_eq!(sizes(&publisher), expected, "a publisher");
}

/// Two readers and two publishers of one server.
#[test]
fn a_server_warns_once_of_each_setting_the_system_cuts() {
    TAKES_SIZE.set(|size| Ok(size.min(100_000)));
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
                assert_eq!(sizes(reader).send, 200_000);
            }
            for publisher in &publishers {
                assert_eq!(sizes(publisher).receive, 200_000);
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
    assert_eq!(sizes(&reader), AT_THE_START, "a reader");

    let (_server, port) = publishable(plain(), "/pub");
    let mut publisher = RawPublisher::connect(port);
    assert_eq!(publisher.announce("/pub", SDP_MP2T), 200);
    assert_eq!(publisher.setup_udp("/pub", "streamid=0", 50000).0, 200);
    assert_eq!(publisher.record("/pub"), 200);
    let publisher = publisher.into_tcp();
    assert_eq!(sizes(&publisher), AT_THE_START, "a publisher");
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
    assert_eq!(sizes(&publisher.into_tcp()).set, SEND);
}

/// The window a peer may fill has a limit of its own, which the size does
/// not move and which stays where the start size left it.
#[test]
fn a_long_announce_does_not_narrow_the_opened_side() {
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
    s.connect(&SocketAddr::from(([127, 0, 0, 1], port)).into())
        .unwrap();
    let mut publisher = TcpStream::from(s);
    record(&mut publisher, port, "/pub", 3000);
    let segment = option(
        &SockRef::from(&publisher),
        libc::IPPROTO_TCP,
        libc::TCP_MAXSEG,
    );
    assert!(
        segment <= mss,
        "the row's precondition is not met: segments of {segment} bytes"
    );
    let size = sizes(&publisher).receive;
    let window = on_servers_side(&publisher, |s| {
        option(&s, libc::IPPROTO_TCP, libc::TCP_WINDOW_CLAMP)
    });
    println!("size {size}, window at most {window}");
    let at_least = SIZE.min(granted(SIZE).receive);
    assert!(size >= at_least, "size {size}");
    assert!(window as usize >= at_least, "window {window}");
}

#[test]
fn a_connection_whose_role_ended_has_the_start_sizes_again() {
    let (rig, port) = started(plain());
    rig.server.add_publish_mount("/pub").unwrap();
    let mut client = connect(port);
    let sid = play(&mut client, port);
    assert_eq!(sizes(&client).set, RECEIVE, "the reader's side is open");

    // `remove_mount` would end the session with the mount.
    rig.state().mounts.lock().unwrap().remove("/live");
    let refused = in_session(&mut client, port, "PLAY", "/live", 3, &sid);
    assert!(refused.contains(" 404 "), "{refused}");
    // They go back after the reply.
    until_at_the_start(&client);

    record(&mut client, port, "/pub", 0);
    let opened = sizes(&client);
    assert_eq!((opened.set, opened.send), (SEND, START), "a publisher now");
}

#[test]
fn a_reader_its_own_mount_refuses_has_the_start_sizes_again() {
    let (rig, port) = started(plain());
    let mut reader = connect(port);
    let sid = play(&mut reader, port);
    assert_eq!(sizes(&reader).set, RECEIVE, "the reader's side is open");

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
    assert!(
        full.send > START,
        "the row's precondition is not met: {full:?}"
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
    assert_eq!(sizes(&reader), full);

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
