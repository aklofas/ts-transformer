//! How the server ends a connection after its last message: the `Notice:
//! 5402` `ANNOUNCE` of `stop()` and `remove_mount`, an accepted TEARDOWN's
//! `200`, a `Connection: close` reply, a `453` at the reader cap, the third
//! `401` and a `413`. A peer that is still sending when that message
//! arrives reads it and a clean end, and is not reset.
//!
//! A socket closed with the peer's bytes unread, or that receives bytes
//! after its close, answers with a reset, and on Windows a reset discards
//! what the peer had not read yet (the last message, the end). Linux keeps
//! them, so these raw peers ask their socket instead: each writes one more
//! frame after it has read the end, keeps its own side open until the
//! server has ended the session, and then looks for a reset the one way
//! that works on every platform: the socket's pending error or a write
//! that fails (see `held_reset` and `until_reset`).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use secrecy::SecretString;
use tst_rtp::{RtspServer, RtspServerBuilder};

use crate::fixtures::raw_rtsp::{make_muxer_cfg, request, scaled, session_id, try_header};
use crate::fixtures::raw_rtsp_publisher::{RawPublisher, SDP_MP2T, frame, rtp_wrap};
use crate::fixtures::wait_for;

/// One interleaved RTP frame of MP2T payload on `channel`.
fn media(channel: u8, seq: u16) -> Vec<u8> {
    frame(channel, &rtp_wrap(seq, 0, 0x5eed, 33, &[0x47; 188 * 7]))
}

/// A raw peer on one connection: a reading handle, and a writing handle
/// that a writer thread may share.
struct Peer {
    read: TcpStream,
    write: Arc<Mutex<TcpStream>>,
    channel: u8,
    stop_writing: Arc<AtomicBool>,
    writer: Option<JoinHandle<Option<std::io::ErrorKind>>>,
}

/// What a peer saw of the server's end of the connection.
#[derive(Debug)]
struct Seen {
    /// Everything read from the trigger to the end.
    read: String,
    /// How the read ended: `Ok(())` for the end of stream.
    end: Result<(), std::io::ErrorKind>,
    /// The writer thread's failed write, if one failed before the end.
    write_failed: Option<std::io::ErrorKind>,
    /// The frame written after the end.
    after_end: Result<(), std::io::ErrorKind>,
    /// The reset found once the server had ended the session
    /// ([`held_reset`]).
    reset: Option<std::io::ErrorKind>,
}

impl Peer {
    fn new(tcp: TcpStream, channel: u8) -> Self {
        tcp.set_nodelay(true).unwrap();
        tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
            .unwrap();
        let write = Arc::new(Mutex::new(tcp.try_clone().unwrap()));
        Self {
            read: tcp,
            write,
            channel,
            stop_writing: Arc::new(AtomicBool::new(false)),
            writer: None,
        }
    }

    /// Write one media frame a millisecond on another thread until
    /// [`Self::stop_writing`]; the first failed write ends it.
    fn keep_writing(&mut self) {
        let (write, stop, channel) = (self.write.clone(), self.stop_writing.clone(), self.channel);
        self.writer = Some(std::thread::spawn(move || {
            let mut seq = 0u16;
            while !stop.load(Ordering::Acquire) {
                seq = seq.wrapping_add(1);
                if let Err(e) = write.lock().unwrap().write_all(&media(channel, seq)) {
                    return Some(e.kind());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            None
        }));
    }

    /// Stop the writer thread; its failed write, if any.
    fn stop_writing(&mut self) -> Option<std::io::ErrorKind> {
        self.stop_writing.store(true, Ordering::Release);
        self.writer.take().and_then(|w| w.join().unwrap())
    }

    fn write(&self, bytes: &[u8]) -> Result<(), std::io::ErrorKind> {
        self.write
            .lock()
            .unwrap()
            .write_all(bytes)
            .map_err(|e| e.kind())
    }

    /// Read until the end of stream or an error (a read that times out is
    /// an error too).
    fn read_to_end(&mut self) -> (String, Result<(), std::io::ErrorKind>) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let end = loop {
            match self.read.read(&mut chunk) {
                Ok(0) => break Ok(()),
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) => break Err(e.kind()),
            }
        };
        (String::from_utf8_lossy(&buf).into_owned(), end)
    }

