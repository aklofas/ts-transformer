//! How a sending shell ends its transport: [`Transport::close`], or
//! [`Transport::abandon`] when its caller fired its cancel before the end.
//!
//! A shell reads the ending at the START of its own end, before it fires
//! any cancel of its own: a cancel the library fires to wake a parked call
//! is not the caller's, and must end with the ordinary close. A shell whose
//! end can run on several threads (`MuxSender::close` takes `&self`) reads
//! it once, at its first end, and every later end uses that answer. Inner
//! layers never decide: a wrapper's `close` closes its inner transport and
//! its `abandon` abandons it.
//!
//! The binding layer cannot be read off the latch: it fires the shell's
//! cancel itself before it ends the shell. It knows whose cancel it was and
//! says so through [`scoped`], which every reader below takes over the
//! latch. **Any binding path that fires a shell's cancel itself and then
//! ends the shell must go through [`crate::binding::Owned::close`] or
//! [`scoped`].**
//!
//! Without `std` there is no scope, and the readers read the latch.
//!
//! Two more parts of an end are shared here by the shells that keep what a
//! transport refused (`Sender`, `MuxSender`): `begin`, which lets the
//! transport wait for room, and `report`, what `finish` answers.
//!
//! Public, hidden, for one more reader outside this crate: an RTSP push
//! reads the ending at the start of its own end, and the bindings' push
//! sessions end it inside [`crate::binding::parking::ParkingSlot::end`]'s
//! scope.

use alloc::string::String;
use alloc::sync::Arc;

use tst_core::transport::{
    BrokenCause, RECEIVER_BEHIND, Transport, TransportCancel, TransportError,
};

/// How a shell ends its transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// [`Transport::close`].
    Close,
    /// [`Transport::abandon`].
    Abandon,
}

impl Ending {
    pub(crate) fn apply<T: Transport + ?Sized>(self, t: &mut T) {
        match self {
            Self::Close => t.close(),
            Self::Abandon => t.abandon(),
        }
    }
}

#[cfg(feature = "std")]
std::thread_local! {
    static SCOPE: core::cell::Cell<Option<Ending>> = const { core::cell::Cell::new(None) };
}

/// The ending for `t`: the scope's, if one is set, else `Abandon` when its
/// cancel is latched, else `Close`.
pub fn at_end<T: Transport + ?Sized>(t: &T) -> Ending {
    at_end_of(t.cancel_handle().as_ref())
}

/// [`at_end`] over a stored cancel handle, for a shell that cannot reach its
/// transport without a lock a parked send holds.
pub fn at_end_of(cancel: Option<&Arc<dyn TransportCancel + Send + Sync>>) -> Ending {
    #[cfg(feature = "std")]
    if let Some(e) = SCOPE.try_with(core::cell::Cell::get).ok().flatten() {
        return e;
    }
    if cancel.is_some_and(|c| c.is_cancelled()) {
        Ending::Abandon
    } else {
        Ending::Close
    }
}

/// Run `f` with every reader on this thread answering `e`. The previous
/// answer comes back when `f` returns or unwinds.
#[cfg(feature = "std")]
pub fn scoped<R>(e: Ending, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Ending>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = SCOPE.try_with(|s| s.set(self.0));
        }
    }
    let _restore = Restore(SCOPE.try_with(|s| s.replace(Some(e))).ok().flatten());
    f()
}

/// Without `std` there is no scope: the readers read the latch.
#[cfg(not(feature = "std"))]
pub fn scoped<R>(_e: Ending, f: impl FnOnce() -> R) -> R {
    f()
}

/// What every `finish` after a failed one says.
pub(crate) const ENDED: &str = "the sender has ended; its first finish() reported why";

/// The text of a shell's error after its kind.
pub(crate) fn text(ended_before: bool, source: &dyn core::fmt::Display) -> String {
    if ended_before {
        ENDED.into()
    } else {
        alloc::string::ToString::to_string(source)
    }
}

/// Tell `t` that its sender's end begins, so that it waits for room
/// ([`Transport::begin_end`]). `false`: it does not wait, and the end makes
/// one attempt. That is so after any latched cancel, a wake of the library
/// included, and while a panic unwinds.
pub(crate) fn begin<T: Transport + ?Sized>(t: &mut T) -> bool {
    #[cfg(feature = "std")]
    if std::thread::panicking() {
        return false;
    }
    if t.cancel_handle().is_some_and(|c| c.is_cancelled()) {
        return false;
    }
    t.begin_end(None)
}

/// `"3 bundles were not sent"`.
pub(crate) fn not_sent(left: usize, unit: &str) -> String {
    match left {
        1 => format!("1 {unit} was not sent"),
        n => format!("{n} {unit}s were not sent"),
    }
}

/// The text of a receiver that did not keep up: `own` count, then what
/// `theirs`, a `Backpressure` text of the layer below, adds to it.
pub(crate) fn behind(own: &str, theirs: &str) -> String {
    let theirs = theirs
        .strip_prefix(RECEIVER_BEHIND)
        .map_or(theirs, |m| m.trim_start_matches(": "));
    if theirs.is_empty() {
        format!("{RECEIVER_BEHIND}: {own}")
    } else {
        format!("{RECEIVER_BEHIND}: {own}; {theirs}")
    }
}

