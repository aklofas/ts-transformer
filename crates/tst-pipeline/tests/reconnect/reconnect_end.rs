//! The end of a managed sender: `finish()` and `close()` wait for the gap
//! buffer within one budget, tell every connection that the end has begun,
//! and `finish()` says what was left.

use crate::common::broken;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tst_test_helpers::timing::scaled;

use tst_core::cancel::FlagCancel;
use tst_core::transport::{Transport, TransportCancel, TransportError};
use tst_pipeline::{
    BackoffStrategy, FactoryCancel, ManagedTransport, OverflowPolicy, ReconnectMode,
    ReconnectPolicy, Sender, SenderConfig, SenderError, ShellErrorKind,
};

/// One bundle of seven TS packets.
const BUNDLE: usize = 1316;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// What a connection does with a send.
#[derive(Clone, Copy, PartialEq)]
enum Does {
    Take,
    Break,
    /// Refuse for lack of room, as a transport told of an end does for good.
    Refuse,
    /// Wait inside the send until the cancel.
    Park,
}

/// What the test and every connection of one sender share.
struct Peer {
    first: Mutex<Does>,
    later: Mutex<Does>,
    /// No dial succeeds before this.
    up_at: Mutex<Instant>,
    delivered: AtomicUsize,
    dials: AtomicUsize,
    /// The time left each connection was told, in milliseconds.
    told: Mutex<Vec<u64>>,
    /// The cancel was latched when a connection's `finish` ran.
    finished_cancelled: Mutex<Vec<bool>>,
    dropped_while_parked: AtomicBool,
    last_dial_ms: AtomicU64,
}

struct Connection {
    peer: Arc<Peer>,
    first: bool,
    cancel: FlagCancel,
}

impl Transport for Connection {
    fn send_bytes(&mut self, m: &[u8]) -> Result<(), TransportError> {
        if self.cancel.is_cancelled() {
            return Err(TransportError::ExplicitClose);
        }
        let does = *if self.first {
            self.peer.first.lock().unwrap()
        } else {
            self.peer.later.lock().unwrap()
        };
        match does {
            Does::Take => {
                self.peer.delivered.fetch_add(m.len(), SeqCst);
                Ok(())
            }
            Does::Break => Err(broken("gone")),
            Does::Refuse => Err(TransportError::Backpressure {
                msg: "full".into(),
                errno_code: None,
            }),
            Does::Park => {
                while !self.cancel.is_cancelled() {
                    std::thread::sleep(ms(2));
                }
                self.peer.dropped_while_parked.store(true, SeqCst);
                Err(TransportError::ExplicitClose)
            }
        }
    }
    fn max_payload(&self) -> usize {
        BUNDLE
    }
    fn is_alive(&self) -> bool {
        true
    }
    fn close(&mut self) {}
    fn finish(&mut self) -> Result<(), TransportError> {
        let cancelled = self.cancel.is_cancelled();
        self.peer.finished_cancelled.lock().unwrap().push(cancelled);
        Ok(())
    }
    fn begin_end(&mut self, left: Option<Duration>) -> bool {
        let left = left.expect("the wrapper passes what is left");
        let left = u64::try_from(left.as_millis()).unwrap();
        self.peer.told.lock().unwrap().push(left);
        true
    }
    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        Some(Arc::new(self.cancel.clone()))
    }
}

fn policy(mode: ReconnectMode) -> ReconnectPolicy {
    ReconnectPolicy::default()
        .with_mode(mode)
        .with_max_attempts(None)
        .with_backoff(BackoffStrategy::Constant(ms(20)))
        .with_gap_buffer_capacity(1_000)
}

fn managed(
    policy: ReconnectPolicy,
    down_for: Duration,
) -> (ManagedTransport<Connection>, Arc<Peer>) {
    let began = Instant::now();
    let peer = Arc::new(Peer {
        first: Mutex::new(Does::Take),
        later: Mutex::new(Does::Take),
        up_at: Mutex::new(began + down_for),
        delivered: AtomicUsize::new(0),
        dials: AtomicUsize::new(0),
        told: Mutex::default(),
        finished_cancelled: Mutex::default(),
        dropped_while_parked: AtomicBool::new(false),
        last_dial_ms: AtomicU64::new(0),
    });
    let connect = |peer: &Arc<Peer>, first| Connection {
        peer: Arc::clone(peer),
        first,
        cancel: FlagCancel::new(),
    };
    let dialled = Arc::clone(&peer);
    let m = ManagedTransport::new(
        connect(&peer, true),
        move || {
            dialled.dials.fetch_add(1, SeqCst);
            let at = u64::try_from(began.elapsed().as_millis()).unwrap();
            dialled.last_dial_ms.store(at, SeqCst);
            if Instant::now() < *dialled.up_at.lock().unwrap() {
                return Err(broken("refused"));
            }
            Ok(connect(&dialled, false))
        },
        policy,
    )
    .expect("the policy validates");
    (m, peer)
}

