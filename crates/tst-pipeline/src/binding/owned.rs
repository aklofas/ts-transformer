//! [`Owned<T, S>`] — the one handle state machine behind every binding
//! object.
//!
//! A binding wraps a pipeline shell `T` in an `Owned` and reaches it only
//! through [`Owned::with_mut`] / [`Owned::with_ref_blocking`]. Cross-thread cancel
//! goes through [`Owned::cancel`], which never touches the slot at all, so
//! it is prompt however long the parked operation runs. [`Owned::close`]
//! fires that same cancel FIRST and only then takes the slot: it does wait
//! for the slot, but only for as long as the cancelled operation needs to
//! unwind — never for the original blocking call to finish on its own.
//! Construction-constant getters (local address, port, URL text) read the
//! [`Owned::snapshot`] captured at construction, never the slot, so a
//! getter never hangs behind a parked call.
//!
//! # Rules (each pinned by a unit test below)
//!
//! - **Lock inside**: `with_mut`, `with_ref_blocking` and a `try_with_ref`
//!   that acquires the slot all hold the lock WHILE THE CALLER'S CLOSURE
//!   RUNS, so another thread's call can wait behind any of them. `take` and
//!   `close` hold it only to move the value out (`close` runs
//!   `Close::close` after releasing it). "Non-blocking" (`is_closed`,
//!   `try_with_ref`, `alive`) describes acquiring the slot: they never wait
//!   for it, but the closure `try_with_ref` / `alive` take still runs under
//!   it. The binding holds no mutex of its own around these calls, and
//!   takes the lock with the GIL released / outside the JNI critical region.
//! - **Poison policy**: readers (`with_ref_blocking`, `take`, `is_closed`, `close`)
//!   RECOVER a poisoned mutex; the mutator `with_mut` REFUSES with
//!   [`HandleState::Poisoned`]: a reader only observes, while a mutator
//!   would build on a value a panic may have left half-updated.
//! - **Panic policy**: a panic inside the closure is caught and reported as
//!   [`HandleState::Panicked`] for THAT call; the guard lives outside the
//!   boundary, so the mutex is NOT poisoned. A panicking MUTATOR retires
//!   `T` the way [`Owned::close`] does: it takes the value, releases the
//!   lock, fires [`Owned::cancel`], and only then drops the value, inside
//!   its own panic boundary (later calls → [`HandleState::Closed`]). A
//!   panicking READER keeps the value.
//! - **Cancel is terminal for the data plane**: a binding's receive, send,
//!   flush and finish entries go through [`Owned::with_mut_unless_cancelled`]
//!   / [`Owned::with_ref_blocking_unless_cancelled`], which refuse with
//!   [`HandleState::Cancelled`] once the cancel latch is set (or a carried
//!   caller's mark, `Owned::with_caller_mark`), so buffered
//!   packets or bytes are never delivered or sent after a cancel. Everything
//!   else (stats, config, the H.264 receiver's receive, which hands out the
//!   access units it holds before it reports the cancel, `close`) stays on
//!   the ungated entries.
//! - **Double close is quiet**: the second `close()` is `Ok(())`.
//! - **Implicit drop cancels first**: dropping an `Owned` whose slot still
//!   holds a value (a binding object freed or collected without `close()`)
//!   fires the cancel before the value drops, so the value's own
//!   `Drop` (a sender's final flush through a reconnecting transport) sees
//!   a cancelled transport and returns instead of retrying. An emptied
//!   slot (`close`, `take`, a panicked mutator) fires nothing. The take
//!   recovers a poisoned mutex, like the other readers.
//! - **Only the caller's cancel abandons**: [`Owned::cancel`] and `cancel()`
//!   on a handle from [`Owned::cancel_arc`] mark the cancel as the
//!   caller's. The cancels `Owned` fires itself (in `close`, the implicit
//!   drop, a panic retire) carry no mark, and the value's end runs inside
//!   the ending scope that mark sets: a sending shell abandons its
//!   transport ([`tst_core::transport::Transport::abandon`]) after the
//!   caller's cancel and closes it otherwise, whatever the latch says. The
//!   cancels `Owned` fires itself reach the transport as
//!   [`TransportCancel::wake`], the caller's as `cancel`, so a transport
//!   can tell them apart too (a TCP sender's ordinary close stops waiting
//!   for its peer only on the caller's). That holds with `std`; without it
//!   there is no scope, the shells read the latch, and a binding's close
//!   ends the shell's transport with `abandon`.
//!   Any binding path that fires a shell's cancel itself and then ends the
//!   shell must go through [`Owned::close`] or that scope. The JVM
//!   registry's `close` and `close_with_end_reason` fire the PUBLIC cancel,
//!   which counts as the caller's, so a TCP-capable sender must end
//!   through its method for a `T: Close`. A caller's cancel racing
//!   `close()` on another thread is decided by which reads the mark first:
//!   a cancel that lands after `Owned::close` has read it gives the
//!   ordinary close, which that cancel then ends without waiting for the
//!   peer. The mark is read once, by the value's first end (a `close`, a
//!   panic retire or the drop), and every later end on any thread uses
//!   that answer: a second `close` that overtakes the first after such a
//!   cancel still gives the ordinary close. A value converted from a
//!   session that marks its caller's cancels itself (an RTSP push) carries
//!   that session's mark (`Owned::with_caller_mark`), read beside the
//!   handle's own, so a cancel handle taken from the session before the
//!   conversion counts too. `Owned` never sets a carried mark.
//! - **Snapshot getters never take the slot**; **`cancel()` never takes the
//!   slot** — the cancel handle is an `Arc` read lock-free, so a cancel
//!   never waits behind the parked call it must wake.
//!
//! # `no_std` targets
//!
//! Without `std` the slot lock is a spin lock (`crate::mutex::ShellMutex`):
//! it cannot be poisoned and has no priority inheritance, and
//! [`panic::catch`] cannot catch (the target aborts on panic), so the
//! `Poisoned` and `Panicked` arms are unreachable there. Drive each
//! handle from one task: sharing an `Owned` across preemptive tasks can
//! livelock a higher-priority task against a preempted lock holder — the
//! same contract `MuxSender` documents. The end-reason cell is `std`-only.

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::ending::{self, Ending};
use crate::mutex::{ShellMutex, TryLockError};
use tst_core::transport::TransportCancel;

use super::panic;
use super::view::BlockingReason;
#[cfg(feature = "std")]
use tst_core::transport::{EndReason, EndReasonHandle};

/// Explicit, fallible shutdown of the value an [`Owned`] holds.
///
/// Implemented by the pipeline shells (and by transports the bindings box
/// directly) so [`Owned::close`] can run the real close *after* the slot
/// has been taken — outside the lock, so a parked operation on another
/// thread is never waited on while the lock is held.
pub trait Close {
    /// The shell's own close error (e.g. a failed final flush).
    type Error: core::fmt::Debug + core::fmt::Display;
    /// Close the value. Called at most once per value by [`Owned::close`],
    /// inside the ending scope set from the caller's mark: a sending shell
    /// reads its ending there, not off the latch `Owned::close` has just
    /// set to wake it.
    fn close(&mut self) -> Result<(), Self::Error>;
}

/// Why [`Owned::with_mut`] / [`Owned::with_ref_blocking`] (or their
/// `_unless_cancelled` twins) could not run the closure.
///
/// The failure modes of the state machine; each has exactly one mapping
/// per binding, implemented once in `binding::kind`: `Closed` and
/// `Cancelled` → the binding's `CLOSED` kind, `Poisoned` → its
/// internal-error kind, `Panicked` → its panic kind.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandleState {
    /// The slot is empty: [`Owned::close`] or [`Owned::take`] ran.
    Closed,
    /// The mutex is poisoned and the operation is a mutator, which the
    /// policy refuses. Readers keep recovering; `close()` still works.
    Poisoned,
    /// The closure panicked; `detail` is [`panic::payload_message`] of the
    /// payload. The mutex is NOT poisoned by this; whether the slot survives
    /// depends on the call: a mutator panic drops `T` (later calls report
    /// `Closed`), a reader panic keeps it.
    Panicked {
        /// Panic message (or `"non-string panic payload"`).
        detail: String,
    },
    /// The handle's cancel latch (or a carried caller's mark) is set and
    /// this entry refuses to run the
    /// closure; the slot still holds the value. Only the `_unless_cancelled`
    /// entries report it.
    Cancelled,
}

/// Why [`Owned::close`] did not complete cleanly.
#[derive(Debug)]
pub enum CloseFailure<E> {
    /// [`Close::close`] returned this error. The slot is already empty.
    Inner(E),
    /// [`Close::close`] panicked, or `T`'s `Drop` did — both run inside
    /// [`Owned::close`]'s panic boundary, so neither escapes. The value is
    /// gone and the slot is already empty.
    Panicked {
        /// Panic message (or `"non-string panic payload"`).
        detail: String,
    },
}

/// A binding's ownership of one pipeline value `T`, plus the two things a
/// cross-thread caller may touch without the slot: the cancel handle and
/// the construction-time snapshot `S`.
///
/// See the module docs for the rules. `S` defaults to `()` for shells
/// with no construction-constant getters.
pub struct Owned<T, S = ()> {
    inner: ShellMutex<Option<T>>,
    /// The latch + the value's transport-side handle, as ONE shareable
    /// `TransportCancel` — what [`Self::cancel_arc`] hands out, so a
    /// cancel fired through a handed-out handle is visible to
    /// [`Self::is_cancelled`] exactly like [`Self::cancel`].
    cancel: Arc<OwnedCancel>,
    /// The caller's mark of the session the value was converted from, read
    /// beside `cancel`'s own; `None` for every other value.
    carried_mark: Option<Arc<AtomicBool>>,
    /// The ending of the value's ends, decided by the first `close`, panic
    /// retire or drop (`decide_ending`): `UNDECIDED` until then.
    ending: AtomicU8,
    #[cfg(feature = "std")]
    end_reason: Option<EndReasonHandle>,
    snapshot: S,
}

const UNDECIDED: u8 = 0;
const CLOSE: u8 = 1;
const ABANDON: u8 = 2;

/// The cancel handle an [`Owned`] owns and shares: latches, then fires the
/// transport's handle (see
/// `owned_cancel_latches_before_it_fires_the_transport_handle`). Private —
/// reached only as `Arc<dyn TransportCancel>` through [`Owned::cancel_arc`].
struct OwnedCancel {
    transport: Arc<dyn TransportCancel>,
    cancelled: AtomicBool,
    /// The CALLER fired this cancel ([`Owned::cancel`], or `cancel()` on a
    /// handle from [`Owned::cancel_arc`]), not `Owned` itself to wake a
    /// parked call: the value's end then abandons its transport.
    by_caller: AtomicBool,
}

impl OwnedCancel {
    /// The cancel without the caller's mark: what `Owned` fires itself. It
    /// reaches the transport as its [`TransportCancel::wake`].
    fn wake(&self) {
        // LATCH FIRST, then wake. Firing the transport handle unblocks a
        // parked operation on ANOTHER thread immediately, and that thread's
        // very next act is to ask `is_cancelled()` whether the failure it
        // just saw was caller-initiated. Storing the latch afterwards loses
        // that race: the woken thread reads `false` and relabels a cancel as
        // a peer disconnect (`TST_E_END_OF_STREAM` at the C ABI instead of
        // `TST_E_CLOSED`). Pinned by
        // `owned_cancel_latches_before_it_fires_the_transport_handle`.
        self.cancelled.store(true, Ordering::SeqCst);
        self.transport.wake();
    }
}

impl TransportCancel for OwnedCancel {
    fn cancel(&self) {
        self.by_caller.store(true, Ordering::SeqCst);
        // Latch first, as in `wake`.
        self.cancelled.store(true, Ordering::SeqCst);
        self.transport.cancel();
    }
    fn wake(&self) {
        OwnedCancel::wake(self);
    }
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst) || self.transport.is_cancelled()
    }
}

