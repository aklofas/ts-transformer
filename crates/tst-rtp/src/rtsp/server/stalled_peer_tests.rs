//! A peer that stops taking what the server writes: its connection is reset
//! once it has acknowledged nothing for the write timeout. Linux only: the
//! tests look at the server's side in the kernel's table.

#[path = "../../../tests/fixtures/mod.rs"]
pub(super) mod fixtures;

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use socket2::SockRef;
use tst_core::mpegts::common::Pts90khz;

use super::builder::RtspServerBuilder;
use super::listener::run_listener;
use super::mount::MountHandle;
use super::socket::tests::Lines;
use super::{RtspServer, ServerState};
use fixtures::own_socket::on_servers_side_now;
use fixtures::raw_rtsp::{make_muxer_cfg, request, scaled};
use fixtures::tcp_reader::{connect, connect_from, kernel, play, playing, read_out, until_gone};
use fixtures::wait_for;

const WRITE_TIMEOUT: Duration = Duration::from_secs(1);
/// Less than the 20 s after which nextest kills a test: a failure says what
/// it waited for.
pub(super) const WAIT: Duration = Duration::from_secs(10);
/// The start size of a connection's sides, 64 KiB, as Linux reads it back.
pub(super) const START: usize = 128 * 1024;
/// `SO_BUF_LOCK`'s bit for a send side whose size is set.
pub(super) const SEND: i32 = 1;
/// An RTCP receiver report without blocks, as a reader sends one.
const REPORT: &[u8] = b"$\x01\x00\x08\x80\xc9\x00\x01\x00\x00\x00\x01";

pub(super) struct Rig {
    pub(super) server: RtspServer,
    mount: MountHandle,
}

pub(super) fn builder(url: &str, write_timeout: Duration) -> RtspServerBuilder {
    let mut b = RtspServerBuilder::new(url).unwrap();
    b.write_timeout(write_timeout);
    // An ended connection that is followed stays in the kernel's table.
    b.undelivered_timeout(Duration::from_secs(60));
    // No warning of dropped frames while a reader's socket is filled.
    b.fanout_capacity(4096);
    b
}

/// A server that is not started.
pub(super) fn built(b: RtspServerBuilder) -> Rig {
    let server = b.build().unwrap();
    let mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    Rig { server, mount }
}

pub(super) fn started(b: RtspServerBuilder) -> (Rig, u16) {
    let rig = built(b);
    rig.server.start().unwrap();
    let port = rig.server.local_addr().unwrap().port();
    (rig, port)
}

fn plain() -> (Rig, u16) {
    started(builder("rtsp://127.0.0.1:0", WRITE_TIMEOUT))
}

impl Rig {
    pub(super) fn state(&self) -> &std::sync::Arc<ServerState> {
        &self.server.state
    }

    fn push(&self, frames: usize) {
        let mut nal = vec![0xBB; 32 * 1024];
        nal[..5].copy_from_slice(&[0, 0, 0, 1, 0x65]);
        for _ in 0..frames {
            // Several frames may share a time stamp: nobody decodes them.
            self.mount
                .push_video(&nal, Pts90khz::new(3600), true)
                .unwrap();
        }
    }

    /// Media until a write waits for `reader`, which plays; a time no later
    /// than the last write that was taken.
    ///
    /// An opened send side grows when a segment of the peer arrives after a
    /// write has found it full. Toward a reader that has stopped reading that
    /// is the answer to the first window probe, about 200 ms later: a write
    /// that waits until then is taken then.
    pub(super) fn fill(&self, reader: &TcpStream) -> Instant {
        let mut last = self.server.interleaved_write_probe().1;
        let (mut before, mut looked) = (Instant::now(), Instant::now());
        let (mut since, mut grown) = (Instant::now(), false);
        wait_for(scaled(WAIT), || {
            if self.write_timeouts() > 0 {
                return Some(before);
            }
            let look = Instant::now();
            let (in_flight, written) = self.server.interleaved_write_probe();
            if written != last || in_flight == 0 {
                (last, before) = (written, looked);
                self.push(4);
                // Looked at here only: a write that waits when the side grows
                // is still to be taken.
                grown = on_servers_side_now(reader, |s| has_its_size(&s)).unwrap_or(false);
                since = Instant::now();
            }
            looked = look;
            (grown && since.elapsed() >= Duration::from_millis(200)).then_some(before)
        })
    }