type Managed = Sender<ManagedTransport<Connection>>;

fn ts(bundles: usize) -> Vec<u8> {
    let mut b = vec![0u8; BUNDLE * bundles];
    for p in b.chunks_mut(188) {
        p[..3].copy_from_slice(&[0x47, 0x1f, 0xff]);
    }
    b
}

/// A Background sender whose connection broke with `queued` bundles behind it.
fn in_outage(policy: ReconnectPolicy, down_for: Duration, queued: usize) -> (Managed, Arc<Peer>) {
    let (m, peer) = managed(policy, down_for);
    let mut s = Sender::new(m, SenderConfig::default());
    *peer.first.lock().unwrap() = Does::Break;
    s.send_ts(&ts(queued)).expect("queued");
    (s, peer)
}

fn background() -> ReconnectPolicy {
    policy(ReconnectMode::Background)
}

const FOREVER: Duration = Duration::from_secs(600);

fn finish(s: &mut Managed) -> (Result<(), SenderError>, Duration) {
    let began = Instant::now();
    let r = s.finish();
    (r, began.elapsed())
}

fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !cond() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(ms(1));
    }
}

#[test]
fn a_background_finish_waits_for_its_gap() {
    let (mut s, peer) = in_outage(background(), ms(300), 40);
    let (r, _) = finish(&mut s);
    r.expect("the peer came back in time");
    assert_eq!(peer.delivered.load(SeqCst), 40 * BUNDLE);
    // The connection ended before the wrapper fired its own cancel.
    assert_eq!(*peer.finished_cancelled.lock().unwrap(), [false]);
}

#[test]
fn a_background_finish_names_the_messages_left() {
    let (m, peer) = managed(background(), Duration::ZERO);
    *peer.later.lock().unwrap() = Does::Refuse;
    *peer.first.lock().unwrap() = Does::Break;
    let mut s = Sender::new(m, SenderConfig::default());
    s.send_ts(&ts(40)).expect("queued");
    let (r, took) = finish(&mut s);
    let e = r.expect_err("the receiver takes nothing");
    assert_eq!(e.kind, ShellErrorKind::Backpressure, "{e}");
    let want = "the receiver did not keep up: 40 queued messages were not sent";
    assert!(e.to_string().ends_with(want), "{e}");
    // One second without a delivery on a live connection, not the budget.
    assert!(took >= ms(1_000) && took < scaled(ms(3_500)), "{took:?}");
    let again = s.finish().expect_err("it has ended");
    assert_eq!(again.kind, ShellErrorKind::Closed);
}

#[test]
fn a_blocking_finish_starts_no_dial_after_the_deadline() {
    // Attempts without a limit: only the end's budget stops them.
    let (m, peer) = managed(policy(ReconnectMode::Blocking), FOREVER);
    let mut s = Sender::new(m, SenderConfig::default());
    // A stream of three packets is sent at the end.
    s.send_ts(&ts(1)[..3 * 188]).unwrap();
    *peer.first.lock().unwrap() = Does::Break;
    let (r, took) = finish(&mut s);
    let e = r.expect_err("the peer never comes back");
    assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{e}");
    assert!(
        e.to_string()
            .contains("the connection was lost and not replaced"),
        "{e}"
    );
    assert!(took >= ms(4_800) && took < scaled(ms(7_000)), "{took:?}");
}

/// The backoff before the next attempt outlasts the end: it is not waited for.
#[test]
fn a_blocking_finish_does_not_wait_for_a_backoff_past_the_deadline() {
    let p = policy(ReconnectMode::Blocking).with_backoff(BackoffStrategy::Constant(FOREVER));
    let (m, peer) = managed(p, Duration::ZERO);
    let mut s = Sender::new(m, SenderConfig::default());
    s.send_ts(&ts(1)[..3 * 188]).unwrap();
    *peer.first.lock().unwrap() = Does::Break;
    let (r, took) = finish(&mut s);
    assert_eq!(r.unwrap_err().kind, ShellErrorKind::TransportBroken);
    assert!(took < scaled(ms(1_000)), "{took:?}");
    assert_eq!(peer.dials.load(SeqCst), 0);
}

