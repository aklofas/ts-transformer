//! The look at the send memory of a server's connections. Linux only: the
//! figures are, and the tests look at the server's side in the kernel's table.
//!
//! Where the system's figures are the test's, the server runs on the test's
//! thread and the clock is paused: it stands still while a client is busy.

use std::cell::Cell;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::time::Instant as Clock;

use super::builder::RtspServerBuilder;
use super::connection_sizes_tests::START;
use super::listener::run_listener;
use super::socket::tests::{Lines, SEND_MEMORY};
use super::socket::{LOOK_EVERY, LOOKS_OVER_LIMIT, SEND_MEMORY_MARGIN, SendMemory};
use super::stalled_peer_tests::{Rig, WAIT, builder, built, fixtures, started};
use fixtures::own_socket::on_servers_side;
use fixtures::raw_rtsp::{request, scaled};
use fixtures::tcp_reader::{connect, kernel, play, playing, read_out, until_gone};
use fixtures::wait_for;

/// Longer than any row.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// A server on this thread, for whose connections the system says "over the
/// limit" while `over` is set.
struct Paused {
    rig: Arc<Rig>,
    port: u16,
    over: Rc<Cell<bool>>,
    lines: Lines,
    _logs: tracing::subscriber::DefaultGuard,
}

impl Paused {
    async fn new(rig: Arc<Rig>) -> Self {
        let over = Rc::new(Cell::new(false));
        let says = over.clone();
        SEND_MEMORY.set(Some(Box::new(move || {
            Ok(SendMemory {
                queued: SEND_MEMORY_MARGIN + usize::from(says.get()),
                size: 0,
            })
        })));
        let lines = Lines::default();
        let logs = tracing::subscriber::set_default(lines.clone());
        let (started, address) = std::sync::mpsc::channel();
        *rig.state().startup_tx.lock().unwrap() = Some(started);
        tokio::spawn(run_listener(rig.state().clone()));
        let port = loop {
            match address.try_recv() {
                Ok(r) => break r.unwrap().port(),
                Err(_) => tokio::task::yield_now().await,
            }
        };
        Self {
            rig,
            port,
            over,
            lines,
            _logs: logs,
        }
    }

    /// The looks until the one connection has ended, which `began` a look.
    async fn looks_until_ended(&self, began: Clock) -> f64 {
        while self.rig.server.stats().active_sessions != 0 {
            assert!(began.elapsed() < WRITE_TIMEOUT / 2, "not ended");
            tokio::time::sleep(LOOK_EVERY / 100).await;
        }
        began.elapsed().as_secs_f64() / LOOK_EVERY.as_secs_f64()
    }

    /// The connection of `client` was reset, for its send memory and once.
    async fn was_reset(self, client: TcpStream) {
        let resets = &self.rig.state().resets;
        assert_eq!(resets.send_memory.load(Ordering::Relaxed), 1);
        assert_eq!(resets.write_timeouts.load(Ordering::Relaxed), 0);
        let peer = client.local_addr().unwrap();
        let port = self.port;
        busy(move || {
            until_gone(port, &client);
            assert_eq!(read_out(&client).1, Some(ErrorKind::ConnectionReset));
        })
        .await;
        let stats = self.rig.server.stats();
        assert_eq!(stats.connections_reset_undelivered, 0);
        let warnings = self.lines.warnings();
        let [line] = &warnings[..] else {
            panic!("{warnings:#?}")
        };
        assert!(line.contains(&format!(" peer={peer}")), "{line}");
        assert!(line.contains("more send memory than"), "{line}");
    }
}

fn paused(rig: Rig, row: impl AsyncFnOnce(Paused)) {
    // Outlives the runtime below: one cannot be dropped inside another, and
    // the rig's server has its own.
    let rig = Arc::new(rig);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async { row(Paused::new(rig.clone()).await).await });
}

/// What a client does; the paused clock stands still meanwhile.
async fn busy<T: Send + 'static>(client: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(client).await.unwrap()
}

fn plain() -> RtspServerBuilder {
    builder("rtsp://127.0.0.1:0", WRITE_TIMEOUT)
}

/// A client that sends nothing: over `rtsps://` the handshake has not begun.
async fn a_silent_connection_is_looked_at(server: Paused) {
    server.over.set(true);
    let port = server.port;
    let state = server.rig.state().clone();
    let client = busy(move || {
        let client = connect(port);
        wait_for(scaled(WAIT), || {
            (state.active_sessions.load(Ordering::Relaxed) == 1).then_some(())
        });
        client
    })
    .await;
    let looks = server.looks_until_ended(Clock::now()).await;
    assert_eq!(looks.round(), f64::from(LOOKS_OVER_LIMIT), "{looks}");
    server.was_reset(client).await;
}

#[test]
fn a_connection_on_which_no_write_waits_is_looked_at_too() {
    paused(built(plain()), a_silent_connection_is_looked_at);
}

/// The session is over by then, and off the server's list.
#[test]
fn a_connection_that_lingers_is_looked_at() {
    paused(built(plain()), lingers);
}