    fn write_timeouts(&self) -> u64 {
        self.server.stats().write_timeouts
    }

    fn reset_undelivered(&self) -> u64 {
        self.server.stats().connections_reset_undelivered
    }
}

/// Whether an opened send side will not grow any more, or not for the first
/// time: it is above the start size, or it has a set size.
fn has_its_size(s: &SockRef<'_>) -> bool {
    s.send_buffer_size().unwrap() > START
        || option(s, libc::SOL_SOCKET, libc::SO_BUF_LOCK) & SEND != 0
}

pub(super) fn option(s: &SockRef<'_>, level: i32, name: i32) -> i32 {
    let (mut value, mut len) = (0i32, 4);
    // SAFETY: `value` and `len` are valid for the call.
    let rc = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            level,
            name,
            (&raw mut value).cast(),
            &raw mut len,
        )
    };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    value
}

/// After [`Rig::fill`], for a reader that is to be kept: a side at the start
/// size can stall for a reason of the kernel's. `None`: the connection went
/// while it was filled.
fn assert_grown(reader: &TcpStream) {
    let size = on_servers_side_now(reader, |s| s.send_buffer_size().unwrap_or(0));
    assert!(
        size > Some(START),
        "the row's precondition is not met, unless the tests of the opening or of the reset \
         are red too: the send side is not above the start size, {size:?}"
    );
}

/// `reader`'s connection goes although it sends on, and not before the write
/// timeout has passed since `began`.
fn is_reset(
    rig: &Rig,
    port: u16,
    reader: &TcpStream,
    began: Instant,
    mut send: impl FnMut() -> std::io::Result<()>,
) {
    let mut refused = None;
    wait_for(scaled(WAIT), || {
        refused = refused.or(send().err().map(|e| e.kind()));
        std::thread::sleep(Duration::from_millis(180));
        kernel(port, reader).is_none().then_some(())
    });
    let took = began.elapsed();
    assert!(took >= WRITE_TIMEOUT, "gone after {took:?}");
    // A write that comes after the reset takes the error from the reads.
    let end = refused.or_else(|| read_out(reader).1);
    assert_eq!(end, Some(ErrorKind::ConnectionReset));
    assert_eq!(rig.write_timeouts(), 1);
    assert_eq!(rig.server.stats().connections_reset_send_memory, 0);
}

#[test]
fn a_reader_that_stops_reading_is_reset_at_the_write_timeout() {
    let (rig, port) = plain();
    let reader = playing(port);
    let began = rig.fill(&reader);
    is_reset(&rig, port, &reader, began, || (&reader).write_all(REPORT));
}

/// Requests until the server reads no more: a write of the peer has been
/// blocked for 300 ms.
pub(super) fn ask_until_blocked(tcp: &TcpStream, mut peer: impl Write, request: &str) {
    tcp.set_write_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let batch = request.repeat(64);
    let deadline = Instant::now() + scaled(WAIT);
    loop {
        match peer.write(batch.as_bytes()) {
            // A cut request is completed by the next batch: one bad
            // request, answered like the others.
            Ok(_) => assert!(
                Instant::now() < deadline,
                "the row's precondition is not met: the server reads on"
            ),
            Err(e) if e.kind() == ErrorKind::WouldBlock => return,
            Err(e) => panic!("the row's precondition is not met: {e}"),
        }
    }
}

#[test]
fn a_peer_that_reads_no_replies_is_reset_at_the_write_timeout() {
    let (rig, port) = plain();
    let mut peer = connect(port);
    let setup = request(
        &mut peer,
        "SETUP rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 1\r\n\
         Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n",
    );
    let sid = fixtures::raw_rtsp::session_id(&setup);
    ask_until_blocked(
        &peer,
        &peer,
        &format!(
            "GET_PARAMETER rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 2\r\nSession: {sid}\r\n\r\n"
        ),
    );
    wait_for(scaled(WAIT), || kernel(port, &peer).is_none().then_some(()));
    assert_eq!(read_out(&peer).1, Some(ErrorKind::ConnectionReset));
    assert_eq!(rig.write_timeouts(), 1);
}

