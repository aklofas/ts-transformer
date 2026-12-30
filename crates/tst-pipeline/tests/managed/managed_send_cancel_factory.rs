//! Send-side mirror of `managed_receive_cancel_factory.rs`: a cancel that
//! lands while `ManagedTransport`'s reconnect factory is running must not be
//! lost. The fresh inner the factory hands back is installed into an
//! already-cancelled `CancelSlot` (which fires its wake handle on arrival),
//! and the wrapper must then report the caller-initiated close instead of
//! draining the gap buffer through a connection the caller already asked it
//! to abandon.

use crate::common::{FlagCancel, broken};

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tst_core::transport::{Transport, TransportCancel, TransportError};
use tst_pipeline::{BackoffStrategy, ManagedTransport, ReconnectPolicy};

/// What the mock reports as `max_payload`: one SRT TS bundle (7 × 188-byte
/// packets), the ceiling the real transports advertise — large enough that
/// the wrapper's size pre-check never rejects the test's single packet.
const MAX_PAYLOAD: usize = 7 * 188;

/// Both ends of the mid-factory race in one type, because
/// `ManagedTransport<T>` rebuilds its inner from the same `T`: `dead: true`
/// breaks on the first send and sends the wrapper into its reconnect loop;
/// `dead: false` is the healthy connection the factory hands back *after*
/// the cancel already landed. It would happily accept bytes — only the
/// wrapper can decide not to write to it. Its `cancel_handle()` latches
/// `cancelled` (what the test checks the wrapper fired) and `delivered`
/// counts every send that reached it (what the test checks stayed at zero).
struct RaceInner {
    cancelled: Arc<AtomicBool>,
    delivered: Arc<AtomicU32>,
    dead: bool,
}

impl Transport for RaceInner {
    fn send_bytes(&mut self, _msg: &[u8]) -> Result<(), TransportError> {
        if self.dead {
            return Err(broken("dead on arrival"));
        }
        // Deliberately ignores `cancelled`: a real socket would fail here
        // after its cancel, which would let the wrapper's drain surface a
        // wire-looking `Broken` for a caller-initiated close. Accepting the
        // bytes instead makes a wrapper that drains after the cancel visible
        // as "delivered", not just mis-reported.
        self.delivered.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn max_payload(&self) -> usize {
        MAX_PAYLOAD
    }

    fn is_alive(&self) -> bool {
        !self.dead && !self.cancelled.load(Ordering::SeqCst)
    }

    fn close(&mut self) {}

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        Some(Arc::new(FlagCancel(Arc::clone(&self.cancelled))))
    }
}

/// A cancel that lands *while the factory runs* must not be lost. The
/// factory here succeeds after the cancel, so the wrapper holds a perfectly
/// healthy fresh connection that the caller has already asked it to abandon:
/// it must fire that connection's wake handle (install-after-cancel) and
/// report the caller-initiated close, never drain the gap buffer into it.
#[test]
fn factory_success_after_cancel_is_not_drained_into() {
    let fresh_flag = Arc::new(AtomicBool::new(false));
    let fresh_delivered = Arc::new(AtomicU32::new(0));
    // The managed transport's own cancel handle, handed to the factory
    // closure through a cell because it only exists after construction.
    let handle_cell: Arc<Mutex<Option<Arc<dyn TransportCancel + Send + Sync>>>> =
        Arc::new(Mutex::new(None));

    let cell = Arc::clone(&handle_cell);
    let flag = Arc::clone(&fresh_flag);
    let delivered = Arc::clone(&fresh_delivered);
    let factory = move || {
        // Cancel lands while the factory is "dialling": after this returns,
        // the wrapper must NOT write to the fresh connection.
        cell.lock()
            .unwrap()
            .as_ref()
            .expect("cancel handle installed before the first send")
            .cancel();
        Ok(RaceInner {
            cancelled: Arc::clone(&flag),
            delivered: Arc::clone(&delivered),
            dead: false,
        })
    };

    let policy = ReconnectPolicy::default()
        .with_max_attempts(Some(3))
        .with_backoff(BackoffStrategy::Constant(Duration::ZERO));
    // The initial inner carries its OWN flag and counter: `fresh_*` must
    // only be reachable through the connection the factory built, or the
    // assertions below would pass on the pre-fix code.
    let initial = RaceInner {
        cancelled: Arc::new(AtomicBool::new(false)),
        delivered: Arc::new(AtomicU32::new(0)),
        dead: true,
    };
    let mut managed =
        ManagedTransport::new(initial, factory, policy).expect("the policy validates");
    *handle_cell.lock().unwrap() = managed.cancel_handle();

    let result = managed.send_bytes(&[0x47; 188]);

    assert!(
        matches!(result, Err(TransportError::ExplicitClose)),
        "a cancel that landed mid-factory must surface as the caller-initiated close, got {result:?}"
    );
    assert!(
        fresh_flag.load(Ordering::SeqCst),
        "the fresh inner's cancel handle must have fired (install-after-cancel)"
    );
    assert_eq!(
        fresh_delivered.load(Ordering::SeqCst),
        0,
        "the gap buffer was drained into a connection the caller had already cancelled"
    );
    assert!(
        !managed.is_alive(),
        "managed transport must latch closed after cancel"
    );
}