/// A dial that is in progress at the deadline ends there when it goes
/// through the factory's cancel slot, and is not reported as a cancel.
#[test]
fn a_blocking_finish_ends_a_dial_at_the_deadline() {
    let (_, peer) = managed(background(), FOREVER);
    let slot = Arc::new(FactoryCancel::new());
    let dial = Arc::clone(&slot);
    let m = ManagedTransport::new_with_factory_cancel(
        Connection {
            peer: Arc::clone(&peer),
            first: true,
            cancel: FlagCancel::new(),
        },
        move || {
            let began = Instant::now();
            while !dial.is_cancelled() {
                if began.elapsed() > Duration::from_secs(20) {
                    return Err(broken("nobody ended the dial"));
                }
                std::thread::sleep(ms(5));
            }
            Err(TransportError::ExplicitClose)
        },
        policy(ReconnectMode::Blocking),
        slot,
    )
    .unwrap();
    let mut s = Sender::new(m, SenderConfig::default());
    s.send_ts(&ts(1)[..3 * 188]).unwrap();
    *peer.first.lock().unwrap() = Does::Break;
    let (r, took) = finish(&mut s);
    let e = r.expect_err("no connection");
    assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{e}");
    assert!(took >= ms(4_800) && took < scaled(ms(7_000)), "{took:?}");
}

/// A Blocking sender that has to dial in its end, within `end`.
fn dials_in_its_end(
    end: Duration,
    dial: impl Fn(&FactoryCancel, &Arc<Peer>) -> Result<Connection, TransportError>
    + Send
    + Sync
    + 'static,
) -> (Managed, Arc<Peer>) {
    let (_, peer) = managed(background(), FOREVER);
    let slot = Arc::new(FactoryCancel::new());
    let (dial_slot, dial_peer) = (Arc::clone(&slot), Arc::clone(&peer));
    let first = Connection {
        peer: Arc::clone(&peer),
        first: true,
        cancel: FlagCancel::new(),
    };
    let m = ManagedTransport::new_with_factory_cancel(
        first,
        move || dial(&dial_slot, &dial_peer),
        policy(ReconnectMode::Blocking),
        slot,
    )
    .unwrap()
    .with_end_timeout(end);
    let mut s = Sender::new(m, SenderConfig::default());
    // A stream of three packets is sent at the end.
    s.send_ts(&ts(1)[..3 * 188]).unwrap();
    *peer.first.lock().unwrap() = Does::Break;
    (s, peer)
}

/// Returns once the slot has fired.
fn dial_until_ended(slot: &FactoryCancel, _: &Arc<Peer>) -> Result<Connection, TransportError> {
    wait_until("the dial is ended", || slot.is_cancelled());
    Err(TransportError::ExplicitClose)
}

/// The thread that ends a late dial leaves with the dial, however that ends.
/// In a process of its own: other tests have threads of the same name.
#[test]
fn a_dial_in_an_end_is_not_outlived_by_its_deadline_thread() {
    const CHILD: &str = "TST_PIPELINE_END_DIAL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = "reconnect_end::a_dial_in_an_end_is_not_outlived_by_its_deadline_thread";
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    #[cfg(target_os = "linux")]
    let running = || {
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
            .any(|name| name.trim() == "tst-end-dial")
    };
    #[cfg(not(target_os = "linux"))]
    let running = || false;
    // The dial waits for the thread's work, not for the system to remove the
    // thread. The bound is below the 5 s after which it would leave by itself.
    let assert_gone = || {
        let until = Instant::now() + ms(2_000);
        while running() {
            assert!(Instant::now() < until, "the thread is still there");
            std::thread::sleep(ms(1));
        }
    };

    let (mut s, peer) = dials_in_its_end(ms(5_000), |_, peer| {
        Ok(Connection {
            peer: Arc::clone(peer),
            first: false,
            cancel: FlagCancel::new(),
        })
    });
    let (r, took) = finish(&mut s);
    r.expect("delivered on the new connection");
    assert_eq!(peer.delivered.load(SeqCst), 3 * 188);
    assert!(took < scaled(ms(1_000)), "a dial that succeeds: {took:?}");
    assert_gone();

    let (mut s, _peer) = dials_in_its_end(ms(1_000), dial_until_ended);
    let (r, _) = finish(&mut s);
    assert_eq!(r.unwrap_err().kind, ShellErrorKind::TransportBroken);
    assert_gone();

    let (mut s, _peer) = dials_in_its_end(ms(5_000), |_, _| panic!("the factory panics"));
    let began = Instant::now();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.finish()));
    let took = began.elapsed();
    assert!(r.is_err(), "the panic reaches the caller");
    assert!(took < scaled(ms(1_000)), "a dial that panics: {took:?}");
    assert_gone();
}

