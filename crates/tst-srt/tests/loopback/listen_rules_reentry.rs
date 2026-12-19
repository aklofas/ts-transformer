//! What a decider may do to the port it runs on: close, cancel or drop its
//! own listener, close a connection accepted from it, and call `accept`.
//!
//! A decider is built before its listener, so it reaches the listener, its
//! cancel handle or an accepted socket through a slot the test fills after
//! the bind.

use crate::common::{Loopback, assert_rejected};
use crate::exit_with_parked_call::{expect_child_exits_cleanly, is_child};
use crate::listen_rules::connect;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tst_srt::error::{RejectReason, SrtErrno};
use tst_srt::{AcceptError, ListenRule, SrtListener, SrtListenerBuilder};
use tst_test_helpers::timing::scaled;

/// What a decider is handed after its listener is bound.
type Slot<T> = Arc<Mutex<Option<T>>>;

fn take<T>(slot: &Slot<T>) -> Option<T> {
    slot.lock().unwrap().take()
}

/// The send and receive timeout of every socket here.
fn io_timeout() -> Duration {
    scaled(Duration::from_secs(5))
}

/// Poll `done` until it holds, at most `within`.
fn wait_until(within: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A builder whose accepted sockets time out instead of waiting for ever.
fn builder() -> SrtListenerBuilder {
    let mut b = SrtListenerBuilder::new();
    b.recv_timeout(io_timeout()).send_timeout(io_timeout());
    b
}

/// In a process of its own: an accept that is not refused can hold the
/// decider for ever, and the process then hangs at exit, which only the
/// parent's deadline turns into a failure.
#[test]
fn accept_called_inside_a_decider_is_refused_at_once() {
    if !is_child() {
        expect_child_exits_cleanly(
            "listen_rules_reentry::accept_called_inside_a_decider_is_refused_at_once",
            false,
        );
        return;
    }
    require_loopback!();
    type Answer = (&'static str, Duration, Result<(), AcceptError>);

    let own: Slot<SrtListener> = Slot::default();
    let other = Mutex::new(Loopback::bind().listener);
    let answers: Arc<Mutex<Vec<Answer>>> = Arc::default();
    let mut b = builder();
    {
        let (own, answers) = (own.clone(), answers.clone());
        b.decider(move |_| {
            let mut own = own.lock().unwrap();
            let own = own.as_mut()?;
            let mut other = other.lock().unwrap();
            let mut made = Vec::new();
            let mut timed = |call, accept: &mut dyn FnMut() -> Result<(), AcceptError>| {
                let started = Instant::now();
                let answer = accept();
                made.push((call, started.elapsed(), answer));
            };
            timed(
                "accept_timeout() on the decider's own listener",
                &mut || own.accept_timeout(Duration::from_secs(5)).map(|_| ()),
            );
            timed("accept() on the decider's own listener", &mut || {
                own.accept().map(|_| ())
            });
            timed("accept_timeout() on another listener", &mut || {
                other.accept_timeout(Duration::from_secs(5)).map(|_| ())
            });
            timed("accept() on another listener", &mut || {
                other.accept().map(|_| ())
            });
            *answers.lock().unwrap() = made;
            Some(ListenRule::Reject(RejectReason::Conflict))
        });
    }
    let Loopback { listener, port } = Loopback::bind_with(b);
    *own.lock().unwrap() = Some(listener);

    let dialled = connect(port, Some("cam"));
    // A decider still inside an accept holds its listener's slot: fail
    // without touching the slot, and leave the process to the parent.
    assert!(
        wait_until(scaled(Duration::from_secs(3)), || {
            !answers.lock().unwrap().is_empty()
        }),
        "the decider did not come back from its accept calls; the caller read {:?}",
        dialled.map(|_| ())
    );
    // Break the cycle the slot makes.
    drop(take(&own));
    let answers = answers.lock().unwrap();
    assert_eq!(answers.len(), 4);
    for (call, took, answer) in answers.iter() {
        assert!(
            matches!(
                answer,
                Err(AcceptError::Other {
                    kind: SrtErrno::Unknown(0),
                    message,
                }) if message.contains("decider")
            ),
            "{call} read {answer:?}"
        );
        assert!(
            *took < scaled(Duration::from_millis(100)),
            "{call} took {took:?}"
        );
    }
    assert_rejected(dialled, RejectReason::Conflict);
}