/// Without a gap buffer the call sends its own message on the replacement:
/// a factory that fires the caller's cancel as its last act hands out a
/// transport that sees no send, and the send answers the cancel.
#[test]
fn a_cancel_as_the_factory_returns_sends_nothing_without_a_gap_buffer() {
    let fresh_flag = Arc::new(AtomicBool::new(false));
    let fresh_delivered = Arc::new(AtomicU32::new(0));
    let handle_cell: Arc<Mutex<Option<Arc<dyn TransportCancel + Send + Sync>>>> =
        Arc::new(Mutex::new(None));

    let cell = Arc::clone(&handle_cell);
    let flag = Arc::clone(&fresh_flag);
    let delivered = Arc::clone(&fresh_delivered);
    let factory = move || {
        cell.lock()
            .unwrap()
            .as_ref()
            .expect("the handle is stored before the first send")
            .cancel();
        Ok(RaceInner {
            cancelled: Arc::clone(&flag),
            delivered: Arc::clone(&delivered),
            dead: false,
        })
    };
    let policy = ReconnectPolicy::default()
        .with_max_attempts(Some(3))
        .with_backoff(BackoffStrategy::Constant(Duration::ZERO))
        .with_gap_buffer_capacity(0);
    let initial = RaceInner {
        cancelled: Arc::new(AtomicBool::new(false)),
        delivered: Arc::new(AtomicU32::new(0)),
        dead: true,
    };
    let mut managed =
        ManagedTransport::new(initial, factory, policy).expect("the policy validates");
    *handle_cell.lock().unwrap() = managed.cancel_handle();

    let result = managed.send_bytes(&[0x47; 188]);
    assert!(
        matches!(result, Err(TransportError::ExplicitClose)),
        "{result:?}"
    );
    assert_eq!(
        fresh_delivered.load(Ordering::SeqCst),
        0,
        "the replacement saw a send after the cancel"
    );
}

/// The fresh inner for the mid-DRAIN race: its first `send_bytes` fires
/// the managed cancel handle (the cancel lands while the post-reconnect
/// gap drain is writing through it) and then fails the way a real
/// socket fails once its cancel handle has closed it — `Broken`. `dead:
/// true` is the construction-time inner that breaks on the first send and
/// sends the wrapper into its reconnect loop.
struct DrainRaceInner {
    handle: Arc<Mutex<Option<Arc<dyn TransportCancel + Send + Sync>>>>,
    fired: Arc<AtomicBool>,
    dead: bool,
}

impl Transport for DrainRaceInner {
    fn send_bytes(&mut self, _msg: &[u8]) -> Result<(), TransportError> {
        if self.dead {
            return Err(broken("dead on arrival"));
        }
        if !self.fired.swap(true, Ordering::SeqCst) {
            self.handle
                .lock()
                .unwrap()
                .as_ref()
                .expect("cancel handle installed before the first send")
                .cancel();
        }
        Err(broken("socket closed by the cancel"))
    }