impl<T, S> Owned<T, S> {
    /// Wrap `inner`. `cancel` is the value's own cancel handle (the managed
    /// wrappers' `ManagedCancel`, a transport's `cancel_handle()`);
    /// `snapshot` is whatever the binding's constant getters must answer
    /// without the slot.
    pub fn new(inner: T, cancel: Arc<dyn TransportCancel>, snapshot: S) -> Self {
        Self {
            inner: ShellMutex::new(Some(inner)),
            cancel: Arc::new(OwnedCancel {
                transport: cancel,
                cancelled: AtomicBool::new(false),
                by_caller: AtomicBool::new(false),
            }),
            carried_mark: None,
            ending: AtomicU8::new(UNDECIDED),
            #[cfg(feature = "std")]
            end_reason: None,
            snapshot,
        }
    }

    /// Read `mark` as the caller's cancel too: once it is set, the value's
    /// end abandons its transport as after [`Self::cancel`], and the
    /// `_unless_cancelled` entries refuse as after it. For a value
    /// converted from a session whose caller's cancel handles set `mark`,
    /// shared, not copied, so a handle taken from the session before the
    /// conversion and fired before the end still counts. `Owned` only reads
    /// it. `None` changes nothing.
    #[doc(hidden)]
    #[must_use]
    pub fn with_caller_mark(mut self, mark: Option<Arc<AtomicBool>>) -> Self {
        self.carried_mark = mark;
        self
    }

    /// The cancel handle as a shareable `Arc<dyn TransportCancel>` — for
    /// `tst_*_cancel_handle` / Python `cancel_handle()` / JVM
    /// `cancelHandle()`. A plain `Arc` clone: never touches the slot, so it
    /// can be obtained while another thread is parked in
    /// [`Self::with_mut`]. `cancel()` on the returned
    /// handle is [`Self::cancel`]: it fires the transport handle AND latches
    /// [`Self::is_cancelled`].
    pub fn cancel_arc(&self) -> Arc<dyn TransportCancel> {
        Arc::clone(&self.cancel) as Arc<dyn TransportCancel>
    }

    /// Attach the receiver's [`EndReasonHandle`] (obtained BEFORE the
    /// receiver moved into `inner`), so [`Self::end_reason`] answers after
    /// the value is gone. Senders never call this.
    #[must_use]
    #[cfg(feature = "std")]
    pub fn with_end_reason(mut self, h: EndReasonHandle) -> Self {
        self.end_reason = Some(h);
        self
    }

    /// Fire the cancel handle and latch [`Self::is_cancelled`]. Never takes
    /// the slot: safe from any thread while another is parked inside
    /// [`Self::with_mut`] — that is the whole point.
    ///
    /// This is the caller's cancel: the value's end that follows
    /// ([`Self::close`], the drop) abandons its transport
    /// ([`tst_core::transport::Transport::abandon`]) instead of closing it.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// The cancel `Owned` fires itself to wake a parked call before it ends
    /// the value: [`Self::cancel`] without the caller's mark.
    ///
    /// Leaving the mark unset is what keeps an end on ANOTHER thread in
    /// order: a call this wake makes return, and that then panics, is
    /// retired with the mark read after the wake, and so is a second `close`
    /// that starts after it. The first end reads the mark before its own
    /// wake, and every later end uses that answer.
    fn wake(&self) {
        self.cancel.wake();
    }

    /// How the value's end ends its transport: `Abandon` once the caller's
    /// cancel ran (on this handle or through a carried mark), else `Close`.
    fn ending(&self) -> Ending {
        let carried = self
            .carried_mark
            .as_ref()
            .is_some_and(|m| m.load(Ordering::SeqCst));
        if carried || self.cancel.by_caller.load(Ordering::SeqCst) {
            Ending::Abandon
        } else {
            Ending::Close
        }
    }

    /// The ending of this value's ends, decided once: the first `close`,
    /// panic retire or drop reads the caller's mark here, before its own
    /// wake, and every later end gets that answer. A caller's cancel that
    /// lands after the first end has read the mark must not turn a later
    /// end, which may be the one that takes the value, into an abandon.
    fn decide_ending(&self) -> Ending {
        let now = self.ending();
        let code = match now {
            Ending::Close => CLOSE,
            Ending::Abandon => ABANDON,
        };
        match self
            .ending
            .compare_exchange(UNDECIDED, code, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => now,
            Err(ABANDON) => Ending::Abandon,
            Err(_) => Ending::Close,
        }
    }

    /// `true` once [`Self::cancel`] (or [`Self::close`], or `cancel()` on a
    /// handle from [`Self::cancel_arc`]) has run.
    pub fn is_cancelled(&self) -> bool {
        // Our own latch first (set by `cancel()` / `close()` on THIS handle),
        // then the transport's: a cancel fired through a handle the caller
        // obtained directly from the shell (`cancel_handle()`) is still a
        // cancel, and every `TransportCancel` can say so. The
        // transport's latch is a CANCEL latch, never a liveness proxy, so a
        // peer EOF does not reach this (see `TransportCancel`'s docs).
        self.cancel.cancelled.load(Ordering::SeqCst) || self.cancel.transport.is_cancelled()
    }

    /// The construction-time snapshot. Lock-free by construction — a plain
    /// field read — so a getter routed here can never park behind a
    /// blocked `with_mut`.
    pub fn snapshot(&self) -> &S {
        &self.snapshot
    }

    /// The recorded end reason, or `None` when no handle was attached or
    /// the stream has not ended. Lock-free (the handle is a `OnceLock`).
    #[cfg(feature = "std")]
    pub fn end_reason(&self) -> Option<EndReason> {
        self.end_reason.as_ref().and_then(EndReasonHandle::get)
    }

    /// Run `f` on `&mut T` with the lock held while `f` runs (as
    /// [`Self::with_ref_blocking`] and a successful [`Self::try_with_ref`]
    /// also do), so another thread's call on the slot waits behind it.
    /// Bindings call this with the GIL released / outside the JNI critical
    /// region, and hold no mutex of their own around it.
    ///
    /// # Errors
    ///
    /// [`HandleState::Poisoned`] — the mutex is poisoned (a mutator
    /// refuses); [`HandleState::Closed`] — the slot is empty;
    /// [`HandleState::Panicked`] — `f` panicked. In the last case the guard
    /// was held OUTSIDE the catch boundary, so the mutex is not poisoned —
    /// but a panic mid-mutation leaves `T` in an unknown state, so the slot
    /// is DROPPED: the panicking call reports `Panicked` and every later
    /// call reports `Closed` (the std-poisoning model). The panic path
    /// mirrors [`Self::close`]: the value is taken out, the lock is
    /// released, [`Self::cancel`] fires, and only then does the value drop,
    /// so its own `Drop` (a sender's final flush through a reconnecting
    /// transport) sees a cancelled transport and returns, and no other
    /// thread waits on the slot meanwhile. That drop runs inside its own
    /// panic boundary: a panicking `T::Drop` is swallowed and the closure's
    /// original panic is what is reported. Readers ([`Self::with_ref_blocking`]) keep
    /// the slot: a `&T` closure can only mutate through interior mutability, and every such
    /// interior (transport mutex, atomics) carries its own poison/latch
    /// rule, which contains a reader panic.
    pub fn with_mut<R>(&self, f: impl FnOnce(&mut T) -> R) -> Result<R, HandleState> {
        self.with_mut_gated(false, f)
    }

    /// [`Self::with_mut`], refusing with [`HandleState::Cancelled`] after a
    /// cancel when `gated`. The slot is checked first: an emptied slot is
    /// `Closed` whether or not a cancel preceded it.
    fn with_mut_gated<R>(
        &self,
        gated: bool,
        f: impl FnOnce(&mut T) -> R,
    ) -> Result<R, HandleState> {
        let mut guard = self.inner.lock().map_err(|_| HandleState::Poisoned)?;
        if guard.is_none() {
            return Err(HandleState::Closed);
        }
        if gated && self.cancel_requested() {
            self.record_cancelled_end();
            return Err(HandleState::Cancelled);
        }
        match panic::catch(|| f(guard.as_mut().expect("checked non-empty above"))) {
            Ok(r) => Ok(r),
            Err(detail) => {
                // Retire `T` as `close` does: empty the slot, release the
                // lock, cancel, then drop. Cancel-first makes the value's
                // own `Drop` (a final flush through a reconnecting
                // transport) return instead of retrying; dropping with the
                // lock released keeps that `Drop` from holding the slot
                // other threads wait on. The drop has its own panic
                // boundary, so the ORIGINAL closure panic is what gets
                // reported; a drop panic is swallowed. The cancel is the
                // wake, not the caller's: the drop ends its transport as the
                // caller's mark says, not as the latch the wake sets.
                let taken = guard.take();
                drop(guard);
                let e = self.decide_ending();
                self.wake();
                let _ = panic::catch(move || ending::scoped(e, move || drop(taken)));
                Err(HandleState::Panicked { detail })
            }
        }
    }

    /// [`Self::with_mut`] for a data-plane entry (receive, send, flush,
    /// finish): refuses with [`HandleState::Cancelled`] once the handle is
    /// cancelled, so a cancel is terminal even for output the shell still
    /// buffers. Otherwise exactly [`Self::with_mut`].
    ///
    /// The gate reads the handle's own cancel latch, set by the binding's
    /// cancel entry ([`Self::cancel`], [`Self::cancel_arc`]), and a carried
    /// caller's mark ([`Self::with_caller_mark`]); not a
    /// transport-internal close, so a second `finish()` stays idempotent.
    ///
    /// The gate is read once the slot is held, after the empty-slot check,
    /// so a call after `close()` still reports [`HandleState::Closed`]. A
    /// call already inside the closure when the cancel lands is ended by the
    /// transport's own cancel handle, not by this check. A refused call records
    /// [`EndReason::Cancelled`] on an attached end-reason handle unless a
    /// reason was already recorded.
    ///
    /// # Errors
    ///
    /// [`HandleState::Cancelled`], or whatever [`Self::with_mut`] reports.
    pub fn with_mut_unless_cancelled<R>(
        &self,
        f: impl FnOnce(&mut T) -> R,
    ) -> Result<R, HandleState> {
        self.with_mut_gated(true, f)
    }

    /// [`Self::with_ref_blocking`] for a data-plane entry that takes `&T`
    /// (the muxing shells' sends and `finish`): the same cancel gate as
    /// [`Self::with_mut_unless_cancelled`].
    ///
    /// # Errors
    ///
    /// [`HandleState::Cancelled`], or whatever [`Self::with_ref_blocking`]
    /// reports.
    pub fn with_ref_blocking_unless_cancelled<R>(
        &self,
        why: BlockingReason,
        f: impl FnOnce(&T) -> R,
    ) -> Result<R, HandleState> {
        self.with_ref_gated(true, why, f)
    }

    /// The handle's own cancel latch, set by [`Self::cancel`] and by a handle
    /// from [`Self::cancel_arc`], or a carried mark, set by a caller's handle
    /// of the session the value was converted from. Unlike
    /// [`Self::is_cancelled`] it ignores the transport's latch, which the
    /// shell's own `finish()` / `close()` fires internally.
    fn cancel_requested(&self) -> bool {
        self.cancel.cancelled.load(Ordering::SeqCst)
            || self
                .carried_mark
                .as_ref()
                .is_some_and(|m| m.load(Ordering::SeqCst))
    }

    /// A gated entry refused after a cancel: the stream ended by cancel,
    /// though the receiver never ran to record it. First record wins, so an
    /// end of stream the receiver saw earlier is kept.
    fn record_cancelled_end(&self) {
        #[cfg(feature = "std")]
        if let Some(h) = &self.end_reason {
            h.record(EndReason::Cancelled);
        }
    }