/// The end's time runs out just as the dial succeeds: the new connection has
/// been closed, by the end and not by a cancel.
#[test]
fn a_dial_that_succeeds_as_the_end_ends_it_is_no_cancel() {
    let (mut s, _peer) = dials_in_its_end(ms(1_000), |slot, peer| {
        wait_until("the dial is ended", || slot.is_cancelled());
        let cancel = FlagCancel::new();
        cancel.wake();
        Ok(Connection {
            peer: Arc::clone(peer),
            first: false,
            cancel,
        })
    });
    let (r, _) = finish(&mut s);
    let e = r.expect_err("not delivered");
    assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{e}");
    let want = "the connection was lost and not replaced";
    assert!(e.to_string().contains(want), "{e}");
}

/// The caller's cancel ends a dial of an end at once, as a cancel.
#[test]
fn a_cancel_during_a_dial_of_an_end_ends_it() {
    let (mut s, _peer) = dials_in_its_end(ms(5_000), dial_until_ended);
    let cancel = s.cancel_handle().expect("a cancel handle");
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(ms(200));
        cancel.cancel();
    });
    let (r, took) = finish(&mut s);
    canceller.join().unwrap();
    assert_eq!(r.unwrap_err().kind, ShellErrorKind::Closed);
    assert!(took < scaled(ms(1_500)), "{took:?}");
}

/// A cancel at the moment the end's time runs out: one of the two is
/// reported, whole, and neither waits for the other.
#[test]
fn a_cancel_racing_the_deadline_of_a_dial_gives_one_outcome() {
    for early_us in [1_000, 200, 0, 0, 0] {
        let (mut s, _peer) = dials_in_its_end(ms(1_000), dial_until_ended);
        let cancel = s.cancel_handle().expect("a cancel handle");
        let at = Instant::now() + ms(1_000) - Duration::from_micros(early_us);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            cancel.cancel();
        });
        let (r, took) = finish(&mut s);
        canceller.join().unwrap();
        let e = r.expect_err("no connection");
        match e.kind {
            ShellErrorKind::Closed => {}
            ShellErrorKind::TransportBroken => assert!(
                e.to_string()
                    .contains("the connection was lost and not replaced"),
                "{e}"
            ),
            _ => panic!("{e}"),
        }
        assert!(took < scaled(ms(2_000)), "{took:?}");
        let again = s.finish().expect_err("it has ended");
        assert_eq!(again.kind, ShellErrorKind::Closed);
    }
}

#[test]
fn a_connection_installed_during_an_end_is_told_of_it() {
    let (mut s, peer) = in_outage(background(), ms(500), 3);
    let (r, _) = finish(&mut s);
    r.expect("delivered");
    let told = peer.told.lock().unwrap().clone();
    // Once, before its first send, with what the end has left.
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0] < 4_900, "{told:?}");
}

/// The connection in place is told, breaks, and so is its replacement.
#[test]
fn every_connection_of_an_end_is_told_of_it() {
    let (m, peer) = managed(policy(ReconnectMode::Blocking), ms(300));
    let mut s = Sender::new(m, SenderConfig::default());
    s.send_ts(&ts(1)[..3 * 188]).unwrap();
    *peer.first.lock().unwrap() = Does::Break;
    s.finish().expect("sent on the second connection");
    let told = peer.told.lock().unwrap().clone();
    assert!(
        matches!(told[..], [a, b] if a > 4_000 && b < a && b <= 4_800),
        "{told:?}"
    );
}

#[test]
fn the_connection_in_place_is_told_of_the_end() {
    for mode in [ReconnectMode::Blocking, ReconnectMode::Background] {
        let (m, peer) = managed(policy(mode), Duration::ZERO);
        let mut s = Sender::new(m, SenderConfig::default());
        s.send_ts(&ts(4)).unwrap();
        s.finish().expect("nothing is left");
        let told = peer.told.lock().unwrap().clone();
        assert!(
            matches!(told[..], [left] if left > 4_000 && left <= 5_000),
            "{told:?}"
        );
        assert_eq!(*peer.finished_cancelled.lock().unwrap(), [false]);
    }
}

