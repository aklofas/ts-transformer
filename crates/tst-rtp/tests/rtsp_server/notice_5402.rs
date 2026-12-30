//! `Notice: 5402` `ANNOUNCE` ("Server-Initiated TEARDOWN"; a convention of
//! deployed servers, in no RFC) wire delivery.
//!
//! Drives a raw TCP client through OPTIONS / DESCRIBE / SETUP / PLAY
//! against a real `RtspServer`, then calls `server.stop()` on a worker
//! thread (so `stop()`'s drain sleep doesn't block this test thread)
//! and reads the bytes the server pushes out before the TCP closes.
//! Asserts the ANNOUNCE arrives with `Notice: 5402`.
//!
//! We can't use `RtspClient` here: it's a request/response client and
//! has no path to surface a server-initiated ANNOUNCE to the caller.

use std::io::Read;
use std::net::TcpStream;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::time::{Duration, Instant};

use tst_core::mpegts::common::Pts90khz;
use tst_rtp::{MountHandle, MountPolicy, MountRule, RefuseStatus, RtspServer, RtspServerBuilder};

use crate::fixtures::raw_rtsp::scaled;
use crate::fixtures::raw_rtsp::{
    Wire, WireReader, in_session, make_muxer_cfg, request, session_id, setup_reader,
};
use crate::fixtures::{push_until_fanout_parks, tcp_reader};
use tst_test_helpers::capability::skip_unless_required;

/// Read from `stream` until `terminator` appears anywhere in the
/// accumulated buffer, EOF, or `deadline` passes. Returns the
/// accumulated bytes (which may not contain `terminator` if we hit EOF
/// or timeout). Uses a short per-read timeout so we don't block the
/// whole way to `deadline` after the peer goes idle.
fn read_until(stream: &mut TcpStream, terminator: &[u8], deadline: Instant) -> Vec<u8> {
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut buf = Vec::with_capacity(2048);
    while Instant::now() < deadline {
        let mut chunk = [0u8; 1024];
        match stream.read(&mut chunk) {
            Ok(0) => break, // EOF — peer closed.
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(terminator.len()).any(|w| w == terminator) {
                    return buf;
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    buf
}

#[test]
fn stop_sends_notice_5402_announce_to_active_session() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let _mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();

    // Connect a raw TCP client + drive OPTIONS → DESCRIBE → SETUP →
    // PLAY by hand. We use `?transport=tcp` so SETUP completes without
    // the server needing to allocate UDP sockets (which would expand
    // the test's port surface).
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_nodelay(true).unwrap();
    tcp.set_read_timeout(Some(crate::fixtures::raw_rtsp::scaled(
        Duration::from_secs(2),
    )))
    .unwrap();

    let opts = request(
        &mut tcp,
        &format!("OPTIONS rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\n\r\n"),
    );
    assert!(opts.contains("200 OK"), "OPTIONS failed: {opts}");

    let describe = request(
        &mut tcp,
        &format!(
            "DESCRIBE rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 2\r\nAccept: application/sdp\r\n\r\n"
        ),
    );
    assert!(describe.contains("200 OK"), "DESCRIBE failed: {describe}");

    let setup = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 3\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert!(setup.contains("200 OK"), "SETUP failed: {setup}");

    // Extract the Session: header so we can assert it round-trips into
    // the ANNOUNCE.
    let session_id = session_id(&setup);

    let play = request(
        &mut tcp,
        &format!(
            "PLAY rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 4\r\nSession: {session_id}\r\n\r\n"
        ),
    );
    assert!(play.contains("200 OK"), "PLAY failed: {play}");

    // Kick stop() off on a worker thread — stop() blocks for the full
    // graceful drain (~1.1 s by default), and we want to read the
    // server's outbound bytes from this thread while that's happening.
    // We can't `drop(server)` from another thread without moving it;
    // wrap in an Arc so both threads can observe.
    let server = std::sync::Arc::new(server);
    let server_clone = server.clone();
    let stop_thread = std::thread::spawn(move || {
        server_clone.stop().unwrap();
    });

    // Now read whatever bytes the server pushes before TCP close.
    // stop() should have queued the ANNOUNCE before this read starts;
    // we give ourselves up to 3 s of read budget.
    let deadline = Instant::now() + scaled(Duration::from_secs(3));
    let buf = read_until(&mut tcp, b"\r\n\r\n", deadline);
    let text = String::from_utf8_lossy(&buf);

    stop_thread.join().unwrap();

    // Assertions on the received bytes.
    assert!(
        text.starts_with("ANNOUNCE "),
        "expected ANNOUNCE start-line; got: {text:?}"
    );
    assert!(
        text.contains("Notice: 5402"),
        "expected `Notice: 5402` header; got: {text:?}"
    );
    assert!(
        text.contains("Server-Initiated TEARDOWN"),
        "expected Notice reason phrase; got: {text:?}"
    );
    assert!(
        text.contains(&format!("Session: {session_id}")),
        "expected Session: {session_id}; got: {text:?}"
    );
    assert!(
        text.contains("/live"),
        "expected mount path /live in request URI; got: {text:?}"
    );
    assert!(
        text.contains("CSeq:"),
        "expected server-allocated CSeq; got: {text:?}"
    );

    // Drop the server reference so its Drop hard-cancels the runtime.
    drop(server);
}

/// A server bound on an IPv6 literal names its host in brackets in the
/// Notice's request URI (RFC 3986 section 3.2.2), before the port it
/// listens on: without them the URI's host and port cannot be told apart.
#[test]
fn stop_on_an_ipv6_bind_names_the_host_in_brackets_in_its_notice() {
    let started = RtspServer::bind("rtsp://[::1]:0").and_then(|server| {
        server.add_mount("/live", make_muxer_cfg()).unwrap();
        server.start().map(|_| server)
    });
    let server = match started {
        Ok(s) => s,
        Err(e) => return skip_unless_required("IPV6", format!("no IPv6 loopback bind: {e}")),
    };
    let port = server.local_addr().unwrap().port();
    let mut tcp = match TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, port)) {
        Ok(tcp) => tcp,
        Err(e) => return skip_unless_required("IPV6", format!("no IPv6 loopback: {e}")),
    };
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(2))))
        .unwrap();
    let setup = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://[::1]:{port}/live RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert!(setup.contains("200 OK"), "SETUP failed: {setup}");

    let stop_thread = std::thread::spawn(move || server.stop().unwrap());
    let deadline = Instant::now() + scaled(Duration::from_secs(3));
    let buf = read_until(&mut tcp, b"\r\n\r\n", deadline);
    let text = String::from_utf8_lossy(&buf);
    stop_thread.join().unwrap();
    assert!(
        text.starts_with(&format!("ANNOUNCE rtsp://[::1]:{port}/live RTSP/1.0\r\n")),
        "the Notice's request line: {text:?}"
    );
}