    /// Run `f` on `&T` (stats, `is_alive`, `repr`). Recovers a poisoned
    /// mutex; otherwise the same contract as [`Self::with_mut`]. BLOCKING:
    /// it waits behind a call parked in the slot, and `why` names, at the
    /// call site, why this reader may wait behind a parked call.
    ///
    /// # Errors
    ///
    /// [`HandleState::Closed`], [`HandleState::Panicked`] — never `Poisoned`.
    pub fn with_ref_blocking<R>(
        &self,
        why: BlockingReason,
        f: impl FnOnce(&T) -> R,
    ) -> Result<R, HandleState> {
        self.with_ref_gated(false, why, f)
    }

    /// [`Self::with_ref_blocking`] with the gate of [`Self::with_mut_gated`].
    fn with_ref_gated<R>(
        &self,
        gated: bool,
        _why: BlockingReason,
        f: impl FnOnce(&T) -> R,
    ) -> Result<R, HandleState> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let t = guard.as_ref().ok_or(HandleState::Closed)?;
        if gated && self.cancel_requested() {
            self.record_cancelled_end();
            return Err(HandleState::Cancelled);
        }
        panic::catch(|| f(t)).map_err(|detail| HandleState::Panicked { detail })
    }

    /// Take the value out (consuming ops: `into_inner`, `finish`). Recovers a
    /// poisoned mutex. `None` if already taken or closed.
    pub fn take(&self) -> Option<T> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// `true` when the slot is empty. NON-BLOCKING: a slot another thread
    /// currently holds (a parked receive) is by definition still open, so
    /// this answers `false` without waiting — the `is_alive()` / `repr()`
    /// probes the bindings run from a watchdog thread must never queue
    /// behind the parked call. Recovers a poisoned
    /// mutex.
    pub fn is_closed(&self) -> bool {
        match self.inner.try_lock() {
            Ok(guard) => guard.is_none(),
            Err(TryLockError::Poisoned(p)) => p.into_inner().is_none(),
            Err(TryLockError::WouldBlock) => false,
        }
    }

    /// Non-blocking [`Self::with_ref_blocking`]. `None` when another thread holds
    /// the slot — the caller decides what "busy" means (the bindings'
    /// `is_alive()` reports open, as [`Self::alive`] does); otherwise
    /// exactly `Some(with_ref_blocking(_, f))`: `Err(Closed)` on an empty slot,
    /// `Err(Panicked)` if `f` panics, poison recovered. Only acquiring the
    /// slot is non-blocking: `f` runs with the lock held.
    pub fn try_with_ref<R>(&self, f: impl FnOnce(&T) -> R) -> Option<Result<R, HandleState>> {
        let guard = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        let Some(t) = guard.as_ref() else {
            return Some(Err(HandleState::Closed));
        };
        Some(panic::catch(|| f(t)).map_err(|detail| HandleState::Panicked { detail }))
    }

    /// Whether another call holds the slot right now (a parked receive).
    /// Test seam: a test waits for it before reading a getter, to prove the
    /// getter answered while the call was parked. Never waits.
    #[doc(hidden)]
    pub fn is_held(&self) -> bool {
        matches!(self.inner.try_lock(), Err(TryLockError::WouldBlock))
    }

    /// Non-blocking liveness: `alive(&T)` when the slot can be inspected
    /// now, `true` while another thread holds it (a parked call means
    /// open), `false` once it is empty. Never waits behind a parked call.
    pub fn alive(&self, alive: impl FnOnce(&T) -> bool) -> bool {
        match self.try_with_ref(alive) {
            None => true,
            Some(Ok(b)) => b,
            Some(Err(_)) => false,
        }
    }

    /// The construction-time snapshot while the shell is open, `None` once
    /// it is closed. Never takes the slot: [`Self::is_closed`] answers
    /// "open" without waiting when a parked call holds it.
    pub fn open_snapshot(&self) -> Option<&S> {
        (!self.is_closed()).then(|| self.snapshot())
    }
}

impl<T: Close, S> Owned<T, S> {
    /// Cancel-first close, enforced once for every binding:
    ///
    /// 1. the cancel [`Self::cancel`] fires, without its caller's mark — a
    ///    thread parked inside [`Self::with_mut`] returns (its operation
    ///    fails with `ExplicitClose`) and releases the slot. Whether the
    ///    caller had cancelled is read BEFORE it, once, by the value's first
    ///    end: only then does the value's end abandon its transport;
    /// 2. [`Self::take`] — recovers a poisoned mutex, empties the slot;
    /// 3. [`Close::close`] on the taken value, OUTSIDE the lock, inside a
    ///    panic boundary; then the value's `Drop`, inside a SECOND boundary,
    ///    so a `Drop` that panics never runs while a `Close::close` panic
    ///    unwinds (a panic during an unwind aborts the process).
    ///
    /// A second call finds the slot empty and returns `Ok(())` (the cancel
    /// handle is fired again — idempotent by the `TransportCancel`
    /// contract). Never panics, so a binding's `Drop` may call it — which is
    /// why step 3 must contain the value's own drop: a panic escaping here
    /// during an unwind aborts the process.
    ///
    /// # Invariant: step 2's take must stay BLOCKING
    ///
    /// Every binding's cross-thread `close()` — the C ABI's `tst_*_close`,
    /// tst-py's `close()`, tst-jni's `nClose` — is memory-safe on a reader
    /// parked INSIDE a call only because of the order above: step 1 makes
    /// that call return, and step 2 then WAITS on the mutex until it has
    /// released the slot. The value is dropped in step 3 strictly after the
    /// parked call is provably out of it.
    ///
    /// Making the take non-blocking (a `try_lock` fast path, a "give up and
    /// drop anyway" timeout) would let step 3 free a value another thread is
    /// still executing inside — a use-after-free reachable from every
    /// binding's close, not a missed close. If a close ever appears to hang,
    /// the bug is a cancel that did not wake its transport (step 1), never
    /// the wait in step 2.
    ///
    /// # Errors
    ///
    /// [`CloseFailure::Inner`] / [`CloseFailure::Panicked`] from step 3; in
    /// both cases the slot is already empty and a retry is the quiet
    /// double close. A panic from `T`'s `Drop` reports `Panicked` as well,
    /// and takes precedence over a `Close::close` that had returned an
    /// error — the panic is the more severe signal, and the value is gone
    /// either way. When `Close::close` itself panicked, its panic is what is
    /// reported, whatever the `Drop` then does.
    pub fn close(&self) -> Result<(), CloseFailure<T::Error>> {
        let e = self.decide_ending();
        self.wake();
        let Some(value) = self.take() else {
            return Ok(());
        };
        // Two boundaries: the close panic is caught BEFORE the value drops,
        // so a panicking `Drop` never runs during that unwind (pinned by
        // `close_with_a_panicking_close_and_a_panicking_drop_reports_the_close_panic`
        // and `close_catches_a_panicking_drop_of_the_taken_value`). Both run
        // in the scope of the ending read before the wake: a `Close` impl
        // that panics before its shell has ended leaves the shell's `Drop`
        // to end it, and that `Drop` must not read the wake as the caller's.
        let (closed, dropped) = ending::scoped(e, move || {
            let mut value = value;
            let closed = panic::catch(|| value.close());
            let dropped = panic::catch(move || drop(value));
            (closed, dropped)
        });
        match (closed, dropped) {
            (Err(detail), _) | (Ok(_), Err(detail)) => Err(CloseFailure::Panicked { detail }),
            (Ok(Ok(())), Ok(())) => Ok(()),
            (Ok(Err(e)), Ok(())) => Err(CloseFailure::Inner(e)),
        }
    }
}