/// What a shell's end could not deliver, and why it stopped: `sent` is how
/// its last sends ended, `ended` the transport's own report
/// ([`Transport::finish`]), `left` how many of its `unit`s the shell still
/// holds, `cancelled` whether the cancel was latched before the transport
/// ended (its own end may latch it), `taken_alive` whether the transport read
/// alive when the shell took it.
///
/// The first that applies: a cancel, whoever fired it, is `ExplicitClose`; a
/// failed connection is `Broken`, and any other error of the transport keeps
/// its kind. A send refused with `Closed` is a failed connection too: an
/// earlier send reported the loss, and the shell itself has not ended. Not so
/// for a transport that was dead when the shell took it: its owner had closed
/// it, or knew of the loss, and it stays `Closed`. What is left is time that
/// ran out with a connection in place, `Backpressure`, one sentence with both
/// halves' counts.
pub(crate) fn report(
    sent: Result<(), TransportError>,
    ended: Result<(), TransportError>,
    left: usize,
    unit: &str,
    cancelled: bool,
    taken_alive: bool,
) -> Result<(), TransportError> {
    use TransportError::{Backpressure, Broken, Closed, ExplicitClose};
    match (sent, ended) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(_), _) | (_, Err(_)) if cancelled => Err(ExplicitClose),
        (Err(ExplicitClose), _) | (_, Err(ExplicitClose)) => Err(ExplicitClose),
        (Ok(()), Err(e)) => Err(e),
        (Err(Backpressure { errno_code, .. }), Ok(())) => Err(Backpressure {
            msg: format!("{RECEIVER_BEHIND}: {}", not_sent(left, unit)),
            errno_code,
        }),
        (Err(Backpressure { errno_code, .. }), Err(Backpressure { msg, .. })) => {
            Err(Backpressure {
                msg: behind(&not_sent(left, unit), &msg),
                errno_code,
            })
        }
        (
            Err(Broken {
                msg,
                errno_code,
                cause,
            }),
            Err(Broken { msg: theirs, .. }),
        ) => Err(Broken {
            msg: format!("{msg}; {}; {theirs}", not_sent(left, unit)),
            errno_code,
            cause,
        }),
        (Err(Closed), Ok(()) | Err(Closed | Backpressure { .. })) if taken_alive => Err(Broken {
            msg: format!(
                "the transport had failed before the end; {}",
                not_sent(left, unit)
            ),
            errno_code: None,
            cause: BrokenCause::Unspecified,
        }),
        (Err(Backpressure { .. } | Closed), Err(e)) | (Err(e), _) => Err(match e {
            Broken {
                msg,
                errno_code,
                cause,
            } => Broken {
                msg: format!("{msg}; {}", not_sent(left, unit)),
                errno_code,
                cause,
            },
            other => other,
        }),
    }
}

/// A transport for the shells' unit tests that records how it was ended.
#[cfg(test)]
pub(crate) mod testing {
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    use tst_core::cancel::FlagCancel;
    use tst_core::transport::{Transport, TransportCancel, TransportError};

    /// Every `close` and `abandon`, in order.
    pub(crate) type Ends = Arc<Mutex<Vec<&'static str>>>;

    /// A transport with a cancel latch that records its ends. A send after
    /// the cancel reports it, as a real transport's does.
    pub(crate) struct EndLog {
        pub(crate) latch: FlagCancel,
        pub(crate) ends: Ends,
    }

    impl EndLog {
        pub(crate) fn new() -> (Self, Ends) {
            let ends = Ends::default();
            let log = Self {
                latch: FlagCancel::new(),
                ends: Arc::clone(&ends),
            };
            (log, ends)
        }
    }

    impl Transport for EndLog {
        fn send_bytes(&mut self, _: &[u8]) -> Result<(), TransportError> {
            if self.latch.is_cancelled() {
                Err(TransportError::ExplicitClose)
            } else {
                Ok(())
            }
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn close(&mut self) {
            self.ends.lock().unwrap().push("close");
        }
        fn abandon(&mut self) {
            self.ends.lock().unwrap().push("abandon");
        }
        fn is_alive(&self) -> bool {
            !self.latch.is_cancelled()
        }
        fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
            Some(Arc::new(self.latch.clone()))
        }
    }

    /// A transport whose close reports what it could not deliver through
    /// `Transport::finish`, and records `finish` apart from `close`. As
    /// `TcpTransport`'s does, its `finish` reports the loss as the cancel
    /// once the caller's cancel fired, and not after only a wake.
    pub(crate) struct Reporting {
        pub(crate) ends: Ends,
        cancel: Arc<ReportingCancel>,
    }

    /// [`Reporting`]'s cancel handle: `cancel` latches and marks the
    /// caller's cancel, `wake` only latches.
    #[derive(Default)]
    pub(crate) struct ReportingCancel {
        latch: FlagCancel,
        by_caller: AtomicBool,
    }