#[test]
fn a_background_finish_does_not_wait_behind_a_parked_send_past_the_deadline() {
    let (m, peer) = managed(background(), Duration::ZERO);
    *peer.later.lock().unwrap() = Does::Park;
    *peer.first.lock().unwrap() = Does::Break;
    let mut s = Sender::new(m, SenderConfig::default());
    s.send_ts(&ts(5)).unwrap();
    wait_until("a new connection", || peer.dials.load(SeqCst) > 0);
    std::thread::sleep(ms(100));
    let (r, took) = finish(&mut s);
    let e = r.expect_err("the send never returned by itself");
    // The wrapper's own wake of the parked send is not a cancel.
    assert_eq!(e.kind, ShellErrorKind::Backpressure, "{e}");
    assert!(e.to_string().contains("5 queued messages"), "{e}");
    assert!(took < scaled(ms(3_500)), "{took:?}");
    assert!(peer.dropped_while_parked.load(SeqCst));
}

#[test]
fn a_dropped_managed_transport_does_not_wait() {
    let (mut m, peer) = managed(background(), FOREVER);
    *peer.first.lock().unwrap() = Does::Break;
    m.send_bytes(&ts(1)).expect("queued");
    m.begin_end(None);
    let began = Instant::now();
    drop(m);
    assert!(began.elapsed() < scaled(ms(500)), "{:?}", began.elapsed());
}

#[test]
fn a_background_finish_waits_out_a_redial_longer_than_one_second() {
    let (mut s, peer) = in_outage(background(), ms(2_000), 40);
    let (r, _) = finish(&mut s);
    r.expect("the peer came back within the budget");
    assert_eq!(peer.delivered.load(SeqCst), 40 * BUNDLE);
}

#[test]
fn a_finish_whose_connection_does_not_come_back_reads_broken() {
    let (mut s, _peer) = in_outage(background(), FOREVER, 4);
    let (r, took) = finish(&mut s);
    let e = r.expect_err("no connection");
    assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{e}");
    let want = "the connection was lost and not replaced: 4 queued messages were not sent";
    assert!(e.to_string().ends_with(want), "{e}");
    assert!(took >= ms(4_800) && took < scaled(ms(7_000)), "{took:?}");
}

/// Without a gap buffer nothing is queued, and the worker still re-dials.
#[test]
fn a_finish_without_a_gap_buffer_reads_a_lost_connection_as_broken() {
    for overflow in [OverflowPolicy::Reject, OverflowPolicy::DropOldest] {
        let p = background()
            .with_gap_buffer_capacity(0)
            .with_overflow_policy(overflow);
        let (m, peer) = managed(p, FOREVER);
        let mut s = Sender::new(m.with_end_timeout(ms(1_000)), SenderConfig::default());
        *peer.first.lock().unwrap() = Does::Break;
        // `Reject` refuses the bundle and the shell keeps it; `DropOldest`
        // drops and counts it.
        let sent = s.send_ts(&ts(1));
        assert_eq!(sent.is_err(), overflow == OverflowPolicy::Reject);
        let (r, took) = finish(&mut s);
        let e = r.expect_err("no connection");
        assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{overflow:?}: {e}");
        let want = "the connection was lost and not replaced";
        assert!(e.to_string().contains(want), "{overflow:?}: {e}");
        assert!(took < scaled(ms(2_500)), "{overflow:?}: {took:?}");
    }
}

#[test]
fn a_finish_after_the_worker_gave_up_reports_the_backlog() {
    for before in [true, false] {
        // The first attempt comes after 100 ms, the give-up after 300 ms.
        let p = background()
            .with_max_attempts(Some(3))
            .with_backoff(BackoffStrategy::Constant(ms(100)));
        let (m, peer) = managed(p, FOREVER);
        let reconnecting = m.reconnecting_handle();
        let mut s = Sender::new(m, SenderConfig::default());
        *peer.first.lock().unwrap() = Does::Break;
        s.send_ts(&ts(4)).expect("queued");
        if before {
            wait_until("the give-up", || !reconnecting.load(SeqCst));
        }
        let (r, took) = finish(&mut s);
        let e = r.expect_err("nothing was sent");
        assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{e}");
        assert!(
            e.to_string().contains("4 queued messages were not sent"),
            "{e}"
        );
        assert!(took < scaled(ms(2_500)), "{took:?}");
        assert_eq!(peer.dials.load(SeqCst), 3, "the backlog is not re-dialled");
    }
}