impl<T, S> Drop for Owned<T, S> {
    fn drop(&mut self) {
        // The value drops first, as it would with the fields, now that its
        // transport is woken, and in the scope of the caller's mark: the
        // wake is not the caller's cancel.
        let value = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(value) = value {
            let e = self.decide_ending();
            self.wake();
            ending::scoped(e, move || drop(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use std::sync::atomic::AtomicU32;

    /// Cancel handle that counts calls and flips a flag `Parked` polls.
    struct MockCancel {
        calls: AtomicU32,
        flag: Arc<AtomicBool>,
    }
    impl TransportCancel for MockCancel {
        fn cancel(&self) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.flag.store(true, Ordering::SeqCst);
        }
        fn is_cancelled(&self) -> bool {
            self.flag.load(Ordering::SeqCst)
        }
    }

    /// The `T` under test: a counter plus the cancel flag it shares with
    /// `MockCancel`, and a `Close` impl that logs + counts.
    struct Mock {
        n: u32,
        // read only by the thread-parking helper, which is `std`-plane
        #[cfg_attr(not(feature = "std"), allow(dead_code))]
        flag: Arc<AtomicBool>,
        closes: Arc<AtomicU32>,
        log: Arc<std::sync::Mutex<Vec<&'static str>>>,
    }
    #[derive(Debug)]
    struct MockCloseError;
    impl core::fmt::Display for MockCloseError {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("mock close failed")
        }
    }
    impl Close for Mock {
        type Error = MockCloseError;
        fn close(&mut self) -> Result<(), MockCloseError> {
            self.closes.fetch_add(1, Ordering::SeqCst);
            self.log.lock().unwrap().push("close");
            if self.n == u32::MAX {
                Err(MockCloseError)
            } else {
                Ok(())
            }
        }
    }

    /// A fresh `Owned<Mock, &'static str>` plus the shared observables.
    struct Fixture {
        owned: Arc<Owned<Mock, &'static str>>,
        cancel: Arc<MockCancel>,
        flag: Arc<AtomicBool>,
        closes: Arc<AtomicU32>,
        log: Arc<std::sync::Mutex<Vec<&'static str>>>,
        /// Attached to `owned`, so tests can drive `end_reason()`'s `Some`
        /// branch and not just its `None` short-circuit.
        #[cfg(feature = "std")]
        end_reason: EndReasonHandle,
    }
    fn fixture() -> Fixture {
        let flag = Arc::new(AtomicBool::new(false));
        let closes = Arc::new(AtomicU32::new(0));
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        #[cfg(feature = "std")]
        let end_reason = EndReasonHandle::default();
        let cancel = Arc::new(MockCancel {
            calls: AtomicU32::new(0),
            flag: Arc::clone(&flag),
        });
        let mock = Mock {
            n: 0,
            flag: Arc::clone(&flag),
            closes: Arc::clone(&closes),
            log: Arc::clone(&log),
        };
        let cancel_dyn: Arc<dyn TransportCancel> = Arc::clone(&cancel) as Arc<dyn TransportCancel>;
        #[cfg(feature = "std")]
        let owned =
            Arc::new(Owned::new(mock, cancel_dyn, "snap").with_end_reason(end_reason.clone()));
        #[cfg(not(feature = "std"))]
        let owned = Arc::new(Owned::new(mock, cancel_dyn, "snap"));
        Fixture {
            owned,
            cancel,
            flag,
            closes,
            log,
            #[cfg(feature = "std")]
            end_reason,
        }
    }

    // ---- construction + lock-free half ----

    #[test]
    fn fresh_handle_is_open_uncancelled_and_carries_its_snapshot() {
        let f = fixture();
        assert!(!f.owned.is_cancelled());
        assert_eq!(*f.owned.snapshot(), "snap");
        #[cfg(feature = "std")]
        assert_eq!(
            f.owned.end_reason(),
            None,
            "handle attached, but no reason recorded yet"
        );
    }

    #[test]
    fn cancel_fires_the_handle_and_latches_is_cancelled() {
        let f = fixture();
        f.owned.cancel();
        assert!(f.owned.is_cancelled());
        assert!(
            f.flag.load(Ordering::SeqCst),
            "the transport-side handle was fired"
        );
        assert_eq!(f.cancel.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cancel_arc_is_the_same_handle_and_latches_is_cancelled() {
        let f = fixture();
        let handed_out: Arc<dyn TransportCancel> = f.owned.cancel_arc();
        assert!(!f.owned.is_cancelled());
        handed_out.cancel();
        assert!(
            f.owned.is_cancelled(),
            "a cancel through the handed-out handle is visible to the Owned"
        );
        assert!(
            f.flag.load(Ordering::SeqCst),
            "and it reached the transport-side handle"
        );
        assert_eq!(f.cancel.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    #[cfg(feature = "std")]
    fn end_reason_reads_the_attached_handle() {
        let f = fixture();
        let h = EndReasonHandle::default();
        // Rebuild with the handle attached (the fixture's Owned is behind an Arc).
        let flag = Arc::new(AtomicBool::new(false));
        let mock = Mock {
            n: 0,
            flag: Arc::clone(&flag),
            closes: Arc::clone(&f.closes),
            log: Arc::clone(&f.log),
        };
        let owned = Owned::new(
            mock,
            Arc::new(MockCancel {
                calls: AtomicU32::new(0),
                flag,
            }) as Arc<dyn TransportCancel>,
            (),
        )
        .with_end_reason(h.clone());
        assert_eq!(owned.end_reason(), None, "not yet ended");
        h.record(EndReason::Cancelled);
        assert_eq!(owned.end_reason(), Some(EndReason::Cancelled));
    }

    #[test]
    fn owned_is_send_and_sync_for_a_send_inner() {
        fn assert_send_sync<X: Send + Sync>() {}
        assert_send_sync::<Owned<Mock, &'static str>>();
    }

    // ---- slot access, poison + panic policy ----

    /// Poison the fixture's mutex the only way std allows: unwind while a
    /// guard is held, on another thread (the test's own `with_mut` cannot,
    /// by design — see `with_mut_panic_does_not_poison`).
    #[cfg(feature = "std")]
    fn poison(f: &Fixture) {
        let o = Arc::clone(&f.owned);
        let r = std::thread::spawn(move || {
            let _guard = o.inner.lock().unwrap();
            panic!("poisoning on purpose");
        })
        .join();
        assert!(r.is_err(), "the poisoning thread must have panicked");
        assert!(f.owned.inner.is_poisoned());
    }

    #[test]
    fn with_mut_and_with_ref_reach_the_value() {
        let f = fixture();
        assert_eq!(
            f.owned.with_mut(|m| {
                m.n += 5;
                m.n
            }),
            Ok(5)
        );
        assert_eq!(
            f.owned
                .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |m| m.n),
            Ok(5)
        );
    }

    #[test]
    fn take_empties_the_slot_and_everything_after_is_closed() {
        let f = fixture();
        let taken = f.owned.take().expect("first take yields the value");
        assert_eq!(taken.n, 0);
        assert!(f.owned.take().is_none(), "second take: slot already empty");
        assert!(f.owned.is_closed());
        assert_eq!(f.owned.with_mut(|m| m.n), Err(HandleState::Closed));
        assert_eq!(
            f.owned
                .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |m| m.n),
            Err(HandleState::Closed)
        );
    }

    #[test]
    #[cfg(feature = "std")]
    fn with_mut_panic_is_reported_once_and_drops_the_slot() {
        let f = fixture();
        let r = f.owned.with_mut(|_| -> u32 { panic!("mutator boom") });
        assert_eq!(
            r,
            Err(HandleState::Panicked {
                detail: String::from("mutator boom")
            })
        );
        assert!(
            !f.owned.inner.is_poisoned(),
            "the guard lives outside the catch boundary"
        );
        assert_eq!(
            f.owned.with_mut(|m| {
                m.n += 1;
                m.n
            }),
            Err(HandleState::Closed),
            "a mutator panic closes the slot"
        );
        assert!(f.owned.is_closed());
        assert_eq!(
            f.closes.load(Ordering::SeqCst),
            0,
            "dropped, not Close::close()d — the state is unknown"
        );
        assert!(f.owned.close().is_ok(), "close() after a panic is quiet");
    }

    #[test]
    #[cfg(feature = "std")]
    fn with_mut_panic_with_a_panicking_drop_still_reports_closed_next() {
        // Dropping the value after a mutator panic happens under the guard,
        // so it must be inside its own panic boundary: an escaping `Drop`
        // panic would poison the mutex and every later `with_mut` would
        // answer `Poisoned` instead of the `Closed` the contract promises.
        struct DropPanics;
        impl Drop for DropPanics {
            fn drop(&mut self) {
                panic!("drop boom in with_mut");
            }
        }

        let flag = Arc::new(AtomicBool::new(false));
        let owned = Owned::new(
            DropPanics,
            Arc::new(MockCancel {
                calls: AtomicU32::new(0),
                flag,
            }) as Arc<dyn TransportCancel>,
            (),
        );

        let r = owned.with_mut(|_| -> u32 { panic!("mutator boom") });
        assert_eq!(
            r,
            Err(HandleState::Panicked {
                detail: String::from("mutator boom")
            }),
            "the ORIGINAL mutator panic is what gets reported, not the drop's"
        );
        assert!(
            !owned.inner.is_poisoned(),
            "a panicking Drop must not poison the mutex"
        );
        assert_eq!(
            owned.with_mut(|_: &mut DropPanics| 0u32),
            Err(HandleState::Closed),
            "the contract promises Closed after a mutator panic, never Poisoned"
        );
        assert!(owned.is_closed());
    }

    #[test]
    #[cfg(feature = "std")]
    fn with_ref_panic_is_reported_and_keeps_the_slot() {
        let f = fixture();
        let r = f
            .owned
            .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |_| -> u32 {
                panic!("reader boom {}", 2)
            });
        assert_eq!(
            r,
            Err(HandleState::Panicked {
                detail: String::from("reader boom 2")
            })
        );
        assert!(!f.owned.inner.is_poisoned());
        assert_eq!(
            f.owned
                .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |m| m.n),
            Ok(0)
        );
    }

    #[test]
    #[cfg(feature = "std")]
    fn poisoned_mutex_refuses_the_mutator_and_recovers_for_readers() {
        let f = fixture();
        poison(&f);
        assert_eq!(
            f.owned.with_mut(|m| m.n),
            Err(HandleState::Poisoned),
            "mutator: refuse"
        );
        assert_eq!(
            f.owned
                .with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |m| m.n),
            Ok(0),
            "reader: recover"
        );
        assert!(!f.owned.is_closed(), "is_closed: recover (slot still Some)");
        assert!(f.owned.take().is_some(), "take: recover");
        assert!(f.owned.is_closed());
    }

    #[test]
    fn try_with_ref_uncontended_paths() {
        let f = fixture();
        assert_eq!(f.owned.try_with_ref(|m| m.n), Some(Ok(0)));
        // Panics and poison exist only where `std` can unwind.
        #[cfg(feature = "std")]
        {
            let r = f.owned.try_with_ref(|_| -> u32 { panic!("probe boom") });
            assert_eq!(
                r,
                Some(Err(HandleState::Panicked {
                    detail: String::from("probe boom")
                }))
            );
            assert!(!f.owned.inner.is_poisoned());
            poison(&f);
            assert_eq!(
                f.owned.try_with_ref(|m| m.n),
                Some(Ok(0)),
                "poison recovered, like with_ref_blocking"
            );
        }
        assert!(f.owned.take().is_some());
        assert_eq!(
            f.owned.try_with_ref(|m| m.n),
            Some(Err(HandleState::Closed))
        );
    }

    // ---- close ----

    #[test]
    fn close_cancels_first_then_closes_once_and_empties_the_slot() {
        let f = fixture();
        // Outcome pin: the cancel handle fired (flag), the latch is set,
        // Mock::close ran once, the slot is empty. The ORDER of cancel vs
        // close is pinned separately by `close_fires_cancel_before_close_close`.
        assert!(f.owned.close().is_ok());
        assert!(f.flag.load(Ordering::SeqCst), "cancel handle fired");
        assert!(f.owned.is_cancelled());
        assert_eq!(
            f.closes.load(Ordering::SeqCst),
            1,
            "Close::close ran exactly once"
        );
        assert!(f.owned.is_closed());
        assert_eq!(f.owned.with_mut(|m| m.n), Err(HandleState::Closed));
    }

    #[test]
    fn close_fires_cancel_before_close_close() {
        // Order pin: Mock::close pushes "close"; a cancel wrapper that logs
        // "cancel" sits in front of the mock handle.
        let f = fixture();
        let log = Arc::clone(&f.log);
        let mock = Mock {
            n: 0,
            flag: Arc::clone(&f.flag),
            closes: Arc::clone(&f.closes),
            log: Arc::clone(&log),
        };
        let owned = Owned::new(
            mock,
            Arc::new(LoggingCancel(Arc::clone(&log), Arc::clone(&f.cancel)))
                as Arc<dyn TransportCancel>,
            (),
        );
        assert!(owned.close().is_ok());
        assert_eq!(*log.lock().unwrap(), vec!["wake", "close"]);
    }

    /// Logs which of its calls the transport got, in front of the mock
    /// handle.
    struct LoggingCancel(Arc<std::sync::Mutex<Vec<&'static str>>>, Arc<MockCancel>);
    impl TransportCancel for LoggingCancel {
        fn cancel(&self) {
            self.0.lock().unwrap().push("cancel");
            self.1.cancel();
        }
        fn is_cancelled(&self) -> bool {
            self.1.is_cancelled()
        }
        fn wake(&self) {
            self.0.lock().unwrap().push("wake");
            self.1.cancel();
        }
    }

    /// The cancels `Owned` fires itself (its close, its drop, the retire
    /// after a panic) reach the transport as `wake`; the caller's, through
    /// `cancel` or a handle from `cancel_arc`, as `cancel`.
    #[test]
    fn only_the_callers_cancel_reaches_the_transport_as_cancel() {
        let logged = |end: &dyn Fn(&Owned<Mock>)| {
            let f = fixture();
            let log = Arc::new(std::sync::Mutex::new(Vec::new()));
            let mock = Mock {
                n: 0,
                flag: Arc::clone(&f.flag),
                closes: Arc::clone(&f.closes),
                log: Arc::new(std::sync::Mutex::new(Vec::new())),
            };
            let owned = Owned::new(
                mock,
                Arc::new(LoggingCancel(Arc::clone(&log), Arc::clone(&f.cancel)))
                    as Arc<dyn TransportCancel>,
                (),
            );
            end(&owned);
            drop(owned);
            log.lock().unwrap().clone()
        };
        assert_eq!(logged(&|o| drop(o.close())), ["wake"], "close");
        assert_eq!(logged(&|_| {}), ["wake"], "the implicit drop");
        // Panics exist only where `std` can unwind.
        #[cfg(feature = "std")]
        assert_eq!(
            logged(&|o| {
                let _ = o.with_mut(|_| -> u32 { panic!("mutator boom") });
            }),
            ["wake"],
            "the retire after a panic"
        );
        // Then the drop's own wake.
        assert_eq!(logged(&|o| o.cancel()), ["cancel", "wake"], "Owned::cancel");
        assert_eq!(
            logged(&|o| o.cancel_arc().cancel()),
            ["cancel", "wake"],
            "a handle from cancel_arc"
        );
    }

    #[test]
    fn second_close_is_quiet_and_does_not_close_again() {
        let f = fixture();
        assert!(f.owned.close().is_ok());
        assert!(f.owned.close().is_ok(), "double close is Ok(())");
        assert_eq!(f.closes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn close_surfaces_the_inner_error_and_still_empties_the_slot() {
        let f = fixture();
        assert!(f.owned.with_mut(|m| m.n = u32::MAX).is_ok()); // arms Mock::close to fail
        match f.owned.close() {
            Err(CloseFailure::Inner(MockCloseError)) => {}
            other => panic!("expected CloseFailure::Inner, got {other:?}"),
        }
        assert!(
            f.owned.is_closed(),
            "the value was taken before its close ran"
        );
        assert!(
            f.owned.close().is_ok(),
            "and the retry is the quiet double close"
        );
    }

    #[test]
    #[cfg(feature = "std")]
    fn close_reports_a_panicking_close_and_still_empties_the_slot() {
        struct Explodes;
        impl Close for Explodes {
            type Error = MockCloseError;
            fn close(&mut self) -> Result<(), MockCloseError> {
                panic!("close boom")
            }
        }
        let flag = Arc::new(AtomicBool::new(false));
        let owned = Owned::new(
            Explodes,
            Arc::new(MockCancel {
                calls: AtomicU32::new(0),
                flag,
            }) as Arc<dyn TransportCancel>,
            (),
        );
        match owned.close() {
            Err(CloseFailure::Panicked { detail }) => assert_eq!(detail, "close boom"),
            other => panic!("expected CloseFailure::Panicked, got {other:?}"),
        }
        assert!(owned.is_closed());
        assert!(!owned.inner.is_poisoned());
    }

    #[test]
    #[cfg(feature = "std")]
    fn close_recovers_a_poisoned_mutex() {
        let f = fixture();
        poison(&f);
        assert!(
            f.owned.close().is_ok(),
            "Drop-never-panics: close always recovers"
        );
        assert_eq!(f.closes.load(Ordering::SeqCst), 1);
    }

    #[test]
    #[cfg(feature = "std")]
    fn close_catches_a_panicking_drop_of_the_taken_value() {
        // `close()` promises never to panic, because bindings call it from
        // their own `Drop`, where an escaping panic during unwind aborts the
        // process. That promise covers dropping the taken value too: `T`'s
        // `Drop` must run INSIDE the panic boundary, not after `close()`
        // returns.
        struct DropPanics;
        impl Close for DropPanics {
            type Error = MockCloseError;
            fn close(&mut self) -> Result<(), MockCloseError> {
                Ok(()) // the close itself succeeds; only the drop panics
            }
        }
        impl Drop for DropPanics {
            fn drop(&mut self) {
                panic!("drop boom");
            }
        }

        let flag = Arc::new(AtomicBool::new(false));
        let owned = Owned::new(
            DropPanics,
            Arc::new(MockCancel {
                calls: AtomicU32::new(0),
                flag,
            }) as Arc<dyn TransportCancel>,
            (),
        );
        match owned.close() {
            Err(CloseFailure::Panicked { detail }) => assert_eq!(detail, "drop boom"),
            other => panic!("expected CloseFailure::Panicked from the drop, got {other:?}"),
        }
        assert!(owned.is_closed());
    }

    #[test]
    #[cfg(feature = "std")]
    fn close_drop_panic_takes_precedence_over_an_inner_close_error() {
        // Ruled precedence: when `Close::close` returns an error AND the drop
        // then panics, the panic wins — it is the more severe signal and the
        // value is gone either way, so `Inner(e)` could tell the caller
        // nothing `Panicked` does not.
        struct FailsThenDropPanics;
        impl Close for FailsThenDropPanics {
            type Error = MockCloseError;
            fn close(&mut self) -> Result<(), MockCloseError> {
                Err(MockCloseError)
            }
        }
        impl Drop for FailsThenDropPanics {
            fn drop(&mut self) {
                panic!("drop boom after a failed close");
            }
        }

        let flag = Arc::new(AtomicBool::new(false));
        let owned = Owned::new(
            FailsThenDropPanics,
            Arc::new(MockCancel {
                calls: AtomicU32::new(0),
                flag,
            }) as Arc<dyn TransportCancel>,
            (),
        );
        match owned.close() {
            Err(CloseFailure::Panicked { detail }) => {
                assert_eq!(detail, "drop boom after a failed close");
            }
            other => panic!("the drop panic must win over CloseFailure::Inner, got {other:?}"),
        }
        assert!(owned.is_closed());
    }

    // ---- concurrency: nothing but with_mut/with_ref_blocking/take/is_closed/close
    // waits on the slot ----

    #[cfg(feature = "std")]
    const PARK_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
    /// Bound on how long a call that must NOT wait on the slot may take.
    ///
    /// Deliberately loose. It never asserts that an operation was *fast* —
    /// the tests only fail if the bound is exceeded, and the failure mode it
    /// catches (a call that took the lock behind a parked `with_mut`) blocks
    /// for `PARK_DEADLINE`, i.e. forever on this scale. So the only cost of a
    /// generous bound is how long a genuine regression takes to report, while
    /// a tight one would flake: these tests also run under ASan/TSan in the
    /// nightly sanitizers job, where thread scheduling is 5–15x slower.
    #[cfg(feature = "std")]
    const PROMPT: std::time::Duration = std::time::Duration::from_secs(10);

    /// Latch-and-poll with a bounded watchdog — never a wall-clock assert.
    #[cfg(feature = "std")]
    fn wait_for(deadline: std::time::Duration, f: impl Fn() -> bool) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < deadline {
            if f() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        f()
    }

    /// Park a thread inside `with_mut` until the shared cancel flag flips
    /// (the shape of a receive parked in libsrt that only the cancel handle
    /// can return). Returns the thread + an `entered` latch.
    #[cfg(feature = "std")]
    fn park_in_with_mut(
        f: &Fixture,
    ) -> (
        std::thread::JoinHandle<Result<u32, HandleState>>,
        Arc<AtomicBool>,
    ) {
        let entered = Arc::new(AtomicBool::new(false));
        let o = Arc::clone(&f.owned);
        let e = Arc::clone(&entered);
        let h = std::thread::spawn(move || {
            o.with_mut(|m| {
                e.store(true, Ordering::SeqCst);
                let start = std::time::Instant::now();
                while !m.flag.load(Ordering::SeqCst) {
                    assert!(
                        start.elapsed() < PARK_DEADLINE,
                        "parked closure was never released — watchdog"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                m.n += 1;
                m.n
            })
        });
        assert!(
            wait_for(PARK_DEADLINE, || entered.load(Ordering::SeqCst)),
            "never entered with_mut"
        );
        (h, entered)
    }

    #[test]
    #[cfg(feature = "std")]
    fn cancel_returns_promptly_while_another_thread_is_parked_in_with_mut() {
        let f = fixture();
        let (parked, _) = park_in_with_mut(&f);
        // cancel() from THIS thread must return without the slot.
        let canceller = {
            let o = Arc::clone(&f.owned);
            std::thread::spawn(move || o.cancel())
        };
        assert!(
            wait_for(PROMPT, || canceller.is_finished()),
            "cancel() waited on the parked slot"
        );
        canceller.join().unwrap();
        assert!(f.owned.is_cancelled());
        // The parked closure observes the fired handle and returns.
        assert_eq!(parked.join().unwrap(), Ok(1));
    }

    #[test]
    #[cfg(feature = "std")]
    fn snapshot_and_end_reason_and_is_cancelled_never_take_the_slot() {
        let f = fixture();
        // Record BEFORE parking so the reader exercises `end_reason()`'s
        // `Some` branch — an actual `OnceLock` read — rather than the
        // `self.end_reason.is_none()` short-circuit.
        f.end_reason.record(EndReason::EndOfStream);
        let (parked, _) = park_in_with_mut(&f);
        let reader = {
            let o = Arc::clone(&f.owned);
            std::thread::spawn(move || {
                let handle = o.cancel_arc(); // must not lease the slot
                (*o.snapshot(), o.end_reason(), o.is_cancelled(), handle)
            })
        };
        assert!(
            wait_for(PROMPT, || reader.is_finished()),
            "a snapshot getter or cancel_arc() waited on the parked slot"
        );
        let (snap, reason, cancelled, handle) = reader.join().unwrap();
        assert_eq!(
            (snap, reason, cancelled),
            ("snap", Some(EndReason::EndOfStream), false)
        );
        handle.cancel(); // release the parked thread THROUGH the handed-out handle
        assert_eq!(parked.join().unwrap(), Ok(1));
        assert!(f.owned.is_cancelled());
    }

    #[test]
    #[cfg(feature = "std")]
    fn close_from_another_thread_returns_the_parked_call_first() {
        let f = fixture();
        let (parked, _) = park_in_with_mut(&f);
        let closer = {
            let o = Arc::clone(&f.owned);
            std::thread::spawn(move || o.close())
        };
        assert!(
            wait_for(PROMPT, || closer.is_finished()),
            "close() blocked behind the parked with_mut"
        );
        assert!(closer.join().unwrap().is_ok());
        assert_eq!(
            parked.join().unwrap(),
            Ok(1),
            "the parked call completed (released by cancel), then close took the slot"
        );
        assert_eq!(f.closes.load(Ordering::SeqCst), 1);
        assert!(f.owned.is_closed());
    }

    #[test]
    #[cfg(feature = "std")]
    fn is_closed_and_try_with_ref_never_wait_on_a_parked_slot() {
        let f = fixture();
        let (parked, _) = park_in_with_mut(&f);
        let prober = {
            let o = Arc::clone(&f.owned);
            std::thread::spawn(move || (o.is_closed(), o.try_with_ref(|m| m.n)))
        };
        assert!(
            wait_for(PROMPT, || prober.is_finished()),
            "a non-blocking probe waited on the parked slot"
        );
        assert_eq!(
            prober.join().unwrap(),
            (false, None),
            "busy slot = still open; the probe declines rather than waits"
        );
        f.owned.cancel(); // release the parked thread
        let _ = parked.join().unwrap();
    }

    #[test]
    #[cfg(feature = "std")]
    fn is_held_is_true_only_while_another_thread_holds_the_slot() {
        let f = fixture();
        assert!(!f.owned.is_held(), "idle open slot");
        let (parked, _) = park_in_with_mut(&f);
        assert!(f.owned.is_held(), "a call parked inside with_mut holds it");
        f.owned.cancel(); // release the parked thread
        let _ = parked.join().unwrap();
        assert!(!f.owned.is_held(), "released after the call returned");
        poison(&f);
        assert!(!f.owned.is_held(), "a poisoned slot is not held");
        assert!(f.owned.take().is_some());
        assert!(!f.owned.is_held(), "an empty slot is not held");
    }

    /// ORDER PIN for the private `OwnedCancel` — the latch must be visible
    /// BEFORE the transport handle is fired.
    ///
    /// Firing the handle wakes a parked operation on ANOTHER thread, and that
    /// thread's very next act is to ask `is_cancelled()` whether the failure
    /// it just observed was caller-initiated. Latching afterwards loses that
    /// race: the woken reader sees `false` and relabels a caller cancel as a
    /// peer disconnect (at the C ABI: `TST_E_END_OF_STREAM` instead of
    /// `TST_E_CLOSED`). With the order reversed this shows up as an
    /// intermittent failure of the six
    /// `bindings/c/tests/receiving/cancel_first.rs` parked-recv tests.
    ///
    /// Deterministic — no polling: the transport handle reads the `Owned`'s
    /// own latch from INSIDE its `cancel()`, exactly where a woken reader
    /// would. `Weak` keeps the back-reference from forming an `Arc` cycle.
    #[test]
    fn owned_cancel_latches_before_it_fires_the_transport_handle() {
        struct OrderCancel {
            owned: std::sync::OnceLock<std::sync::Weak<Owned<u8, ()>>>,
            latch_seen_from_transport: std::sync::Mutex<Option<bool>>,
        }
        impl TransportCancel for OrderCancel {
            fn cancel(&self) {
                // The `Owned`'s own drop fires the cancel once more, when
                // the `Weak` can no longer upgrade; only the explicit cancel
                // below is under test.
                let Some(owned) = self
                    .owned
                    .get()
                    .expect("wired immediately after construction")
                    .upgrade()
                else {
                    return;
                };
                *self.latch_seen_from_transport.lock().unwrap() = Some(owned.is_cancelled());
            }
            // DELIBERATELY latch-less: `Owned::is_cancelled` ORs this in, so
            // a `true` here would satisfy the assertion below without
            // `OwnedCancel` having latched first and make the test vacuous.
            // (It must also not call back into `owned.is_cancelled()` — that
            // would recurse through the OR.)
            fn is_cancelled(&self) -> bool {
                false
            }
        }

        let c = Arc::new(OrderCancel {
            owned: std::sync::OnceLock::new(),
            latch_seen_from_transport: std::sync::Mutex::new(None),
        });
        let owned = Arc::new(Owned::new(
            0u8,
            Arc::clone(&c) as Arc<dyn TransportCancel>,
            (),
        ));
        c.owned
            .set(Arc::downgrade(&owned))
            .expect("set exactly once");

        owned.cancel();
        assert_eq!(
            *c.latch_seen_from_transport.lock().unwrap(),
            Some(true),
            "is_cancelled() must already be true when the transport handle is \
             fired — a woken reader relabels the cancel as end-of-stream otherwise"
        );
        assert!(
            owned.is_cancelled(),
            "and the latch is still set once cancel returns"
        );
    }

    #[test]
    fn owned_is_send_and_sync_for_a_send_but_not_sync_inner() {
        // The other half of the auto-trait claim: `Mutex<Option<T>>` is `Sync`
        // iff `T: Send`, so a `!Sync` inner still yields a `Send + Sync`
        // handle. `Cell<u32>` is `Send` but not `Sync`.
        fn assert_send_sync<X: Send + Sync>() {}
        assert_send_sync::<Owned<core::cell::Cell<u32>, ()>>();
    }

    #[test]
    #[cfg(feature = "std")]
    fn close_runs_the_inner_close_outside_the_lock() {
        // `close()` takes the value OUT of the slot and only then runs
        // `Close::close`. So while the inner close is parked, the slot is
        // empty AND unlocked: a BLOCKING `with_ref_blocking` from another thread must
        // answer `Err(Closed)` immediately instead of queueing behind it.
        struct GatedClose {
            gate: Arc<AtomicBool>,
            in_close: Arc<AtomicBool>,
        }
        impl Close for GatedClose {
            type Error = MockCloseError;
            fn close(&mut self) -> Result<(), MockCloseError> {
                self.in_close.store(true, Ordering::SeqCst);
                let start = std::time::Instant::now();
                while !self.gate.load(Ordering::SeqCst) {
                    assert!(
                        start.elapsed() < PARK_DEADLINE,
                        "close gate was never opened — watchdog"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Ok(())
            }
        }

        let gate = Arc::new(AtomicBool::new(false));
        let in_close = Arc::new(AtomicBool::new(false));
        let flag = Arc::new(AtomicBool::new(false));
        let owned = Arc::new(Owned::new(
            GatedClose {
                gate: Arc::clone(&gate),
                in_close: Arc::clone(&in_close),
            },
            Arc::new(MockCancel {
                calls: AtomicU32::new(0),
                flag,
            }) as Arc<dyn TransportCancel>,
            (),
        ));

        let closer = {
            let o = Arc::clone(&owned);
            std::thread::spawn(move || o.close())
        };
        assert!(
            wait_for(PARK_DEADLINE, || in_close.load(Ordering::SeqCst)),
            "never entered Close::close"
        );

        let reader = {
            let o = Arc::clone(&owned);
            std::thread::spawn(move || {
                o.with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |_| ())
            })
        };
        assert!(
            wait_for(PROMPT, || reader.is_finished()),
            "with_ref_blocking queued behind Close::close — the inner close is running under the lock"
        );
        assert_eq!(
            reader.join().unwrap(),
            Err(HandleState::Closed),
            "the value was taken before its close ran"
        );

        gate.store(true, Ordering::SeqCst);
        assert!(closer.join().unwrap().is_ok());
    }

    // ---- Owned over a FlagCancel ----

    #[test]
    fn owned_cancel_latches_both_flags_over_a_flag_cancel() {
        use tst_core::cancel::FlagCancel;
        let fresh = Arc::new(FlagCancel::new());
        let owned = Owned::new(0u8, Arc::clone(&fresh) as Arc<dyn TransportCancel>, ());
        assert!(!owned.is_cancelled());
        assert!(!fresh.is_cancelled());
        owned.cancel();
        assert!(fresh.is_cancelled());
        assert!(owned.is_cancelled());
    }

    // ---- implicit drop ----

    /// A `MockCancel` as the `Arc<dyn TransportCancel>` an `Owned` takes,
    /// plus the flag it flips.
    fn mock_cancel() -> (Arc<dyn TransportCancel>, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(MockCancel {
            calls: AtomicU32::new(0),
            flag: Arc::clone(&flag),
        });
        (cancel as Arc<dyn TransportCancel>, flag)
    }

    #[test]
    fn dropping_an_owned_with_a_value_fires_the_cancel_first() {
        let (cancel, flag) = mock_cancel();
        let seen = Arc::new(AtomicBool::new(false));
        struct SeesCancel(Arc<AtomicBool>, Arc<AtomicBool>);
        impl Drop for SeesCancel {
            fn drop(&mut self) {
                self.1
                    .store(self.0.load(Ordering::SeqCst), Ordering::SeqCst);
            }
        }
        drop(Owned::new(
            SeesCancel(flag.clone(), seen.clone()),
            cancel,
            (),
        ));
        assert!(
            seen.load(Ordering::SeqCst),
            "the value's Drop ran after the cancel"
        );
    }

    #[test]
    fn dropping_an_emptied_owned_does_not_fire_the_cancel() {
        let (cancel, flag) = mock_cancel();
        let o = Owned::new(7u32, cancel, ());
        assert_eq!(o.take(), Some(7));
        drop(o);
        assert!(!flag.load(Ordering::SeqCst));
    }

    /// The managed-sender shape a binding retires after its peer is gone:
    /// every inner send and every reconnect fails, the policy retries
    /// forever, and a partial bundle is still buffered, so `Sender::drop`'s
    /// flush enters the reconnect loop. Only a fired cancel makes that flush
    /// return.
    #[cfg(feature = "std")]
    fn owned_managed_sender_after_the_peer_is_lost() -> Owned<impl Send + 'static, ()> {
        use crate::reconnect::{BackoffStrategy, ManagedTransport, ReconnectPolicy};
        use crate::sender::{Sender, SenderConfig};
        use tst_core::transport::{BrokenCause, Transport, TransportError};

        fn broken() -> TransportError {
            TransportError::Broken {
                msg: "peer lost".into(),
                errno_code: None,
                cause: BrokenCause::Unspecified,
            }
        }
        struct Lost;
        impl Transport for Lost {
            fn send_bytes(&mut self, _: &[u8]) -> Result<(), TransportError> {
                Err(broken())
            }
            fn max_payload(&self) -> usize {
                1316
            }
            fn is_alive(&self) -> bool {
                false
            }
            fn close(&mut self) {}
        }

        let policy = ReconnectPolicy {
            max_attempts: None,
            backoff: BackoffStrategy::Constant(std::time::Duration::from_millis(50)),
            ..ReconnectPolicy::default()
        };
        let managed = ManagedTransport::new(Lost, || Err::<Lost, _>(broken()), policy)
            .expect("the policy validates");
        let cancel = managed
            .cancel_handle()
            .expect("a managed transport has one");
        let mut sender = Sender::new(managed, SenderConfig::default());
        // Three packets: fewer than a bundle, so they stay buffered and only
        // the drop's flush tries to send them.
        let mut ts = [0u8; 3 * 188];
        for p in ts.chunks_mut(188) {
            p[0] = 0x47;
            p[1] = 0x1F;
            p[2] = 0xFF;
            p[3] = 0x10;
        }
        sender
            .send_ts(&ts)
            .expect("a partial bundle is only buffered");
        Owned::new(sender, cancel as Arc<dyn TransportCancel>, ())
    }

    /// A binding drops the managed sender without `close()`; the cancel
    /// that `Owned`'s drop fires first is what makes the flush return.
    #[test]
    #[cfg(feature = "std")]
    fn dropping_a_managed_sender_owned_after_the_peer_is_lost_returns_promptly() {
        let owned = owned_managed_sender_after_the_peer_is_lost();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(owned);
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(tst_test_helpers::timing::scaled(
                std::time::Duration::from_secs(2)
            ))
            .is_ok(),
            "dropping the Owned parked in the reconnect loop"
        );
    }

    // ---- mutator-panic retirement + double panics ----

    /// A value whose `Drop` records whether the cancel handle had fired.
    #[cfg(feature = "std")]
    struct RecordsCancelAtDrop {
        flag: Arc<AtomicBool>,
        log: Arc<std::sync::Mutex<Vec<&'static str>>>,
    }
    #[cfg(feature = "std")]
    impl Drop for RecordsCancelAtDrop {
        fn drop(&mut self) {
            let entry = if self.flag.load(Ordering::SeqCst) {
                "drop:cancelled"
            } else {
                "drop:live"
            };
            self.log.lock().unwrap().push(entry);
        }
    }

    #[test]
    #[cfg(feature = "std")]
    fn with_mut_panic_fires_cancel_before_the_taken_value_drops() {
        let flag = Arc::new(AtomicBool::new(false));
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cancel = Arc::new(MockCancel {
            calls: AtomicU32::new(0),
            flag: Arc::clone(&flag),
        });
        let owned = Owned::new(
            RecordsCancelAtDrop {
                flag,
                log: Arc::clone(&log),
            },
            Arc::clone(&cancel) as Arc<dyn TransportCancel>,
            (),
        );
        let r = owned.with_mut(|_| -> u32 { panic!("mutator boom") });
        assert_eq!(
            r,
            Err(HandleState::Panicked {
                detail: String::from("mutator boom")
            })
        );
        assert_eq!(log.lock().unwrap().as_slice(), &["drop:cancelled"]);
        assert_eq!(cancel.calls.load(Ordering::SeqCst), 1);
        assert!(owned.is_cancelled());
    }

    #[test]
    #[cfg(feature = "std")]
    fn with_mut_panic_drops_the_value_outside_the_slot_lock() {
        // The value's Drop announces itself, then blocks until the test
        // says "go"; while it is blocked the slot lock must be free.
        struct GatedDrop {
            dropping: std::sync::mpsc::Sender<()>,
            go: std::sync::mpsc::Receiver<()>,
        }
        impl Drop for GatedDrop {
            fn drop(&mut self) {
                let _ = self.dropping.send(());
                let _ = self.go.recv_timeout(PARK_DEADLINE);
            }
        }
        let (dropping_tx, dropping) = std::sync::mpsc::channel();
        let (go, go_rx) = std::sync::mpsc::channel();
        let (cancel, _flag) = mock_cancel();
        let owned = Arc::new(Owned::new(
            GatedDrop {
                dropping: dropping_tx,
                go: go_rx,
            },
            cancel,
            (),
        ));
        let panicker = {
            let o = Arc::clone(&owned);
            std::thread::spawn(move || o.with_mut(|_| -> u32 { panic!("mutator boom") }))
        };
        dropping
            .recv_timeout(tst_test_helpers::timing::scaled(
                std::time::Duration::from_secs(2),
            ))
            .expect("the taken value's drop started");
        assert!(
            owned.inner.try_lock().is_ok(),
            "the value drops with the slot lock released"
        );
        go.send(()).unwrap();
        assert!(matches!(
            panicker.join().unwrap(),
            Err(HandleState::Panicked { .. })
        ));
        assert!(owned.is_closed());
    }

    #[test]
    #[cfg(feature = "std")]
    fn with_mut_panic_over_a_parked_managed_sender_returns_promptly() {
        // A mutator panic retires the shell like a drop does: without the
        // cancel first, the dropped sender's flush enters the reconnect
        // loop and never returns.
        let owned = owned_managed_sender_after_the_peer_is_lost();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = owned.with_mut(|_| -> u32 { panic!("mutator boom") });
            let _ = tx.send(r);
        });
        let r = rx
            .recv_timeout(tst_test_helpers::timing::scaled(
                std::time::Duration::from_secs(2),
            ))
            .expect("a mutator panic over a managed sender parked in the reconnect loop");
        assert_eq!(
            r,
            Err(HandleState::Panicked {
                detail: String::from("mutator boom")
            })
        );
    }

    #[test]
    #[cfg(feature = "std")]
    fn close_with_a_panicking_close_and_a_panicking_drop_reports_the_close_panic() {
        // The value's Drop must not run while the close panic unwinds: a
        // panic during an unwind aborts the process.
        struct BothPanic;
        impl Close for BothPanic {
            type Error = MockCloseError;
            fn close(&mut self) -> Result<(), MockCloseError> {
                panic!("close boom")
            }
        }
        impl Drop for BothPanic {
            fn drop(&mut self) {
                panic!("drop boom");
            }
        }
        let (cancel, _flag) = mock_cancel();
        let owned = Owned::new(BothPanic, cancel, ());
        assert!(matches!(
            owned.close(),
            Err(CloseFailure::Panicked { detail }) if detail == "close boom"
        ));
        assert!(owned.is_closed());
        assert!(!owned.inner.is_poisoned());
    }

    // ---- cancel-gated data-plane entries ----

    #[test]
    fn with_mut_unless_cancelled_refuses_after_cancel_and_keeps_the_slot() {
        let f = fixture();
        assert_eq!(
            f.owned.with_mut_unless_cancelled(|m| m.n),
            Ok(0),
            "runs before a cancel"
        );
        f.owned.cancel();
        assert_eq!(
            f.owned.with_mut_unless_cancelled(|m| m.n),
            Err(HandleState::Cancelled)
        );
        assert!(!f.owned.is_closed(), "the value stays until close()");
        assert_eq!(
            f.owned.with_mut(|m| m.n),
            Ok(0),
            "plain with_mut is NOT gated: the H.264 drain path relies on it"
        );
    }

    #[test]
    fn with_ref_blocking_unless_cancelled_refuses_after_cancel() {
        let f = fixture();
        let why = BlockingReason::NoAnswerWithoutSlot;
        assert_eq!(
            f.owned.with_ref_blocking_unless_cancelled(why, |m| m.n),
            Ok(0),
            "runs before a cancel"
        );
        f.owned.cancel_arc().cancel(); // a handed-out handle gates it too
        assert_eq!(
            f.owned.with_ref_blocking_unless_cancelled(why, |m| m.n),
            Err(HandleState::Cancelled)
        );
        assert!(!f.owned.is_closed(), "the value stays until close()");
        assert_eq!(
            f.owned.with_ref_blocking(why, |m| m.n),
            Ok(0),
            "plain with_ref_blocking is NOT gated"
        );
    }

    #[test]
    fn cancelled_state_maps_to_the_closed_kind() {
        use crate::binding::{BindingError, BindingErrorKind};
        let e: BindingError = HandleState::Cancelled.into();
        assert_eq!(
            (e.kind, e.detail.as_str()),
            (BindingErrorKind::Closed, "cancelled from another thread")
        );
    }

    #[test]
    #[cfg(feature = "std")]
    fn a_gated_refusal_records_cancelled_unless_a_reason_is_already_recorded() {
        let f = fixture();
        f.owned.cancel();
        let _ = f.owned.with_mut_unless_cancelled(|m| m.n);
        assert_eq!(f.owned.end_reason(), Some(EndReason::Cancelled));

        let g = fixture();
        g.end_reason.record(EndReason::EndOfStream);
        g.owned.cancel();
        let why = BlockingReason::NoAnswerWithoutSlot;
        let _ = g.owned.with_ref_blocking_unless_cancelled(why, |m| m.n);
        assert_eq!(
            g.owned.end_reason(),
            Some(EndReason::EndOfStream),
            "the first recorded reason wins"
        );
    }

    #[test]
    fn a_gated_call_after_close_reports_closed_not_cancelled() {
        // `close()` cancels first, but an emptied slot is `Closed`: a binding's
        // `finish()` after `close()` stays a quiet no-op.
        let f = fixture();
        assert!(f.owned.close().is_ok());
        assert!(f.owned.is_cancelled());
        assert_eq!(
            f.owned.with_mut_unless_cancelled(|m| m.n),
            Err(HandleState::Closed)
        );
        assert_eq!(
            f.owned
                .with_ref_blocking_unless_cancelled(BlockingReason::IsItselfBlocking, |m| m.n),
            Err(HandleState::Closed)
        );
    }

    #[test]
    fn the_gate_ignores_a_transport_internal_latch() {
        // The shell's own `finish()` closes its transport, which fires the
        // transport's handle: that is not a caller cancel.
        let f = fixture();
        f.cancel.cancel(); // the transport-side handle only
        assert!(
            f.owned.is_cancelled(),
            "is_cancelled still ORs the transport latch"
        );
        assert_eq!(f.owned.with_mut_unless_cancelled(|m| m.n), Ok(0));
        assert_eq!(
            f.owned
                .with_ref_blocking_unless_cancelled(BlockingReason::IsItselfBlocking, |m| m.n),
            Ok(0)
        );
    }
}

#[cfg(all(test, feature = "std"))]
mod ending_tests {
    use super::*;
    use crate::binding::shells::SendHalf;
    use crate::ending::testing::{EndLog, Ends, Gate, seen, wait_for};
    use crate::{MuxSender, RawSender, RawSenderConfig, Sender, SenderConfig};
    use alloc::vec::Vec;
    use core::convert::Infallible;
    use std::sync::Mutex;
    use tst_core::cancel::FlagCancel;

    /// What a [`Probe`]'s `close` and `Drop` read as the ending.
    type Readings = Arc<Mutex<Vec<(&'static str, Ending)>>>;

    /// A value whose `close` (which may panic after it reads) and `Drop`
    /// record the ending they read for its transport.
    struct Probe {
        t: EndLog,
        readings: Readings,
        close_panics: bool,
    }

    impl Close for Probe {
        type Error = Infallible;
        fn close(&mut self) -> Result<(), Infallible> {
            let e = ending::at_end(&self.t);
            self.readings.lock().unwrap().push(("close", e));
            assert!(!self.close_panics, "close panics");
            Ok(())
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            let e = ending::at_end(&self.t);
            self.readings.lock().unwrap().push(("drop", e));
        }
    }

    /// An `Owned` over a [`Probe`] whose cancel is its transport's latch,
    /// and that latch: firing it directly is what Python's exit hook does.
    fn probe(close_panics: bool) -> (Owned<Probe>, FlagCancel, Readings) {
        let (t, _) = EndLog::new();
        let latch = t.latch.clone();
        let readings = Readings::default();
        let value = Probe {
            t,
            readings: Arc::clone(&readings),
            close_panics,
        };
        let owned = Owned::new(value, Arc::new(latch.clone()), ());
        (owned, latch, readings)
    }

    fn read(r: &Readings) -> Vec<(&'static str, Ending)> {
        r.lock().unwrap().clone()
    }

    #[test]
    fn close_after_the_callers_cancel_reads_abandon() {
        let (owned, _, r) = probe(false);
        owned.cancel();
        owned.close().expect("close");
        assert_eq!(read(&r)[0], ("close", Ending::Abandon));

        let (owned, _, r) = probe(false);
        owned.cancel_arc().cancel();
        owned.close().expect("close");
        assert_eq!(read(&r)[0], ("close", Ending::Abandon));
    }

    /// The handle below the `Owned` fired directly (Python's exit hook) is
    /// not the caller's cancel, and neither is the wake `close` fires.
    #[test]
    fn close_without_the_callers_cancel_reads_close() {
        let (owned, latch, r) = probe(false);
        latch.cancel();
        owned.close().expect("close");
        assert_eq!(
            read(&r),
            [("close", Ending::Close), ("drop", Ending::Close)]
        );

        let (owned, latch, r) = probe(false);
        owned.close().expect("close");
        assert!(latch.is_cancelled(), "close wakes first");
        assert_eq!(
            read(&r),
            [("close", Ending::Close), ("drop", Ending::Close)]
        );
    }

    #[test]
    fn a_send_half_is_abandoned_exactly_after_the_callers_cancel() {
        for cancelled in [false, true] {
            let (t, ends) = EndLog::new();
            let latch = t.latch.clone();
            let owned = Owned::new(SendHalf(t), Arc::new(latch), ());
            if cancelled {
                owned.cancel();
            }
            owned.close().expect("close");
            let want = if cancelled { "abandon" } else { "close" };
            assert_eq!(seen(&ends), [want], "cancelled {cancelled}");
        }
    }

    /// A `close` that panics leaves the value's `Drop` to end it; that drop
    /// still reads the caller's mark, not the wake's latch.
    #[test]
    fn the_drop_after_a_panicking_close_reads_the_callers_mark() {
        for (cancelled, want) in [(false, Ending::Close), (true, Ending::Abandon)] {
            let (owned, _, r) = probe(true);
            if cancelled {
                owned.cancel();
            }
            let got = owned.close();
            assert!(matches!(got, Err(CloseFailure::Panicked { .. })), "{got:?}");
            assert_eq!(
                read(&r),
                [("close", want), ("drop", want)],
                "cancelled {cancelled}"
            );
        }
    }

    /// A real `Sender`'s close inside `Owned::close`: the wake set the
    /// transport's latch, and the transport is still closed.
    #[test]
    fn a_sender_closed_through_owned_closes_its_transport() {
        let (t, ends) = EndLog::new();
        let s = Sender::new(t, SenderConfig::default());
        let c: Arc<dyn TransportCancel> = s.cancel_handle().expect("a cancel handle");
        let owned = Owned::new(s, c, ());
        owned.close().expect("close");
        assert_eq!(seen(&ends), ["close"]);
    }

    #[test]
    fn the_implicit_drop_reads_the_callers_mark() {
        for (cancelled, want) in [(false, Ending::Close), (true, Ending::Abandon)] {
            let (owned, latch, r) = probe(false);
            if cancelled {
                owned.cancel();
            }
            drop(owned);
            assert!(latch.is_cancelled(), "the drop wakes first");
            assert_eq!(read(&r), [("drop", want)], "cancelled {cancelled}");
        }
    }

    #[test]
    fn a_panic_retire_reads_the_callers_mark() {
        for (cancelled, want) in [(false, Ending::Close), (true, Ending::Abandon)] {
            let (owned, _, r) = probe(false);
            if cancelled {
                owned.cancel();
            }
            let got: Result<(), HandleState> = owned.with_mut(|_| panic!("retire"));
            assert!(matches!(got, Err(HandleState::Panicked { .. })), "{got:?}");
            assert_eq!(read(&r), [("drop", want)], "cancelled {cancelled}");
        }
    }

    /// A `close` on another thread wakes a call parked in `with_mut`, which
    /// then panics: the panic retire reads the mark after that wake, and the
    /// wake is not the caller's cancel.
    #[test]
    fn a_panic_retire_after_another_threads_close_reads_close() {
        let (owned, latch, r) = probe(false);
        let owned = Arc::new(owned);
        let parked = Arc::new(AtomicBool::new(false));
        let call = {
            let (owned, parked) = (Arc::clone(&owned), Arc::clone(&parked));
            std::thread::spawn(move || {
                let got: Result<(), HandleState> = owned.with_mut(|_| {
                    parked.store(true, Ordering::SeqCst);
                    wait_for("the close's wake", || latch.is_cancelled());
                    panic!("woken");
                });
                matches!(got, Err(HandleState::Panicked { .. }))
            })
        };
        wait_for("the call parked", || parked.load(Ordering::SeqCst));
        owned.close().expect("close");
        assert!(call.join().expect("the parked call"), "it panicked");
        assert_eq!(read(&r), [("drop", Ending::Close)]);
    }

    /// A `close` that starts after another thread's `close` has woken the
    /// value (that close held inside its cancel, before its take) reads the
    /// mark after the wake, and ends the value: the wake is not the
    /// caller's cancel.
    #[test]
    fn a_close_after_another_threads_wake_reads_close() {
        let (t, _) = EndLog::new();
        let gate = Gate::new(t.latch.clone(), true);
        let r = Readings::default();
        let value = Probe {
            t,
            readings: Arc::clone(&r),
            close_panics: false,
        };
        let owned = Arc::new(Owned::new(
            value,
            Arc::clone(&gate) as Arc<dyn TransportCancel>,
            (),
        ));
        let first = {
            let owned = Arc::clone(&owned);
            std::thread::spawn(move || owned.close().expect("the first close"))
        };
        wait_for("the first close's wake", || gate.is_cancelled());
        owned.close().expect("the second close");
        gate.open();
        first.join().expect("the first close");
        assert_eq!(
            read(&r),
            [("close", Ending::Close), ("drop", Ending::Close)]
        );
    }

    /// Only an end decides the ending. A call that is not one (each of the
    /// four entries) leaves it open: the caller's cancel after such a call
    /// still makes the `close` an abandon.
    #[test]
    fn a_call_before_the_callers_cancel_does_not_decide_the_ending() {
        type Call = fn(&Owned<Probe>) -> Result<(), HandleState>;
        let calls: [(&str, Call); 4] = [
            ("with_mut", |o| o.with_mut(|_| ())),
            ("with_mut_unless_cancelled", |o| {
                o.with_mut_unless_cancelled(|_| ())
            }),
            ("with_ref_blocking", |o| {
                o.with_ref_blocking(BlockingReason::NoAnswerWithoutSlot, |_| ())
            }),
            ("with_ref_blocking_unless_cancelled", |o| {
                o.with_ref_blocking_unless_cancelled(BlockingReason::NoAnswerWithoutSlot, |_| ())
            }),
        ];
        for (name, call) in calls {
            let (owned, _, r) = probe(false);
            assert_eq!(call(&owned), Ok(()), "{name}");
            owned.cancel();
            owned.close().expect("close");
            assert_eq!(
                read(&r),
                [("close", Ending::Abandon), ("drop", Ending::Abandon)],
                "after {name}"
            );
        }
    }

    /// The first `close` read the mark before the caller's cancel (it is
    /// held inside its wake, before its take). A second `close` that starts
    /// after that cancel and ends the value uses the first one's answer.
    #[test]
    fn a_close_that_overtakes_the_first_keeps_its_ending_after_a_later_cancel() {
        let (t, _) = EndLog::new();
        let gate = Gate::new(t.latch.clone(), true);
        let r = Readings::default();
        let value = Probe {
            t,
            readings: Arc::clone(&r),
            close_panics: false,
        };
        let owned = Arc::new(Owned::new(
            value,
            Arc::clone(&gate) as Arc<dyn TransportCancel>,
            (),
        ));
        let first = {
            let owned = Arc::clone(&owned);
            std::thread::spawn(move || owned.close().expect("the first close"))
        };
        wait_for("the first close's wake", || gate.is_holding());
        owned.cancel_arc().cancel();
        owned.close().expect("the second close");
        gate.open();
        first.join().expect("the first close");
        assert_eq!(
            read(&r),
            [("close", Ending::Close), ("drop", Ending::Close)]
        );
    }

    /// The same for a panic retire: a `close` on another thread read the
    /// mark and woke the parked call, the caller's cancel came next, and the
    /// call then panicked. Its retire uses the close's answer.
    #[test]
    fn a_panic_retire_after_a_close_keeps_its_ending_after_a_later_cancel() {
        let (owned, latch, r) = probe(false);
        let owned = Arc::new(owned);
        let parked = Arc::new(AtomicBool::new(false));
        let go = Arc::new(AtomicBool::new(false));
        let call = {
            let (owned, parked, go) = (Arc::clone(&owned), Arc::clone(&parked), Arc::clone(&go));
            std::thread::spawn(move || {
                let got: Result<(), HandleState> = owned.with_mut(|_| {
                    parked.store(true, Ordering::SeqCst);
                    wait_for("the cancel after the close's wake", || {
                        go.load(Ordering::SeqCst)
                    });
                    panic!("woken");
                });
                matches!(got, Err(HandleState::Panicked { .. }))
            })
        };
        wait_for("the call parked", || parked.load(Ordering::SeqCst));
        let closing = {
            let owned = Arc::clone(&owned);
            std::thread::spawn(move || owned.close().expect("close"))
        };
        wait_for("the close's wake", || latch.is_cancelled());
        owned.cancel();
        go.store(true, Ordering::SeqCst);
        assert!(call.join().expect("the parked call"), "it panicked");
        closing.join().expect("the close");
        assert_eq!(read(&r), [("drop", Ending::Close)]);
    }

    /// An `Owned` over a [`Probe`] that reads `mark` beside its own, as a
    /// shell converted from a push session reads the session's mark.
    fn owned_reading_mark(mark: &Arc<AtomicBool>) -> (Owned<Probe>, FlagCancel, Readings) {
        let (owned, latch, r) = probe(false);
        (owned.with_caller_mark(Some(Arc::clone(mark))), latch, r)
    }

    /// A carried mark set before the end is the caller's cancel at every
    /// end: `close`, the implicit drop and a panic retire.
    #[test]
    fn a_carried_mark_counts_at_every_end() {
        for set in [false, true] {
            let want = if set { Ending::Abandon } else { Ending::Close };
            let mark = Arc::new(AtomicBool::new(set));
            let (owned, _, r) = owned_reading_mark(&mark);
            owned.close().expect("close");
            assert_eq!(
                read(&r),
                [("close", want), ("drop", want)],
                "close, set {set}"
            );

            let (owned, _, r) = owned_reading_mark(&mark);
            drop(owned);
            assert_eq!(read(&r), [("drop", want)], "drop, set {set}");

            let (owned, _, r) = owned_reading_mark(&mark);
            let got: Result<(), HandleState> = owned.with_mut(|_| panic!("retire"));
            assert!(matches!(got, Err(HandleState::Panicked { .. })), "{got:?}");
            assert_eq!(read(&r), [("drop", want)], "retire, set {set}");
        }
    }

    /// The mark is shared: set after the `Owned` was built, it counts. The
    /// `Owned`'s own wake and its own caller's cancel leave it as it was.
    #[test]
    fn a_carried_mark_is_shared_and_only_read() {
        let mark = Arc::new(AtomicBool::new(false));
        let (owned, _, r) = owned_reading_mark(&mark);
        mark.store(true, Ordering::SeqCst);
        owned.close().expect("close");
        assert_eq!(read(&r)[0], ("close", Ending::Abandon));

        let mark = Arc::new(AtomicBool::new(false));
        let (owned, latch, r) = owned_reading_mark(&mark);
        owned.close().expect("close");
        assert!(latch.is_cancelled(), "close wakes first");
        assert!(
            !mark.load(Ordering::SeqCst),
            "the wake set the carried mark"
        );
        assert_eq!(
            read(&r),
            [("close", Ending::Close), ("drop", Ending::Close)]
        );

        let (owned, _, _) = owned_reading_mark(&mark);
        owned.cancel();
        assert!(
            !mark.load(Ordering::SeqCst),
            "the cancel set the carried mark"
        );
    }

    /// A carried mark, once set, closes both gated entries as the handle's
    /// own cancel does: a handle taken from the session before the
    /// conversion and fired after it ends the shell's data plane. The
    /// ungated entries still run.
    #[test]
    fn a_carried_mark_refuses_both_gated_entries() {
        let why = BlockingReason::NoAnswerWithoutSlot;
        let mark = Arc::new(AtomicBool::new(false));
        let (owned, _, _) = owned_reading_mark(&mark);
        assert_eq!(owned.with_mut_unless_cancelled(|_| 1), Ok(1));
        assert_eq!(owned.with_ref_blocking_unless_cancelled(why, |_| 2), Ok(2));
        mark.store(true, Ordering::SeqCst);
        assert_eq!(
            owned.with_mut_unless_cancelled(|_| 1),
            Err(HandleState::Cancelled)
        );
        assert_eq!(
            owned.with_ref_blocking_unless_cancelled(why, |_| 2),
            Err(HandleState::Cancelled)
        );
        assert_eq!(owned.with_mut(|_| 3), Ok(3), "with_mut is not gated");
        assert_eq!(owned.with_ref_blocking(why, |_| 4), Ok(4));
    }

    /// The library's own wake of the session (its cancel fired without the
    /// caller's mark) leaves the gated entries open.
    #[test]
    fn a_wake_below_a_carried_mark_leaves_the_gated_entries_open() {
        let mark = Arc::new(AtomicBool::new(false));
        let (owned, latch, _) = owned_reading_mark(&mark);
        latch.cancel();
        assert_eq!(owned.with_mut_unless_cancelled(|_| 1), Ok(1));
        assert_eq!(
            owned.with_ref_blocking_unless_cancelled(BlockingReason::NoAnswerWithoutSlot, |_| 2),
            Ok(2)
        );
    }

    /// A carried mark set after `close` has read it (the close held inside
    /// its wake, before its take) does not count: the ordinary close.
    #[test]
    fn a_carried_mark_set_after_the_close_read_it_does_not_count() {
        let (t, _) = EndLog::new();
        let gate = Gate::new(t.latch.clone(), true);
        let r = Readings::default();
        let value = Probe {
            t,
            readings: Arc::clone(&r),
            close_panics: false,
        };
        let mark = Arc::new(AtomicBool::new(false));
        let owned = Arc::new(
            Owned::new(value, Arc::clone(&gate) as Arc<dyn TransportCancel>, ())
                .with_caller_mark(Some(Arc::clone(&mark))),
        );
        let closing = {
            let owned = Arc::clone(&owned);
            std::thread::spawn(move || owned.close().expect("close"))
        };
        wait_for("the close's wake", || gate.is_holding());
        mark.store(true, Ordering::SeqCst);
        gate.open();
        closing.join().expect("the close");
        assert_eq!(
            read(&r),
            [("close", Ending::Close), ("drop", Ending::Close)]
        );
    }

    /// First end wins through `Owned` too: the shell ended (`finish`, or a
    /// raw sender's `close`), then the caller's cancel, then `Owned::close`
    /// or the implicit drop. The transport's first end is `close`, and it
    /// is never abandoned.
    #[test]
    fn after_the_shells_own_end_the_callers_cancel_abandons_nothing() {
        fn check(ends: &Ends, what: &str) {
            let ends = seen(ends);
            assert_eq!(ends.first(), Some(&"close"), "{what}: {ends:?}");
            assert!(!ends.contains(&"abandon"), "{what}: {ends:?}");
        }
        for by_close in [true, false] {
            let (t, ends) = EndLog::new();
            let s = Sender::new(t, SenderConfig::default());
            let c: Arc<dyn TransportCancel> = s.cancel_handle().expect("a cancel handle");
            let owned = Owned::new(s, c, ());
            owned
                .with_mut(|s| s.finish())
                .expect("slot")
                .expect("finish");
            owned.cancel();
            finish_off(owned, by_close);
            check(&ends, "Sender");

            let (t, ends) = EndLog::new();
            let m = MuxSender::new(t, mux_config()).expect("mux sender");
            let c: Arc<dyn TransportCancel> = m.cancel_handle().expect("a cancel handle");
            let owned = Owned::new(m, c, ());
            owned
                .with_mut(|m| m.finish())
                .expect("slot")
                .expect("finish");
            owned.cancel();
            finish_off(owned, by_close);
            check(&ends, "MuxSender");

            let (t, ends) = EndLog::new();
            let r = RawSender::new(t, RawSenderConfig::default());
            let c: Arc<dyn TransportCancel> = r.cancel_handle().expect("a cancel handle");
            let owned = Owned::new(r, c, ());
            owned.with_mut(RawSender::close).expect("slot");
            owned.cancel();
            finish_off(owned, by_close);
            check(&ends, "RawSender");
        }
    }

    fn finish_off<T: Close>(owned: Owned<T>, by_close: bool) {
        if by_close {
            owned.close().expect("close");
        } else {
            drop(owned);
        }
    }

    fn mux_config() -> tst_core::mpegts::mux::MuxerConfig {
        use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x1011, VideoCodec::H264);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        b.build().expect("config")
    }
}