/// After `server.stop()` returns, the per-session TCP write half is
/// explicitly shut down (FIN sent), so the client's next read
/// observes EOF promptly instead of timing out.
///
/// Cancelling the per-session task drops only the read half — the write
/// half stays open through Arc clones held by `state.sessions` and the
/// fanout task — so without the explicit shutdown loop in `stop()` the
/// client sees no EOF until its own teardown deadline. This test pins
/// the EOF-arrives-promptly behavior.
#[test]
fn stop_shuts_down_per_session_write_half_so_client_sees_eof_promptly() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let _mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();

    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_nodelay(true).unwrap();
    tcp.set_read_timeout(Some(crate::fixtures::raw_rtsp::scaled(
        Duration::from_secs(2),
    )))
    .unwrap();
    // Drive through SETUP so the server registers an ActiveSession with
    // a populated `tcp_write` — the new shutdown loop only fires on
    // sessions present in the registry at stop() time.
    let _ = request(
        &mut tcp,
        &format!("OPTIONS rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\n\r\n"),
    );
    let _ = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );

    // Call stop() in the foreground — it blocks for the full graceful
    // drain (~1.1 s default + 500 ms shutdown timeout per session)
    // before returning.
    server.stop().unwrap();

    // After stop() returns, the server should have shutdown the write
    // half — so a read here should return Ok(0) (EOF) within a tight
    // budget (50 ms is conservative; FIN should have already landed).
    tcp.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut buf = [0u8; 1024];
    let started = Instant::now();
    loop {
        match tcp.read(&mut buf) {
            Ok(0) => break, // FIN observed — fix is working.
            Ok(_) => {
                // The notice 5402 ANNOUNCE arrived first; keep reading
                // until we hit FIN (which the explicit shutdown guarantees).
                continue;
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                panic!(
                    "expected EOF on read after server.stop() — got read-timeout after \
                     {:?}. The server-side per-session TCP write half is leaking open \
                     (regression: removing the explicit shutdown loop in RtspServer::stop?)",
                    started.elapsed()
                );
            }
            Err(_) => break, // Connection reset is also acceptable.
        }
    }
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "EOF observation took too long: {:?}",
        started.elapsed()
    );
}