    fn max_payload(&self) -> usize {
        MAX_PAYLOAD
    }

    fn is_alive(&self) -> bool {
        !self.dead
    }

    fn close(&mut self) {}
}

/// A cancel that lands DURING the post-reconnect gap drain — one step
/// after the mid-factory window the test above closes — must be reported
/// as the caller-initiated close, not as the drain's
/// `Broken("transport broken during drain")`. Bindings map the two to
/// different kinds, so the wrong one surfaces a watchdog cancel as a
/// transport fault. The caller-initiated answer is `ExplicitClose` —
/// `Closed` is reserved for the wrapper's OWN `close()`/`Drop`.
#[test]
fn cancel_during_post_reconnect_drain_reports_explicit_close() {
    let handle_cell: Arc<Mutex<Option<Arc<dyn TransportCancel + Send + Sync>>>> =
        Arc::new(Mutex::new(None));
    let fired = Arc::new(AtomicBool::new(false));

    let cell = Arc::clone(&handle_cell);
    let fired_cl = Arc::clone(&fired);
    let factory = move || {
        Ok(DrainRaceInner {
            handle: Arc::clone(&cell),
            fired: Arc::clone(&fired_cl),
            dead: false,
        })
    };

    let policy = ReconnectPolicy::default()
        .with_max_attempts(Some(3))
        .with_backoff(BackoffStrategy::Constant(Duration::ZERO));
    let initial = DrainRaceInner {
        handle: Arc::new(Mutex::new(None)),
        fired: Arc::new(AtomicBool::new(false)),
        dead: true,
    };
    let mut managed =
        ManagedTransport::new(initial, factory, policy).expect("the policy validates");
    *handle_cell.lock().unwrap() = managed.cancel_handle();

    let result = managed.send_bytes(&[0x47; 188]);

    assert!(
        fired.load(Ordering::SeqCst),
        "test setup: the fresh inner's first drain send must have fired the cancel"
    );
    assert!(
        matches!(result, Err(TransportError::ExplicitClose)),
        "a cancel that landed mid-drain must surface as the caller-initiated close, got {result:?}"
    );
    assert!(
        !managed.is_alive(),
        "managed transport must latch closed after cancel"
    );
}

/// What a [`CancelAtSend`] does with a message.
#[derive(Clone, Copy)]
enum AtSend {
    /// The connection is lost: nothing is taken.
    Broken,
    /// Takes the message, and the cancel lands before the send returns.
    TakenThenCancelled,
    /// The cancel lands, and the send refuses the message as it returns.
    CancelledThenRefused,
}

/// An inner whose send takes or refuses the message as the wrapper's cancel
/// lands. It has no cancel handle of its own, so the cancel changes nothing
/// about what it answers.
struct CancelAtSend {
    handle: Arc<Mutex<Option<Arc<dyn TransportCancel + Send + Sync>>>>,
    wire: Arc<Mutex<Vec<Vec<u8>>>>,
    at_send: AtSend,
}

impl CancelAtSend {
    fn cancel(&self) {
        self.handle
            .lock()
            .unwrap()
            .as_ref()
            .expect("cancel handle installed before the first send")
            .cancel();
    }
}

impl Transport for CancelAtSend {
    fn send_bytes(&mut self, msg: &[u8]) -> Result<(), TransportError> {
        match self.at_send {
            AtSend::Broken => Err(broken("dead on arrival")),
            AtSend::TakenThenCancelled => {
                self.wire.lock().unwrap().push(msg.to_vec());
                self.cancel();
                Ok(())
            }
            AtSend::CancelledThenRefused => {
                self.cancel();
                Err(TransportError::Backpressure {
                    msg: "no room".into(),
                    errno_code: None,
                })
            }
        }
    }

    fn max_payload(&self) -> usize {
        MAX_PAYLOAD
    }

    fn is_alive(&self) -> bool {
        !matches!(self.at_send, AtSend::Broken)
    }

    fn close(&mut self) {}
}

