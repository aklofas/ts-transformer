//! A rebuild in progress ends at the wrapper's own end: `close()`, a
//! cancel and `Drop` cancel the slot the factory dials through. So does an
//! inner, or a dial, that reports the cancel of its own handle.
//!
//! The factory below stands in for a dial: it installs a wake handle into
//! the slot, parks until that handle fires, and reports `ExplicitClose`
//! when the slot was cancelled. Without the slot the wrapper's end cannot
//! reach it: `close()` joins a worker parked in the factory, and a Blocking
//! send waits in it on the caller's thread.
//!
//! Every wait is bounded. The park itself gives up after [`PARK_CEILING`],
//! so a regression fails at the bounds below instead of hanging.

use crate::common::{Gate, broken, wait_for};

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tst_core::transport::{Transport, TransportCancel, TransportError};
use tst_pipeline::{
    BackoffStrategy, FactoryCancel, ManagedTransport, ReconnectMode, ReconnectPolicy,
};

/// How long the factory is given to park.
const PARK_DEADLINE: Duration = Duration::from_secs(5);
/// The longest the factory parks when nothing wakes it.
const PARK_CEILING: Duration = Duration::from_secs(10);
/// How soon after the wrapper's end the rebuild must be over. The wake is
/// one slot cancel on the ending thread and returns in microseconds; the
/// bound leaves room for a loaded single core and still sits far below the
/// park ceiling a missing wake runs to.
const END_BOUND: Duration = Duration::from_millis(250);

/// The wake handle the factory installs: what closing a dialling socket
/// does to a dial.
struct GateCancel {
    fired: Arc<AtomicBool>,
    gate: Arc<Gate>,
}

impl TransportCancel for GateCancel {
    fn cancel(&self) {
        self.fired.store(true, Ordering::SeqCst);
        self.gate.open();
    }
    fn is_cancelled(&self) -> bool {
        self.fired.load(Ordering::SeqCst)
    }
}

/// An inner that breaks on its first send, so the first send starts a
/// rebuild.
struct BreaksAtOnce;

impl Transport for BreaksAtOnce {
    fn send_bytes(&mut self, _msg: &[u8]) -> Result<(), TransportError> {
        Err(broken("inner is down"))
    }
    fn max_payload(&self) -> usize {
        1316
    }
    fn is_alive(&self) -> bool {
        false
    }
    fn close(&mut self) {}
    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        None
    }
}

/// What the test reads of the parked factory.
#[derive(Clone, Default)]
struct Dial {
    parked: Arc<AtomicBool>,
    fired: Arc<AtomicBool>,
    returned: Arc<AtomicBool>,
    /// The gate of the dial in progress, for the cleanup.
    gate: Arc<Mutex<Option<Arc<Gate>>>>,
}

impl Dial {
    /// Open whatever gate is parked, so nothing outlives the test.
    fn release(&self) {
        if let Some(gate) = self.gate.lock().expect("not poisoned").as_ref() {
            gate.open();
        }
    }
}

/// A factory that dials the way a caller-mode SRT open does: refused at
/// once on a cancelled slot, otherwise its wake handle goes into the slot
/// for the length of the park, and a failure under a cancelled slot is the
/// cancel.
fn parking_factory(
    slot: Arc<FactoryCancel>,
    dial: Dial,
) -> impl Fn() -> Result<BreaksAtOnce, TransportError> + Send + Sync + 'static {
    move || {
        if slot.is_cancelled() {
            return Err(TransportError::ExplicitClose);
        }
        let gate = Arc::new(Gate::new());
        *dial.gate.lock().expect("not poisoned") = Some(Arc::clone(&gate));
        slot.install(Arc::new(GateCancel {
            fired: Arc::clone(&dial.fired),
            gate: Arc::clone(&gate),
        }));
        dial.parked.store(true, Ordering::SeqCst);
        gate.wait_at_most(PARK_CEILING);
        slot.clear();
        dial.returned.store(true, Ordering::SeqCst);
        if slot.is_cancelled() {
            Err(TransportError::ExplicitClose)
        } else {
            Err(broken("dial timed out"))
        }
    }
}

fn policy(mode: ReconnectMode) -> ReconnectPolicy {
    ReconnectPolicy::default()
        .with_max_attempts(Some(1))
        // Near-zero: the rebuild under test starts at once.
        .with_backoff(BackoffStrategy::Constant(Duration::from_millis(1)))
        .with_gap_buffer_capacity(64)
        .with_mode(mode)
}