#[test]
fn stop_without_active_sessions_is_clean_noop_path() {
    // Smoke test: stop() with zero active sessions should not iterate
    // anything, not panic, and complete in graceful_shutdown_drain.
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let _mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let started = Instant::now();
    server.stop().unwrap();
    // Loose upper bound — drain is 100ms + 1s safety buffer in the
    // default builder + per-session timeouts (none here).
    assert!(
        started.elapsed() < scaled(Duration::from_secs(5)),
        "stop() with no sessions took too long: {:?}",
        started.elapsed()
    );
}

fn key_frame(size: usize) -> Vec<u8> {
    let mut nal = vec![0u8; size];
    nal[..5].copy_from_slice(&[0, 0, 0, 1, 0x65]);
    nal
}

/// A connection that is set up on `path`, and its session id.
fn set_up(port: u16, path: &str) -> (TcpStream, String) {
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_nodelay(true).unwrap();
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    let r = setup_reader(&mut tcp, port, path, 1, "");
    assert!(r.starts_with("RTSP/1.0 200"), "{r}");
    let sid = session_id(&r);
    (tcp, sid)
}

/// The readers of `/live` that have stopped reading. A removal waits one
/// second for each of them, in turn.
const STALLED: usize = 3;

/// A server with `/live` and `/other`; the readers of `/live` are, in the
/// order they connected, one that reads and [`STALLED`] ones that do not.
struct Stalled {
    server: RtspServer,
    other: MountHandle,
    port: u16,
    first: TcpStream,
    _stalled: Vec<TcpStream>,
}

