//! What a decider may do to the port it runs on: close, cancel or drop its
//! own listener, close a connection accepted from it, and call `accept`.
//!
//! A decider is built before its listener, so it reaches the listener, its
//! cancel handle or an accepted socket through a slot the test fills after
//! the bind.

use crate::common::{Loopback, ParkLatch, assert_rejected};
use crate::exit_with_parked_call::{expect_child_exits_cleanly, is_child};
use crate::listen_rules::connect;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tst_core::CancelSlot;
use tst_core::transport::TransportError;
use tst_srt::error::{RejectReason, SrtErrno};
use tst_srt::{
    AcceptError, BindError, ListenRule, ListenRuleError, ListenRules, ResourceCancel, SrtListener,
    SrtListenerBuilder, SrtListenerConfig, SrtSocket, SrtSocketState,
};
use tst_test_helpers::timing::scaled;

const MSG: [u8; 188] = [0x47; 188];

/// What a decider is handed after its listener is bound.
type Slot<T> = Arc<Mutex<Option<T>>>;

fn take<T>(slot: &Slot<T>) -> Option<T> {
    slot.lock().unwrap().take()
}

/// The send and receive timeout of every socket here.
fn io_timeout() -> Duration {
    scaled(Duration::from_secs(5))
}

fn accept_timeout() -> Duration {
    scaled(Duration::from_secs(2))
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

/// Connect as `stream_id` and accept that caller: (caller, accepted).
fn pair(listener: &mut SrtListener, port: u16, stream_id: &str) -> (SrtSocket, SrtSocket) {
    let mut caller = connect(port, Some(stream_id)).expect("the caller connects");
    caller
        .set_recv_timeout(Some(io_timeout()))
        .expect("the caller's receive timeout");
    let (accepted, _) = listener
        .accept_timeout(accept_timeout())
        .expect("accept the caller");
    (caller, accepted)
}

/// One message from the caller to the accepted side and one back, each
/// read. The caller sends first: its connect has returned by then, so the
/// answer cannot be lost to a connect that is still completing.
fn carry_each_way(caller: &mut SrtSocket, accepted: &mut SrtSocket) -> Result<(), String> {
    let mut buf = [0u8; 1500];
    caller
        .send(&MSG)
        .map_err(|e| format!("the caller's send: {e:?}"))?;
    let n = accepted
        .recv(&mut buf)
        .map_err(|e| format!("the accepted side's recv: {e:?}"))?;
    if buf[..n] != MSG {
        return Err(format!("the accepted side read {n} other bytes"));
    }
    accepted
        .send(&MSG)
        .map_err(|e| format!("the accepted side's send: {e:?}"))?;
    let n = caller
        .recv(&mut buf)
        .map_err(|e| format!("the caller's recv: {e:?}"))?;
    if buf[..n] != MSG {
        return Err(format!("the caller read {n} other bytes"));
    }
    Ok(())
}

/// How the decider ends its own listener.
#[derive(Clone, Copy, Debug)]
enum End {
    /// `cancel()` on the listener's cancel handle, with another thread
    /// parked in `accept()`.
    Cancel,
    /// `close()` on the listener, which the decider owns.
    Close,
    /// Drop of the listener, which the decider owns.
    Drop,
}

fn end_the_listener_inside_its_decider(how: End) {
    let cancel: Slot<ResourceCancel> = Slot::default();
    let owned: Slot<SrtListener> = Slot::default();
    let rules: Slot<ListenRules> = Slot::default();
    // How long the call inside the decider took, and whether the listen
    // rules read closed right after it, still inside the decider.
    let call: Slot<(Duration, bool)> = Slot::default();
    let mut b = builder();
    {
        let (cancel, owned, rules, call) =
            (cancel.clone(), owned.clone(), rules.clone(), call.clone());
        b.decider(move |hs| {
            if hs.stream_id() != b"end" {
                return None;
            }
            let started = Instant::now();
            let made = match how {
                End::Cancel => take(&cancel).map(|c| c.cancel()).is_some(),
                End::Close => take(&owned).map(SrtListener::close).is_some(),
                End::Drop => take(&owned).map(drop).is_some(),
            };
            let took = started.elapsed();
            if made && let Some(rules) = take(&rules) {
                let closed = matches!(
                    rules.set("cam", ListenRule::Accept),
                    Err(ListenRuleError::Closed)
                );
                *call.lock().unwrap() = Some((took, closed));
            }
            Some(ListenRule::Reject(RejectReason::Conflict))
        });
    }
    let Loopback { mut listener, port } = Loopback::bind_with(b);
    *rules.lock().unwrap() = Some(listener.rules());
    let rules = listener.rules();

    // A connection made earlier on the same port: it must go on working.
    let (mut early, mut early_accepted) = pair(&mut listener, port, "early");
    carry_each_way(&mut early, &mut early_accepted)
        .unwrap_or_else(|e| panic!("{how:?}: before the decider ends the listener: {e}"));
    let base = tst_srt::operations_in_flight();

    let parked = match how {
        End::Cancel => {
            *cancel.lock().unwrap() = Some(listener.cancel_handle());
            // The blocking accept: a cancel ends a parked `accept_timeout`
            // only at libsrt's next housekeeping pass, about 1 s later.
            let latch = ParkLatch::default();
            let accept = latch.park(move || listener.accept().map(|_| ()));
            latch.assert_parked();
            Some(accept)
        }
        End::Close | End::Drop => {
            *owned.lock().unwrap() = Some(listener);
            None
        }
    };

    let dialled = connect(port, Some("end"));
    let Some((took, closed_at_once)) = take(&call) else {
        panic!(
            "{how:?}: the call inside the decider did not return, so the port's \
             receive thread is lost; the caller read {:?}",
            dialled.map(|_| ())
        );
    };
    assert!(
        took < scaled(Duration::from_millis(100)),
        "{how:?}: the call inside the decider took {took:?}"
    );
    assert!(
        closed_at_once,
        "{how:?}: the listen rules did not read Closed right after the call, inside the decider"
    );
    assert_rejected(dialled, RejectReason::Conflict);

    if let Some(accept) = parked {
        assert!(
            wait_until(scaled(Duration::from_secs(1)), || accept.is_finished()),
            "{how:?}: the parked accept() did not return within 1 s of the cancel"
        );
        let answer = accept.join().expect("the accept thread");
        assert!(
            matches!(answer, Err(AcceptError::ListenerClosed)),
            "{how:?}: the parked accept() read {answer:?}"
        );
    }
    assert!(
        matches!(
            rules.set("cam", ListenRule::Accept),
            Err(ListenRuleError::Closed)
        ),
        "{how:?}: the listen rules do not read Closed"
    );
    assert!(
        wait_until(scaled(Duration::from_secs(1)), || {
            tst_srt::operations_in_flight() == base
        }),
        "{how:?}: the listener's close did not finish within 1 s: {} operation(s) in \
         flight, {base} before",
        tst_srt::operations_in_flight()
    );
    carry_each_way(&mut early, &mut early_accepted)
        .unwrap_or_else(|e| panic!("{how:?}: after the decider ended the listener: {e}"));
}

/// In a process of its own: the operation count it reads is the whole
/// process's, and a port that lost its receive thread hangs process exit,
/// which only the parent's deadline turns into a failure.
#[test]
fn closing_a_listener_from_inside_its_decider_never_loses_the_port() {
    if !is_child() {
        expect_child_exits_cleanly(
            "listen_rules_reentry::closing_a_listener_from_inside_its_decider_never_loses_the_port",
            false,
        );
        return;
    }
    require_loopback!();
    for how in [End::Cancel, End::Close, End::Drop] {
        end_the_listener_inside_its_decider(how);
    }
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

#[test]
fn cancelling_an_accepted_connection_inside_the_decider_breaks_it_without_stalling_the_port() {
    require_loopback!();
    let victim: Slot<SrtSocket> = Slot::default();
    // How long the cancel and the drop inside the decider took.
    let call: Slot<Duration> = Slot::default();
    // Linger on, and data the peer has not acknowledged: the one case in
    // which a close made on the port's receive thread holds that thread, for
    // the whole linger, because the acknowledgements that would empty the
    // send buffer are read by the thread the close is waiting on.
    let mut b = builder();
    b.linger(Duration::from_secs(3));
    {
        let (victim, call) = (victim.clone(), call.clone());
        b.decider(move |hs| {
            if hs.stream_id() == b"new"
                && let Some(mut socket) = take(&victim)
            {
                for _ in 0..20 {
                    let _ = socket.send(&[0x47; 1316]);
                }
                let started = Instant::now();
                socket.cancel_handle().cancel();
                drop(socket);
                *call.lock().unwrap() = Some(started.elapsed());
            }
            Some(ListenRule::Accept)
        });
    }
    let Loopback { mut listener, port } = Loopback::bind_with(b);
    let (mut old, mut old_accepted) = pair(&mut listener, port, "old");
    old.set_send_timeout(Some(io_timeout()))
        .expect("the old caller's send timeout");
    carry_each_way(&mut old, &mut old_accepted).expect("the old connection carries data");
    *victim.lock().unwrap() = Some(old_accepted);

    let dialled = Instant::now();
    let new = connect(port, Some("new"));
    let connected_after = dialled.elapsed();
    // A close that holds the port outlives the new caller's connect.
    assert!(
        wait_until(Duration::from_secs(8), || call.lock().unwrap().is_some()),
        "the decider never came back from cancelling the old connection"
    );
    let took = take(&call).expect("checked above");
    assert!(
        took < scaled(Duration::from_millis(100)),
        "the cancel inside the decider took {took:?}"
    );
    let _new = new.expect("the new caller connects");
    assert!(
        connected_after < scaled(Duration::from_secs(1)),
        "the new caller connected after {connected_after:?}"
    );
    assert!(
        wait_until(scaled(Duration::from_secs(1)), || old.send(&MSG).is_err()),
        "the old caller could still send 1 s after its connection was cancelled"
    );
    listener
        .accept_timeout(accept_timeout())
        .expect("the new caller is accepted");
}

#[test]
fn a_decider_that_admits_a_caller_and_cancels_its_listener_refuses_that_caller() {
    require_loopback!();
    let cancel: Slot<ResourceCancel> = Slot::default();
    let mut b = builder();
    {
        let cancel = cancel.clone();
        b.decider(move |hs| {
            if hs.stream_id() == b"last"
                && let Some(cancel) = take(&cancel)
            {
                cancel.cancel();
            }
            Some(ListenRule::Accept)
        });
    }
    let Loopback { mut listener, port } = Loopback::bind_with(b);
    *cancel.lock().unwrap() = Some(listener.cancel_handle());
    let latch = ParkLatch::default();
    let accept = latch.park(move || listener.accept().map(|_| ()));
    latch.assert_parked();

    // Admitted by its decider, onto a listener that same decision closed.
    assert_rejected(connect(port, Some("last")), RejectReason::Fallback);
    assert!(
        wait_until(scaled(Duration::from_secs(1)), || accept.is_finished()),
        "the parked accept() did not return within 1 s of the cancel"
    );
    let answer = accept.join().expect("the accept thread");
    assert!(
        matches!(answer, Err(AcceptError::ListenerClosed)),
        "the parked accept() read {answer:?}"
    );
}

/// The decision here ends only once the close from the other thread has
/// begun, so the close is proven to have waited by the order of two
/// instants, with no bound on either.
#[test]
fn a_close_from_another_thread_waits_for_the_decision_and_its_caller_is_refused() {
    require_loopback!();
    let rules: Slot<ListenRules> = Slot::default();
    let entered = Arc::new(AtomicBool::new(false));
    // When the decision ended, if it saw the close begin.
    let ended: Slot<Instant> = Slot::default();
    let mut b = builder();
    {
        let (rules, entered, ended) = (rules.clone(), entered.clone(), ended.clone());
        b.decider(move |_| {
            let rules = take(&rules)?;
            entered.store(true, Ordering::SeqCst);
            // A close has begun once the rules read closed.
            let closing = wait_until(io_timeout(), || {
                matches!(
                    rules.set("cam", ListenRule::Accept),
                    Err(ListenRuleError::Closed)
                )
            });
            // The decision goes on while the close waits for it.
            std::thread::sleep(Duration::from_millis(100));
            if closing {
                *ended.lock().unwrap() = Some(Instant::now());
            }
            Some(ListenRule::Accept)
        });
    }
    let Loopback { listener, port } = Loopback::bind_with(b);
    *rules.lock().unwrap() = Some(listener.rules());

    let caller = std::thread::spawn(move || connect(port, Some("cam")));
    assert!(
        wait_until(io_timeout(), || entered.load(Ordering::SeqCst)),
        "the decider was never asked"
    );
    listener.close();
    let closed = Instant::now();
    let ended = take(&ended).expect("the decision saw the close begin");
    assert!(
        closed >= ended,
        "close() returned {:?} before the decision it had to wait for ended",
        ended - closed
    );
    // Admitted by its decider, onto a listener that closed meanwhile.
    assert_rejected(
        caller.join().expect("the caller thread"),
        RejectReason::Fallback,
    );
}

/// In a process of its own: a bind of the decider's own address that is
/// not refused never returns and takes the port's receive thread with it,
/// and the process then hangs at exit, which only the parent's deadline
/// turns into a failure.
#[test]
fn bind_called_inside_a_decider_is_refused_at_once() {
    if !is_child() {
        expect_child_exits_cleanly(
            "listen_rules_reentry::bind_called_inside_a_decider_is_refused_at_once",
            false,
        );
        return;
    }
    require_loopback!();
    type Answer = (&'static str, Duration, String);

    let own_port = Arc::new(AtomicU16::new(0));
    let answers: Arc<Mutex<Vec<Answer>>> = Arc::default();
    let mut b = builder();
    {
        let (own_port, answers) = (own_port.clone(), answers.clone());
        b.decider(move |_| {
            let own = ("127.0.0.1", own_port.load(Ordering::SeqCst));
            let mut made = Vec::new();
            let mut timed = |call, bind: &mut dyn FnMut() -> String| {
                let started = Instant::now();
                let answer = bind();
                made.push((call, started.elapsed(), answer));
            };
            let shown = |bound: Result<SrtListener, BindError>| match bound {
                Err(BindError::Other {
                    kind: SrtErrno::Unknown(0),
                    message,
                }) => message,
                other => format!("NOT REFUSED: {:?}", other.map(|_| ())),
            };
            timed("bind on another port", &mut || {
                shown(SrtListenerBuilder::new().bind("127.0.0.1:0"))
            });
            timed("bind on the decider's own address", &mut || {
                shown(SrtListenerBuilder::new().bind(own))
            });
            timed("accept_one_cancellable", &mut || {
                let accepted = SrtListener::accept_one_cancellable(
                    &SrtListenerConfig::default(),
                    "127.0.0.1:0",
                    &CancelSlot::new(),
                );
                match accepted {
                    Err(TransportError::Broken { msg, .. }) if msg.starts_with("bind: ") => msg,
                    other => format!("NOT REFUSED: {:?}", other.map(|_| ())),
                }
            });
            *answers.lock().unwrap() = made;
            Some(ListenRule::Reject(RejectReason::Conflict))
        });
    }
    let Loopback { listener, port } = Loopback::bind_with(b);
    own_port.store(port, Ordering::SeqCst);

    let dialled = connect(port, Some("cam"));
    assert!(
        wait_until(scaled(Duration::from_secs(3)), || {
            !answers.lock().unwrap().is_empty()
        }),
        "the decider did not come back from its bind calls; the caller read {:?}",
        dialled.map(|_| ())
    );
    let answers = answers.lock().unwrap();
    assert_eq!(answers.len(), 3);
    for (call, took, answer) in answers.iter() {
        assert!(
            answer.contains("bind called inside a listener's decider"),
            "{call} read {answer}"
        );
        assert!(
            *took < scaled(Duration::from_millis(100)),
            "{call} took {took:?}"
        );
    }
    assert_rejected(dialled, RejectReason::Conflict);
    drop(listener);
}

/// The close a cancel asks for is made by another thread when the cancel
/// is fired inside a decider, and here it then waits out the linger; the
/// socket's state says closed from the cancel on all the same.
#[test]
fn state_reads_closed_inside_a_decider_once_the_sockets_cancel_has_fired() {
    require_loopback!();
    let victim: Slot<SrtSocket> = Slot::default();
    let states: Slot<(SrtSocketState, SrtSocketState)> = Slot::default();
    // Linger on and unacknowledged data: the close cannot finish before the
    // decider returns.
    let mut b = builder();
    b.linger(Duration::from_secs(3));
    {
        let (victim, states) = (victim.clone(), states.clone());
        b.decider(move |hs| {
            if hs.stream_id() == b"new"
                && let Some(mut socket) = take(&victim)
            {
                for _ in 0..20 {
                    let _ = socket.send(&[0x47; 1316]);
                }
                let before = socket.state();
                socket.cancel_handle().cancel();
                *states.lock().unwrap() = Some((before, socket.state()));
            }
            Some(ListenRule::Accept)
        });
    }
    let Loopback { mut listener, port } = Loopback::bind_with(b);
    let (mut old, mut old_accepted) = pair(&mut listener, port, "old");
    carry_each_way(&mut old, &mut old_accepted).expect("the old connection carries data");
    *victim.lock().unwrap() = Some(old_accepted);

    let _new = connect(port, Some("new")).expect("the new caller connects");
    assert_eq!(
        take(&states),
        Some((SrtSocketState::Connected, SrtSocketState::Closed)),
        "the socket's state before and right after its cancel, inside the decider"
    );
    listener
        .accept_timeout(accept_timeout())
        .expect("the new caller is accepted");
}

/// Only a listener's own close, and one that waits for unsent data, has to
/// wait for the decider to return. This one does not: the owner's parked
/// call ends while the decider is still running.
#[test]
fn a_connection_cancelled_inside_a_decider_breaks_while_the_decider_still_runs() {
    require_loopback!();
    let victim: Slot<ResourceCancel> = Slot::default();
    let owner_returned = Arc::new(AtomicBool::new(false));
    // Whether the owner's call returned before the decider did.
    let during: Slot<bool> = Slot::default();
    let mut b = builder();
    {
        let (victim, owner_returned, during) =
            (victim.clone(), owner_returned.clone(), during.clone());
        b.decider(move |hs| {
            if hs.stream_id() == b"new"
                && let Some(cancel) = take(&victim)
            {
                cancel.cancel();
                let seen = wait_until(scaled(Duration::from_secs(1)), || {
                    owner_returned.load(Ordering::SeqCst)
                });
                *during.lock().unwrap() = Some(seen);
            }
            Some(ListenRule::Accept)
        });
    }
    let Loopback { mut listener, port } = Loopback::bind_with(b);
    let (mut old, mut old_accepted) = pair(&mut listener, port, "old");
    carry_each_way(&mut old, &mut old_accepted).expect("the old connection carries data");
    *victim.lock().unwrap() = Some(old_accepted.cancel_handle());
    let latch = ParkLatch::default();
    let owner = {
        let owner_returned = owner_returned.clone();
        latch.park(move || {
            let mut buf = [0u8; 1500];
            let read = old_accepted.recv(&mut buf);
            owner_returned.store(true, Ordering::SeqCst);
            read
        })
    };
    latch.assert_parked();

    let _new = connect(port, Some("new")).expect("the new caller connects");
    assert_eq!(
        take(&during),
        Some(true),
        "the owner's recv did not return while the decider was still running"
    );
    let read = owner.join().expect("the owner thread");
    assert!(read.is_err(), "the owner's recv read {read:?}");
    listener
        .accept_timeout(accept_timeout())
        .expect("the new caller is accepted");
}