fn wrapper(mode: ReconnectMode, dial: &Dial) -> ManagedTransport<BreaksAtOnce> {
    let slot = Arc::new(FactoryCancel::new());
    ManagedTransport::new_with_factory_cancel(
        BreaksAtOnce,
        parking_factory(Arc::clone(&slot), dial.clone()),
        policy(mode),
        slot,
    )
    .expect("the policy validates")
}

/// Run `end` on its own thread and report how long it took, or `None` when
/// it did not return within the park ceiling.
fn timed(end: impl FnOnce() + Send + 'static) -> Option<Duration> {
    let started = Instant::now();
    let handle = std::thread::spawn(end);
    if !wait_for(PARK_CEILING, || handle.is_finished()) {
        return None;
    }
    if let Err(panic) = handle.join() {
        std::panic::resume_unwind(panic);
    }
    Some(started.elapsed())
}

/// `close()` joins the Background worker; the worker must first come back
/// from the factory, which only the slot's cancel can wake.
#[test]
fn close_ends_a_background_redial_in_progress() {
    let dial = Dial::default();
    let mut managed = wrapper(ReconnectMode::Background, &dial);
    managed
        .send_bytes(b"x")
        .expect("background mode queues the send");
    assert!(
        wait_for(PARK_DEADLINE, || dial.parked.load(Ordering::SeqCst)),
        "the worker never reached the factory"
    );

    let took = timed(move || managed.close());
    dial.release();

    let took = took.expect("close() did not return within the park ceiling");
    assert!(
        took < END_BOUND,
        "close() took {took:?}, the bound is {END_BOUND:?}"
    );
    assert!(
        dial.fired.load(Ordering::SeqCst),
        "the factory's dial was never cancelled"
    );
}

/// In Blocking mode the rebuild runs inside the caller's send; the managed
/// cancel ends it there with the cancel's error.
#[test]
fn a_cancel_ends_a_blocking_redial_on_the_callers_thread() {
    let dial = Dial::default();
    let mut managed = wrapper(ReconnectMode::Blocking, &dial);
    let cancel = managed
        .cancel_handle()
        .expect("managed always hands out a cancel handle");
    let (tx, rx) = std::sync::mpsc::channel();
    let sender = std::thread::spawn(move || {
        let result = managed.send_bytes(b"x");
        let _ = tx.send((result, Instant::now()));
    });
    assert!(
        wait_for(PARK_DEADLINE, || dial.parked.load(Ordering::SeqCst)),
        "the send never reached the factory"
    );

    let fired_at = Instant::now();
    cancel.cancel();
    let outcome = rx.recv_timeout(PARK_CEILING);
    dial.release();
    let _ = sender.join();

    let (result, returned_at) = outcome.expect("the send did not return within the park ceiling");
    let took = returned_at.duration_since(fired_at);
    assert_eq!(result, Err(TransportError::ExplicitClose));
    assert!(
        took < END_BOUND,
        "the send returned {took:?} after the cancel, the bound is {END_BOUND:?}"
    );
}

/// `Drop` never blocks, so it cannot join: the factory must still be woken,
/// or the detached worker stays parked in it.
#[test]
fn drop_ends_a_background_redial_in_progress() {
    let dial = Dial::default();
    let mut managed = wrapper(ReconnectMode::Background, &dial);
    managed
        .send_bytes(b"x")
        .expect("background mode queues the send");
    assert!(
        wait_for(PARK_DEADLINE, || dial.parked.load(Ordering::SeqCst)),
        "the worker never reached the factory"
    );

    let dropped_at = Instant::now();
    drop(managed);
    let woken = wait_for(END_BOUND, || dial.returned.load(Ordering::SeqCst));
    let took = dropped_at.elapsed();
    dial.release();

    assert!(
        woken,
        "the factory was still parked {took:?} after the drop, the bound is {END_BOUND:?}"
    );
    assert!(
        dial.fired.load(Ordering::SeqCst),
        "the factory's dial was never cancelled"
    );
}

/// An inner that sends nothing: it breaks, or once its own handle was
/// cancelled from outside the wrapper, reports that (`ExplicitClose`).
struct Fails {
    cancelled: bool,
}