fn with_stalled_readers() -> Stalled {
    let mut b = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
    // The rows need full connections, not large ones.
    b.reader_send_buffer(64 * 1024);
    let server = b.build().unwrap();
    let live = server.add_mount("/live", make_muxer_cfg()).unwrap();
    let other = server.add_mount("/other", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();

    let (first, _) = set_up(port, "/live");
    let stalled = (0..STALLED).map(|_| tcp_reader::playing(port)).collect();
    let nal = key_frame(32 * 1024);
    // One parked reader is enough for `push_until_fanout_parks` when the
    // others get no turn for a moment.
    let budget = scaled(Duration::from_secs(10));
    let deadline = Instant::now() + budget;
    while server.interleaved_write_probe().0 != STALLED as u64 {
        push_until_fanout_parks(&server, budget, || {
            assert!(
                Instant::now() < deadline,
                "the row's precondition is not met: not every stalled reader's connection is full"
            );
            live.push_video(&nal, Pts90khz::new(0), true).unwrap();
        });
    }
    Stalled {
        server,
        other,
        port,
        first,
        _stalled: stalled,
    }
}

/// Remove `/live` and run `leave` while the removal waits for the readers
/// that have stopped reading.
///
/// The removal goes through its readers in the order they connected.
/// `first` is the first of them: its Notice shows that the removal has its
/// list and has gone on to the stalled ones, so `leave` has [`STALLED`]
/// seconds. A `leave` that took longer meets a removal that has reached its
/// reader, which looks like the fault these tests are for: it fails as a
/// precondition instead.
fn during_the_removal(
    server: &RtspServer,
    first: &mut TcpStream,
    leave: impl FnOnce(&mut TcpStream),
) {
    std::thread::scope(|s| {
        let removal = s.spawn(|| server.remove_mount("/live").unwrap());
        let notice = WireReader::default().reply(first);
        assert!(notice.contains("Notice: 5402"), "{notice}");
        let told = Instant::now();
        let left = catch_unwind(AssertUnwindSafe(|| leave(first)));
        let took = told.elapsed();
        let waits = Duration::from_secs(STALLED as u64);
        let late = left.is_err() && took > waits - Duration::from_millis(500);
        assert!(
            !late && !removal.is_finished(),
            "the row's precondition is not met: the reader took {took:?}, \
             the removal waits {waits:?} for the readers before it (a panic \
             printed before this one is what the late reader then met)"
        );
        if let Err(panic) = left {
            resume_unwind(panic);
        }
    });
}

/// Call `leave` on a reader of `/live` that connected after the stalled ones,
/// while the removal waits for those; then return that reader and the handle
/// of `/other`.
fn leave_during_the_removal(
    leave: impl FnOnce(&RtspServer, &mut TcpStream, u16, &str),
) -> (RtspServer, MountHandle, TcpStream, u16) {
    let mut s = with_stalled_readers();
    let (mut leaving, sid) = set_up(s.port, "/live");
    during_the_removal(&s.server, &mut s.first, |_| {
        leave(&s.server, &mut leaving, s.port, &sid);
    });
    (s.server, s.other, leaving, s.port)
}

/// Push on `mount` until `reader` has a frame of it; a Notice or the end of
/// the connection fails.
fn until_a_frame(mount: &MountHandle, wire: &mut WireReader, reader: &mut TcpStream) {
    reader
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let nal = key_frame(900);
    let deadline = Instant::now() + scaled(Duration::from_secs(5));
    loop {
        assert!(Instant::now() < deadline, "no frame within the deadline");
        mount.push_video(&nal, Pts90khz::new(0), true).unwrap();
        match wire.next(reader) {
            Wire::Frame(_) => return,
            Wire::Reply(r) => panic!("the reader was sent {r}"),
            Wire::Quiet => {}
        }
    }
}

/// `reader` sets up and plays `/other`, and is served.
fn plays_the_other_mount(mount: &MountHandle, mut reader: TcpStream, port: u16) {
    let r = setup_reader(&mut reader, port, "/other", 3, "");
    assert!(r.starts_with("RTSP/1.0 200"), "{r}");
    let r = in_session(&mut reader, port, "PLAY", "/other", 4, &session_id(&r));
    assert!(r.starts_with("RTSP/1.0 200"), "{r}");
    until_a_frame(mount, &mut WireReader::default(), &mut reader);
}

/// `reader`, on `/live`, sets up and plays `/other`.
fn move_to_the_other_mount(reader: &mut TcpStream, port: u16) {
    let r = setup_reader(reader, port, "/other", 2, "");
    assert!(r.starts_with("RTSP/1.0 200"), "{r}");
    let r = in_session(reader, port, "PLAY", "/other", 3, &session_id(&r));
    assert!(r.starts_with("RTSP/1.0 200"), "{r}");
}

/// `reader`, which has moved to `/other`, is still served there once the
/// removal has returned.
fn goes_on_playing(other: &MountHandle, mut reader: TcpStream, port: u16) {
    // Nothing was pushed on `/other` before the removal returned, so every
    // frame here comes after it.
    let mut wire = WireReader::default();
    until_a_frame(other, &mut wire, &mut reader);
    // A session that was cancelled answers no further request.
    use std::io::Write as _;
    write!(
        reader,
        "OPTIONS rtsp://127.0.0.1:{port}/other RTSP/1.0\r\nCSeq: 4\r\n\r\n"
    )
    .unwrap();
    let r = wire.reply(&mut reader);
    assert!(r.starts_with("RTSP/1.0 200"), "{r}");
    until_a_frame(other, &mut wire, &mut reader);
}

/// A reader that sets up another mount while its old mount's removal is
/// still under way is told nothing and goes on playing.
#[test]
fn a_reader_that_moved_outlives_the_removal_of_its_old_mount() {
    let (_server, other, reader, port) =
        leave_during_the_removal(|_, tcp, port, _| move_to_the_other_mount(tcp, port));
    goes_on_playing(&other, reader, port);
}

/// The Notice of the old mount does not commit a reader to its end: one that
/// moves after it, before the removal is done, goes on playing.
#[test]
fn a_reader_that_moves_after_its_notice_goes_on_playing() {
    let mut s = with_stalled_readers();
    during_the_removal(&s.server, &mut s.first, |first| {
        move_to_the_other_mount(first, s.port);
    });
    goes_on_playing(&s.other, s.first, s.port);
}

/// A reader whose request on the removed mount was refused has no session
/// any more: its connection stays open for another mount.
#[test]
fn a_reader_refused_on_its_own_mount_during_the_removal_is_left_open() {
    let (_server, other, reader, port) = leave_during_the_removal(|server, tcp, port, sid| {
        server
            .mount_rules()
            .set(
                "/live",
                MountRule::both(MountPolicy::Refuse(RefuseStatus::Forbidden)),
            )
            .unwrap();
        let r = in_session(tcp, port, "PLAY", "/live", 2, sid);
        assert!(r.starts_with("RTSP/1.0 403"), "{r}");
    });
    plays_the_other_mount(&other, reader, port);
}

/// As above, for a reader whose PLAY found the mount gone.
#[test]
fn a_reader_answered_404_during_the_removal_is_left_open() {
    let (_server, other, reader, port) = leave_during_the_removal(|_, tcp, port, sid| {
        let r = in_session(tcp, port, "PLAY", "/live", 2, sid);
        assert!(r.starts_with("RTSP/1.0 404"), "{r}");
    });
    plays_the_other_mount(&other, reader, port);
}