/// A cancel that lands after the replacement took the whole replay does not
/// take the success back: the call that put the message on the wire answers
/// `Ok`, nothing is handed back to a caller who would send it again, and the
/// next call reports the cancel.
#[test]
fn a_cancel_after_a_completed_replay_keeps_the_ok() {
    let handle_cell: Arc<Mutex<Option<Arc<dyn TransportCancel + Send + Sync>>>> =
        Arc::new(Mutex::new(None));
    let wire = Arc::new(Mutex::new(Vec::new()));

    let factory = {
        let handle = Arc::clone(&handle_cell);
        let wire = Arc::clone(&wire);
        move || {
            Ok(CancelAtSend {
                handle: Arc::clone(&handle),
                wire: Arc::clone(&wire),
                at_send: AtSend::TakenThenCancelled,
            })
        }
    };
    let policy = ReconnectPolicy::default()
        .with_max_attempts(Some(3))
        .with_backoff(BackoffStrategy::Constant(Duration::ZERO));
    let initial = CancelAtSend {
        handle: Arc::new(Mutex::new(None)),
        wire: Arc::clone(&wire),
        at_send: AtSend::Broken,
    };
    let mut managed =
        ManagedTransport::new(initial, factory, policy).expect("the policy validates");
    *handle_cell.lock().unwrap() = managed.cancel_handle();
    let stats = managed.stats_handle();

    let result = managed.send_bytes(b"A");

    assert_eq!(
        *wire.lock().unwrap(),
        vec![b"A".to_vec()],
        "the row's precondition is not met: the replacement did not take the replay"
    );
    assert!(
        result.is_ok(),
        "the message is on the wire: the call keeps its success, got {result:?}"
    );
    assert_eq!(
        stats.stats().expect("gap lock not poisoned").gap_len,
        0,
        "nothing stays queued"
    );
    let next = managed.send_bytes(b"B");
    assert!(
        matches!(next, Err(TransportError::ExplicitClose)),
        "the next call reports the cancel, got {next:?}"
    );
    assert_eq!(
        *wire.lock().unwrap(),
        vec![b"A".to_vec()],
        "nothing is sent after the cancel"
    );
}

/// A direct send the connection refuses as the cancel lands took nothing:
/// the call reports the cancel, not a refusal that invites the same bytes
/// again.
#[test]
fn a_direct_send_refused_as_the_cancel_lands_reports_the_cancel() {
    let handle_cell: Arc<Mutex<Option<Arc<dyn TransportCancel + Send + Sync>>>> =
        Arc::new(Mutex::new(None));
    let wire = Arc::new(Mutex::new(Vec::new()));
    let factory_calls = Arc::new(AtomicU32::new(0));

    let factory = {
        let calls = Arc::clone(&factory_calls);
        move || -> Result<CancelAtSend, TransportError> {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(broken("no replacement"))
        }
    };
    let policy = ReconnectPolicy::default()
        .with_max_attempts(Some(3))
        .with_backoff(BackoffStrategy::Constant(Duration::ZERO));
    let initial = CancelAtSend {
        handle: Arc::clone(&handle_cell),
        wire: Arc::clone(&wire),
        at_send: AtSend::CancelledThenRefused,
    };
    let mut managed =
        ManagedTransport::new(initial, factory, policy).expect("the policy validates");
    *handle_cell.lock().unwrap() = managed.cancel_handle();
    let stats = managed.stats_handle();

    let result = managed.send_bytes(b"A");

    assert!(
        matches!(result, Err(TransportError::ExplicitClose)),
        "a refusal under the cancel is the cancel's to report, got {result:?}"
    );
    assert!(wire.lock().unwrap().is_empty(), "nothing was taken");
    assert_eq!(
        stats.stats().expect("gap lock not poisoned").gap_len,
        0,
        "the refused message is the caller's"
    );
    assert_eq!(
        factory_calls.load(Ordering::SeqCst),
        0,
        "a refusal starts no reconnect"
    );
    let next = managed.send_bytes(b"A");
    assert!(
        matches!(next, Err(TransportError::ExplicitClose)),
        "the next call reports the cancel as well, got {next:?}"
    );
}
