//! A peer that stops taking what the server writes: its connection is reset
//! once it has acknowledged nothing for the write timeout. Where the system
//! does not tell what a peer has acknowledged (Windows), once no write was
//! taken for that long.

use std::io::{ErrorKind, Read, Write};
#[cfg(target_os = "linux")]
use std::net::Shutdown;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::time::Instant as Clock;

use super::ServerState;
use super::listener::run_listener;
use super::socket::tests::Lines;
#[cfg(target_os = "linux")]
use super::test_support::START;
#[cfg(not(target_os = "linux"))]
use super::test_support::TIMED_OUT;
use super::test_support::{
    RESET_WITHIN, Rig, WAIT, ask_until_blocked, builder, built, busy, fixtures, paused, started,
};
#[cfg(target_os = "macos")]
use super::test_support::{unacknowledged, unread};
#[cfg(target_os = "linux")]
use fixtures::own_socket::on_servers_side_now;
use fixtures::raw_rtsp::{request, scaled};
#[cfg(target_os = "linux")]
use fixtures::tcp_reader::kernel;
use fixtures::tcp_reader::{connect, connect_from, play, playing, read_out};
use fixtures::wait_for;

const WRITE_TIMEOUT: Duration = Duration::from_secs(1);
/// An RTCP receiver report without blocks, as a reader sends one.
const REPORT: &[u8] = b"$\x01\x00\x08\x80\xc9\x00\x01\x00\x00\x00\x01";

fn plain() -> (Rig, u16) {
    started(builder("rtsp://127.0.0.1:0", WRITE_TIMEOUT))
}

impl Rig {
    fn reset_undelivered(&self) -> u64 {
        self.server.stats().connections_reset_undelivered
    }
}

/// After [`Rig::fill`], for a reader that is to be kept: a side at the start
/// size can stall for a reason of the kernel's. `None`: the connection went
/// while it was filled.
#[cfg(target_os = "linux")]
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
    println!("sending until the reset");
    let mut refused = None;
    wait_for(scaled(RESET_WITHIN), || {
        refused = refused.or(send().err().map(|e| e.kind()));
        std::thread::sleep(Duration::from_millis(180));
        rig.has_reset(port, reader).then_some(())
    });
    let took = began.elapsed();
    println!("counted after {took:?}, a send ended in {refused:?}");
    assert!(took >= WRITE_TIMEOUT, "gone after {took:?}");
    // macOS can say this of a write after a reset too; the reset is then
    // left for the reads.
    #[cfg(target_os = "macos")]
    let refused = refused.filter(|&e| e != ErrorKind::BrokenPipe);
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
    rig.until_reset(port, &peer);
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
#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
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

/// It takes 32 KiB a second for 45 s, at the default write timeout and size.
/// On macOS what it has not acknowledged rests for 5 s again and again, and
/// was seen to rest for 11.7 s.
#[cfg(not(target_os = "linux"))]
#[test]
fn a_reader_that_takes_a_little_is_kept() {
    let (rig, port) = started(builder("rtsp://127.0.0.1:0", Duration::from_secs(30)));
    let mut reader = connect_from(port, [127, 0, 0, 1], 64 * 1024);
    play(&mut reader, port);
    // Its own buffer can be empty for seconds.
    reader
        .set_read_timeout(Some(scaled(Duration::from_secs(15))))
        .unwrap();
    rig.fill(&reader);
    // More than the reader takes: a write waits throughout.
    rig.push(64);
    let state = || {
        let written = rig.server.interleaved_write_probe().1;
        #[cfg(target_os = "macos")]
        let held = unacknowledged(&reader);
        #[cfg(not(target_os = "macos"))]
        let held = None::<usize>;
        (written, held)
    };
    // The bytes the reader's system holds for it, and room for how many.
    let readers = || {
        let s = socket2::SockRef::from(&reader);
        #[cfg(target_os = "macos")]
        let held = Some(unread(&s));
        #[cfg(not(target_os = "macos"))]
        let held = None::<usize>;
        (held, s.recv_buffer_size().unwrap())
    };
    println!("reading a little for 45 s");
    let (mut stream, began) = (Vec::new(), Instant::now());
    let (mut before, mut moved, mut longest) = (state(), began, Duration::ZERO);
    let mut at_the_move = readers();
    while began.elapsed() < Duration::from_secs(45) {
        let mut taken = [0u8; 8192];
        let n = (&reader).read(&mut taken).unwrap();
        assert_ne!(n, 0, "the reader is kept");
        stream.extend_from_slice(&taken[..n]);
        std::thread::sleep(Duration::from_millis(250));
        let now = state();
        let rested = moved.elapsed();
        longest = longest.max(rested);
        if now.0 != before.0 || now.1 < before.1 {
            if rested > Duration::from_secs(3) {
                println!(
                    "at {:?}: after {rested:?}, {before:?} is {now:?}; the reader's unread \
                     bytes and buffer were {at_the_move:?}, are {:?}",
                    began.elapsed(),
                    readers()
                );
            }
            (moved, at_the_move) = (Instant::now(), readers());
        }
        before = now;
    }
    println!("longest time without a taken write or a fall of the count: {longest:?}");
    // Nothing was pushed meanwhile: what waits now has waited since.
    wait_for(scaled(Duration::from_secs(1)), || {
        (rig.server.interleaved_write_probe().0 == 1).then_some(())
    });
    assert!(
        longest < Duration::from_secs(20),
        "the row's precondition is not met: nothing moved for {longest:?}; the lines printed \
         above have each rest and the reader's buffer"
    );
    assert_eq!(rig.write_timeouts(), 0);

    // It reads on: whole frames, the ones pushed now too.
    println!("reading all there is");
    rig.push(1);
    let (rest, end) = read_out(&reader);
    assert_eq!(end, Some(TIMED_OUT), "the connection is open");
    stream.extend_from_slice(&rest);
    let frames = whole_frames(&stream);
    assert_eq!(frames, rig.server.interleaved_write_probe().1);
}

