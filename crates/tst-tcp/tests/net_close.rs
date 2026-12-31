//! An ordinary close of a `tcp://` or `tcps://` sender delivers what its
//! sends accepted. Over `tcps://` it writes out the TLS records rustls still
//! holds and the `close_notify`, until the kernel has taken none of them
//! for its bound (twice the connection's smoothed round trip, at least
//! 250 ms and at most 5 s: 250 ms on loopback) or 5 s after the close
//! began; then it shuts down only its write side and reads on, discarding
//! what the receiver sends, until the receiver's end of file, the caller's
//! cancel (fired before the close or during it), 16 MiB or 16 384 reads
//! (whichever comes first), or the bound
//! (counted over `tcps://` from the last bytes the kernel took, never past
//! those 5 s). A wake the library fires itself (a shell or a binding ending
//! a value it owns) does not end the wait.
//! `finish()` reports what a close could not deliver.
//!
//! Before, the close shut the connection down in both directions at once:
//! data the receiver sent afterwards (a TLS 1.3 receiver's session tickets,
//! any byte over `tcp://`) made the sender's kernel reset the connection and
//! drop what it had not sent, and over `tcps://` the records rustls held
//! were lost when one write found no room.
//!
//! Every peer that reads late or slowly sets a 4 KiB receive buffer on its
//! LISTENING socket, so each accepted connection advertises a small window
//! from the handshake on. Every failure message names what the receiver read
//! and how its stream ended, the facts a run on another system is read by.
//!
//! Every test carries `loopback` in its name, so nextest runs it in the
//! serialised `network` group.

#[cfg(feature = "tls")]
#[path = "support/certs.rs"]
mod certs;
#[path = "support/numbered.rs"]
mod numbered;
#[path = "support/small_window.rs"]
mod small_window;
use numbered::numbered;
use small_window::small_window_listener;

use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener as StdTcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tst_core::mpegts::common::Pts90khz;
use tst_core::mpegts::mux::MuxerConfig;
use tst_core::transport::{Transport, TransportCancel, TransportError};
use tst_pipeline::{MuxSender, Sender, SenderConfig, SenderErrorSource, ShellErrorKind};
use tst_tcp::TcpTransport;
use tst_test_helpers::timing::scaled;

const BUNDLE: usize = 1316;
/// The transport's tick (`CANCEL_POLL_INTERVAL`).
const TICK: Duration = Duration::from_millis(100);
/// The close's bound on loopback: the floor, as twice loopback's round trip
/// is far below it.
const BOUND: Duration = Duration::from_millis(250);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A close that waited for its bound took at least this long.
fn at_least_the_bound() -> Duration {
    BOUND - ms(10)
}

/// A close that waited for its bound took at most this long.
fn at_most_the_bound() -> Duration {
    scaled(BOUND + TICK)
}

/// Where `got` first leaves `want`, for a failed comparison.
fn departure(got: &[u8], want: &[u8]) -> String {
    let at = got.iter().zip(want).position(|(a, b)| a != b);
    format!(
        "the receiver read {} bytes, {} accepted; first difference at {:?}",
        got.len(),
        want.len(),
        at.or_else(|| (got.len() != want.len()).then(|| got.len().min(want.len())))
    )
}

/// The time an ordinary end took, the instant it began sent to `closing`
/// first.
fn timed_end(closing: &mpsc::Sender<Instant>, end: impl FnOnce()) -> Duration {
    let t0 = Instant::now();
    closing.send(t0).expect("the receiver waits for the close");
    end();
    t0.elapsed()
}

/// A plain peer that reads every byte, keeps its socket open for 3 s, then
/// closes it.
fn peer_that_stays_open() -> u16 {
    let l = StdTcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        let (mut s, _) = l.accept().expect("peer accept");
        s.set_read_timeout(Some(ms(20))).unwrap();
        let t0 = Instant::now();
        let mut buf = vec![0u8; 64 * 1024];
        while t0.elapsed() < Duration::from_secs(3) {
            if let Ok(0) = s.read(&mut buf) {
                thread::sleep(ms(10));
            }
        }
    });
    port
}

/// 80 bundles over `tcp://` to a peer that reads them all and stays open.
fn sent_to_a_peer_that_stays_open() -> TcpTransport {
    let port = peer_that_stays_open();
    let mut t = TcpTransport::connect(&format!("tcp://127.0.0.1:{port}")).expect("connect");
    for c in numbered(BUNDLE * 80).chunks(BUNDLE) {
        t.send_bytes(c).expect("send");
    }
    t
}

/// When a plain peer writes one byte back to the sender.
#[derive(Clone, Copy, Debug)]
enum Poke {
    Never,
    AtAccept,
    /// This long after the close began.
    IntoClose(Duration),
}

/// A plain peer: its port, the channel the test sends the close's start
/// on, and what the peer read with how its reads ended.
struct PokingPeer {
    port: u16,
    closing: mpsc::Sender<Instant>,
    done: mpsc::Receiver<(Vec<u8>, Result<(), ErrorKind>)>,
}

/// A plain peer on a small window that reads 4 KiB every 10 ms to the end
/// of the stream and writes one byte when `poke` says.
fn poking_peer(poke: Poke) -> PokingPeer {
    let l = small_window_listener();
    let port = l.local_addr().unwrap().port();
    let (closing, closing_rx) = mpsc::channel::<Instant>();
    let (tx, done) = mpsc::channel();
    thread::spawn(move || {
        let (mut s, _) = l.accept().expect("peer accept");
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        if let Poke::AtAccept = poke {
            s.write_all(b"x").expect("poke");
        }
        let mut due = None;
        let mut buf = vec![0u8; 4096];
        let mut got = Vec::new();
        let end = loop {
            if due.is_none()
                && let Poke::IntoClose(after) = poke
                && let Ok(at) = closing_rx.try_recv()
            {
                due = Some(at + after);
            }
            if due.is_some_and(|d| Instant::now() >= d) {
                due = Some(Instant::now() + Duration::from_secs(3600));
                let _ = s.write_all(b"x");
            }
            match s.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    got.extend_from_slice(&buf[..n]);
                    thread::sleep(ms(10));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => break Err(e.kind()),
            }
        };
        let _ = tx.send((got, end));
    });
    PokingPeer {
        port,
        closing,
        done,
    }
}

/// Over `tcp://`, a sender sends for 1 s or until a send reports
/// `Backpressure`, then closes; the peer that reads slowly gets every byte
/// the sends accepted and then the end of the stream, whenever `poke` makes
/// it write.
fn plain_close_delivers_with(poke: Poke) {
    let peer = poking_peer(poke);
    let mut t = TcpTransport::connect(&format!("tcp://127.0.0.1:{}", peer.port)).expect("connect");
    let data = numbered(16 << 20);
    let t0 = Instant::now();
    let mut accepted = 0usize;
    for chunk in data.chunks(BUNDLE) {
        if t0.elapsed() >= Duration::from_secs(1) {
            break;
        }
        match t.send_bytes(chunk) {
            Ok(()) => accepted += chunk.len(),
            Err(TransportError::Backpressure { .. }) => break,
            Err(e) => panic!("send after {accepted} bytes: {e:?}"),
        }
    }
    let took = timed_end(&peer.closing, || Transport::close(&mut t));
    drop(t);
    let (got, end) = peer
        .done
        .recv_timeout(scaled(Duration::from_secs(60)))
        .expect("the peer's reads ended");
    eprintln!(
        "poke {poke:?}: the sends accepted {accepted} bytes; the close took {took:?}; \
         the receiver read {} bytes, then {end:?}",
        got.len()
    );
    assert_eq!(
        end,
        Ok(()),
        "poke {poke:?}: the receiver's reads failed after {} of {accepted} bytes",
        got.len()
    );
    assert!(
        got == data[..accepted],
        "poke {poke:?}: {}",
        departure(&got, &data[..accepted])
    );
}

/// Over `tcp://`, a byte the receiver wrote before the close does not make
/// the sender's end reset the connection: the close reads it.
#[test]
fn a_byte_from_the_receiver_before_the_close_loses_nothing_loopback() {
    plain_close_delivers_with(Poke::AtAccept);
}

/// Over `tcp://`, a byte the receiver writes while the close reads on is
/// read and discarded; the receiver gets every byte.
#[test]
fn a_byte_from_the_receiver_during_the_close_loses_nothing_loopback() {
    plain_close_delivers_with(Poke::IntoClose(ms(100)));
}

/// Over `tcp://`, a receiver that never writes gets every byte.
#[test]
fn a_receiver_that_never_writes_gets_every_byte_loopback() {
    plain_close_delivers_with(Poke::Never);
}

/// A close to a peer that read everything and keeps its socket open waits
/// for its bound, no shorter and not much longer.
#[test]
fn a_close_to_a_peer_that_stays_open_waits_for_its_bound_loopback() {
    let mut t = sent_to_a_peer_that_stays_open();
    let t0 = Instant::now();
    Transport::close(&mut t);
    let took = t0.elapsed();
    assert!(
        took >= at_least_the_bound() && took <= at_most_the_bound(),
        "the close took {took:?}; its bound on loopback is {BOUND:?}"
    );
}

/// A cancel fired while the close waits ends the wait within one tick, also
/// after a wake fired before the close (as a binding's close and
/// `MuxSender::close` fire one to end a parked send).
#[test]
fn a_cancel_during_the_close_ends_its_wait_within_a_tick_loopback() {
    for woken_before in [false, true] {
        let mut t = sent_to_a_peer_that_stays_open();
        let h = t.cancel_handle();
        if woken_before {
            TransportCancel::wake(&h);
        }
        let canceller = thread::spawn(move || {
            thread::sleep(ms(50));
            h.cancel();
            Instant::now()
        });
        let t0 = Instant::now();
        Transport::close(&mut t);
        let returned = Instant::now();
        let fired = canceller.join().expect("the canceller");
        let after = returned.saturating_duration_since(fired);
        eprintln!(
            "woken before the close: {woken_before}; the close took {:?}, \
             returning {after:?} after the cancel during it",
            returned - t0
        );
        assert!(
            returned >= fired,
            "woken before the close: {woken_before}: the close returned {:?} \
             before the cancel during it (took {:?})",
            fired - returned,
            returned - t0
        );
        assert!(
            after <= scaled(TICK + ms(50)),
            "woken before the close: {woken_before}: the close returned {after:?} \
             after the cancel during it"
        );
    }
}

/// The caller's cancel fired before `finish` ends the close without a wait
/// for the peer: on the transport, through `Sender` and through
/// `MuxSender`.
#[test]
fn finish_after_the_callers_cancel_returns_within_a_tick_loopback() {
    for via in ["the transport", "Sender", "MuxSender"] {
        let mut t = sent_to_a_peer_that_stays_open();
        t.cancel_handle().cancel();
        let t0 = Instant::now();
        let ended = match via {
            "Sender" => Sender::new(t, SenderConfig::default())
                .finish()
                .map_err(|e| format!("{:?}", e.source)),
            "MuxSender" => MuxSender::new(t, MuxerConfig::default())
                .expect("MuxSender")
                .finish()
                .map_err(|e| format!("{e:?}")),
            _ => Transport::finish(&mut t).map_err(|e| format!("{e:?}")),
        };
        let took = t0.elapsed();
        eprintln!("finish through {via} after the caller's cancel took {took:?}: {ended:?}");
        assert!(
            took <= scaled(TICK),
            "finish through {via} took {took:?} after the caller's cancel"
        );
    }
}