/// A full buffer refuses the shell's bundles until the peer is back; what the
/// end holds is delivered or counted, and nothing is evicted.
#[test]
fn an_end_waits_for_room_in_a_full_gap() {
    for overflow in [OverflowPolicy::Reject, OverflowPolicy::DropOldest] {
        for back in [true, false] {
            let p = background()
                .with_gap_buffer_capacity(5)
                .with_overflow_policy(overflow);
            let down = if back { ms(300) } else { FOREVER };
            let (m, peer) = managed(p, down);
            let mut m = m;
            *peer.first.lock().unwrap() = Does::Break;
            for _ in 0..5 {
                m.send_bytes(&ts(1)).expect("queued");
            }
            let stats = m.stats_handle();
            // What a shell does at its end, with eight messages of its own.
            assert!(m.begin_end(None));
            let mut refused = 0;
            for _ in 0..8 {
                match m.send_bytes(&ts(1)) {
                    Ok(()) => {}
                    Err(e) => {
                        assert!(matches!(e, TransportError::Backpressure { .. }), "{e:?}");
                        refused += 1;
                    }
                }
            }
            let r = m.finish();
            let delivered = peer.delivered.load(SeqCst) / BUNDLE;
            let s = stats.stats().expect("stats");
            assert_eq!(s.gap_messages_dropped, 0, "{overflow:?} {back}");
            if back {
                r.expect("delivered");
                assert_eq!((delivered, refused), (13, 0), "{overflow:?}");
            } else {
                let e = r.expect_err("no connection");
                assert!(matches!(e, TransportError::Broken { .. }), "{e:?}");
                assert!(e.to_string().contains("5 queued messages"), "{e}");
                assert_eq!((delivered, refused), (0, 8), "{overflow:?}");
            }
        }
    }
}

#[test]
fn a_cancel_during_a_background_finish_ends_it() {
    let (mut s, _peer) = in_outage(background(), FOREVER, 4);
    let cancel = s.cancel_handle().expect("a cancel handle");
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(ms(300));
        cancel.cancel();
    });
    let (r, took) = finish(&mut s);
    canceller.join().unwrap();
    assert_eq!(r.unwrap_err().kind, ShellErrorKind::Closed);
    assert!(took < scaled(ms(1_500)), "{took:?}");
}

/// After a wake (what a binding's close fires first) nothing is waited for.
#[test]
fn an_end_after_a_wake_does_not_wait_for_the_gap() {
    let (mut s, peer) = in_outage(background(), FOREVER, 4);
    s.cancel_handle().expect("a cancel handle").wake();
    let began = Instant::now();
    s.close();
    assert!(began.elapsed() < scaled(ms(500)), "{:?}", began.elapsed());
    assert!(peer.told.lock().unwrap().is_empty());
}

#[test]
fn a_managed_sender_takes_its_end_timeout() {
    for (asked, least) in [(ms(3_000), 3_000), (ms(1_000), 1_000), (ms(10), 1_000)] {
        let (m, peer) = managed(background(), FOREVER);
        let mut s = Sender::new(m.with_end_timeout(asked), SenderConfig::default());
        *peer.first.lock().unwrap() = Does::Break;
        s.send_ts(&ts(4)).expect("queued");
        let (r, took) = finish(&mut s);
        assert_eq!(r.unwrap_err().kind, ShellErrorKind::TransportBroken);
        let least = ms(least);
        assert!(
            took >= least && took < least + scaled(ms(1_500)),
            "{took:?}"
        );
    }
}

/// A binding ends its senders through `Owned`, whose cancel comes first: a
/// close or an implicit drop during an outage waits for no gap buffer.
#[test]
fn a_bindings_close_during_an_outage_does_not_wait() {
    use tst_pipeline::binding::owned::{Close, Owned};
    struct Shell(Sender<ManagedTransport<Connection>>);
    impl Close for Shell {
        type Error = std::convert::Infallible;
        fn close(&mut self) -> Result<(), Self::Error> {
            self.0.close();
            Ok(())
        }
    }
    for closes in [true, false] {
        let (m, peer) = managed(background(), FOREVER);
        let mut s = Sender::new(m, SenderConfig::default());
        *peer.first.lock().unwrap() = Does::Break;
        s.send_ts(&ts(4)).expect("queued");
        let cancel = s.cancel_handle().expect("a cancel handle");
        let owned = Owned::new(Shell(s), cancel, ());
        let began = Instant::now();
        if closes {
            owned.close().expect("close");
        }
        drop(owned);
        let took = began.elapsed();
        assert!(took < scaled(ms(500)), "close {closes}: {took:?}");
    }
}