/// How many frames `stream` holds; it ends with one.
fn whole_frames(stream: &[u8]) -> u64 {
    let (mut at, mut frames) = (0, 0);
    while at < stream.len() {
        assert_eq!(stream[at..at + 2], [b'$', 0], "frame {frames} at byte {at}");
        at += 4 + usize::from(u16::from_be_bytes([stream[at + 2], stream[at + 3]]));
        frames += 1;
    }
    assert_eq!(at, stream.len(), "the last frame is cut");
    frames
}

/// It takes 20 KiB a second. No write is taken in all that time, because the
/// kernel asks for more only when a third of the send side is free: what
/// keeps the connection is what the reader acknowledges.
#[test]
fn a_reader_that_takes_a_little_is_kept() {
    let mut b = builder("rtsp://127.0.0.1:0", Duration::from_secs(5));
    b.reader_send_buffer(1024 * 1024);
    let (rig, port) = started(b);
    let mut reader = connect_from(port, [127, 0, 0, 1], 16 * 1024);
    play(&mut reader, port);
    rig.fill(&reader);
    assert_grown(&reader);
    let written = rig.server.interleaved_write_probe();
    let mut stream = Vec::new();
    let began = Instant::now();
    let mut held = kernel(port, &reader).unwrap().1;
    let (mut fell, mut longest) = (began, Duration::ZERO);
    while began.elapsed() < Duration::from_secs(15) {
        let mut taken = [0u8; 4096];
        let n = reader.read(&mut taken).unwrap();
        stream.extend_from_slice(&taken[..n]);
        std::thread::sleep(Duration::from_millis(200));
        let (_, now_held) = kernel(port, &reader).expect("the reader is kept");
        longest = longest.max(fell.elapsed());
        if now_held < held {
            fell = Instant::now();
        }
        held = now_held;
    }
    let after = rig.server.interleaved_write_probe();
    println!("written {written:?} then {after:?}; longest time without a fall {longest:?}");
    assert_eq!(
        (written, written.0),
        (after, 1),
        "the row's precondition is not met: a write waits throughout"
    );
    assert!(
        longest < Duration::from_millis(2500),
        "the row's precondition is not met: the count rested for {longest:?}"
    );
    assert_eq!(rig.write_timeouts(), 0);

    // It reads on: whole frames, the ones pushed now too.
    rig.push(1);
    reader
        .set_read_timeout(Some(scaled(Duration::from_secs(1))))
        .unwrap();
    let (rest, end) = read_out(&reader);
    assert_eq!(end, Some(ErrorKind::WouldBlock), "the connection is open");
    stream.extend_from_slice(&rest);
    let frames = whole_frames(&stream);
    assert_eq!(frames, rig.server.interleaved_write_probe().1);
}

/// The same reader where the kernel sizes the send side, as by default.
#[test]
fn a_reader_that_takes_a_little_is_kept_at_the_kernels_size() {
    let (rig, port) = started(builder("rtsp://127.0.0.1:0", Duration::from_secs(5)));
    let mut reader = connect_from(port, [127, 0, 0, 1], 16 * 1024);
    play(&mut reader, port);
    rig.fill(&reader);
    assert_grown(&reader);
    let (mut stream, began) = (Vec::new(), Instant::now());
    while began.elapsed() < Duration::from_secs(10) {
        let mut taken = [0u8; 4096];
        let n = reader.read(&mut taken).unwrap();
        stream.extend_from_slice(&taken[..n]);
        std::thread::sleep(Duration::from_millis(200));
        kernel(port, &reader).expect("the reader is kept");
    }
    reader
        .set_read_timeout(Some(scaled(Duration::from_secs(1))))
        .unwrap();
    let (rest, end) = read_out(&reader);
    assert_eq!(end, Some(ErrorKind::WouldBlock), "the connection is open");
    stream.extend_from_slice(&rest);
    println!("{} frames", whole_frames(&stream));
    assert_eq!(rig.write_timeouts(), 0);
}

#[test]
fn a_stalled_connection_is_reset_and_not_followed() {
    let (rig, port) = plain();
    let reader = playing(port);
    rig.fill(&reader);
    wait_for(scaled(WAIT), || (rig.write_timeouts() == 1).then_some(()));
    until_gone(port, &reader);
    assert_eq!(rig.write_timeouts(), 1);
    assert_eq!(rig.reset_undelivered(), 0);
}