impl Transport for Fails {
    fn send_bytes(&mut self, _msg: &[u8]) -> Result<(), TransportError> {
        if self.cancelled {
            Err(TransportError::ExplicitClose)
        } else {
            Err(broken("inner is down"))
        }
    }
    fn max_payload(&self) -> usize {
        1316
    }
    fn is_alive(&self) -> bool {
        false
    }
    fn close(&mut self) {}
    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        None
    }
}

/// What the test reads of the factory's calls.
#[derive(Clone, Default)]
struct Calls {
    made: Arc<AtomicU32>,
    returned: Arc<AtomicBool>,
}

/// A factory that answers every call with `answer`.
fn answering(
    calls: Calls,
    answer: fn() -> Result<Fails, TransportError>,
) -> impl Fn() -> Result<Fails, TransportError> + Send + Sync + 'static {
    move || {
        calls.made.fetch_add(1, Ordering::SeqCst);
        let r = answer();
        calls.returned.store(true, Ordering::SeqCst);
        r
    }
}

fn managed_over(
    first: Fails,
    calls: &Calls,
    answer: fn() -> Result<Fails, TransportError>,
    mode: ReconnectMode,
    slot: &Arc<FactoryCancel>,
) -> ManagedTransport<Fails> {
    ManagedTransport::new_with_factory_cancel(
        first,
        answering(calls.clone(), answer),
        policy(mode),
        Arc::clone(slot),
    )
    .expect("the policy validates")
}

/// A Blocking send whose inner reports its own cancel ends the wrapper as
/// its cancel does, the factory's slot included: no re-dial starts.
#[test]
fn an_inner_cancelled_through_its_own_handle_cancels_the_factory_slot() {
    let slot = Arc::new(FactoryCancel::new());
    let calls = Calls::default();
    let mut managed = managed_over(
        Fails { cancelled: true },
        &calls,
        || Ok(Fails { cancelled: false }),
        ReconnectMode::Blocking,
        &slot,
    );
    assert_eq!(managed.send_bytes(b"x"), Err(TransportError::ExplicitClose));
    assert!(slot.is_cancelled(), "the factory's slot was not cancelled");
    assert_eq!(calls.made.load(Ordering::SeqCst), 0, "a re-dial started");
}

/// Waits for the worker's one factory call to return, then for the
/// factory's slot to read cancelled: whether it did within [`END_BOUND`].
fn the_worker_cancels_the_slot(calls: &Calls, slot: &FactoryCancel) -> bool {
    assert!(
        wait_for(PARK_DEADLINE, || calls.returned.load(Ordering::SeqCst)),
        "the worker never called the factory"
    );
    wait_for(END_BOUND, || slot.is_cancelled())
}

/// The Background worker's dial reports the cancel of the dialling
/// socket's own handle (the slot untouched): the worker ends the wrapper,
/// the factory's slot included.
#[test]
fn a_background_dial_cancelled_through_its_own_handle_cancels_the_factory_slot() {
    let slot = Arc::new(FactoryCancel::new());
    let calls = Calls::default();
    let mut managed = managed_over(
        Fails { cancelled: false },
        &calls,
        || Err(TransportError::ExplicitClose),
        ReconnectMode::Background,
        &slot,
    );
    managed
        .send_bytes(b"x")
        .expect("background mode queues the send");
    assert!(
        the_worker_cancels_the_slot(&calls, &slot),
        "the factory's slot was not cancelled {END_BOUND:?} after the dial's cancel"
    );
    assert_eq!(managed.send_bytes(b"y"), Err(TransportError::ExplicitClose));
    assert_eq!(calls.made.load(Ordering::SeqCst), 1, "dials made");
}

/// The Background worker's new inner reports the cancel of its own handle
/// at the drain's first send: the worker ends the wrapper, the factory's
/// slot included.
#[test]
fn a_background_drain_into_an_inner_cancelled_through_its_own_handle_cancels_the_factory_slot() {
    let slot = Arc::new(FactoryCancel::new());
    let calls = Calls::default();
    let mut managed = managed_over(
        Fails { cancelled: false },
        &calls,
        || Ok(Fails { cancelled: true }),
        ReconnectMode::Background,
        &slot,
    );
    managed
        .send_bytes(b"x")
        .expect("background mode queues the send");
    assert!(
        the_worker_cancels_the_slot(&calls, &slot),
        "the factory's slot was not cancelled {END_BOUND:?} after the drain's cancel"
    );
    assert_eq!(managed.send_bytes(b"y"), Err(TransportError::ExplicitClose));
    assert_eq!(calls.made.load(Ordering::SeqCst), 1, "dials made");
}