#[test]
fn a_stalled_connection_is_reset_and_not_followed() {
    let (rig, port) = plain();
    let reader = playing(port);
    rig.fill(&reader);
    rig.until_reset(port, &reader);
    assert_eq!(rig.reset_undelivered(), 0);
}

/// Linux only: elsewhere the server does not follow an ended connection.
#[cfg(target_os = "linux")]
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
    println!("asking until the slot is free");
    wait_for(scaled(RESET_WITHIN), || {
        setup().contains(" 200 ").then_some(())
    });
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
        println!("waiting for the connections to end");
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
    let counts = cfg!(any(target_os = "linux", target_os = "macos"));
    let why = if counts {
        "the peer acknowledged nothing within the write timeout"
    } else {
        "no write was taken within the write timeout"
    };
    assert!(line.contains(why), "{line}");
    assert_eq!(line.contains(" unacknowledged_bytes="), counts, "{line}");
}

#[test]
fn the_reset_is_warned_of_once_with_the_peers_address() {
    let rig = built(builder("rtsp://127.0.0.1:0", WRITE_TIMEOUT));
    let mut peer = None;
    let media = warnings(&rig, |port| {
        let reader = playing(port);
        peer = Some(reader.local_addr().unwrap());
        rig.fill(&reader);
        rig.until_reset(port, &reader);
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
            peer = Some(client.local_addr().unwrap());
            ask_until_blocked(&client, &client, request);
            rig.until_reset(port, &client);
        });
        let all = said.len();
        // Each such request has a warning of its own.
        said.retain(|l| !l.contains("unparseable RTSP request"));
        assert_eq!(all > said.len(), answered);
        assert_one(&said, peer.unwrap());
    }
}

const REFUSED: &str = "was refused: the server had given the connection up";
const TIMED_OUT_ITSELF: &str = "ran out of its own second";

/// What a removal's Notice came to, from what the removal logged.
fn notice(said: &Lines) -> &'static str {
    let has = |level: &str, what: &str| said.of(level).iter().any(|l| l.contains(what));
    if has("DEBUG", "Notice 5402 ANNOUNCE write failed") {
        REFUSED
    } else if has("WARN", "Notice 5402 ANNOUNCE write failed") {
        "failed with an error that is warned of"
    } else if has("WARN", "Notice 5402 ANNOUNCE timed out") {
        TIMED_OUT_ITSELF
    } else if has("INFO", "Notice 5402 ANNOUNCE sent") {
        "was sent"
    } else {
        "was not written, and the removal logged nothing of it"
    }
}