async fn lingers(server: Paused) {
    server.over.set(true);
    let port = server.port;
    let client = busy(move || {
        let mut client = connect(port);
        let answer = request(&mut client, "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n");
        assert!(answer.contains(" 200 "), "{answer}");
        client
    })
    .await;
    let began = Clock::now();
    // The linger is a quarter of a second.
    tokio::time::sleep(LOOK_EVERY * LOOKS_OVER_LIMIT - LOOK_EVERY / 10).await;
    let _client = busy(move || {
        (&client)
            .write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 2\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut answer = String::new();
        (&client).read_to_string(&mut answer).unwrap();
        assert!(answer.contains(" 200 "), "{answer}");
        client
    })
    .await;
    assert_eq!(server.rig.state().sessions.lock().unwrap().len(), 0);
    assert_eq!(server.rig.server.stats().active_sessions, 1);
    let looks = server.looks_until_ended(began).await;
    assert!(
        (looks - f64::from(LOOKS_OVER_LIMIT)).abs() < 0.05,
        "{looks}"
    );
    let resets = &server.rig.state().resets;
    assert_eq!(resets.send_memory.load(Ordering::Relaxed), 1);
}

/// A reader that has stopped reading, with a media write that waits.
async fn a_reader_is_reset_for_its_send_memory<C: Send + 'static>(
    server: Paused,
    plays: impl FnOnce(u16) -> (C, TcpStream) + Send + 'static,
) {
    let (port, rig) = (server.port, server.rig.clone());
    let (_reader, tcp) = busy(move || {
        let (reader, tcp) = plays(port);
        rig.fill(&tcp);
        (reader, tcp)
    })
    .await;
    server.over.set(true);
    let looks = server.looks_until_ended(Clock::now()).await;
    let expected = f64::from(LOOKS_OVER_LIMIT);
    assert!(
        (expected - 1.0..=expected + 0.1).contains(&looks),
        "{looks}"
    );
    server.was_reset(tcp).await;
}

#[test]
fn a_reset_for_send_memory_has_its_own_count_and_one_warning() {
    paused(built(plain()), async |server| {
        a_reader_is_reset_for_its_send_memory(server, |port| ((), playing(port))).await;
    });
}

/// The refused PLAY ends the role and puts the sizes back; what the reader
/// has not taken yet stays queued, more than the start size allows. The
/// figures are the kernel's.
#[test]
fn a_reader_whose_role_ended_with_a_full_queue_is_kept() {
    let (rig, port) = started(plain());
    let mut reader = connect(port);
    let sid = play(&mut reader, port);
    let opened = || on_servers_side(&reader, |s| s.send_buffer_size().unwrap());
    rig.fill(&reader);
    println!("size {} when full", opened());
    // `remove_mount` would end the session with the mount.
    rig.state().mounts.lock().unwrap().remove("/live");
    let again =
        format!("PLAY rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 3\r\nSession: {sid}\r\n\r\n");
    (&reader).write_all(again.as_bytes()).unwrap();
    // The reply waits for room in the full side.
    let mut taken = Vec::new();
    let mut take = || {
        let mut some = [0u8; 16 * 1024];
        let n = (&reader).read(&mut some).unwrap();
        assert!(n > 0, "the connection has ended");
        taken.extend_from_slice(&some[..n]);
    };
    wait_for(scaled(WAIT), || {
        take();
        (opened() == START).then_some(())
    });
    let began = Instant::now();
    while began.elapsed() < LOOK_EVERY * (LOOKS_OVER_LIMIT + 2) {
        take();
        let (_, held) = kernel(port, &reader).expect("the reader is kept");
        assert!(
            held > START + SEND_MEMORY_MARGIN,
            "the precondition is not met: {held} bytes held after {:?}",
            began.elapsed()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("{:?} held at the end", kernel(port, &reader));
    reader
        .set_read_timeout(Some(scaled(Duration::from_secs(1))))
        .unwrap();
    let (rest, end) = read_out(&reader);
    assert_eq!(end, Some(ErrorKind::WouldBlock), "the connection is open");
    taken.extend_from_slice(&rest);
    assert!(
        taken.windows(13).any(|w| w == b"RTSP/1.0 404 "),
        "the PLAY is not refused"
    );
    let resets = &rig.state().resets;
    assert_eq!(resets.send_memory.load(Ordering::Relaxed), 0);
}

#[cfg(feature = "rtsp-server-tls")]
mod tls {
    use super::super::stalled_peer_tests::tls::loaded;
    use super::*;
    use fixtures::tcp_reader::playing_tls;
    use fixtures::tls_certs::SelfSignedCert;

    #[test]
    fn a_connection_in_its_tls_handshake_is_looked_at() {
        let certs = SelfSignedCert::generate();
        paused(
            loaded(&certs, WRITE_TIMEOUT),
            a_silent_connection_is_looked_at,
        );
    }

    #[test]
    fn an_rtsps_reader_is_reset_for_its_send_memory() {
        let certs = SelfSignedCert::generate();
        let rig = loaded(&certs, WRITE_TIMEOUT);
        paused(rig, async |server| {
            a_reader_is_reset_for_its_send_memory(server, move |port| {
                let reader = playing_tls(&certs, port);
                let tcp = reader.sock.try_clone().unwrap();
                (reader, tcp)
            })
            .await;
        });
    }
}