#[test]
fn a_reader_that_half_closes_before_the_timeout_is_followed() {
    let mut b = builder("rtsp://127.0.0.1:0", Duration::from_secs(8));
    b.undelivered_timeout(Duration::from_secs(1));
    let (rig, port) = started(b);
    let reader = playing(port);
    rig.fill(&reader);
    reader.shutdown(Shutdown::Write).unwrap();
    wait_for(scaled(WAIT), || {
        (rig.reset_undelivered() == 1).then_some(())
    });
    assert_eq!(rig.write_timeouts(), 0);
}

#[test]
fn a_stalled_reader_frees_its_reader_slot() {
    let mut b = builder("rtsp://127.0.0.1:0", WRITE_TIMEOUT);
    b.max_readers(1);
    let (rig, port) = started(b);
    let stalled = playing(port);
    rig.fill(&stalled);
    let setup = || {
        request(
            &mut connect(port),
            &format!(
                "SETUP rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\n\
                 Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
            ),
        )
    };
    assert!(
        rig.write_timeouts() > 0 || setup().contains(" 453 "),
        "the row's precondition is not met: the slot is free"
    );
    wait_for(scaled(WAIT), || setup().contains(" 200 ").then_some(()));
}

/// The warnings of a server while `drive` is a client of it, and until its
/// connections have ended. The server runs on one thread, whose subscriber
/// sees every event.
fn warnings(rig: &Rig, drive: impl FnOnce(u16)) -> Vec<String> {
    /// Also when `drive` panics, or the scope would wait for ever.
    struct Stop<'a>(&'a ServerState);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.cancel_token.cancel();
        }
    }
    let lines = Lines::default();
    std::thread::scope(|s| {
        let _stop = Stop(rig.state());
        let (state, logs) = (rig.state().clone(), lines.clone());
        s.spawn(|| {
            tracing::subscriber::with_default(logs, || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(run_listener(state))
                    .unwrap();
            });
        });
        let local = wait_for(scaled(WAIT), || *rig.state().local_addr.lock().unwrap());
        drive(local.port());
        wait_for(scaled(WAIT), || {
            (rig.server.stats().active_sessions == 0).then_some(())
        });
    });
    lines.warnings()
}

/// The one warning of a stalled connection names its peer.
fn assert_one(warnings: &[String], peer: SocketAddr) {
    let [line] = warnings else {
        panic!("{warnings:#?}")
    };
    assert!(line.contains(&format!(" peer={peer}")), "{line}");
    assert!(line.contains("within the write timeout"), "{line}");
    assert!(line.contains(" unacknowledged_bytes="), "{line}");
}

#[test]
fn the_reset_is_warned_of_once_with_the_peers_address() {
    let rig = built(builder("rtsp://127.0.0.1:0", WRITE_TIMEOUT));
    let mut peer = None;
    let media = warnings(&rig, |port| {
        let reader = playing(port);
        rig.fill(&reader);
        until_gone(port, &reader);
        peer = Some(reader.local_addr().unwrap());
    });
    assert_one(&media, peer.unwrap());
}

#[test]
fn a_stalled_reply_is_warned_of_once() {
    for (request, answered) in [
        ("OPTIONS * RTSP/1.0\r\nCSeq: 2\r\n\r\n", false),
        ("NO_SUCH_METHOD * RTSP/1.0\r\nCSeq: 2\r\n\r\n", true),
    ] {
        let rig = built(builder("rtsp://127.0.0.1:0", WRITE_TIMEOUT));
        let mut peer = None;
        let mut said = warnings(&rig, |port| {
            let client = connect(port);
            ask_until_blocked(&client, &client, request);
            until_gone(port, &client);
            peer = Some(client.local_addr().unwrap());
        });
        let all = said.len();
        // Each such request has a warning of its own.
        said.retain(|l| !l.contains("unparseable RTSP request"));
        assert_eq!(all > said.len(), answered);
        assert_one(&said, peer.unwrap());
    }
}