    impl TransportCancel for ReportingCancel {
        fn cancel(&self) {
            self.by_caller.store(true, Ordering::SeqCst);
            self.latch.cancel();
        }
        fn is_cancelled(&self) -> bool {
            self.latch.is_cancelled()
        }
        fn wake(&self) {
            self.latch.cancel();
        }
    }

    impl Reporting {
        pub(crate) fn new() -> (Self, Ends) {
            let ends = Ends::default();
            let t = Self {
                ends: Arc::clone(&ends),
                cancel: Arc::default(),
            };
            (t, ends)
        }

        /// What its `finish` returns without the caller's cancel.
        pub(crate) fn report() -> TransportError {
            TransportError::Broken {
                msg: "7 bytes the sender had not yet sent were lost".into(),
                errno_code: None,
                cause: tst_core::transport::BrokenCause::Unspecified,
            }
        }
    }

    impl Transport for Reporting {
        fn send_bytes(&mut self, _: &[u8]) -> Result<(), TransportError> {
            Ok(())
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn close(&mut self) {
            self.ends.lock().unwrap().push("close");
        }
        fn finish(&mut self) -> Result<(), TransportError> {
            self.ends.lock().unwrap().push("finish");
            if self.cancel.by_caller.load(Ordering::SeqCst) {
                Err(TransportError::ExplicitClose)
            } else {
                Err(Self::report())
            }
        }
        fn is_alive(&self) -> bool {
            true
        }
        fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
            Some(Arc::clone(&self.cancel) as Arc<dyn TransportCancel + Send + Sync>)
        }
    }

    /// What `ends` holds now.
    pub(crate) fn seen(ends: &Ends) -> Vec<&'static str> {
        ends.lock().unwrap().clone()
    }

    /// Wait up to 10 s for `cond`.
    pub(crate) fn wait_for(what: &str, cond: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !cond() {
            assert!(std::time::Instant::now() < deadline, "never: {what}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// A cancel handle over `latch` whose first `cancel`, when held, keeps
    /// its caller after the latch is set until [`Gate::open`]: an end that
    /// has fired its cancel and not yet gone on.
    pub(crate) struct Gate {
        pub(crate) latch: FlagCancel,
        hold: AtomicBool,
        holding: AtomicBool,
        open: AtomicBool,
    }

    impl Gate {
        pub(crate) fn new(latch: FlagCancel, hold: bool) -> Arc<Self> {
            Arc::new(Self {
                latch,
                hold: AtomicBool::new(hold),
                holding: AtomicBool::new(false),
                open: AtomicBool::new(false),
            })
        }

        pub(crate) fn open(&self) {
            self.open.store(true, Ordering::SeqCst);
        }

        /// The held `cancel` has set the latch and is waiting.
        pub(crate) fn is_holding(&self) -> bool {
            self.holding.load(Ordering::SeqCst)
        }
    }

    impl TransportCancel for Gate {
        fn cancel(&self) {
            // Taken before the latch is set: once the latch reads set, no
            // later caller can be the held one.
            let held = self.hold.swap(false, Ordering::SeqCst);
            self.latch.cancel();
            if held {
                self.holding.store(true, Ordering::SeqCst);
                wait_for("the gate opened", || self.open.load(Ordering::SeqCst));
            }
        }
        fn is_cancelled(&self) -> bool {
            self.latch.is_cancelled()
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::testing::EndLog;
    use super::*;
    use tst_core::cancel::FlagCancel;

    fn latched(cancelled: bool) -> EndLog {
        let (t, _) = EndLog::new();
        if cancelled {
            t.latch.cancel();
        }
        t
    }

    #[test]
    fn outside_a_scope_the_latch_decides() {
        assert_eq!(at_end(&latched(false)), Ending::Close);
        assert_eq!(at_end(&latched(true)), Ending::Abandon);
        let c: Arc<dyn TransportCancel + Send + Sync> = Arc::new(FlagCancel::new());
        assert_eq!(at_end_of(Some(&c)), Ending::Close);
        c.cancel();
        assert_eq!(at_end_of(Some(&c)), Ending::Abandon);
        assert_eq!(at_end_of(None), Ending::Close);
    }

    #[test]
    fn a_scope_decides_over_the_latch_and_a_nested_one_restores_the_outer() {
        scoped(Ending::Close, || {
            assert_eq!(at_end(&latched(true)), Ending::Close);
            scoped(Ending::Abandon, || {
                assert_eq!(at_end(&latched(false)), Ending::Abandon);
            });
            assert_eq!(at_end(&latched(true)), Ending::Close);
        });
        assert_eq!(at_end(&latched(true)), Ending::Abandon);
    }

    #[test]
    fn a_panic_inside_a_scope_restores_the_outer_one() {
        scoped(Ending::Abandon, || {
            let r = std::panic::catch_unwind(|| {
                scoped(Ending::Close, || panic!("inside"));
            });
            assert!(r.is_err());
            assert_eq!(at_end(&latched(false)), Ending::Abandon);
        });
        assert_eq!(at_end(&latched(false)), Ending::Close);
    }
}