/// What a [`Line`] does with a send.
#[derive(Clone, Copy, PartialEq, Debug)]
enum LineSend {
    Takes,
    Breaks,
    /// Answers `Closed`, as a transport whose connection has gone.
    Closed,
    /// Refuses for lack of room: the connection is alive.
    Refuses,
    /// Refuses the message for its size: the connection is alive.
    Oversize,
    Panics,
}

/// A connection for a caller that ends the managed transport itself, with no
/// shell above it: its `finish` answers what it is given.
#[derive(Clone)]
struct Line {
    send: LineSend,
    finish: Result<(), TransportError>,
}

impl Line {
    fn that(send: LineSend) -> Self {
        Self {
            send,
            finish: Ok(()),
        }
    }
}

impl Transport for Line {
    fn send_bytes(&mut self, _: &[u8]) -> Result<(), TransportError> {
        match self.send {
            LineSend::Takes => Ok(()),
            LineSend::Breaks => Err(broken("the line is dead")),
            LineSend::Closed => Err(TransportError::Closed),
            LineSend::Refuses => Err(TransportError::Backpressure {
                msg: "no room".into(),
                errno_code: None,
            }),
            LineSend::Oversize => Err(TransportError::TooLarge { len: 1, max: 0 }),
            LineSend::Panics => panic!("a send that panics"),
        }
    }
    fn max_payload(&self) -> usize {
        BUNDLE
    }
    fn is_alive(&self) -> bool {
        matches!(
            self.send,
            LineSend::Takes | LineSend::Refuses | LineSend::Oversize
        )
    }
    fn close(&mut self) {}
    fn finish(&mut self) -> Result<(), TransportError> {
        self.finish.clone()
    }
}

/// A managed transport over `first`; every dial gives `replacement`, or fails
/// without one.
fn over(first: Line, replacement: Option<Line>, policy: ReconnectPolicy) -> ManagedTransport<Line> {
    ManagedTransport::new(
        first,
        move || replacement.clone().ok_or_else(|| broken("refused")),
        policy,
    )
    .expect("the policy validates")
}

/// Two attempts, 1 ms apart.
fn gives_up(mode: ReconnectMode) -> ReconnectPolicy {
    policy(mode)
        .with_max_attempts(Some(2))
        .with_backoff(BackoffStrategy::Constant(ms(1)))
}

const NOT_REPLACED: &str = "the connection was lost and not replaced";

fn assert_not_replaced(r: &Result<(), TransportError>, row: &str) {
    assert!(
        matches!(r, Err(TransportError::Broken { msg, .. }) if msg.contains(NOT_REPLACED)),
        "{row}: {r:?}"
    );
}

/// The replay broke the replacement: the call took its message back, nothing
/// is queued and no connection is in place. The first end says so; a later
/// one does nothing, as after any end. Without a gap buffer the call sends
/// its own message on the replacement, which stays in place, dead.
#[test]
fn a_finish_after_a_replay_that_broke_reads_broken() {
    for capacity in [1_000, 0] {
        for dead in [LineSend::Breaks, LineSend::Closed] {
            let row = format!("capacity {capacity}, the replacement {dead:?}");
            let mut m = over(
                Line::that(LineSend::Breaks),
                Some(Line::that(dead)),
                gives_up(ReconnectMode::Blocking).with_gap_buffer_capacity(capacity),
            );
            let stats = m.stats_handle();
            let sent = m.send_bytes(&ts(1));
            assert!(
                matches!(sent, Err(TransportError::Broken { .. })),
                "{row}: {sent:?}"
            );
            let s = stats.stats().expect("stats");
            assert_eq!(
                (s.reconnect_successes, s.gap_len),
                (1, 0),
                "{row}: one replacement, nothing queued"
            );
            assert_not_replaced(&m.finish(), &row);
            assert_eq!(m.finish(), Ok(()), "{row}: a later end");
        }
    }
}

/// A replacement that refuses a message, for lack of room or for its size, is
/// a connection in place: the caller keeps the message, and the end has
/// nothing to report.
#[test]
fn a_finish_after_a_replacement_refused_a_message_is_quiet() {
    for refusal in [LineSend::Refuses, LineSend::Oversize] {
        let mut m = over(
            Line::that(LineSend::Breaks),
            Some(Line::that(refusal)),
            gives_up(ReconnectMode::Blocking).with_gap_buffer_capacity(0),
        );
        let sent = m.send_bytes(&ts(1));
        assert!(
            matches!(
                sent,
                Err(TransportError::Backpressure { .. } | TransportError::TooLarge { .. })
            ),
            "{refusal:?}: {sent:?}"
        );
        assert_eq!(m.finish(), Ok(()), "{refusal:?}");
    }
}

