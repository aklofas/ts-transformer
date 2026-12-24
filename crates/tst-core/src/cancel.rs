//! Cancellation primitives: [`FlagCancel`] (a shared flag), [`ResourceCancel`]
//! (one fixed resource handle plus its closer) and [`CancelSlot`] (whichever
//! handle is currently able to unblock a worker).
//!
//! **Stability: Stable** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
//! That tier is the module's; [`CancelSlot`] is the one item that diverges
//! from it and is **Provisional**, as its own docs and the table's `cancel`
//! row both record.
//!
//! [`ResourceCancel`] wraps an integer resource handle (tst-srt's
//! `SRTSOCKET`) plus a caller-supplied closer closure. Calling `cancel()`
//! from any thread atomically swaps the handle to a sentinel and invokes
//! the closer exactly once. Subsequent `cancel()` calls are no-ops.
//!
//! It is used by `srt::Socket` and `srt::Listener` so a thread parked in
//! `srt_sendmsg` / `srt_recvmsg` / `srt_accept` can be woken from
//! another thread by closing the underlying SRT handle. Per libsrt's
//! semantics, closing a socket that another thread is parked on causes
//! the parked syscall to return with an error (`SRT_ECONNLOST` or
//! similar) — `Socket::send` / `Socket::recv` report `ConnectionBroken`,
//! and `SrtTransport` turns that into `TransportError::ExplicitClose` when
//! its own handle has fired (the normative table in
//! [`crate::transport`]).
//!
//! [`CancelSlot`] (std-only) generalizes that to a *replaceable* target:
//! a worker publishes the handle that can wake its current blocking call
//! and clears it afterwards, while a canceller fires whatever is installed
//! and latches so a late publish cancels itself.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::time::Duration;
use portable_atomic::{AtomicBool, AtomicI64, Ordering};