/// A Notice that waits behind a stalled write is no second warning. The
/// connection is served on this thread under a paused clock, which stands
/// until the removal is about to ask for the writer: the write timeout then
/// passes long before the Notice's own second, which is counted in real
/// time. A Notice that comes to the writer only after the stalled write has
/// ended is refused all the same.
#[test]
fn a_notice_behind_a_stalled_write_is_not_warned_of() {
    let rig = built(builder("rtsp://127.0.0.1:0", WRITE_TIMEOUT));
    paused(rig, async |server| {
        let (port, rig) = (server.port, server.rig.clone());
        let said = Lines::default();
        let (logs, removes) = (said.clone(), rig.clone());
        let (reader, removal) = busy(move || {
            let reader = playing(port);
            removes.fill(&reader);
            let sessions = removes.state().sessions.lock().unwrap().clone();
            let [session] = &sessions[..] else {
                panic!("{} connections", sessions.len())
            };
            let handles = Arc::strong_count(&session.writer);
            let removal = std::thread::spawn({
                let rig = removes.clone();
                move || {
                    let began = Instant::now();
                    tracing::subscriber::with_default(logs, || {
                        rig.server.remove_mount("/live").unwrap();
                    });
                    began.elapsed()
                }
            });
            // The removal takes a handle of the writer once it has found the
            // connection on the mount, just before it asks for the writer.
            // Looked for without a sleep: the sooner the clock runs, the less
            // time the reader's system has to take the write after all.
            println!("waiting until the removal has its handle of the writer");
            let began = Instant::now();
            while Arc::strong_count(&session.writer) == handles {
                assert!(
                    began.elapsed() < scaled(WAIT),
                    "the row's precondition is not met: the removal never asked for the writer"
                );
                std::thread::yield_now();
            }
            (reader, removal)
        })
        .await;
        let waited = rig.server.interleaved_write_probe().0 == 1 && !removal.is_finished();
        // Only now the clock runs, up to the end of the write that waits.
        let began = Clock::now();
        while rig.server.interleaved_write_probe().0 != 0 && began.elapsed() < WAIT {
            tokio::time::sleep(WRITE_TIMEOUT / 10).await;
        }
        let ended_after = began.elapsed();
        let took = busy(move || removal.join().unwrap()).await;

        let ended = notice(&said);
        let row = format!(
            "the Notice {ended}. The write still waited when the removal had its handle of \
             the writer: {waited}; it ended after {ended_after:?} of the server's clock; the \
             removal took {took:?} and logged {:#?}",
            said.of("")
        );
        println!("{row}");
        assert!(waited, "the row's precondition is not met: {row}");
        // The Notice's own time is warned of by design; any other warning
        // of the removal is the second one.
        if ended != TIMED_OUT_ITSELF {
            assert_eq!(said.warnings(), [""; 0], "a second warning: {row}");
        }
        assert_eq!(ended, REFUSED, "the row's precondition is not met: {row}");
        // The clock stood since before the write began to wait: a write
        // that ended sooner did not end by the write timeout.
        assert!(
            ended_after >= WRITE_TIMEOUT,
            "the write that waited ended before the write timeout: {row}"
        );

        // The one warning is the stalled connection's own.
        let peer = reader.local_addr().unwrap();
        busy(move || rig.until_reset(port, &reader)).await;
        assert_one(&server.lines.warnings(), peer);
    });
}

#[cfg(feature = "rtsp-server-tls")]
pub(super) mod tls {
    use super::*;
    use crate::rtsp::server::builder::RtspServerBuilder;
    use crate::rtsp::server::tls::TlsServerConfig;
    #[cfg(target_os = "linux")]
    use fixtures::tcp_reader::ESTABLISHED;
    use fixtures::tcp_reader::{playing_tls, tls_client};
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
            peer = Some(reader.sock.local_addr().unwrap());
            rig.fill(&reader.sock);
            rig.until_reset(port, &reader.sock);
        });
        assert_one(&said, peer.unwrap());
    }

    /// Whether the server's part of the handshake is under way.
    fn is_answered(port: u16, client: &TcpStream) -> bool {
        #[cfg(target_os = "linux")]
        return kernel(port, client).is_some_and(|k| k.0 == ESTABLISHED && k.1 > 50_000);
        #[cfg(target_os = "macos")]
        {
            let _ = port;
            unacknowledged(client).is_some_and(|held| held > 50_000)
        }
        // Its first record has come. That the rest waits is what the reset
        // shows.
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            const HANDSHAKE: u8 = 22;
            let _ = port;
            let mut first = [0];
            client.peek(&mut first).is_ok_and(|n| n == 1) && first[0] == HANDSHAKE
        }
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
            peer = Some(tcp.local_addr().unwrap());
            tls_client(&certs).write_tls(&mut tcp).unwrap();
            println!("waiting for the server's part of the handshake");
            let asked = Instant::now();
            wait_for(scaled(WAIT), || is_answered(port, &tcp).then_some(()));
            let came = tcp.peek(&mut [0; 64 * 1024]);
            println!(
                "bytes of it that have come: {came:?}, after {:?}",
                asked.elapsed()
            );
            rig.until_reset(port, &tcp);
        });
        assert_one(&said, peer.unwrap());
    }
}