/// The reconnect gave up and the dead connection is still in place: its own
/// `finish` has nothing to report, the wrapper has. A dead connection that
/// does report keeps its own, more specific error.
#[test]
fn a_finish_after_a_give_up_reads_broken() {
    let mut m = over(
        Line::that(LineSend::Breaks),
        None,
        gives_up(ReconnectMode::Blocking),
    );
    let sent = m.send_bytes(&ts(1));
    assert!(
        matches!(sent, Err(TransportError::Broken { .. })),
        "{sent:?}"
    );
    assert_not_replaced(&m.finish(), "a connection that reports nothing");

    let own = TransportError::Broken {
        msg: "the peer reset the line".into(),
        errno_code: Some(104),
        cause: tst_core::transport::BrokenCause::Unspecified,
    };
    let dead = Line {
        send: LineSend::Breaks,
        finish: Err(own.clone()),
    };
    let mut m = over(dead, None, gives_up(ReconnectMode::Blocking));
    let sent = m.send_bytes(&ts(1));
    assert!(
        matches!(sent, Err(TransportError::Broken { .. })),
        "{sent:?}"
    );
    assert_eq!(m.finish(), Err(own), "a connection that reports its own");
}

/// Without a gap buffer a worker that gave up leaves nothing queued, and the
/// dead connection in place.
#[test]
fn a_finish_after_the_worker_gave_up_without_a_gap_buffer_reads_broken() {
    let p = gives_up(ReconnectMode::Background)
        .with_gap_buffer_capacity(0)
        .with_overflow_policy(OverflowPolicy::DropOldest);
    let mut m = over(Line::that(LineSend::Breaks), None, p);
    let reconnecting = m.reconnecting_handle();
    m.send_bytes(&ts(1)).expect("dropped and counted");
    wait_until("the give-up", || !reconnecting.load(SeqCst));
    assert_not_replaced(&m.finish(), "after the give-up");
}

/// A send that panicked left the connection in a state nobody knows.
#[test]
fn a_finish_after_a_send_that_panicked_reads_broken() {
    let mut m = over(
        Line::that(LineSend::Panics),
        None,
        gives_up(ReconnectMode::Blocking),
    );
    let sent = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| m.send_bytes(&ts(1))));
    assert!(sent.is_err(), "the row's precondition is not met: no panic");
    let r = m.finish();
    assert!(matches!(r, Err(TransportError::Broken { .. })), "{r:?}");
}

/// A cancel comes first, as for anything else an end has lost.
#[test]
fn a_cancelled_finish_without_a_connection_reads_the_cancel() {
    let mut m = over(
        Line::that(LineSend::Breaks),
        None,
        gives_up(ReconnectMode::Blocking),
    );
    let sent = m.send_bytes(&ts(1));
    assert!(
        matches!(sent, Err(TransportError::Broken { .. })),
        "{sent:?}"
    );
    m.cancel_handle().expect("a cancel handle").cancel();
    assert_eq!(m.finish(), Err(TransportError::ExplicitClose));
}

/// A connection that was replaced is in place: its end has nothing to report,
/// in either mode.
#[test]
fn a_finish_on_a_replaced_connection_is_quiet() {
    for mode in [ReconnectMode::Blocking, ReconnectMode::Background] {
        let mut m = over(
            Line::that(LineSend::Breaks),
            Some(Line::that(LineSend::Takes)),
            gives_up(mode),
        );
        let reconnecting = m.reconnecting_handle();
        let stats = m.stats_handle();
        m.send_bytes(&ts(1)).expect("sent or queued");
        wait_until("the replacement", || {
            let s = stats.stats().expect("stats");
            s.reconnect_successes == 1 && s.gap_len == 0 && !reconnecting.load(SeqCst)
        });
        assert_eq!(m.finish(), Ok(()), "{mode:?}");
    }
}

/// A connection that was never lost: a cancel alone leaves nothing to report.
#[test]
fn a_cancelled_finish_on_a_live_connection_is_quiet() {
    let mut m = over(
        Line::that(LineSend::Takes),
        None,
        gives_up(ReconnectMode::Blocking),
    );
    m.send_bytes(&ts(1)).expect("sent");
    m.cancel_handle().expect("a cancel handle").cancel();
    assert_eq!(m.finish(), Ok(()));
}