/// Standard cancel-poll interval of the flag-polled socket transports (UDP,
/// TCP and RTP).
/// Receivers/senders set this as the socket read/write timeout so that
/// close/cancel flags get checked at most this often during a blocking call.
pub const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Poll interval for a non-blocking `accept()` loop (e.g.
/// `tst_tcp::listener::TcpListener::accept_blocking`) — shorter than
/// [`CANCEL_POLL_INTERVAL`] on purpose. Unlike a parked `recv`/`send`, whose
/// cadence comes from `SO_RCVTIMEO`/`SO_SNDTIMEO` (the OS wakes the thread
/// the instant data/window is available, so the *timeout* value only bounds
/// the cancel-check latency, not the data latency), a non-blocking `accept()`
/// loop has no such wakeup: every connection that lands has to wait out the
/// current sleep before the next `accept()` attempt notices it. At
/// `CANCEL_POLL_INTERVAL` (100 ms) that put up to ~100 ms of latency on
/// every accept, tight enough to occasionally blow a caller's own ~100 ms
/// I/O deadline (observed: a TLS handshake's first write).
/// 5 ms keeps an idle listener's wakeup cost negligible (200 Hz) while
/// cutting worst-case accept latency 20×; a cancel is still observed within
/// one tick either way.
pub const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Sentinel stored in the atomic once cancel has run. Picked as `i64::MIN`
/// because libsrt's `SRTSOCKET` (= `c_int`) cannot legally take this value
/// (and even libsrt's own `SRT_INVALID_SOCK = -1` won't collide).
const CANCELLED: i64 = i64::MIN;

/// Type-erased closer the handle invokes on its first `cancel()` call.
type Closer = Box<dyn Fn(i64) + Send + Sync>;

/// A cancel handle that is a shared flag: [`cancel`](Self::cancel) sets it
/// and the owner polls it. For transports whose blocking calls wake on a
/// socket timeout ([`CANCEL_POLL_INTERVAL`]) or a runtime `select!` — UDP,
/// RIST, the RTP sockets, the RTSP client and server — and for binding
/// objects that have nothing to wake.
///
/// `Clone` shares the flag: every clone reads and sets the same one.
/// `cancel()` is a single lock-free atomic store (`Release`) on every target
/// with native atomics, so it is safe to call from a signal handler;
/// `is_cancelled()` is an `Acquire` load.
///
/// The flag records the CALLER's intent and is deliberately separate from
/// any liveness flag the owner keeps: an owner also goes dead on `close()`,
/// a peer EOF or a wire failure, and the bindings tell "the caller closed
/// it" from "the stream ended" by reading this flag alone.
#[derive(Clone, Debug, Default)]
pub struct FlagCancel(Arc<AtomicBool>);

impl FlagCancel {
    /// A clear flag.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the flag. Idempotent.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// `true` once [`cancel`](Self::cancel) has run on this handle or any
    /// clone of it.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl crate::transport::TransportCancel for FlagCancel {
    fn cancel(&self) {
        FlagCancel::cancel(self);
    }
    fn is_cancelled(&self) -> bool {
        FlagCancel::is_cancelled(self)
    }
}

/// Thread-safe one-shot socket-close primitive.
///
/// Construct via `Socket::cancel_handle()` / `Listener::cancel_handle()`
/// (or the test-only `ResourceCancel::new`). Clone freely — every clone
/// shares the same atomic state, so calling `cancel()` on any clone
/// fires the closer exactly once.
#[derive(Clone)]
pub struct ResourceCancel {
    state: Arc<State>,
}

struct State {
    handle: AtomicI64,
    closer: Closer,
    /// The CALLER-visible cancel latch, deliberately separate from the
    /// `handle` sentinel.
    ///
    /// The sentinel says "the closer has run, or the thread that claimed the
    /// handle is about to run it", which happens on the owner's internal
    /// teardown too — `Socket::drop`, and every transport error
    /// path that retires its socket. `is_cancelled()` must mean "a CALLER
    /// cancelled", never "this socket is dead": the bindings choose between
    /// "caller closed" and "stream ended" from exactly this bit, so reading
    /// the sentinel turned every peer disconnect into a reported caller
    /// close (`TST_E_CLOSED` instead of `TST_E_END_OF_STREAM`).
    cancelled: AtomicBool,
}

impl ResourceCancel {
    /// Build a handle. The closer is invoked at most once, with the
    /// handle value passed in here. Public so callers outside the `srt`
    /// module (e.g. test mocks) can construct one; production code uses
    /// `Socket::cancel_handle()` / `Listener::cancel_handle()`.
    pub fn new<F>(handle: i64, closer: F) -> Self
    where
        F: Fn(i64) + Send + Sync + 'static,
    {
        Self {
            state: Arc::new(State {
                handle: AtomicI64::new(handle),
                closer: Box::new(closer),
                cancelled: AtomicBool::new(false),
            }),
        }
    }

    /// Trigger the closer if it hasn't already run, and latch
    /// [`Self::is_cancelled`] — the CALLER-initiated path.
    ///
    /// Idempotent: extra calls (including from other threads) are no-ops.
    /// The closer always runs to completion on the thread that wins the
    /// atomic swap.
    pub fn cancel(&self) {
        // Claim, latch, close, in this order.
        //
        // The claim comes before the latch: a thread that polls
        // `is_cancelled()` may close the moment it reads `true`, and must
        // find the handle taken. Otherwise it would run the closer, which
        // can block (an SRT close waits out its linger), in this thread's
        // place.
        //
        // The latch comes before the closer: the closer unblocks a parked
        // call on another thread, and that thread's next act is to ask
        // `is_cancelled()` whether what it saw was caller-initiated.
        let claimed = self.claim();
        #[cfg(test)]
        pause_point::run();
        self.state.cancelled.store(true, Ordering::Release);
        if let Some(handle) = claimed {
            (self.state.closer)(handle);
        }
    }

    /// Trigger the closer WITHOUT latching [`Self::is_cancelled`] — the
    /// owner's internal teardown path.
    ///
    /// For `Socket`/`Listener` `Drop` and the transport error paths that
    /// retire a dead socket: the libsrt handle must still be closed and any
    /// parked call still woken, but no caller asked for this, so the
    /// caller-visible latch must stay clear. Using [`Self::cancel`] here
    /// makes a peer disconnect indistinguishable from a caller cancel and
    /// mislabels the stream's end in every binding.
    pub fn close_without_cancel(&self) {
        if let Some(handle) = self.claim() {
            (self.state.closer)(handle);
        }
    }

    /// Swap in the sentinel. The one caller that gets the handle runs the
    /// closer on it.
    fn claim(&self) -> Option<i64> {
        let prev = self.state.handle.swap(CANCELLED, Ordering::AcqRel);
        (prev != CANCELLED).then_some(prev)
    }

    /// Returns `true` once [`Self::cancel`] has been called on this handle
    /// (or any clone of it). Advisory — the underlying socket close may not
    /// have completed yet on another thread.
    ///
    /// A teardown through [`Self::close_without_cancel`] does NOT set this,
    /// and neither does a peer disconnect: this is the caller's intent, not
    /// the socket's liveness.
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    /// `true` once the handle is claimed by any path (caller cancel OR owner
    /// teardown). Crate-internal: the sentinel is an implementation detail,
    /// `is_cancelled()` is the contract.
    #[cfg(test)]
    fn handle_is_claimed(&self) -> bool {
        self.state.handle.load(Ordering::Acquire) == CANCELLED
    }
}

/// A `ResourceCancel` is itself a [`TransportCancel`](crate::transport::TransportCancel):
/// this lets a `Listener`'s handle (the cross-thread wake for a parked
/// `accept()`) be installed wherever a `dyn TransportCancel` is expected —
/// notably a managed receiver's reconnect-factory cancel slot.
impl crate::transport::TransportCancel for ResourceCancel {
    fn cancel(&self) {
        ResourceCancel::cancel(self);
    }
    fn is_cancelled(&self) -> bool {
        ResourceCancel::is_cancelled(self)
    }
}

impl core::fmt::Debug for ResourceCancel {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ResourceCancel")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// A latched, replaceable cancel target.
///
/// **Stability: Provisional** — see the
/// [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
///
/// Where [`ResourceCancel`] wraps *one* fixed handle, a `CancelSlot` holds
/// *whichever* [`TransportCancel`](crate::transport::TransportCancel) can
/// currently unblock a worker — a thing that changes as the worker moves
/// from one blocking call to the next. A producer publishes the current one
/// with [`install`](Self::install) before it blocks and drops it with
/// [`clear`](Self::clear) after; a canceller calls [`cancel`](Self::cancel),
/// which latches and fires whatever is installed. The library's own fire
/// (a wrapper ending itself) is [`wake`](Self::wake), which fires the
/// target's [`TransportCancel::wake`](crate::transport::TransportCancel::wake)
/// and keeps the target, so a caller's cancel after it still reaches it.
///
/// The latch is what closes the publish/cancel race: an `install` that lands
/// *after* the cancel fires its target immediately rather than parking a
/// worker nobody can reach any more (its `cancel` after a `cancel`, its
/// `wake` after only a `wake`). [`is_cancelled`](Self::is_cancelled)
/// lets a worker that came back from a blocking call tell "cancelled by us"
/// from "the transport faulted".
///
/// Targets are always fired **outside** the internal lock, so a target may
/// re-enter the slot (e.g. read `is_cancelled`) without deadlocking.
///
/// `std`-only: it holds a `std::sync::Mutex`.
#[cfg(feature = "std")]
#[derive(Default)]
pub struct CancelSlot {
    state: std::sync::Mutex<CancelSlotState>,
}

#[cfg(feature = "std")]
#[derive(Default)]
struct CancelSlotState {
    cancelled: bool,
    /// [`CancelSlot::cancel`] ran (not only [`CancelSlot::wake`]).
    by_caller: bool,
    handle: Option<Arc<dyn crate::transport::TransportCancel + Send + Sync>>,
}

#[cfg(feature = "std")]
impl CancelSlot {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish the target that can wake the producer's current blocking
    /// call. Fires its `cancel` at once if [`cancel`](Self::cancel) already
    /// ran; after only a [`wake`](Self::wake), keeps it and fires its
    /// `wake`.
    pub fn install(&self, handle: Arc<dyn crate::transport::TransportCancel + Send + Sync>) {
        let (cancel_now, wake_now) = {
            let mut s = self.lock();
            if s.by_caller {
                (true, false)
            } else {
                s.handle = Some(Arc::clone(&handle));
                (false, s.cancelled)
            }
        };
        // Outside the lock: the handle may close a socket.
        if cancel_now {
            handle.cancel();
        } else if wake_now {
            handle.wake();
        }
    }

    /// Forget the installed target (the blocking call returned).
    pub fn clear(&self) {
        self.lock().handle = None;
    }

    /// Latch cancelled and fire the installed target's `cancel`, if any:
    /// the caller's cancel.
    pub fn cancel(&self) {
        let handle = {
            let mut s = self.lock();
            s.cancelled = true;
            s.by_caller = true;
            s.handle.take()
        };
        if let Some(h) = handle {
            h.cancel();
        }
    }

    /// Latch cancelled and fire the installed target's
    /// [`TransportCancel::wake`](crate::transport::TransportCancel::wake),
    /// if any: the library's own fire. The target stays installed, so a
    /// later [`cancel`](Self::cancel) still reaches it.
    pub fn wake(&self) {
        let handle = {
            let mut s = self.lock();
            s.cancelled = true;
            s.handle.clone()
        };
        if let Some(h) = handle {
            h.wake();
        }
    }

    /// `true` once [`cancel`](Self::cancel) or [`wake`](Self::wake) has run.
    /// A producer checks this before it starts work (skip the whole attempt)
    /// and after its blocking call returns with an error (report a close,
    /// not a transport fault).
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.lock().cancelled
    }

    // Recover on poison: the state is two plain fields, never left
    // half-updated by a panic; cancel is best-effort by contract.
    fn lock(&self) -> std::sync::MutexGuard<'_, CancelSlotState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A test's pause point inside [`ResourceCancel::cancel`], between its claim
/// of the handle and its latch. Per thread, and taken before it runs.
#[cfg(test)]
mod pause_point {
    use alloc::boxed::Box;
    use core::cell::Cell;

    type Pause = Box<dyn FnOnce()>;

    std::thread_local! {
        static PAUSE: Cell<Option<Pause>> = const { Cell::new(None) };
    }

    /// Runs `f` at the calling thread's next `cancel()`.
    pub(super) fn arm(f: impl FnOnce() + 'static) {
        PAUSE.with(|p| p.set(Some(Box::new(f))));
    }

    pub(super) fn run() {
        // A `cancel()` made while the thread's locals are destroyed finds none.
        if let Ok(Some(f)) = PAUSE.try_with(Cell::take) {
            f();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_prelude::*;

    /// Construct a ResourceCancel around an integer "handle" using a stub
    /// closer that records its calls. Verifies idempotence: the closer
    /// runs at most once across any number of cancel() calls (including
    /// concurrent ones).
    #[test]
    fn cancel_runs_closer_once_across_many_calls() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let calls = std::sync::Arc::new(AtomicU32::new(0));
        let calls_cl = calls.clone();
        let h = ResourceCancel::new(42, move |handle| {
            assert_eq!(handle, 42);
            calls_cl.fetch_add(1, Ordering::SeqCst);
        });

        h.cancel();
        h.cancel();
        h.cancel();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cancel_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ResourceCancel>();
    }

    #[test]
    fn cancel_concurrent_runs_closer_once() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicU32, Ordering};
        let calls = std::sync::Arc::new(AtomicU32::new(0));
        let calls_cl = calls.clone();
        let h = std::sync::Arc::new(ResourceCancel::new(7, move |handle| {
            // Verify the closer receives the original handle value, not the
            // CANCELLED sentinel. Catches a future bug where someone might
            // "fix" cancel() to pass CANCELLED instead of prev.
            assert_eq!(handle, 7);
            calls_cl.fetch_add(1, Ordering::SeqCst);
        }));
        let barrier = std::sync::Arc::new(Barrier::new(16));

        let mut threads = Vec::new();
        for _ in 0..16 {
            let h2 = h.clone();
            let b2 = barrier.clone();
            threads.push(std::thread::spawn(move || {
                b2.wait();
                h2.cancel();
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn is_cancelled_flips_after_cancel() {
        let h = ResourceCancel::new(1, |_| {});
        assert!(!h.is_cancelled());
        h.cancel();
        assert!(h.is_cancelled());
    }

    /// The owner's teardown path closes and wakes WITHOUT latching
    /// the caller-visible latch.
    ///
    /// `Socket::drop` fires the handle, and `SrtTransport` drops its socket
    /// on every peer-break path — so if teardown latched `is_cancelled()`, a
    /// peer disconnect would be indistinguishable from a caller cancel and
    /// every clean SRT end-of-stream would be reported as a caller close.
    #[test]
    fn close_without_cancel_runs_the_closer_but_does_not_latch() {
        use core::sync::atomic::AtomicU32;
        let runs = alloc::sync::Arc::new(AtomicU32::new(0));
        let r = runs.clone();
        let h = ResourceCancel::new(5, move |handle| {
            assert_eq!(handle, 5);
            r.fetch_add(1, Ordering::SeqCst);
        });

        h.close_without_cancel();
        assert_eq!(runs.load(Ordering::SeqCst), 1, "the closer must still run");
        assert!(h.handle_is_claimed(), "the sentinel is set either way");
        assert!(
            !h.is_cancelled(),
            "owner teardown is not a caller cancel — this bit decides \
             END_OF_STREAM vs CLOSED in every binding"
        );

        // And a later caller cancel still latches, even though the closer
        // has already run (it will not run twice).
        h.cancel();
        assert!(h.is_cancelled());
        assert_eq!(runs.load(Ordering::SeqCst), 1, "the closer runs once");
    }

    /// An owner that closes the moment it reads the latch finds the handle
    /// claimed: the closer, which can block for as long as a socket lingers,
    /// runs on the thread that cancelled.
    #[test]
    fn a_close_made_once_the_latch_reads_set_never_runs_the_closer() {
        use std::sync::{Mutex, mpsc};
        use std::thread;
        let ran_on = Arc::new(Mutex::new(Vec::new()));
        let h = ResourceCancel::new(9, {
            let ran_on = ran_on.clone();
            move |_| ran_on.lock().unwrap().push(thread::current().id())
        });

        let (closed_tx, closed_rx) = mpsc::channel();
        let owner = thread::spawn({
            let h = h.clone();
            move || {
                while !h.is_cancelled() {
                    thread::yield_now();
                }
                h.close_without_cancel();
                let _ = closed_tx.send(());
            }
        });
        // A latch that shows before the claim lets the owner in: wait for its
        // close, so that such an order fails every time.
        pause_point::arm({
            let h = h.clone();
            move || {
                if h.is_cancelled() {
                    closed_rx.recv().expect("the owner closes");
                }
            }
        });
        h.cancel();
        assert!(h.is_cancelled(), "or the owner would never close");
        owner.join().unwrap();

        assert_eq!(
            *ran_on.lock().unwrap(),
            [thread::current().id()],
            "the closer runs once, on the thread that cancelled"
        );
    }

    /// The closer is what wakes a parked call, and that call then asks
    /// whether a caller cancelled.
    #[test]
    fn a_thread_woken_by_a_cancels_close_reads_the_latch() {
        use std::sync::{Mutex, mpsc};
        let (wake_tx, wake_rx) = mpsc::channel();
        let (read_tx, read_rx) = mpsc::channel();
        let read_rx = Mutex::new(read_rx);
        let read_in_closer = Arc::new(Mutex::new(None));
        let h = ResourceCancel::new(11, {
            let read_in_closer = read_in_closer.clone();
            move |_| {
                wake_tx.send(()).unwrap();
                // The closer does not return before the woken thread has read.
                *read_in_closer.lock().unwrap() = read_rx.lock().unwrap().recv().ok();
            }
        });
        let parked = std::thread::spawn({
            let h = h.clone();
            move || {
                wake_rx.recv().unwrap();
                read_tx.send(h.is_cancelled()).unwrap();
            }
        });
        h.cancel();
        parked.join().unwrap();
        assert_eq!(*read_in_closer.lock().unwrap(), Some(true));
    }

    /// An owner's close between a cancel's claim and its latch closes
    /// nothing and latches nothing; the cancel then does both.
    #[test]
    fn an_owners_close_inside_a_cancel_leaves_the_close_to_the_cancel() {
        use core::sync::atomic::AtomicU32;
        let runs = Arc::new(AtomicU32::new(0));
        let h = ResourceCancel::new(13, {
            let runs = runs.clone();
            move |handle| {
                assert_eq!(handle, 13);
                runs.fetch_add(1, Ordering::SeqCst);
            }
        });
        let inside = Arc::new(AtomicU32::new(u32::MAX));
        pause_point::arm({
            let (h, runs, inside) = (h.clone(), runs.clone(), inside.clone());
            move || {
                assert!(
                    !h.is_cancelled(),
                    "the cancel shows too early: the latch comes after the claim and this pause"
                );
                h.close_without_cancel();
                inside.store(runs.load(Ordering::SeqCst), Ordering::SeqCst);
            }
        });
        h.cancel();
        assert_eq!(
            inside.load(Ordering::SeqCst),
            0,
            "the owner's close found the handle claimed"
        );
        assert!(h.is_cancelled());
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// `is_cancelled` is part of the `TransportCancel` object contract,
    /// reachable through the trait object every binding and managed wrapper
    /// holds — not only through the inherent method. Pinned via the trait
    /// path so a missing trait method is a compile failure here.
    #[test]
    fn is_cancelled_is_reachable_through_the_trait_object() {
        use crate::transport::TransportCancel;
        let h = ResourceCancel::new(3, |_| {});
        let dyn_h: &dyn TransportCancel = &h;
        assert!(!dyn_h.is_cancelled());
        dyn_h.cancel();
        assert!(
            dyn_h.is_cancelled(),
            "the trait view must read the same latch as the inherent method"
        );
    }
}

#[cfg(all(test, feature = "std"))]
mod cancel_slot_tests {
    use super::CancelSlot;
    use crate::transport::TransportCancel;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    /// Cancel target that counts its firings, so a test can pin "exactly
    /// once" rather than merely "at least once".
    struct Flag(AtomicU32);

    impl Flag {
        fn new() -> Self {
            Self(AtomicU32::new(0))
        }

        fn fired(&self) -> u32 {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl TransportCancel for Flag {
        fn cancel(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::SeqCst) > 0
        }
    }

    /// The race the slot exists to close: the cancel lands between the
    /// producer's bind and its install. Installing into an already-cancelled
    /// slot fires at once — and does not retain the target, so a later
    /// `cancel()` cannot fire it a second time.
    #[test]
    fn install_after_cancel_fires_immediately_and_is_not_retained() {
        let slot = CancelSlot::new();
        slot.cancel();
        assert!(slot.is_cancelled());

        let target = Arc::new(Flag::new());
        slot.install(target.clone());
        assert_eq!(
            target.fired(),
            1,
            "install() into a cancelled slot did not fire the target"
        );

        slot.cancel();
        assert_eq!(
            target.fired(),
            1,
            "a target fired by install() must not be retained by the slot"
        );
    }

    #[test]
    fn cancel_fires_installed_target_once_and_latches() {
        let slot = CancelSlot::new();
        let target = Arc::new(Flag::new());
        slot.install(target.clone());
        assert!(!slot.is_cancelled());

        slot.cancel();
        assert_eq!(target.fired(), 1);
        assert!(slot.is_cancelled(), "cancel() must latch");

        slot.cancel();
        assert_eq!(
            target.fired(),
            1,
            "the target is taken on the first cancel, so extra cancels fire nothing"
        );
    }

    /// Cancel target that counts its cancels and its wakes apart.
    #[derive(Default)]
    struct Fires {
        cancels: AtomicU32,
        wakes: AtomicU32,
    }

    impl Fires {
        fn counts(&self) -> (u32, u32) {
            (
                self.cancels.load(Ordering::SeqCst),
                self.wakes.load(Ordering::SeqCst),
            )
        }
    }

    impl TransportCancel for Fires {
        fn cancel(&self) {
            self.cancels.fetch_add(1, Ordering::SeqCst);
        }
        fn wake(&self) {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
        fn is_cancelled(&self) -> bool {
            self.counts() != (0, 0)
        }
    }

    /// `wake` latches and fires the target's `wake`, not its `cancel`, and
    /// keeps the target: the caller's cancel after it still reaches it.
    #[test]
    fn wake_fires_the_targets_wake_and_keeps_it_for_a_later_cancel() {
        let slot = CancelSlot::new();
        let target = Arc::new(Fires::default());
        slot.install(target.clone());

        slot.wake();
        assert_eq!(target.counts(), (0, 1), "(cancels, wakes) after wake()");
        assert!(slot.is_cancelled(), "wake() must latch");

        slot.cancel();
        assert_eq!(target.counts(), (1, 1), "(cancels, wakes) after cancel()");
    }

    /// An install after only a `wake` fires the target's `wake` and keeps
    /// it; an install after a `cancel` fires its `cancel`, also when a
    /// `wake` came first.
    #[test]
    fn install_after_a_wake_fires_wake_and_after_a_cancel_fires_cancel() {
        let slot = CancelSlot::new();
        slot.wake();
        let woken = Arc::new(Fires::default());
        slot.install(woken.clone());
        assert_eq!(woken.counts(), (0, 1), "install after wake()");
        slot.cancel();
        assert_eq!(woken.counts(), (1, 1), "the woken target is kept");

        let late = Arc::new(Fires::default());
        slot.install(late.clone());
        assert_eq!(late.counts(), (1, 0), "install after wake() then cancel()");
        slot.cancel();
        assert_eq!(
            late.counts(),
            (1, 0),
            "a target fired by install() is not kept"
        );
    }

    #[test]
    fn clear_forgets_target_so_cancel_fires_nothing() {
        let slot = CancelSlot::new();
        let target = Arc::new(Flag::new());
        slot.install(target.clone());
        slot.clear();

        slot.cancel();
        assert_eq!(target.fired(), 0, "a cleared target must not fire");
        assert!(slot.is_cancelled(), "clear() must not un-latch a cancel");
    }

    #[test]
    fn install_replaces_previous_target() {
        let slot = CancelSlot::new();
        let first = Arc::new(Flag::new());
        let second = Arc::new(Flag::new());
        slot.install(first.clone());
        slot.install(second.clone());

        slot.cancel();
        assert_eq!(first.fired(), 0, "the replaced target must not fire");
        assert_eq!(second.fired(), 1);
    }

    /// A target that calls back into the slot must not deadlock: `cancel()`
    /// and `install()` fire targets OUTSIDE the slot mutex. Pinned because
    /// a "simplification" that fired under the guard would hang here rather
    /// than fail visibly.
    #[test]
    fn target_may_reenter_is_cancelled_without_deadlock() {
        struct Reenter(Arc<CancelSlot>, AtomicBool);

        impl TransportCancel for Reenter {
            fn cancel(&self) {
                assert!(
                    self.0.is_cancelled(),
                    "the latch must be visible to a target firing from cancel()"
                );
                self.1.store(true, Ordering::SeqCst);
            }
            fn is_cancelled(&self) -> bool {
                self.1.load(Ordering::SeqCst)
            }
        }

        let slot = Arc::new(CancelSlot::new());
        let target = Arc::new(Reenter(Arc::clone(&slot), AtomicBool::new(false)));
        slot.install(target.clone());

        slot.cancel(); // would deadlock if the target fired under the lock
        assert!(target.1.load(Ordering::SeqCst));

        // `install()` fires targets too — into an already-cancelled slot —
        // and that firing has its own outside-the-lock requirement. Pinned
        // separately: the assertion above passes even if only `cancel()`
        // fires outside the guard.
        let late = Arc::new(Reenter(Arc::clone(&slot), AtomicBool::new(false)));
        slot.install(late.clone()); // would deadlock if install() fired under the lock
        assert!(
            late.1.load(Ordering::SeqCst),
            "install() into a cancelled slot did not fire the target"
        );
    }

    #[test]
    fn cancel_slot_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CancelSlot>();
    }
}

#[cfg(test)]
mod flag_cancel_tests {
    use super::FlagCancel;
    use crate::transport::TransportCancel;

    #[test]
    fn a_fresh_flag_is_clear_and_cancel_latches_every_clone() {
        let a = FlagCancel::new();
        let b = a.clone();
        assert!(!b.is_cancelled());
        a.cancel();
        a.cancel();
        assert!(a.is_cancelled() && b.is_cancelled());
        assert!(!FlagCancel::default().is_cancelled());
    }

    #[test]
    fn the_trait_object_reads_the_same_flag() {
        let f = FlagCancel::new();
        let dyn_f: alloc::sync::Arc<dyn TransportCancel> = alloc::sync::Arc::new(f.clone());
        dyn_f.cancel();
        assert!(f.is_cancelled() && dyn_f.is_cancelled());
    }
}