/// A Notice that waits behind a stalled write is no second warning.
#[test]
fn a_notice_behind_a_stalled_write_is_not_warned_of() {
    // On a slow machine the reset can come before the Notice.
    for _ in 0..10 {
        let (rig, port) = plain();
        let reader = playing(port);
        rig.fill(&reader);
        let lines = Lines::default();
        tracing::subscriber::with_default(lines.clone(), || {
            rig.server.remove_mount("/live").unwrap();
        });
        let said = lines.of("DEBUG");
        if said.iter().any(|l| l.contains("Notice 5402")) {
            assert_eq!(lines.warnings(), [""; 0]);
            return;
        }
    }
    panic!("the row's precondition is not met: no Notice met the stalled write");
}

#[cfg(feature = "rtsp-server-tls")]
pub(super) mod tls {
    use super::*;
    use crate::rtsp::server::tls::TlsServerConfig;
    use fixtures::tcp_reader::{ESTABLISHED, playing_tls, tls_client};
    use fixtures::tls_certs::SelfSignedCert;

    fn tls_builder(certs: &SelfSignedCert, write_timeout: Duration) -> RtspServerBuilder {
        let mut b = builder("rtsps://127.0.0.1:0", write_timeout);
        b.tls_cert(certs.cert_path.clone(), certs.key_path.clone());
        b
    }

    pub(in crate::rtsp::server) fn loaded(certs: &SelfSignedCert, write_timeout: Duration) -> Rig {
        let rig = built(tls_builder(certs, write_timeout));
        let config = TlsServerConfig::load(&certs.cert_path, &certs.key_path).unwrap();
        *rig.state().tls_config.lock().unwrap() = Some(config);
        rig
    }

    #[test]
    fn an_rtsps_reader_that_stops_reading_is_reset_at_the_write_timeout() {
        let certs = SelfSignedCert::generate();
        let (rig, port) = started(tls_builder(&certs, WRITE_TIMEOUT));
        let mut reader = playing_tls(&certs, port);
        let began = rig.fill(&reader.sock);
        let tcp = reader.sock.try_clone().unwrap();
        is_reset(&rig, port, &tcp, began, || {
            // `StreamOwned` hides the socket's error.
            reader.conn.writer().write_all(REPORT)?;
            reader.conn.write_tls(&mut reader.sock).map(drop)
        });
    }

    #[test]
    fn a_stalled_rtsps_reader_is_warned_of_once() {
        let certs = SelfSignedCert::generate();
        let rig = loaded(&certs, WRITE_TIMEOUT);
        let mut peer = None;
        let said = warnings(&rig, |port| {
            let reader = playing_tls(&certs, port);
            rig.fill(&reader.sock);
            until_gone(port, &reader.sock);
            peer = Some(reader.sock.local_addr().unwrap());
        });
        assert_one(&said, peer.unwrap());
    }

    /// The server's part of the handshake is larger than what the kernel
    /// takes for a peer that does not read.
    #[test]
    fn a_stalled_tls_handshake_is_warned_of_once() {
        let certs = SelfSignedCert::generate();
        let mut params = rcgen::CertificateParams::new(Vec::new()).unwrap();
        params.custom_extensions = vec![rcgen::CustomExtension::from_oid_content(
            &[1, 3, 6, 1, 4, 1, 99_999, 1],
            vec![0; 128 * 1024],
        )];
        let key = rcgen::KeyPair::generate().unwrap();
        let large = params.self_signed(&key).unwrap().pem();
        let mut chain = certs.root_pem.clone();
        for _ in 0..64 {
            chain.push_str(&large);
        }
        std::fs::write(&certs.cert_path, chain).unwrap();
        let rig = loaded(&certs, WRITE_TIMEOUT);
        let mut peer = None;
        let said = warnings(&rig, |port| {
            let mut tcp = connect(port);
            tls_client(&certs).write_tls(&mut tcp).unwrap();
            wait_for(scaled(WAIT), || {
                kernel(port, &tcp).filter(|k| k.0 == ESTABLISHED && k.1 > 50_000)
            });
            until_gone(port, &tcp);
            peer = Some(tcp.local_addr().unwrap());
        });
        assert_eq!(rig.write_timeouts(), 1);
        assert_one(&said, peer.unwrap());
    }
}