    /// Read to the end, stop the writer, write one frame after the end,
    /// wait for `server_ended`, then look for a reset ([`held_reset`]).
    fn finish(mut self, server_ended: impl FnOnce()) -> Seen {
        let (read, end) = self.read_to_end();
        let write_failed = self.stop_writing();
        let after_end = self.write(&media(self.channel, 0));
        server_ended();
        let reset = held_reset(&self.read);
        Seen {
            read,
            end,
            write_failed,
            after_end,
            reset,
        }
    }
}

/// The reset the socket's pending error shows, if any. Not every platform
/// sets it without a call in progress (Windows does not), so no check rests
/// on it alone: see [`probe_write`].
fn pending_reset(tcp: &TcpStream) -> Option<std::io::ErrorKind> {
    match tcp.take_error() {
        Ok(Some(e)) => Some(e.kind()),
        _ => None,
    }
}

/// One small write, an empty interleaved frame: on every platform it fails
/// once a reset has reached the socket.
fn probe_write(tcp: &TcpStream) -> Option<std::io::ErrorKind> {
    let mut w = tcp;
    w.write_all(b"$\0\0\0").err().map(|e| e.kind())
}

/// The reset that has reached `tcp`, for a test that expects none, once
/// the server has finished with the connection. It waits up to 100 ms for
/// the pending error (a reset the kernel hands to another thread under
/// load: one round in 200 on a loaded machine needed more than 20 ms), then
/// makes a probe write, the last thing the peer does. A reset that had
/// already arrived fails that write on every platform; one still on its way
/// after the wait does not, and the probe itself may draw a reset that
/// nobody reads. So the no-reset assertions rest on the end being read as a
/// clean end, on every write being taken, and on this probe.
fn held_reset(tcp: &TcpStream) -> Option<std::io::ErrorKind> {
    for _ in 0..20 {
        if let Some(e) = pending_reset(tcp) {
            return Some(e);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    probe_write(tcp)
}

/// How long a test that expects a reset waits for one after the write that
/// provokes it. On loopback a reset answers that write within a round trip;
/// unscaled, the wait stays well inside the linger's 250 ms, so a server
/// that reads on is not taken for one that stopped.
const RESET_WITHIN: Duration = Duration::from_millis(100);

/// The reset that reaches `tcp` within [`RESET_WITHIN`] (scaled) after a
/// write that provokes one: a probe write every 2 ms until one fails or the
/// pending error shows it; `None` at the deadline. A probe that reaches a
/// socket the server has closed draws a reset too, so `Some` tells that the
/// server stopped reading by the deadline, whether its own close reset or
/// not.
fn until_reset(tcp: &TcpStream) -> Option<std::io::ErrorKind> {
    let deadline = Instant::now() + scaled(RESET_WITHIN);
    loop {
        if let Some(e) = pending_reset(tcp).or_else(|| probe_write(tcp)) {
            return Some(e);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The peer read `last` and a clean end, no write of its own failed and
/// no reset had reached its socket by the final probe.
fn assert_graceful(what: &str, seen: &Seen, last: &str) {
    assert!(seen.read.contains(last), "{what}: no {last:?} in {seen:?}");
    assert_eq!(seen.end, Ok(()), "{what}: {seen:?}");
    assert_eq!(seen.write_failed, None, "{what}: {seen:?}");
    assert_eq!(seen.after_end, Ok(()), "{what}: {seen:?}");
    assert_eq!(
        seen.reset, None,
        "{what}: the server reset the connection: {seen:?}"
    );
}

/// Wait until the server holds no session.
#[track_caller]
fn until_no_session(server: &RtspServer) {
    wait_for(scaled(Duration::from_secs(5)), || {
        (server.stats().active_sessions == 0).then_some(())
    });
}

fn server(configure: impl FnOnce(&mut RtspServerBuilder)) -> (RtspServer, u16) {
    let mut b = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
    configure(&mut b);
    let server = b.build().unwrap();
    let _ = server.add_mount("/live", make_muxer_cfg()).unwrap();
    let _ = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    (server, port)
}

/// A publisher that has RECORDed on `/pub` over TCP-interleaved.
fn recording_publisher(port: u16) -> Peer {
    let mut p = RawPublisher::connect(port);
    assert_eq!(p.announce("/pub", SDP_MP2T), 200);
    let (status, channel) = p.setup_interleaved("/pub", "streamid=0");
    assert_eq!(status, 200);
    assert_eq!(p.record("/pub"), 200);
    Peer::new(p.into_tcp(), channel.expect("an interleaved channel"))
}

/// A reader of `/live` that is playing over TCP-interleaved; its frames go
/// to its RTCP channel.
fn playing_reader(port: u16) -> Peer {
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    let r = request(
        &mut tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert!(r.contains(" 200 "), "{r}");
    let rtcp = try_header(&r, "Transport")
        .and_then(|t| {
            t.split(';')
                .find_map(|p| p.trim().strip_prefix("interleaved="))
        })
        .and_then(|v| v.split_once('-'))
        .and_then(|(_, b)| b.parse().ok())
        .expect("an interleaved pair");
    let sid = session_id(&r);
    let r = request(
        &mut tcp,
        &format!("PLAY rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 2\r\nSession: {sid}\r\n\r\n"),
    );
    assert!(r.contains(" 200 "), "{r}");
    Peer::new(tcp, rtcp)
}

/// `stop()` on another thread while `peer` keeps sending; what the peer
/// saw, and how long `stop()` took.
fn stop_while_sending(server: RtspServer, mut peer: Peer) -> (Seen, Duration) {
    peer.keep_writing();
    let server = Arc::new(server);
    let stopping = server.clone();
    let stop = std::thread::spawn(move || {
        let t = Instant::now();
        stopping.stop().unwrap();
        t.elapsed()
    });
    let mut took = None;
    let seen = peer.finish(|| took = Some(stop.join().unwrap()));
    (seen, took.unwrap())
}

/// The server's `stop()` notice reaches a publisher that is still sending
/// media, and so does the end; nothing the publisher sends up to its own
/// close is answered with a reset.
#[test]
fn stop_ends_a_publisher_that_is_still_sending_without_a_reset() {
    let (server, port) = server(|b| {
        b.graceful_shutdown_drain(Duration::from_secs(2));
    });
    let peer = recording_publisher(port);
    let (seen, _) = stop_while_sending(server, peer);
    assert_graceful("stop, publisher", &seen, "Notice: 5402");
}

/// The same for a reader that is still sending its RTCP.
#[test]
fn stop_ends_a_reader_that_is_still_sending_without_a_reset() {
    let (server, port) = server(|b| {
        b.graceful_shutdown_drain(Duration::from_secs(2));
    });
    let peer = playing_reader(port);
    let (seen, _) = stop_while_sending(server, peer);
    assert_graceful("stop, reader", &seen, "Notice: 5402");
}

/// The same over `rtsps://` for a publisher that keeps sending: the
/// notice, the server's `close_notify` and the end reach it, and nothing it
/// sends up to its own close is answered with a reset. One thread writes a
/// frame and then reads for at most a millisecond, until the end.
#[cfg(feature = "rtsp-server-tls")]
#[test]
fn stop_ends_an_rtsps_publisher_that_is_still_sending_without_a_reset() {
    let certs = crate::fixtures::tls_certs::SelfSignedCert::generate();
    let mut b = RtspServerBuilder::new("rtsps://127.0.0.1:0").unwrap();
    b.tls_cert(certs.cert_path.clone(), certs.key_path.clone());
    b.graceful_shutdown_drain(Duration::from_secs(2));
    let server = b.build().unwrap();
    let _ = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let roots =
        tst_core::net::tls::load_root_store(certs.root_pem.as_bytes()).expect("trust bundle");
    let mut p = RawPublisher::connect_tls(port, roots);
    assert_eq!(p.announce("/pub", SDP_MP2T), 200);
    let (status, channel) = p.setup_interleaved("/pub", "streamid=0");
    assert_eq!(status, 200);
    assert_eq!(p.record("/pub"), 200);
    let channel = channel.expect("an interleaved channel");
    let mut tls = p.into_tls();
    tls.get_ref()
        .set_read_timeout(Some(Duration::from_millis(1)))
        .unwrap();
    let send = |tls: &mut rustls::StreamOwned<_, TcpStream>, seq| {
        tls.write_all(&media(channel, seq))
            .and_then(|()| tls.flush())
            .map_err(|e| e.kind())
    };
    let server = Arc::new(server);
    let stopping = server.clone();
    let stop = std::thread::spawn(move || stopping.stop().unwrap());
    let deadline = Instant::now() + scaled(Duration::from_secs(5));
    let (mut read, mut chunk, mut write_failed, mut seq) = (Vec::new(), [0u8; 4096], None, 0u16);
    let end = loop {
        seq = seq.wrapping_add(1);
        if write_failed.is_none() {
            write_failed = send(&mut tls, seq).err();
        }
        match tls.read(&mut chunk) {
            Ok(0) => break Ok(()),
            Ok(n) => read.extend_from_slice(&chunk[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && Instant::now() < deadline => {}
            Err(e) => break Err(e.kind()),
        }
    };
    let after_end = send(&mut tls, 0);
    stop.join().unwrap();
    let seen = Seen {
        read: String::from_utf8_lossy(&read).into_owned(),
        end,
        write_failed,
        after_end,
        reset: held_reset(tls.get_ref()),
    };
    assert_graceful("stop, rtsps publisher", &seen, "Notice: 5402");
}

/// `request`, then one frame right behind it in a second write; what the
/// peer saw once the server ended the session.
fn last_reply(server: &RtspServer, peer: Peer, request: &str) -> Seen {
    let sent = peer
        .write(request.as_bytes())
        .and_then(|()| peer.write(&media(peer.channel, 1)));
    let mut seen = peer.finish(|| until_no_session(server));
    seen.write_failed = seen.write_failed.or(sent.err());
    seen
}

#[test]
fn an_accepted_teardown_ends_without_a_reset() {
    let (server, port) = server(|_| {});
    let peer = recording_publisher(port);
    let seen = last_reply(
        &server,
        peer,
        &format!("TEARDOWN rtsp://127.0.0.1:{port}/pub RTSP/1.0\r\nCSeq: 9\r\n\r\n"),
    );
    assert_graceful("TEARDOWN", &seen, "RTSP/1.0 200 OK");
}

#[test]
fn a_connection_close_reply_ends_without_a_reset() {
    let (server, port) = server(|_| {});
    let peer = Peer::new(TcpStream::connect(("127.0.0.1", port)).unwrap(), 0);
    let seen = last_reply(
        &server,
        peer,
        &format!(
            "OPTIONS rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_graceful("Connection: close", &seen, "RTSP/1.0 200 OK");
}

#[test]
fn an_unparseable_request_with_connection_close_ends_without_a_reset() {
    let (server, port) = server(|_| {});
    let peer = Peer::new(TcpStream::connect(("127.0.0.1", port)).unwrap(), 0);
    let seen = last_reply(
        &server,
        peer,
        &format!(
            "FROB rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_graceful("unparseable request", &seen, "RTSP/1.0 501 ");
}

#[test]
fn a_453_at_the_reader_cap_ends_without_a_reset() {
    let (server, port) = server(|b| {
        b.max_readers(0);
    });
    let peer = Peer::new(TcpStream::connect(("127.0.0.1", port)).unwrap(), 0);
    let seen = last_reply(
        &server,
        peer,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert_graceful("453", &seen, "RTSP/1.0 453 ");
}

#[test]
fn the_third_401_ends_without_a_reset() {
    let (server, port) = server(|b| {
        b.auth_basic("realm", "admin", SecretString::new("secret".into()));
    });
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    // "admin:wrong"
    let describe = |cseq: u32| {
        format!(
            "DESCRIBE rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: {cseq}\r\n\
             Authorization: Basic YWRtaW46d3Jvbmc=\r\n\r\n"
        )
    };
    for cseq in 1..=2 {
        let r = request(&mut tcp, &describe(cseq));
        assert!(r.contains(" 401 "), "{r}");
    }
    let seen = last_reply(&server, Peer::new(tcp, 0), &describe(3));
    assert_graceful("third 401", &seen, "RTSP/1.0 401 ");
}

#[test]
fn a_413_ends_without_a_reset() {
    let (server, port) = server(|_| {});
    let peer = Peer::new(TcpStream::connect(("127.0.0.1", port)).unwrap(), 0);
    let mut head = format!("OPTIONS rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\nX-Pad: ");
    head.push_str(&"a".repeat(70 * 1024));
    let seen = last_reply(&server, peer, &head);
    assert_graceful("413", &seen, "RTSP/1.0 413 ");
}

fn teardown(port: u16) -> String {
    format!("TEARDOWN rtsp://127.0.0.1:{port}/pub RTSP/1.0\r\nCSeq: 9\r\n\r\n")
}

/// A peer that reads the end and keeps its side open, sending nothing, is
/// not waited for past the bound: the session ends without it.
#[test]
fn a_peer_that_never_closes_is_not_waited_for() {
    let (server, port) = server(|_| {});
    let mut peer = recording_publisher(port);
    peer.write(teardown(port).as_bytes()).unwrap();
    let (read, end) = peer.read_to_end();
    assert!(read.contains("RTSP/1.0 200 OK"), "{read:?}");
    assert_eq!(end, Ok(()));
    until_no_session(&server);
}

/// `stop()` waits for a peer that reads its Notice and never closes no
/// longer than the bound, far inside a long drain.
#[test]
fn stop_waits_for_a_peer_that_never_closes_no_longer_than_the_bound() {
    let drain = Duration::from_secs(5);
    let (server, port) = server(|b| {
        b.graceful_shutdown_drain(drain);
    });
    let _peer = playing_reader(port);
    let t = Instant::now();
    server.stop().unwrap();
    assert!(t.elapsed() < drain, "stop took {:?}", t.elapsed());
}

/// A peer that sends a flood after the end is cut off once the server has
/// discarded its cap, with a reset, though it has not closed.
#[test]
fn a_peer_that_keeps_sending_after_the_end_is_cut_off() {
    let (server, port) = server(|_| {});
    let mut peer = recording_publisher(port);
    peer.write(teardown(port).as_bytes()).unwrap();
    let (read, end) = peer.read_to_end();
    assert!(read.contains("RTSP/1.0 200 OK"), "{read:?}");
    assert_eq!(end, Ok(()));
    let flood = peer.write(&vec![0u8; 8 << 20]);
    let reset = flood.err().or_else(|| until_reset(&peer.read));
    until_no_session(&server);
    assert!(
        reset.is_some(),
        "an 8 MiB flood after the end was read whole"
    );
}

/// What a publisher slow to stop sends after the end is taken without a
/// reset up to the cap: here 200 frames, about 260 KiB (200 ms of media at
/// about 10 Mbit/s).
#[test]
fn a_publisher_slow_to_stop_sending_is_not_reset() {
    let (server, port) = server(|_| {});
    let mut peer = recording_publisher(port);
    peer.write(teardown(port).as_bytes()).unwrap();
    let (read, end) = peer.read_to_end();
    assert!(read.contains("RTSP/1.0 200 OK"), "{read:?}");
    assert_eq!(end, Ok(()));
    let late: Vec<u8> = (0..200).flat_map(|seq| media(peer.channel, seq)).collect();
    let sent = peer.write(&late);
    let seen = peer.finish(|| until_no_session(&server));
    assert_eq!(sent, Ok(()), "{seen:?}");
    assert_eq!(seen.after_end, Ok(()), "{seen:?}");
    assert_eq!(seen.reset, None, "{seen:?}");
}

/// The hard cancel does not linger: a frame the peer sends after the end
/// draws a reset within [`RESET_WITHIN`].
#[test]
fn the_hard_cancel_closes_at_once() {
    let (server, port) = server(|b| {
        b.graceful_shutdown_drain(Duration::from_secs(2));
    });
    let mut peer = recording_publisher(port);
    server.cancel_handle().cancel();
    let (read, end) = peer.read_to_end();
    let reset = peer
        .write(&media(peer.channel, 0))
        .err()
        .or_else(|| until_reset(&peer.read));
    until_no_session(&server);
    assert!(
        reset.is_some(),
        "the server read on after its hard cancel: read {read:?}, end {end:?}"
    );
}

/// Nothing behind a closing reply is served: an ANNOUNCE pipelined behind
/// an accepted TEARDOWN creates no mount, and the peer reads one reply and
/// the end.
#[test]
fn a_request_behind_a_closing_reply_is_not_served() {
    let (server, port) = server(|b| {
        b.accept_unregistered_publishers(true);
    });
    let mounts = server.stats().mounts;
    let mut peer = recording_publisher(port);
    let pipelined = format!(
        "{}ANNOUNCE rtsp://127.0.0.1:{port}/other RTSP/1.0\r\nCSeq: 10\r\n\
         Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{SDP_MP2T}",
        teardown(port),
        SDP_MP2T.len()
    );
    peer.write(pipelined.as_bytes()).unwrap();
    let (read, end) = peer.read_to_end();
    assert_eq!(read.matches("RTSP/1.0 ").count(), 1, "{read:?}");
    assert!(read.starts_with("RTSP/1.0 200 OK"), "{read:?}");
    assert_eq!(end, Ok(()));
    drop(peer);
    until_no_session(&server);
    assert_eq!(server.stats().mounts, mounts);
    assert!(server.next_publisher(Duration::ZERO).unwrap().is_none());
}