/// A peer on a small window that reads nothing until the returned sender
/// says go, then reads up to 16 KiB about every 2 ms (about 8 MB/s at most)
/// to the end of the stream, and keeps the connection open 6 s more.
/// That frees the sender's kernel room well inside a send's 100 ms deadline
/// on every system: a 1 316-byte send on macOS takes nothing until the whole
/// of it fits, and macOS opens a receive window only once its buffer is
/// empty or a quarter of it is free, a buffer it makes far larger than the
/// 4 KiB asked.
fn steady_reader_on_go() -> (u16, mpsc::Sender<()>) {
    let l = small_window_listener();
    let port = l.local_addr().unwrap().port();
    let (go, go_rx) = mpsc::channel::<()>();
    thread::spawn(move || {
        let (mut s, _) = l.accept().expect("peer accept");
        go_rx
            .recv_timeout(scaled(Duration::from_secs(60)))
            .expect("the go");
        s.set_read_timeout(Some(ms(20))).unwrap();
        let t0 = Instant::now();
        let mut buf = vec![0u8; 16 * 1024];
        while t0.elapsed() < Duration::from_secs(30) {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => thread::sleep(ms(2)),
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) => {}
                Err(_) => break,
            }
        }
        // Open longer than any close's bound: only the caller's cancel ends
        // the close's wait for this peer's end of file.
        thread::sleep(Duration::from_secs(6));
    });
    (port, go)
}

/// A watchdog's cancel that lands while `Sender::finish` or `Sender::close`
/// drains its pending bundles ends the drain, and then the close, within a
/// tick of the cancel.
#[test]
fn a_watchdogs_cancel_ends_a_parked_drain_and_the_close_within_a_tick_loopback() {
    for by_close in [false, true] {
        let what = if by_close {
            "Sender::close"
        } else {
            "Sender::finish"
        };
        let (port, go) = steady_reader_on_go();
        let t =
            TcpTransport::connect(&format!("tcp://127.0.0.1:{port}?sndbuf=4096")).expect("connect");
        let mut s = Sender::new(t, SenderConfig::default());
        // The peer reads nothing yet, so a send meets `Backpressure`, and
        // `send_ts` keeps the rest as pending bundles: 16 MiB, which the end
        // drains at the reader's pace for more than 2 s.
        let sent = s.send_ts(&numbered(188 * 7 * 12_800));
        assert!(
            matches!(&sent, Err(e) if e.input_consumed == Some(true)),
            "send_ts to a peer that reads nothing returned {sent:?}"
        );
        go.send(()).expect("the peer waits");
        let h = s.cancel_handle().expect("a cancel handle");
        let watchdog = thread::spawn(move || {
            thread::sleep(ms(500));
            h.cancel();
            Instant::now()
        });
        let t0 = Instant::now();
        let ended = if by_close {
            s.close();
            None
        } else {
            Some(s.finish().map_err(|e| e.source))
        };
        let returned = Instant::now();
        let fired = watchdog.join().expect("the watchdog");
        let after = returned.saturating_duration_since(fired);
        eprintln!(
            "{what}: the end took {:?}, returning {after:?} after the watchdog's cancel; \
             {ended:?}",
            returned - t0
        );
        assert!(
            returned >= fired,
            "{what} returned {:?} before the watchdog's cancel: its drain ended first ({ended:?})",
            fired - returned
        );
        // The drain's send reports the cancel; a send that met no room for
        // its whole deadline would have ended the drain with `Backpressure`.
        assert!(
            by_close
                || matches!(
                    ended,
                    Some(Err(SenderErrorSource::Transport(
                        TransportError::ExplicitClose
                    )))
                ),
            "{what} returned {ended:?}: the cancel did not end its drain"
        );
        assert!(
            after <= scaled(TICK + ms(50)),
            "{what} returned {after:?} after the watchdog's cancel"
        );
    }
}

/// What a peer read, and how its reads ended.
type PeerEnd = (Vec<u8>, Result<(), ErrorKind>);

/// A peer that accepts any number of connections; for each it reads to the
/// end of the stream, reports what it read and how its reads ended, and
/// keeps the socket open for 1 s more.
fn peers_that_stay_open() -> (u16, mpsc::Receiver<PeerEnd>) {
    let l = StdTcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { return };
            let tx = tx.clone();
            thread::spawn(move || {
                let mut got = Vec::new();
                let end = match s.read_to_end(&mut got) {
                    Ok(_) => Ok(()),
                    Err(e) => Err(e.kind()),
                };
                let _ = tx.send((got, end));
                thread::sleep(Duration::from_secs(1));
            });
        }
    });
    (port, rx)
}

/// The caller's cancel racing the start of `Sender::close` on another
/// thread: every round ends within a tick of the cancel, never after the
/// close's bound, and the receiver reads one whole outcome: every byte and
/// then the end of the stream, or a reset. `TST_CLOSE_RACE_ROUNDS` sets the
/// number of rounds (50).
#[test]
fn the_callers_cancel_racing_the_start_of_a_close_ends_it_within_a_tick_loopback() {
    let rounds: usize = std::env::var("TST_CLOSE_RACE_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(50);
    let (port, outcomes) = peers_that_stay_open();
    let data = numbered(BUNDLE * 3);
    let (mut whole, mut reset) = (0, 0);
    let mut worst = Duration::ZERO;
    for round in 0..rounds {
        let t = TcpTransport::connect(&format!("tcp://127.0.0.1:{port}")).expect("connect");
        let mut s = Sender::new(t, SenderConfig::default());
        s.send_ts(&data).expect("send");
        let h = s.cancel_handle().expect("a cancel handle");
        let go = Arc::new(AtomicBool::new(false));
        // From at once to about 10 µs after the close began.
        let spin = (round % 40) * 250;
        let canceller = {
            let go = Arc::clone(&go);
            thread::spawn(move || {
                while !go.load(Ordering::Acquire) {
                    std::hint::spin_loop();
                }
                for _ in 0..spin {
                    std::hint::spin_loop();
                }
                h.cancel();
                Instant::now()
            })
        };
        let t0 = Instant::now();
        go.store(true, Ordering::Release);
        s.close();
        let returned = Instant::now();
        let fired = canceller.join().expect("the canceller");
        let after = returned.saturating_duration_since(fired);
        worst = worst.max(after);
        let (got, end) = outcomes
            .recv_timeout(scaled(Duration::from_secs(10)))
            .expect("the peer's reads ended");
        match end {
            Ok(()) if got == data => whole += 1,
            Err(ErrorKind::ConnectionReset) if data.starts_with(&got) => reset += 1,
            other => panic!(
                "round {round}: the receiver read {} of {} bytes, then {other:?}",
                got.len(),
                data.len()
            ),
        }
        // A round whose cancel lands just after the read-on's check waits
        // one whole tick, and on Windows' default 15.6 ms timer a 100 ms
        // wait can end one timer tick late.
        assert!(
            after <= scaled(TICK + ms(50)),
            "round {round}: the close took {:?}, returning {after:?} after the caller's cancel",
            returned - t0
        );
    }
    eprintln!(
        "{rounds} rounds: {whole} whole, {reset} reset; the latest return after the cancel \
         {worst:?}"
    );
}

/// A close to a receiver that reads everything at once and closes on our
/// end of file ends at that end of file, well inside its bound.
#[test]
fn a_close_to_a_fast_receiver_ends_at_its_end_of_file_loopback() {
    let l = StdTcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().unwrap().port();
    let peer = thread::spawn(move || {
        let (mut s, _) = l.accept().expect("peer accept");
        let mut got = Vec::new();
        s.read_to_end(&mut got).map(|_| got)
    });
    let mut t = TcpTransport::connect(&format!("tcp://127.0.0.1:{port}")).expect("connect");
    let data = numbered(BUNDLE * 800);
    for c in data.chunks(BUNDLE) {
        t.send_bytes(c).expect("send");
    }
    let t0 = Instant::now();
    Transport::close(&mut t);
    let took = t0.elapsed();
    let got = peer.join().expect("the peer").expect("the peer's reads");
    assert!(got == data, "{}", departure(&got, &data));
    assert!(
        took <= scaled(ms(100)),
        "the close to a receiver that closes at once took {took:?}"
    );
}

/// The last send met a full send buffer; the receiver then reads every
/// byte the sends accepted and closes before the sender's end: `finish`
/// returns `Ok`, at once. On macOS the kernel refuses every socket option
/// once both directions have ended (XNU's `sosetoptlock`), so the close's
/// first wait is refused with no error pending, and only the read without
/// a wait that follows tells the receiver's end of file from a loss.
#[test]
fn finish_after_a_stalled_send_and_the_receivers_end_of_file_returns_ok_loopback() {
    let l = small_window_listener();
    let port = l.local_addr().unwrap().port();
    let (go, go_rx) = mpsc::channel::<()>();
    let (count, count_rx) = mpsc::channel::<usize>();
    // Reads nothing until the go, then every byte the sends accepted, then
    // closes.
    let peer = thread::spawn(move || {
        let (mut s, _) = l.accept().expect("peer accept");
        go_rx
            .recv_timeout(scaled(Duration::from_secs(30)))
            .expect("the go");
        s.set_read_timeout(Some(ms(20))).unwrap();
        let (mut got, mut want) = (Vec::new(), None);
        let mut buf = vec![0u8; 64 * 1024];
        while want.is_none_or(|w| got.len() < w) {
            want = want.or_else(|| count_rx.try_recv().ok());
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => panic!("the peer's read after {} bytes: {e}", got.len()),
            }
        }
        got
    });
    let mut t = TcpTransport::connect(&format!("tcp://127.0.0.1:{port}")).expect("connect");
    let data = Arc::new(numbered(BUNDLE * 16000));
    let returns = Arc::new(AtomicUsize::new(0));
    let refused = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let sending = {
        let (data, returns, refused, stop) = (
            Arc::clone(&data),
            Arc::clone(&returns),
            Arc::clone(&refused),
            Arc::clone(&stop),
        );
        thread::spawn(move || {
            let mut accepted = 0usize;
            for chunk in data.chunks(BUNDLE) {
                loop {
                    if stop.load(Ordering::Acquire) {
                        return (t, accepted);
                    }
                    let r = t.send_bytes(chunk);
                    returns.fetch_add(1, Ordering::AcqRel);
                    match r {
                        Ok(()) => {
                            accepted += chunk.len();
                            break;
                        }
                        Err(TransportError::Backpressure { .. }) => {
                            refused.store(true, Ordering::Release);
                        }
                        Err(e) => panic!("send after {accepted} bytes: {e:?}"),
                    }
                }
            }
            panic!("the whole stream was accepted: no send met a full buffer");
        })
    };
    // A send met a full buffer: one was refused, or one has not returned
    // for 300 ms (it took part of its bundle and waits for the rest).
    let until = Instant::now() + scaled(Duration::from_secs(10));
    let mut seen = (returns.load(Ordering::Acquire), Instant::now());
    while !refused.load(Ordering::Acquire) {
        assert!(Instant::now() < until, "no send met a full buffer");
        thread::sleep(ms(10));
        let n = returns.load(Ordering::Acquire);
        if n != seen.0 {
            seen = (n, Instant::now());
        } else if seen.1.elapsed() >= ms(300) {
            break;
        }
    }
    // The receiver reads only once the sends have stopped or one waits, so
    // the last send met the full buffer too.
    stop.store(true, Ordering::Release);
    let waiting_until = Instant::now() + ms(300);
    while !sending.is_finished() && Instant::now() < waiting_until {
        thread::sleep(ms(5));
    }
    go.send(()).expect("the receiver waits");
    let (mut t, accepted) = sending.join().expect("the sends");
    count.send(accepted).expect("the receiver reads");
    let got = peer.join().expect("the peer");
    // The receiver's end of file reaches the sender before its end begins.
    thread::sleep(ms(50));
    let t0 = Instant::now();
    let ended = Transport::finish(&mut t);
    let took = t0.elapsed();
    eprintln!(
        "the sends accepted {accepted} bytes; the receiver read {} and closed; finish took \
         {took:?} and returned {ended:?}",
        got.len()
    );
    assert!(
        got == data[..accepted],
        "{}",
        departure(&got, &data[..accepted])
    );
    assert!(
        ended.is_ok(),
        "finish returned {ended:?} although the receiver read every byte"
    );
    assert!(
        took <= scaled(ms(100)),
        "finish after the receiver's end of file took {took:?}"
    );
}

/// A peer that floods the closing sender ends the close's reading at 16 MiB,
/// long before its bound. Both ends set their socket buffers, so neither
/// grows once the flood has filled them (macOS grows even a set receive
/// buffer, but only while it is nearly full, so during the fill): the flood
/// first fills both until the peer's writes stop being accepted, and goes
/// on writing while the close reads.
/// What the peer wrote in all is then the close's 16 MiB plus at most what
/// the two buffers held, which also pins the cap from above.
#[test]
fn a_peer_that_floods_the_close_ends_it_at_the_discard_cap_loopback() {
    const CAP: usize = 16 * 1024 * 1024;
    const BUFFER: usize = 128 * 1024;
    const WRITE: usize = 64 * 1024;
    let l = StdTcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().unwrap().port();
    let written = Arc::new(AtomicUsize::new(0));
    let w = Arc::clone(&written);
    let flood = thread::spawn(move || {
        let (mut s, _) = l.accept().expect("peer accept");
        socket2::SockRef::from(&s)
            .set_send_buffer_size(BUFFER)
            .expect("SO_SNDBUF");
        let mut r = s.try_clone().expect("clone");
        thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            while !matches!(r.read(&mut buf), Ok(0) | Err(_)) {}
        });
        // Until the sender's descriptor closes over unread data, which
        // resets the connection.
        let junk = vec![0u8; WRITE];
        loop {
            match s.write(&junk) {
                Ok(0) => break,
                Ok(n) => {
                    w.fetch_add(n, Ordering::AcqRel);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    let mut t =
        TcpTransport::connect(&format!("tcp://127.0.0.1:{port}?rcvbuf={BUFFER}")).expect("connect");
    for c in numbered(BUNDLE * 80).chunks(BUNDLE) {
        t.send_bytes(c).expect("send");
    }
    // Both buffers are full once the peer's writes have not been accepted
    // for 300 ms.
    let until = Instant::now() + scaled(Duration::from_secs(5));
    let mut seen = (0, Instant::now());
    let filled = loop {
        thread::sleep(ms(10));
        let n = written.load(Ordering::Acquire);
        assert!(
            !flood.is_finished(),
            "the peer's writes failed after {n} bytes"
        );
        if n != seen.0 {
            seen = (n, Instant::now());
        } else if n > 0 && seen.1.elapsed() >= scaled(ms(300)) {
            break n;
        }
        assert!(
            Instant::now() < until,
            "the peer's writes were still accepted after {n} bytes"
        );
    };
    let t0 = Instant::now();
    Transport::close(&mut t);
    let took = t0.elapsed();
    drop(t);
    let until = Instant::now() + scaled(Duration::from_secs(5));
    while !flood.is_finished() {
        assert!(
            Instant::now() < until,
            "the peer's writes went on after the sender's descriptor closed"
        );
        thread::sleep(ms(5));
    }
    flood.join().expect("the peer");
    let total = written.load(Ordering::Acquire);
    let report = format!(
        "the flood filled {filled} bytes before the close and the peer wrote {total} in all; \
         the close took {took:?}"
    );
    eprintln!("{report}");
    assert!(took <= scaled(ms(150)), "the close was slow: {report}");
    // The close read at least the cap, all of it accepted by the peer's
    // writes but the one a reset may have cut short.
    assert!(
        total + WRITE >= CAP,
        "the peer wrote less than the cap: {report}"
    );
    // Past the cap the close's last read takes at most 16 KiB, and the
    // buffers hold what they held when the flood stalled plus the part of
    // the stalled write already taken: under `CAP + filled + WRITE + 16 KiB`.
    // The bound leaves room for buffers that pack a little more at the end.
    assert!(
        total <= CAP + filled + 4 * WRITE,
        "the close read more than its cap: {report}"
    );
}

/// A sender that sent nothing closes at once, whatever its peer does.
#[test]
fn a_sender_that_sent_nothing_closes_at_once_loopback() {
    let port = peer_that_stays_open();
    let mut t = TcpTransport::connect(&format!("tcp://127.0.0.1:{port}")).expect("connect");
    let t0 = Instant::now();
    Transport::close(&mut t);
    let took = t0.elapsed();
    assert!(
        took <= scaled(ms(20)),
        "the close of a sender that sent nothing took {took:?}"
    );
}

/// Sixteen closes on sixteen threads to peers that stay open each wait their
/// own bound, side by side: they end together.
#[test]
fn sixteen_closes_at_once_end_together_loopback() {
    let ts: Vec<_> = (0..16).map(|_| sent_to_a_peer_that_stays_open()).collect();
    let t0 = Instant::now();
    let closes: Vec<_> = ts
        .into_iter()
        .map(|mut t| thread::spawn(move || Transport::close(&mut t)))
        .collect();
    for c in closes {
        c.join().expect("a close");
    }
    let took = t0.elapsed();
    assert!(
        took >= at_least_the_bound() && took <= scaled(BOUND * 2),
        "sixteen closes at once took {took:?}; one bound is {BOUND:?}"
    );
}

/// A peer on a small window that resets the connection 50 ms after the
/// close began (the instant sent on the channel), and a transport that has
/// sent it 48 bundles, most of them still in the sender's kernel.
#[cfg(target_os = "linux")]
fn sent_to_a_peer_that_resets_during_the_close()
-> (TcpTransport, mpsc::Sender<Instant>, thread::JoinHandle<()>) {
    let l = small_window_listener();
    let port = l.local_addr().unwrap().port();
    let (closing, closing_rx) = mpsc::channel::<Instant>();
    let peer = thread::spawn(move || {
        let (s, _) = l.accept().expect("peer accept");
        let at = closing_rx
            .recv_timeout(scaled(Duration::from_secs(30)))
            .expect("the close began");
        thread::sleep((at + ms(50)).saturating_duration_since(Instant::now()));
        socket2::SockRef::from(&s)
            .set_linger(Some(Duration::ZERO))
            .expect("SO_LINGER 0");
        drop(s);
    });
    // 48 bundles fit the send buffer asked for, so no send waits; the
    // peer's 4 KiB window leaves most of them in the sender's kernel.
    let mut t =
        TcpTransport::connect(&format!("tcp://127.0.0.1:{port}?sndbuf=262144")).expect("connect");
    for chunk in numbered(BUNDLE * 48).chunks(BUNDLE) {
        t.send_bytes(chunk).expect("send");
    }
    (t, closing, peer)
}

/// `finish` reported the receiver's reset, with the count, and the close
/// ended at the reset.
#[cfg(target_os = "linux")]
fn assert_reported_the_reset(what: &str, ended: Result<(), TransportError>, took: Duration) {
    eprintln!("{what}: finish took {took:?} and returned {ended:?}");
    match ended {
        Err(TransportError::Broken {
            msg,
            cause: tst_core::transport::BrokenCause::Unspecified,
            ..
        }) => assert!(
            msg.contains("bytes the sender had not yet sent were lost: the receiver reset")
                && msg.starts_with(char::is_numeric),
            "{what}: {msg}"
        ),
        other => panic!("{what}: finish returned {other:?} after the receiver's reset"),
    }
    assert!(
        took < at_least_the_bound(),
        "{what}: the close took {took:?}: it did not end at the reset"
    );
}

/// Over `tcp://`, a receiver that reset the connection while the close
/// read on dropped what the sender's kernel still held: `finish` reports
/// it, with the count. Linux only: elsewhere the system gives no count,
/// and the close knows of the loss only when the last send met a full
/// buffer, which a plain send there never reports without parking.
#[cfg(target_os = "linux")]
#[test]
fn finish_reports_what_a_reset_during_the_close_dropped_loopback() {
    let (mut t, closing, peer) = sent_to_a_peer_that_resets_during_the_close();
    let mut ended = None;
    let took = timed_end(&closing, || ended = Some(Transport::finish(&mut t)));
    peer.join().expect("peer");
    assert_reported_the_reset("the transport", ended.expect("finish ran"), took);
}

/// The same through `ManagedTransport`, alone and under a `Sender`: the
/// wrapper wakes its inner before it ends it, and that wake is not the
/// caller's cancel, so the loss is reported as it happened.
#[cfg(target_os = "linux")]
#[test]
fn a_managed_finish_reports_what_a_reset_during_the_close_dropped_loopback() {
    use tst_pipeline::reconnect::{ManagedTransport, ReconnectPolicy};
    for via_sender in [false, true] {
        let (t, closing, peer) = sent_to_a_peer_that_resets_during_the_close();
        let mut m = ManagedTransport::new(
            t,
            || Err(TransportError::Closed),
            ReconnectPolicy::default(),
        )
        .expect("the policy validates");
        let mut ended = None;
        let took = timed_end(&closing, || {
            ended = Some(if via_sender {
                Sender::new(m, SenderConfig::default())
                    .finish()
                    .map_err(|e| match e.source {
                        SenderErrorSource::Transport(e) => e,
                        other => panic!("Sender::finish failed outside the transport: {other:?}"),
                    })
            } else {
                m.finish()
            });
        });
        peer.join().expect("peer");
        let what = if via_sender {
            "Sender<ManagedTransport>"
        } else {
            "ManagedTransport"
        };
        assert_reported_the_reset(what, ended.expect("finish ran"), took);
    }
}

/// A `Sender` whose receiver has gone, after the send that met the loss.
fn sender_that_met_the_loss(t: TcpTransport) -> Sender<TcpTransport> {
    let mut sender = Sender::new(t, SenderConfig::default());
    let ts = [0x47, 0x1f, 0xff, 0x10].iter().copied().chain([0xff; 184]);
    let ts: Vec<u8> = ts.cycle().take(BUNDLE).collect();
    let deadline = Instant::now() + scaled(Duration::from_secs(20));
    loop {
        assert!(Instant::now() < deadline, "no send met the loss");
        match sender.send_ts(&ts) {
            Ok(()) => thread::sleep(ms(5)),
            Err(e) => {
                assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{e}");
                return sender;
            }
        }
    }
}

/// `finish` after the loss was reported: `Broken` with what was not sent, or
/// the caller's cancel; then the sender has ended.
fn assert_finish_after_the_loss(mut sender: Sender<TcpTransport>, cancelled: bool) -> String {
    if cancelled {
        sender.cancel_handle().expect("a cancel handle").cancel();
    }
    let e = sender.finish().expect_err("a bundle is left");
    let text = e.to_string();
    if cancelled {
        assert_eq!(e.kind, ShellErrorKind::Closed, "{text}");
    } else {
        assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{text}");
        assert!(text.ends_with("; 1 bundle was not sent"), "{text}");
    }
    let again = sender.finish().expect_err("the first finish failed");
    assert_eq!(again.kind, ShellErrorKind::Closed, "{again}");
    text
}

/// The send that met the loss reports it once; the transport then answers
/// `Closed`, which is no close of the caller's.
#[test]
fn finish_after_a_send_met_the_loss_is_broken_loopback() {
    for cancelled in [false, true] {
        let l = StdTcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("tcp://{}", l.local_addr().expect("address"));
        let t = TcpTransport::connect(&url).expect("connect");
        drop(l.accept().expect("accept"));
        let text = assert_finish_after_the_loss(sender_that_met_the_loss(t), cancelled);
        assert_eq!(
            text.contains("the transport had failed before the end"),
            !cancelled,
            "{text}"
        );
    }
}

/// Nothing was lost: the owner closed the connection before a shell took it,
/// also one an earlier shell gave back.
#[test]
fn finish_over_a_transport_its_owner_had_closed_is_closed_loopback() {
    let ts = [0x47, 0x1f, 0xff, 0x10].iter().copied().chain([0xff; 184]);
    let ts: Vec<u8> = ts.cycle().take(BUNDLE).collect();
    for given_back in [false, true] {
        let l = StdTcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("tcp://{}", l.local_addr().expect("address"));
        let closed = || {
            let mut t = TcpTransport::connect(&url).expect("connect");
            let peer = l.accept().expect("accept").0;
            if given_back {
                t = MuxSender::new(t, MuxerConfig::default())
                    .expect("MuxSender")
                    .into_inner();
            }
            Transport::close(&mut t);
            (t, peer)
        };

        let (t, _peer) = closed();
        let mut sender = Sender::new(t, SenderConfig::default());
        let e = sender.send_ts(&ts).expect_err("the transport is closed");
        assert_eq!(e.kind, ShellErrorKind::Closed, "{e}");
        let e = sender.finish().expect_err("a bundle is left");
        assert_eq!(e.kind, ShellErrorKind::Closed, "{e}");

        let (t, _peer) = closed();
        let sender = MuxSender::new(t, MuxerConfig::default()).expect("MuxSender");
        let e = sender
            .send_video(&[0, 0, 0, 1, 0x65, 0x88], Pts90khz::new(0), true)
            .expect_err("the transport is closed");
        assert_eq!(e.kind, ShellErrorKind::Closed, "{e}");
        let e = sender.finish().expect_err("a chunk is left");
        assert_eq!(e.kind, ShellErrorKind::Closed, "{e}");
    }
}

#[cfg(feature = "tls")]
mod tls {
    use super::*;
    use crate::certs::Certs;
    use std::sync::Arc;
    use tst_core::mpegts::mux::MuxerConfig;
    use tst_core::transport::{BrokenCause, RecvTransport};
    use tst_pipeline::{MuxSender, Sender, SenderConfig, SenderErrorSource};
    use tst_tcp::TcpConfig;

    #[test]
    fn a_tls_finish_after_a_send_met_the_loss_is_broken_loopback() {
        for cancelled in [false, true] {
            let certs = Certs::new();
            let l = StdTcpListener::bind("127.0.0.1:0").expect("bind");
            let url = certs.url(l.local_addr().expect("address").port());
            let config = Arc::clone(&certs.server);
            let peer = thread::spawn(move || {
                let (s, addr) = l.accept().expect("accept");
                let mut t = tst_tcp::tls::accept_tls(s, addr, &TcpConfig::default(), config)
                    .expect("accept_tls");
                t.recv_bytes(&mut [0u8; 16]).expect("the first byte");
            });
            let mut t = TcpTransport::connect(&url).expect("connect");
            t.send_bytes(&[0u8; 16]).expect("send");
            peer.join().expect("the receiver has gone");
            assert_finish_after_the_loss(sender_that_met_the_loss(t), cancelled);
        }
    }

    /// Send `data` in bundles until `refusals` sends have reported
    /// `Backpressure` after the first accepted one (an accepted `tcps://`
    /// transport's handshake ticks come before it and do not count). Returns
    /// the bytes the sends accepted.
    fn send_until_refused<T: Transport + ?Sized>(t: &mut T, data: &[u8], refusals: usize) -> usize {
        send_until_refused_in(t, data, BUNDLE, refusals)
    }

    /// As [`send_until_refused`], in sends of `size` bytes.
    fn send_until_refused_in<T: Transport + ?Sized>(
        t: &mut T,
        data: &[u8],
        size: usize,
        refusals: usize,
    ) -> usize {
        let until = Instant::now() + scaled(Duration::from_secs(20));
        let (mut accepted, mut refused) = (0usize, 0usize);
        for chunk in data.chunks(size) {
            loop {
                assert!(
                    Instant::now() < until,
                    "{refused} of {refusals} refusals after {accepted} bytes"
                );
                match t.send_bytes(chunk) {
                    Ok(()) => {
                        accepted += chunk.len();
                        break;
                    }
                    Err(TransportError::Backpressure { .. }) => {
                        if accepted > 0 {
                            refused += 1;
                            if refused >= refusals {
                                return accepted;
                            }
                        }
                    }
                    Err(e) => panic!("send after {accepted} bytes: {e:?}"),
                }
            }
        }
        panic!("{refused} of {refusals} refusals: the whole stream was accepted");
    }

    /// The bytes of one [`write_round`]: four large records, then 64 of one
    /// byte.
    const ROUND: usize = 4 * 16 * 1024 + 64;

    /// A stalled receiver writes [`ROUND`] bytes, while the sender reads.
    fn write_round(t: &mut TcpTransport) {
        let until = Instant::now() + scaled(Duration::from_secs(20));
        for size in std::iter::repeat_n(16 * 1024, 4).chain(std::iter::repeat_n(1, 64)) {
            loop {
                assert!(
                    Instant::now() < until,
                    "a stalled receiver's writes got stuck"
                );
                match t.send_bytes(&vec![0x5A; size]) {
                    Ok(()) => break,
                    Err(TransportError::Backpressure { .. }) => {}
                    Err(e) => panic!("a stalled receiver's write: {e:?}"),
                }
            }
        }
    }

    /// A stalled receiver waits for the close: the instant it began. Until
    /// then it writes a round for every message of [`hold_records`].
    fn wait_for_the_close(
        t: &mut TcpTransport,
        rounds: &mpsc::Receiver<()>,
        closing: &mpsc::Receiver<Instant>,
    ) -> Instant {
        loop {
            match closing.recv_timeout(ms(1)) {
                Ok(at) => return at,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(e) => panic!("the close never began: {e}"),
            }
            if rounds.try_recv().is_ok() {
                write_round(t);
            }
        }
    }

    /// Send `data` until rustls holds records that stay held while the
    /// receiver, stalled in [`wait_for_the_close`], writes; the bytes
    /// accepted.
    ///
    /// The receiver's own segments can bring room: macOS enlarges even a
    /// receive buffer of a set size when it works out the window to send, up
    /// to about 320 KiB. So the receiver writes here as it can during the
    /// close, and the sender fills what that opened, until it opens nothing.
    fn hold_records(t: &mut TcpTransport, data: &[u8], rounds: &mpsc::Sender<()>) -> usize {
        // Small sends: rustls holds 64 KiB, and a send it takes in part does
        // not return before it has room.
        let mut accepted = send_until_refused(t, data, 3);
        let until = Instant::now() + scaled(Duration::from_secs(20));
        let mut buf = vec![0u8; 64 * 1024];
        let mut quiet = 0;
        while quiet < 2 {
            rounds.send(()).expect("the receiver waits");
            // The last small records can wait in the receiver's session.
            let mut read = 0;
            while read < ROUND - 64 {
                assert!(Instant::now() < until, "{read} of {ROUND} bytes arrived");
                match t.recv_bytes(&mut buf) {
                    Ok(n) => read += n,
                    Err(TransportError::Backpressure { .. }) => {}
                    Err(e) => panic!("the sender's read: {e:?}"),
                }
            }
            // A refusal takes a whole tick, time for the last segments.
            quiet += 1;
            loop {
                assert!(Instant::now() < until, "still room after {accepted} bytes");
                match t.send_bytes(&data[accepted..accepted + BUNDLE]) {
                    Ok(()) => (accepted, quiet) = (accepted + BUNDLE, 0),
                    Err(TransportError::Backpressure { .. }) => break,
                    Err(e) => panic!("send after {accepted} bytes: {e:?}"),
                }
            }
        }
        accepted
    }

    /// The precondition of a row whose records must find no room for the
    /// whole close, read off what `finish` returned: with all of them
    /// written the close goes on to its read-on, and the row would judge
    /// that instead.
    fn assert_records_left(ended: Option<&TransportError>, what: &str) {
        assert!(
            matches!(ended, Some(TransportError::Broken { msg, .. })
                if msg.contains("bytes of TLS records were lost")),
            "the row's precondition is not met, its records found room during the close: {what}"
        );
    }

    /// The URL of a sender to `port` whose send buffer is 4 KiB (set, so
    /// macOS does not grow it either): what waits in the sender's kernel
    /// ahead of the records rustls holds is then a few KiB. With hundreds
    /// of KiB there, a Linux receiver on a small window can drop a segment
    /// it advertised room for, and the sender waits for its retransmission
    /// timer.
    fn small_send_buffer_url(certs: &Certs, port: u16) -> String {
        format!("{}&sndbuf=4096", certs.url(port))
    }

    /// Sleep until `at + after`.
    fn sleep_until(at: Instant, after: Duration) {
        if let Some(w) = (at + after).checked_duration_since(Instant::now()) {
            thread::sleep(w);
        }
    }

    /// How a stream to a receiver ended: whole and with `close_notify`, or
    /// what went wrong, for the failure messages.
    fn assert_clean_and_whole(what: &str, got: &[u8], end: &TransportError, sent: &[u8]) {
        assert_clean_and_whole_in(what, got, end, sent, "");
    }

    /// As [`assert_clean_and_whole`], with `timeline` in the messages.
    fn assert_clean_and_whole_in(
        what: &str,
        got: &[u8],
        end: &TransportError,
        sent: &[u8],
        timeline: &str,
    ) {
        assert!(
            matches!(
                end,
                TransportError::Broken {
                    cause: BrokenCause::CleanEof,
                    ..
                }
            ),
            "{what}: the stream did not end with close_notify after {} of {} bytes: {end:?}; \
             {timeline}",
            got.len(),
            sent.len()
        );
        assert!(got == sent, "{what}: {}; {timeline}", departure(got, sent));
    }

    /// A `tcps://` receiver on a small window: it reads `stop_after` times,
    /// then waits until `resume` after the sender's close began, then reads
    /// to the end of the stream. Its session tickets go out at its second
    /// read, the first that reaches the socket.
    struct StallingReceiver {
        port: u16,
        closing: mpsc::Sender<Instant>,
        rounds: mpsc::Sender<()>,
        done: mpsc::Receiver<(Vec<u8>, TransportError, Timeline)>,
    }

    /// Write `len` bytes, retrying `Backpressure`, for at most 10 s or
    /// until a write fails (the reads after it show what was lost). Each
    /// write's outcome goes to `timeline`.
    fn write_back(t: &mut TcpTransport, len: usize, timeline: &mut Timeline) {
        let until = Instant::now() + scaled(Duration::from_secs(10));
        let chunk = [0x5Au8; 16 * 1024];
        let mut left = len;
        while left > 0 && Instant::now() < until {
            let n = left.min(chunk.len());
            let sent = t.send_bytes(&chunk[..n]);
            let now = Instant::now();
            match sent {
                Ok(()) => {
                    left -= n;
                    timeline.writes.push((now, WriteBack::Taken(len - left)));
                }
                Err(TransportError::Backpressure { .. }) => {
                    timeline.writes.push((now, WriteBack::Refused));
                }
                Err(e) => {
                    timeline.writes.push((now, WriteBack::Failed));
                    eprintln!(
                        "the receiver's write failed after {} bytes: {e:?}",
                        len - left
                    );
                    return;
                }
            }
        }
    }

    impl StallingReceiver {
        fn spawn(certs: &Certs, stop_after: usize, resume: Duration) -> Self {
            Self::spawn_writing(certs, stop_after, resume, 0)
        }

        /// As [`Self::spawn`]; when it resumes, the receiver first writes
        /// `writes` bytes to the sender, then reads on.
        fn spawn_writing(
            certs: &Certs,
            stop_after: usize,
            resume: Duration,
            writes: usize,
        ) -> Self {
            let l = small_window_listener();
            let port = l.local_addr().unwrap().port();
            let server = Arc::clone(&certs.server);
            let (closing, closing_rx) = mpsc::channel::<Instant>();
            let (rounds, rounds_rx) = mpsc::channel::<()>();
            let (tx, done) = mpsc::channel();
            thread::spawn(move || {
                let (s, addr) = l.accept().expect("peer accept");
                if writes > 0 {
                    // A small send buffer: its writes stop as soon as the
                    // sender stops reading.
                    socket2::SockRef::from(&s)
                        .set_send_buffer_size(4096)
                        .expect("SO_SNDBUF");
                }
                let mut t = tst_tcp::tls::accept_tls(s, addr, &TcpConfig::default(), server)
                    .expect("accept_tls");
                let mut buf = vec![0u8; 64 * 1024];
                let mut got = Vec::new();
                let mut timeline = Timeline::of("bytes of the stream");
                let mut reads = 0;
                let end = loop {
                    match t.recv_bytes(&mut buf) {
                        Ok(n) => {
                            timeline.reads.push((Instant::now(), n));
                            got.extend_from_slice(&buf[..n]);
                            reads += 1;
                            if reads == stop_after {
                                let at = wait_for_the_close(&mut t, &rounds_rx, &closing_rx);
                                timeline.began = Some(at);
                                sleep_until(at, resume);
                                timeline.resumed = Some(Instant::now());
                                write_back(&mut t, writes, &mut timeline);
                            }
                        }
                        Err(e) => break e,
                    }
                };
                let _ = tx.send((got, end, timeline));
            });
            Self {
                port,
                closing,
                rounds,
                done,
            }
        }

        fn end(self) -> (Vec<u8>, TransportError) {
            let (got, end, _) = self.end_timed();
            (got, end)
        }

        /// As [`Self::end`], with when its reads returned.
        fn end_timed(self) -> (Vec<u8>, TransportError, Timeline) {
            self.done
                .recv_timeout(scaled(Duration::from_secs(60)))
                .expect("the receiver's reads ended")
        }
    }

    /// When a receiver that stalled resumes in the close: early, so the
    /// kernel's first take of the records rustls holds (which on macOS can
    /// wait for a delayed acknowledgment, 100 ms) comes well inside the
    /// bound; each take moves the bound on.
    const RESUME: Duration = Duration::from_millis(20);

    /// The sender, on a small send buffer, sends to a receiver that stopped
    /// after its second read until three sends report `Backpressure`
    /// (rustls then holds records the send buffer had no room for), then
    /// `end` ends it; the receiver resumes [`RESUME`] after the end began
    /// and reads every accepted byte, then `close_notify`.
    fn records_held_reach_a_receiver_that_resumes(what: &str, end: impl FnOnce(TcpTransport)) {
        let certs = Certs::new();
        let rx = StallingReceiver::spawn(&certs, 2, RESUME);
        let mut t =
            TcpTransport::connect(&small_send_buffer_url(&certs, rx.port)).expect("connect");
        let data = numbered(BUNDLE * 8000);
        let accepted = send_until_refused(&mut t, &data, 3);
        let closing = rx.closing.clone();
        let took = timed_end(&closing, || end(t));
        let (got, stream_end, timeline) = rx.end_timed();
        let timeline = timeline.describe(took);
        eprintln!("{what}: the sends accepted {accepted} bytes; {timeline}; then {stream_end:?}");
        assert_clean_and_whole_in(what, &got, &stream_end, &data[..accepted], &timeline);
    }

    /// A receiver that writes 256 KiB when the close begins, more than its
    /// small send buffer and the sender's receive buffer hold, and only
    /// then reads: the close reads and discards it while it writes out, so
    /// the receiver's writes end and it reads every accepted byte, then
    /// `close_notify`.
    #[test]
    fn a_receiver_that_writes_during_the_write_out_gets_every_byte_loopback() {
        let certs = Certs::new();
        let rx = StallingReceiver::spawn_writing(&certs, 2, Duration::ZERO, 256 << 10);
        let mut t = TcpTransport::connect(&certs.url(rx.port)).expect("connect");
        let data = numbered(BUNDLE * 8000);
        let accepted = hold_records(&mut t, &data, &rx.rounds);
        let closing = rx.closing.clone();
        let waits = ShortWaits::start();
        let took = timed_end(&closing, || Transport::close(&mut t));
        let waits = waits.describe();
        drop(t);
        let (got, stream_end, timeline) = rx.end_timed();
        let timeline = format!("{}; {waits}", timeline.describe(took));
        eprintln!(
            "the sends accepted {accepted} bytes; the receiver read {} bytes; {timeline}; then \
             {stream_end:?}",
            got.len()
        );
        assert_clean_and_whole_in(
            "a writing receiver",
            &got,
            &stream_end,
            &data[..accepted],
            &timeline,
        );
    }

    /// A receiver that writes without end and never reads: the bytes the
    /// close reads from it do not move the bound, which counts from the last
    /// byte the kernel took, so the close ends at the bound and reports the
    /// records it dropped.
    #[test]
    fn a_receiver_that_only_writes_does_not_hold_the_close_past_its_bound_loopback() {
        let certs = Certs::new();
        let l = small_window_listener();
        let port = l.local_addr().unwrap().port();
        let server = Arc::clone(&certs.server);
        let (closing, close_began) = mpsc::channel::<Instant>();
        let (rounds, rounds_rx) = mpsc::channel::<()>();
        let peer = thread::spawn(move || {
            let (s, addr) = l.accept().expect("peer accept");
            let mut t = tst_tcp::tls::accept_tls(s, addr, &TcpConfig::default(), server)
                .expect("accept_tls");
            let mut buf = vec![0u8; 64 * 1024];
            let mut got = t.recv_bytes(&mut buf).expect("first read");
            wait_for_the_close(&mut t, &rounds_rx, &close_began);
            let until = Instant::now() + scaled(Duration::from_secs(20));
            let mut wrote = 0usize;
            loop {
                assert!(Instant::now() < until, "still writing after {wrote} bytes");
                match t.send_bytes(&[0x5A; 16 * 1024]) {
                    Ok(()) => wrote += 16 * 1024,
                    Err(TransportError::Backpressure { .. }) => {}
                    Err(_) => break,
                }
            }
            loop {
                match t.recv_bytes(&mut buf) {
                    Ok(n) => got += n,
                    Err(e) => return (wrote, got, e),
                }
            }
        });
        let mut t = TcpTransport::connect(&certs.url(port)).expect("connect");
        let accepted = hold_records(&mut t, &numbered(BUNDLE * 8000), &rounds);
        let mut ended = None;
        let took = timed_end(&closing, || ended = Some(Transport::finish(&mut t)));
        drop(t);
        let (wrote, got, end) = peer.join().expect("peer");
        let what = format!(
            "finish took {took:?} and returned {ended:?}; the receiver wrote {wrote} bytes and \
             read {got} of {accepted}, then {end:?}"
        );
        eprintln!("{what}");
        assert_records_left(ended.as_ref().and_then(|e| e.as_ref().err()), &what);
        assert!(
            took >= at_least_the_bound() && took <= at_most_the_bound(),
            "{what}"
        );
        assert!(got < accepted, "{what}");
        assert!(
            !matches!(
                end,
                TransportError::Broken {
                    cause: BrokenCause::CleanEof,
                    ..
                }
            ),
            "{what}"
        );
    }

    /// After the caller's cancel the close does not wait, but it still
    /// writes what the send buffer takes at once: the `close_notify` reaches
    /// a receiver that has read every byte, after `Transport::finish`,
    /// `Sender::close` (nothing is unsent, so it does not reset) and
    /// `Sender::finish`.
    #[test]
    fn the_close_notify_follows_every_byte_after_the_callers_cancel_loopback() {
        for via in ["Transport::finish", "Sender::close", "Sender::finish"] {
            let certs = Certs::new();
            let rx = StallingReceiver::spawn(&certs, usize::MAX, Duration::ZERO);
            let mut t = TcpTransport::connect(&certs.url(rx.port)).expect("connect");
            let data = numbered(BUNDLE * 10);
            for c in data.chunks(BUNDLE) {
                t.send_bytes(c).expect("send");
            }
            // The receiver reads them all meanwhile.
            thread::sleep(ms(300));
            t.cancel_handle().cancel();
            let r = match via {
                "Transport::finish" => Transport::finish(&mut t).map_err(|e| format!("{e:?}")),
                "Sender::close" => {
                    Sender::new(t, SenderConfig::default()).close();
                    Ok(())
                }
                _ => Sender::new(t, SenderConfig::default())
                    .finish()
                    .map_err(|e| format!("{e:?}")),
            };
            let (got, end) = rx.end();
            eprintln!(
                "{via} after the caller's cancel: {r:?}; the receiver read {} of {}, then {end:?}",
                got.len(),
                data.len()
            );
            assert!(r.is_ok(), "{via} after the caller's cancel: {r:?}");
            assert_clean_and_whole(via, &got, &end, &data);
        }
    }

    /// The records rustls held after refused sends, and the `close_notify`,
    /// reach a receiver that resumes during the close.
    #[test]
    fn a_close_delivers_the_records_tls_held_to_a_receiver_that_resumes_loopback() {
        records_held_reach_a_receiver_that_resumes("Transport::close", |mut t| {
            Transport::close(&mut t);
        });
    }

    /// A `Sender` dropped without a close ends as its close does.
    #[test]
    fn a_dropped_sender_delivers_the_records_tls_held_loopback() {
        records_held_reach_a_receiver_that_resumes("Sender dropped", |t| {
            drop(Sender::new(t, SenderConfig::default()));
        });
    }

    /// A `MuxSender` dropped without a close ends as its close does.
    #[test]
    fn a_dropped_mux_sender_delivers_the_records_tls_held_loopback() {
        records_held_reach_a_receiver_that_resumes("MuxSender dropped", |t| {
            drop(MuxSender::new(t, MuxerConfig::default()).expect("MuxSender"));
        });
    }

    /// `MuxSender::close` fires the transport's cancel before it closes, to
    /// wake a parked send; that cancel does not cut the close's wait short.
    #[test]
    fn a_mux_sender_close_delivers_the_records_tls_held_loopback() {
        records_held_reach_a_receiver_that_resumes("MuxSender::close", |t| {
            MuxSender::new(t, MuxerConfig::default())
                .expect("MuxSender")
                .close();
        });
    }

    /// The receiver stops after its first read; the sender, on a small send
    /// buffer, sends until a send takes 80 ms (the buffer is full), then
    /// closes. The receiver resumes [`RESUME`] into the close and writes a
    /// record of application data before it reads on: the close reads and
    /// discards it, and the receiver gets every byte, then `close_notify`.
    /// (The receiver's session tickets usually leave during its first read,
    /// before the close: the record is what reaches the sender while the
    /// close reads on.)
    #[test]
    fn a_record_the_receiver_writes_during_the_close_loses_nothing_loopback() {
        let certs = Certs::new();
        let rx = StallingReceiver::spawn_writing(&certs, 1, RESUME, 64);
        let mut t =
            TcpTransport::connect(&small_send_buffer_url(&certs, rx.port)).expect("connect");
        let data = numbered(BUNDLE * 8000);
        let until = Instant::now() + scaled(Duration::from_secs(20));
        let mut accepted = 0usize;
        'all: for chunk in data.chunks(BUNDLE) {
            loop {
                assert!(
                    Instant::now() < until,
                    "no send took 80 ms after {accepted} bytes"
                );
                let t0 = Instant::now();
                match t.send_bytes(chunk) {
                    Ok(()) => {
                        accepted += chunk.len();
                        if t0.elapsed() >= ms(80) {
                            break 'all;
                        }
                        break;
                    }
                    Err(TransportError::Backpressure { .. }) => {}
                    Err(e) => panic!("send after {accepted} bytes: {e:?}"),
                }
            }
        }
        let closing = rx.closing.clone();
        let took = timed_end(&closing, || Transport::close(&mut t));
        drop(t);
        let (got, end, timeline) = rx.end_timed();
        let timeline = timeline.describe(took);
        eprintln!("the sends accepted {accepted} bytes; {timeline}; then {end:?}");
        assert_clean_and_whole_in(
            "a record during the close",
            &got,
            &end,
            &data[..accepted],
            &timeline,
        );
    }

    /// A cancel fired while the close writes out the records a stalled
    /// receiver has no room for ends the close within about one tick, and
    /// `finish` reports the cancel (`ExplicitClose`), as every call that
    /// fails after a cancel does.
    #[test]
    fn a_cancel_during_the_write_out_ends_it_and_finish_reports_the_cancel_loopback() {
        let certs = Certs::new();
        let rx = StallingReceiver::spawn(&certs, 2, Duration::from_secs(1));
        let mut t = TcpTransport::connect(&certs.url(rx.port)).expect("connect");
        let accepted = hold_records(&mut t, &numbered(BUNDLE * 16000), &rx.rounds);
        let h = t.cancel_handle();
        let canceller = thread::spawn(move || {
            thread::sleep(ms(50));
            h.cancel();
            Instant::now()
        });
        rx.closing.send(Instant::now()).expect("the receiver waits");
        let t0 = Instant::now();
        let ended = Transport::finish(&mut t);
        let returned = Instant::now();
        let fired = canceller.join().expect("the canceller");
        let after = returned.saturating_duration_since(fired);
        eprintln!(
            "the sends accepted {accepted} bytes; finish took {:?}, returning {after:?} after \
             the cancel, and returned {ended:?}",
            returned - t0
        );
        assert!(
            returned >= fired,
            "the row's precondition is not met, its records found room before the cancel: \
             finish returned {:?} before it: {ended:?}",
            fired - returned
        );
        assert!(
            after <= scaled(TICK + ms(50)),
            "finish returned {after:?} after the cancel"
        );
        assert_eq!(ended, Err(TransportError::ExplicitClose));
    }

    /// The library's own wake is no caller's cancel: the close keeps its
    /// bound, and `finish` reports the records it left as `Broken`.
    #[test]
    fn finish_after_a_wake_reports_the_records_left_as_broken_loopback() {
        let certs = Certs::new();
        let rx = StallingReceiver::spawn(&certs, 2, Duration::from_secs(1));
        let mut t = TcpTransport::connect(&certs.url(rx.port)).expect("connect");
        hold_records(&mut t, &numbered(BUNDLE * 16000), &rx.rounds);
        Transport::cancel_handle(&t)
            .expect("a cancel handle")
            .wake();
        rx.closing.send(Instant::now()).expect("the receiver waits");
        let ended = Transport::finish(&mut t);
        assert_records_left(ended.as_ref().err(), &format!("finish returned {ended:?}"));
    }

    /// Through `ManagedTransport`, over a receiver stalled past the bound:
    /// after the caller's cancel of the wrapper, `finish` reports the records
    /// the receiver never took as the cancel, without waiting for it;
    /// without that cancel (the wrapper's own wake is not one), as `Broken`
    /// at the bound.
    #[test]
    fn a_managed_finish_reports_the_cancel_only_after_the_callers_loopback() {
        use tst_pipeline::reconnect::{ManagedTransport, ReconnectPolicy};
        for cancelled in [true, false] {
            let certs = Certs::new();
            let rx = StallingReceiver::spawn(&certs, 2, Duration::from_secs(1));
            let mut t = TcpTransport::connect(&certs.url(rx.port)).expect("connect");
            let accepted = hold_records(&mut t, &numbered(BUNDLE * 16000), &rx.rounds);
            let mut m = ManagedTransport::new(
                t,
                || Err(TransportError::Closed),
                ReconnectPolicy::default(),
            )
            .expect("the policy validates");
            if cancelled {
                m.cancel_handle().expect("a cancel handle").cancel();
            }
            rx.closing.send(Instant::now()).expect("the receiver waits");
            let t0 = Instant::now();
            let ended = m.finish();
            let took = t0.elapsed();
            eprintln!(
                "cancelled: {cancelled}; the sends accepted {accepted} bytes; finish took \
                 {took:?} and returned {ended:?}"
            );
            if cancelled {
                assert_eq!(ended, Err(TransportError::ExplicitClose));
                assert!(
                    took <= scaled(TICK),
                    "finish took {took:?} after the cancel"
                );
            } else {
                assert_records_left(
                    ended.as_ref().err(),
                    &format!("finish took {took:?} and returned {ended:?}"),
                );
                assert!(
                    took >= at_least_the_bound(),
                    "finish took {took:?}; its bound on loopback is {BOUND:?}"
                );
            }
        }
    }

    /// An accepted `tcps://` sender sends to a client that has read one byte
    /// since its handshake until three sends report `Backpressure`, then
    /// `Sender::finish` closes it. The client stays stalled past the bound,
    /// so the records rustls held are dropped: the close returns at its
    /// bound, `finish` reports them, and the client reads a prefix of the
    /// accepted bytes, then a truncated stream.
    #[test]
    fn finish_reports_the_records_a_receiver_stalled_past_the_bound_lost_loopback() {
        let certs = Certs::new();
        let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let url = certs.url(port);
        let (closing, closing_rx) = mpsc::channel::<Instant>();
        let (rounds, rounds_rx) = mpsc::channel::<()>();
        let client = thread::spawn(move || {
            let mut t = TcpTransport::connect(&url).expect("connect");
            // `connect` returns with the client's last handshake flight still
            // queued; the first read writes it, and the server's handshake,
            // driven by its sends, waits for it.
            let mut got = vec![0u8; 1];
            let n = t.recv_bytes(&mut got).expect("the first byte");
            got.truncate(n);
            let at = wait_for_the_close(&mut t, &rounds_rx, &closing_rx);
            sleep_until(at, Duration::from_secs(1));
            let mut buf = vec![0u8; 64 * 1024];
            let end = loop {
                match t.recv_bytes(&mut buf) {
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                    Err(e) => break e,
                }
            };
            (got, end)
        });
        let (s, addr) = listener.accept().expect("accept");
        let mut t =
            tst_tcp::tls::accept_tls(s, addr, &TcpConfig::default(), Arc::clone(&certs.server))
                .expect("accept_tls");
        let data = numbered(BUNDLE * 16000);
        let accepted = hold_records(&mut t, &data, &rounds);
        let mut sender = Sender::new(t, SenderConfig::default());
        let mut report = None;
        let took = timed_end(&closing, || report = Some(sender.finish()));
        drop(sender);
        let (got, end) = client.join().expect("the client's reads ended");
        let report = report.expect("finish ran");
        let what = format!(
            "the sends accepted {accepted} bytes; finish took {took:?} and returned {report:?}; \
             the client read {} bytes, then {end:?}",
            got.len()
        );
        eprintln!("{what}");
        assert_records_left(
            report.as_ref().err().and_then(|e| match &e.source {
                SenderErrorSource::Transport(e) => Some(e),
                _ => None,
            }),
            &what,
        );
        assert!(
            took >= at_least_the_bound() && took <= at_most_the_bound(),
            "finish took {took:?}; its bound on loopback is {BOUND:?}"
        );
        match &report {
            Err(e) => match &e.source {
                SenderErrorSource::Transport(TransportError::Broken {
                    msg,
                    cause: BrokenCause::Unspecified,
                    ..
                }) if msg.contains("bytes of TLS records were lost")
                    && msg.starts_with(char::is_numeric) => {}
                other => panic!("finish reported {other:?}, not the records it dropped"),
            },
            Ok(()) => panic!("finish returned Ok although the close dropped records"),
        }
        assert!(got.len() < accepted, "the client read every byte");
        assert!(
            got == data[..got.len()],
            "{}",
            departure(&got, &data[..accepted])
        );
        match &end {
            TransportError::Broken {
                msg,
                cause: BrokenCause::Unspecified,
                ..
            } if msg.contains("unexpected end of file") => {}
            other => panic!("the client's stream did not end truncated: {other:?}"),
        }
    }

    /// How long waits of 10 ms take while a close runs: long ones say that
    /// the system held threads up, the close's among them.
    struct ShortWaits {
        stop: Arc<AtomicBool>,
        waits: thread::JoinHandle<Vec<Duration>>,
    }

    impl ShortWaits {
        fn start() -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            let waits = thread::spawn(move || {
                let mut waits = Vec::new();
                while !stopped.load(Ordering::Acquire) {
                    let t0 = Instant::now();
                    thread::sleep(ms(10));
                    waits.push(t0.elapsed());
                }
                waits
            });
            Self { stop, waits }
        }

        fn describe(self) -> String {
            self.stop.store(true, Ordering::Release);
            let mut waits = self.waits.join().expect("the waiting thread");
            waits.sort();
            let at = |i: usize| waits.get(i).map_or(0.0, |w| w.as_secs_f64() * 1e3);
            format!(
                "{} waits of 10 ms beside the close took {:.1} ms (median), {:.1} ms (longest)",
                waits.len(),
                at(waits.len() / 2),
                at(waits.len().saturating_sub(1))
            )
        }
    }

    /// What became of one write of a receiver that writes to the sender.
    enum WriteBack {
        /// The transport took it: the bytes taken so far. The last record
        /// may still wait for room in the socket.
        Taken(usize),
        /// `Backpressure`: a tick passed in which the socket took nothing.
        Refused,
        Failed,
    }

    /// When a receiver's reads and writes returned, for the failure
    /// messages.
    struct Timeline {
        /// What the reads count: TLS bytes off the socket or bytes of the
        /// stream.
        of: &'static str,
        /// When the close began, once the receiver was told.
        began: Option<Instant>,
        /// When the receiver read again after the close began.
        resumed: Option<Instant>,
        /// When the receiver wrote a record to the sender, if it did.
        wrote: Option<Instant>,
        /// Each write of [`write_back`], when it returned.
        writes: Vec<(Instant, WriteBack)>,
        /// Each read that returned bytes: when, and how many.
        reads: Vec<(Instant, usize)>,
    }

    impl Timeline {
        fn of(of: &'static str) -> Self {
            Self {
                of,
                began: None,
                resumed: None,
                wrote: None,
                writes: Vec::new(),
                reads: Vec::new(),
            }
        }

        /// The bytes read since the close began.
        fn read_since_began(&self) -> usize {
            let Some(began) = self.began else { return 0 };
            self.reads
                .iter()
                .filter(|(t, _)| *t >= began)
                .map(|(_, n)| n)
                .sum()
        }

        /// How long the end took, when the receiver resumed, its writes
        /// (the close reads them as they arrive, so a long gap says that it,
        /// or the kernel, stood still), and its reads
        /// as stretches (a gap over 20 ms starts a new one), in milliseconds
        /// from the close's start.
        fn describe(&self, took: Duration) -> String {
            let mut out = format!("the end took {:.1} ms", took.as_secs_f64() * 1e3);
            let Some(began) = self.began else {
                return out + "; the receiver never heard that it began";
            };
            let at = |t: Instant| {
                if t >= began {
                    format!("{:.1}", (t - began).as_secs_f64() * 1e3)
                } else {
                    format!("-{:.1}", (began - t).as_secs_f64() * 1e3)
                }
            };
            if let Some(r) = self.resumed {
                out += &format!("; the receiver resumed at {} ms", at(r));
            }
            if let Some(w) = self.wrote {
                out += &format!("; it wrote a record at {} ms", at(w));
            }
            for (i, (t, what)) in self.writes.iter().enumerate() {
                out += if i == 0 { "; it wrote" } else { "," };
                out += &match what {
                    WriteBack::Taken(sum) => format!(" {sum} bytes by {} ms", at(*t)),
                    WriteBack::Refused => format!(" nothing in the tick to {} ms", at(*t)),
                    WriteBack::Failed => format!(" no more: failed at {} ms", at(*t)),
                };
            }
            let mut stretches: Vec<(Instant, Instant, usize, usize)> = Vec::new();
            for &(t, n) in &self.reads {
                match stretches.last_mut() {
                    Some(last) if t.saturating_duration_since(last.1) <= ms(20) => {
                        last.1 = t;
                        last.2 += n;
                        last.3 += 1;
                    }
                    _ => stretches.push((t, t, n, 1)),
                }
            }
            out += "; it read";
            for (i, (from, to, bytes, reads)) in stretches.iter().enumerate() {
                let sep = if i == 0 { "" } else { "," };
                out += &format!(
                    "{sep} {bytes} {} in {reads} reads at {} to {} ms",
                    self.of,
                    at(*from),
                    at(*to)
                );
            }
            out
        }
    }

    /// A `tcps://` receiver that drives its TLS session by hand, so it
    /// decides how many bytes it takes from the socket and when. Its
    /// listening socket sets a receive buffer of `rcvbuf` bytes. It
    /// completes the handshake and writes its session tickets, waits until
    /// `resume` after the close began, then reads at most `chunk` bytes
    /// every `period` (on a schedule that never catches up in a burst;
    /// zero reads as fast as it can) until the stream ends or [`Self::stop`].
    /// Once it has read `writes_after` TLS bytes since the close began, it
    /// writes one record of 64 bytes to the sender before it reads on.
    /// After `close_notify` it keeps its socket open for `stay_open`.
    struct PacedReceiver {
        port: u16,
        closing: mpsc::Sender<Instant>,
        // Only the Linux rows stop a receiver that would read on.
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        stop: Arc<AtomicBool>,
        done: mpsc::Receiver<Paced>,
    }

    /// What a paced receiver read, and how its stream ended: `Ok` after
    /// `close_notify`, else what went wrong.
    struct Paced {
        got: Vec<u8>,
        end: Result<(), String>,
        timeline: Timeline,
    }

    /// The pace of a [`PacedReceiver`].
    #[derive(Clone, Copy)]
    struct Pace {
        rcvbuf: usize,
        resume: Duration,
        chunk: usize,
        period: Duration,
        stay_open: Duration,
        writes_after: Option<usize>,
    }

    /// Move the session's plaintext to `got`; `Some` once the stream has
    /// ended (`Ok` after `close_notify`).
    fn move_plaintext(
        conn: &mut rustls::ServerConnection,
        got: &mut Vec<u8>,
    ) -> Option<Result<(), String>> {
        let mut plain = [0u8; 16 * 1024];
        loop {
            match conn.reader().read(&mut plain) {
                Ok(0) => return Some(Ok(())),
                Ok(n) => got.extend_from_slice(&plain[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return None,
                Err(e) => return Some(Err(e.to_string())),
            }
        }
    }

    /// One socket read of at most `buf.len()` bytes into the session, its
    /// plaintext moved to `got` record by record (rustls holds at most
    /// 16 KiB of it). `Some` once the stream has ended.
    fn take(
        conn: &mut rustls::ServerConnection,
        s: &mut std::net::TcpStream,
        buf: &mut [u8],
        got: &mut Vec<u8>,
        timeline: &mut Timeline,
    ) -> Option<Result<(), String>> {
        match s.read(buf) {
            Ok(0) => {
                let _ = conn.read_tls(&mut &[][..]);
                move_plaintext(conn, got)
            }
            Ok(n) => {
                timeline.reads.push((Instant::now(), n));
                let mut rest = &buf[..n];
                while !rest.is_empty() {
                    if let Err(e) = conn.read_tls(&mut rest) {
                        return Some(Err(format!("read_tls: {e}")));
                    }
                    if let Err(e) = conn.process_new_packets() {
                        return Some(Err(format!("TLS: {e}")));
                    }
                    if let Some(end) = move_plaintext(conn, got) {
                        return Some(end);
                    }
                }
                None
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                None
            }
            Err(e) => Some(Err(format!("read error: {e}"))),
        }
    }

    impl PacedReceiver {
        fn spawn(certs: &Certs, pace: Pace) -> Self {
            let l = {
                use socket2::{Domain, Socket, Type};
                let so = Socket::new(Domain::IPV4, Type::STREAM, None).expect("socket");
                so.set_recv_buffer_size(pace.rcvbuf)
                    .expect("SO_RCVBUF before listen");
                let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
                so.bind(&addr.into()).expect("bind");
                so.listen(1).expect("listen");
                StdTcpListener::from(so)
            };
            let port = l.local_addr().unwrap().port();
            let server = Arc::clone(&certs.server);
            let (closing, closing_rx) = mpsc::channel::<Instant>();
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            let (tx, done) = mpsc::channel();
            thread::spawn(move || {
                let (mut s, _) = l.accept().expect("peer accept");
                s.set_read_timeout(Some(ms(20))).expect("read timeout");
                let mut conn = rustls::ServerConnection::new(server).expect("ServerConnection");
                let (mut got, mut timeline) = (Vec::new(), Timeline::of("TLS bytes"));
                let mut buf = vec![0u8; pace.chunk];
                let until = Instant::now() + scaled(Duration::from_secs(10));
                // Read in small pieces: one large read could take the whole stream
                // and its end with the last handshake message.
                let few = buf.len().min(64);
                while conn.is_handshaking() || conn.wants_write() {
                    assert!(Instant::now() < until, "the handshake did not end");
                    if conn.wants_write() {
                        conn.write_tls(&mut s).expect("write_tls");
                    } else if let Some(end) =
                        take(&mut conn, &mut s, &mut buf[..few], &mut got, &mut timeline)
                    {
                        panic!("the stream ended in the handshake: {end:?}");
                    }
                }
                let began = closing_rx
                    .recv_timeout(scaled(Duration::from_secs(60)))
                    .expect("the close began");
                timeline.began = Some(began);
                sleep_until(began, pace.resume);
                timeline.resumed = Some(Instant::now());
                let mut next = Instant::now();
                let end = 'reads: loop {
                    if stopped.load(Ordering::Acquire) {
                        break Err("stopped".to_string());
                    }
                    if let Some(wait) = next.checked_duration_since(Instant::now()) {
                        thread::sleep(wait);
                    }
                    next = (next + pace.period).max(Instant::now());
                    let write_now = pace
                        .writes_after
                        .is_some_and(|after| timeline.read_since_began() >= after);
                    if write_now && timeline.wrote.is_none() {
                        conn.writer()
                            .write_all(&[0x5A; 64])
                            .expect("a record of plaintext");
                        while conn.wants_write() {
                            if let Err(e) = conn.write_tls(&mut s) {
                                break 'reads Err(format!("the record's write: {e}"));
                            }
                        }
                        timeline.wrote = Some(Instant::now());
                    }
                    if let Some(end) = take(&mut conn, &mut s, &mut buf, &mut got, &mut timeline) {
                        break end;
                    }
                };
                if end.is_ok() {
                    thread::sleep(pace.stay_open);
                }
                drop(s);
                let _ = tx.send(Paced { got, end, timeline });
            });
            Self {
                port,
                closing,
                stop,
                done,
            }
        }

        /// Stop reading and close the socket.
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        fn stop(&self) {
            self.stop.store(true, Ordering::Release);
        }

        fn end(self) -> Paced {
            self.done
                .recv_timeout(scaled(Duration::from_secs(60)))
                .expect("the receiver's reads ended")
        }
    }

    /// One send of 60 KiB: rustls takes it whole (it holds up to 64 KiB of
    /// records it has not written) and the kernel what fits, so on a 4 KiB
    /// send buffer and a receiver that is not reading, tens of KiB of
    /// records stay in rustls. Returns the bytes sent.
    fn send_records_rustls_holds(t: &mut TcpTransport) -> Vec<u8> {
        let data = numbered(60 * 1024);
        t.send_bytes(&data).expect("one send of 60 KiB");
        data
    }

    /// A receiver that takes 4 KiB every 40 ms from 20 ms into the close:
    /// the records rustls holds and the few KiB ahead of them reach it in
    /// about twice the bound, the kernel taking some of them at every read.
    /// (macOS grows a receive buffer it was given, so there its kernel
    /// takes the records before the close.)
    const SLOW: Pace = Pace {
        rcvbuf: 4096,
        resume: Duration::from_millis(20),
        chunk: 4096,
        period: Duration::from_millis(40),
        stay_open: Duration::ZERO,
        writes_after: None,
    };

    /// The sender holds tens of KiB of records when `end` ends it and the
    /// receiver takes them at [`SLOW`]'s pace: the write-out goes on for as
    /// long as the kernel keeps taking them, so the receiver reads every
    /// accepted byte, then `close_notify`, and `end` reports no loss.
    fn a_slow_receiver_gets_every_record(
        what: &str,
        end: impl FnOnce(TcpTransport) -> Result<(), TransportError>,
    ) {
        let certs = Certs::new();
        let rx = PacedReceiver::spawn(&certs, SLOW);
        let mut t =
            TcpTransport::connect(&small_send_buffer_url(&certs, rx.port)).expect("connect");
        let data = send_records_rustls_holds(&mut t);
        let accepted = data.len();
        let mut ended = None;
        let took = timed_end(&rx.closing, || ended = Some(end(t)));
        let paced = rx.end();
        let timeline = paced.timeline.describe(took);
        eprintln!(
            "{what}: the sends accepted {accepted} bytes; {timeline}; then {:?}; the end \
             returned {ended:?}",
            paced.end
        );
        assert_eq!(ended, Some(Ok(())), "{what}: {timeline}");
        assert!(
            paced.end.is_ok(),
            "{what}: the stream did not end with close_notify after {} of {accepted} bytes: \
             {:?}; {timeline}",
            paced.got.len(),
            paced.end
        );
        assert!(
            paced.got == data[..accepted],
            "{what}: {}",
            departure(&paced.got, &data[..accepted])
        );
        // The buffers the pace is sized for are Linux's; elsewhere the row
        // still asserts that every byte arrives.
        if cfg!(target_os = "linux") {
            assert!(
                took >= BOUND + TICK,
                "{what}: the write-out did not outlast the bound by a tick, so the row does \
                 not show it going on: {timeline}"
            );
        }
    }

    #[test]
    fn finish_goes_on_while_a_slow_receiver_takes_records_loopback() {
        a_slow_receiver_gets_every_record("finish", |mut t| Transport::finish(&mut t));
    }

    /// `MuxSender::close`'s wake does not end the write-out either.
    #[test]
    fn a_mux_sender_close_goes_on_while_a_slow_receiver_takes_records_loopback() {
        a_slow_receiver_gets_every_record("MuxSender::close", |t| {
            MuxSender::new(t, MuxerConfig::default())
                .expect("MuxSender")
                .close();
            Ok(())
        });
    }

    /// A receiver whose kernel takes under 1 KiB every 150 ms: more often
    /// than the bound, and too little for the records rustls holds to reach
    /// it within 5 s. Linux only: the pace rests on the receive buffer
    /// staying the size it was set to (macOS grows it) and on a window
    /// update after every read.
    #[cfg(target_os = "linux")]
    const TRICKLE: Pace = Pace {
        rcvbuf: 1024,
        resume: Duration::from_millis(20),
        chunk: 960,
        period: Duration::from_millis(150),
        stay_open: Duration::ZERO,
        writes_after: None,
    };

    /// The sender holds tens of KiB of records and the receiver takes them
    /// at [`TRICKLE`]'s pace: the kernel takes bytes more often than the
    /// bound, so only the close's limit of 5 s in all ends the write-out,
    /// and `finish` reports the records left.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_write_out_ends_five_seconds_in_however_often_the_kernel_takes_bytes_loopback() {
        let certs = Certs::new();
        let rx = PacedReceiver::spawn(&certs, TRICKLE);
        let mut t =
            TcpTransport::connect(&small_send_buffer_url(&certs, rx.port)).expect("connect");
        let data = send_records_rustls_holds(&mut t);
        let accepted = data.len();
        let mut ended = None;
        let took = timed_end(&rx.closing, || ended = Some(Transport::finish(&mut t)));
        rx.stop();
        let paced = rx.end();
        let timeline = paced.timeline.describe(took);
        eprintln!("the sends accepted {accepted} bytes; {timeline}; finish returned {ended:?}");
        assert!(
            took >= ms(4990) && took <= scaled(ms(5000) + TICK),
            "finish took {took:?}; the close's limit is 5 s in all: {timeline}"
        );
        assert!(
            matches!(&ended, Some(Err(TransportError::Broken { msg, .. }))
                if msg.contains("bytes of TLS records were lost") && msg.contains("5 s")),
            "finish returned {ended:?}: {timeline}"
        );
        assert!(
            paced.got == data[..paced.got.len()],
            "{}",
            departure(&paced.got, &data[..accepted])
        );
    }

    /// The caller's cancel 400 ms into a write-out the kernel keeps taking
    /// bytes of ends it within about one tick, and `finish` reports the
    /// cancel.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cancel_ends_a_write_out_that_goes_on_within_a_tick_loopback() {
        let certs = Certs::new();
        let rx = PacedReceiver::spawn(&certs, TRICKLE);
        let mut t =
            TcpTransport::connect(&small_send_buffer_url(&certs, rx.port)).expect("connect");
        let accepted = send_records_rustls_holds(&mut t).len();
        let h = t.cancel_handle();
        let (go, gone) = mpsc::channel::<()>();
        let canceller = thread::spawn(move || {
            gone.recv().expect("the close began");
            thread::sleep(ms(400));
            h.cancel();
            Instant::now()
        });
        let mut ended = None;
        let took = timed_end(&rx.closing, || {
            go.send(()).expect("the canceller waits");
            ended = Some(Transport::finish(&mut t));
        });
        let returned = Instant::now();
        rx.stop();
        let paced = rx.end();
        let fired = canceller.join().expect("the canceller");
        let after = returned.saturating_duration_since(fired);
        let timeline = paced.timeline.describe(took);
        eprintln!(
            "the sends accepted {accepted} bytes; {timeline}; finish returned {ended:?}, \
             {after:?} after the cancel"
        );
        assert!(
            returned >= fired,
            "finish returned {:?} before the cancel with {ended:?}: {timeline}",
            fired - returned
        );
        assert!(
            after <= scaled(TICK + ms(50)),
            "finish returned {after:?} after the cancel: {timeline}"
        );
        assert_eq!(
            ended,
            Some(Err(TransportError::ExplicitClose)),
            "{timeline}"
        );
    }

    /// A receiver that takes everything at once and keeps its socket open:
    /// the write-out ends at once, and the read-on after it still ends at
    /// the bound.
    #[test]
    fn the_read_on_after_a_quick_write_out_ends_at_the_bound_loopback() {
        let certs = Certs::new();
        let rx = PacedReceiver::spawn(
            &certs,
            Pace {
                rcvbuf: 256 * 1024,
                resume: Duration::ZERO,
                chunk: 64 * 1024,
                period: Duration::ZERO,
                stay_open: Duration::from_secs(1),
                writes_after: None,
            },
        );
        let mut t = TcpTransport::connect(&certs.url(rx.port)).expect("connect");
        let data = numbered(BUNDLE * 16);
        for chunk in data.chunks(BUNDLE) {
            t.send_bytes(chunk).expect("send");
        }
        let mut ended = None;
        let took = timed_end(&rx.closing, || ended = Some(Transport::finish(&mut t)));
        let paced = rx.end();
        let timeline = paced.timeline.describe(took);
        eprintln!(
            "{timeline}; finish returned {ended:?}; the stream ended {:?}",
            paced.end
        );
        assert!(
            took >= at_least_the_bound() && took <= at_most_the_bound(),
            "finish took {took:?}; its bound on loopback is {BOUND:?}: {timeline}"
        );
        assert_eq!(ended, Some(Ok(())), "{timeline}");
        assert!(paced.end.is_ok(), "{:?}: {timeline}", paced.end);
        assert!(paced.got == data, "{}", departure(&paced.got, &data));
    }

    /// A receiver at [`SLOW`]'s pace writes a record to the sender once it
    /// has read 47 KiB. The sender's send buffer of 8 KiB (Linux keeps
    /// 16 KiB) and the receiver's window hold the last 20 KiB or so, so by
    /// then the write-out has handed the kernel every record, and the
    /// record reaches the read-on. The read-on waits the bound after the
    /// write-out's last take: it reads and discards the record, `finish`
    /// returns `Ok` and the receiver gets every byte, then `close_notify`.
    /// A read-on that ended at the bound after the close's start would have
    /// ended before the write-out did; the transport dropped right after
    /// `finish` would then answer the record with a reset. Linux only, as
    /// the trickle rows: the pace rests on Linux's buffers.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_slow_receiver_that_writes_after_the_write_out_gets_every_byte_loopback() {
        let certs = Certs::new();
        let rx = PacedReceiver::spawn(
            &certs,
            Pace {
                writes_after: Some(47 * 1024),
                ..SLOW
            },
        );
        let mut t =
            TcpTransport::connect(&format!("{}&sndbuf=8192", certs.url(rx.port))).expect("connect");
        let data = send_records_rustls_holds(&mut t);
        let mut ended = None;
        let took = timed_end(&rx.closing, || ended = Some(Transport::finish(&mut t)));
        // The descriptor closes now, as a caller's drop right after
        // `finish` closes it.
        drop(t);
        let paced = rx.end();
        let timeline = paced.timeline.describe(took);
        eprintln!(
            "finish returned {ended:?}; {timeline}; then {:?}",
            paced.end
        );
        assert!(
            paced.timeline.wrote.is_some(),
            "the receiver never wrote: {timeline}"
        );
        assert_eq!(ended, Some(Ok(())), "{timeline}");
        assert!(
            paced.end.is_ok(),
            "the stream did not end with close_notify after {} of {} bytes: {:?}; \
             {timeline}",
            paced.got.len(),
            data.len(),
            paced.end
        );
        assert!(
            paced.got == data,
            "{}; {timeline}",
            departure(&paced.got, &data)
        );
    }
}
