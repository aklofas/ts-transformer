//! A listener's decider: the closure asked at every handshake, before the
//! listen rules.

use crate::common::{Loopback, assert_rejected, reserve_port};
use crate::listen_rules::{accept_timeout, connect};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tst_core::cancel::CancelSlot;
use tst_core::transport::RecvTransport;
use tst_srt::config::SrtListenerConfig;
use tst_srt::error::RejectReason;
use tst_srt::{
    AcceptError, BindError, Handshake, ListenDecider, ListenRule, ListenRules, SrtConnectError,
    SrtListener, SrtListenerBuilder, SrtSocketBuilder, StreamId,
};
use tst_test_helpers::timing::scaled;

/// A listener on `127.0.0.1:0` whose decider is `f`.
fn with_decider(
    f: impl Fn(&Handshake<'_>) -> Option<ListenRule> + Send + Sync + 'static,
) -> Loopback {
    let mut b = SrtListenerBuilder::new();
    b.decider(f);
    Loopback::bind_with(b)
}

/// What the decider was shown of one handshake.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    stream_id: Vec<u8>,
    peer: SocketAddr,
    version: u32,
}

type Log = Arc<Mutex<Vec<Seen>>>;

fn record(log: &Log, hs: &Handshake<'_>) {
    log.lock().unwrap().push(Seen {
        stream_id: hs.stream_id().to_vec(),
        peer: hs.peer_addr(),
        version: hs.handshake_version(),
    });
}

/// Calls per stream ID.
type Counts = Arc<Mutex<HashMap<Vec<u8>, usize>>>;

fn count(counts: &Counts, hs: &Handshake<'_>) {
    *counts
        .lock()
        .unwrap()
        .entry(hs.stream_id().to_vec())
        .or_insert(0) += 1;
}

fn calls(counts: &Counts, stream_id: &[u8]) -> usize {
    counts.lock().unwrap().get(stream_id).copied().unwrap_or(0)
}

/// A caller sends its handshake again every 250 ms until it is answered, and
/// the listener decides each copy that reaches a refused caller again.
const RESEND: Duration = Duration::from_millis(250);

/// Dial `stream_id`, check it is refused with `reason`, and say whether the
/// refusal came back before the caller could send its handshake again.
fn refused_before_a_resend(port: u16, stream_id: &str, reason: RejectReason) -> bool {
    let started = Instant::now();
    assert_rejected(connect(port, Some(stream_id)), reason);
    started.elapsed() < RESEND
}

/// The decider was asked about `stream_id` `n` times: exactly, or at least
/// when a refusal was slow enough for the handshake to be sent again.
fn assert_calls(counts: &Counts, stream_id: &[u8], n: usize, exact: bool) {
    let got = calls(counts, stream_id);
    let id = String::from_utf8_lossy(stream_id);
    if exact {
        assert_eq!(got, n, "{id}");
    } else {
        assert!(got >= n, "{id}: asked {got} times, fewer than {n}");
    }
}

/// Sets its flag when dropped.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn a_decider_reject_reaches_the_caller_and_accept_never_sees_it() {
    require_loopback!();
    let Loopback { mut listener, port } = with_decider(|hs| {
        (hs.stream_id() == b"taken").then_some(ListenRule::Reject(RejectReason::Conflict))
    });
    assert_rejected(connect(port, Some("taken")), RejectReason::Conflict);
    let free = connect(port, Some("free")).expect("the next caller connects");
    let free_port = free.local_addr().expect("local_addr").port();
    let (socket, peer) = listener
        .accept_timeout(accept_timeout())
        .expect("accept the admitted caller");
    assert_eq!(peer.port(), free_port, "accept returns the admitted caller");
    assert_eq!(socket.stream_id(), Some("free"));
    assert!(
        matches!(
            listener.accept_timeout(scaled(Duration::from_millis(300))),
            Err(AcceptError::TimedOut)
        ),
        "the refused caller never reaches accept"
    );
}

#[test]
fn a_decider_answering_none_leaves_the_caller_to_the_table() {
    require_loopback!();
    let counts = Counts::default();
    let Loopback { mut listener, port } = {
        let counts = counts.clone();
        with_decider(move |hs| {
            count(&counts, hs);
            None
        })
    };
    let rules = listener.rules();
    rules
        .set("deny", ListenRule::Reject(RejectReason::Forbidden))
        .unwrap();
    rules.set("allow", ListenRule::Accept).unwrap();
    rules
        .set_default(ListenRule::Reject(RejectReason::NotFound))
        .unwrap();

    let deny_fast = refused_before_a_resend(port, "deny", RejectReason::Forbidden);
    let other_fast = refused_before_a_resend(port, "other", RejectReason::NotFound);
    let _allow = connect(port, Some("allow")).expect("the table admits allow");
    let (socket, _) = listener
        .accept_timeout(accept_timeout())
        .expect("accept allow");
    assert_eq!(socket.stream_id(), Some("allow"));
    assert_calls(&counts, b"deny", 1, deny_fast);
    assert_calls(&counts, b"other", 1, other_fast);
    assert_calls(&counts, b"allow", 1, true);
}

#[test]
fn the_decider_decides_before_the_table() {
    require_loopback!();
    let Loopback { mut listener, port } = with_decider(|hs| match hs.stream_id() {
        b"t" => Some(ListenRule::Accept),
        b"u" => Some(ListenRule::Reject(RejectReason::Conflict)),
        _ => None,
    });
    let rules = listener.rules();
    rules
        .set("t", ListenRule::Reject(RejectReason::Forbidden))
        .unwrap();
    rules.set("u", ListenRule::Accept).unwrap();

    let _t = connect(port, Some("t")).expect("the decider admits t");
    let (socket, _) = listener.accept_timeout(accept_timeout()).expect("accept t");
    assert_eq!(socket.stream_id(), Some("t"));
    assert_rejected(connect(port, Some("u")), RejectReason::Conflict);
}

#[test]
fn the_decider_sees_each_callers_stream_id_bytes_address_and_version() {
    require_loopback!();
    let log = Log::default();
    let Loopback { mut listener, port } = {
        let log = log.clone();
        with_decider(move |hs| {
            record(&log, hs);
            Some(ListenRule::Accept)
        })
    };
    let long = "x".repeat(512);
    let cases: [(Option<&str>, &[u8]); 3] = [
        (Some("cam/1/a"), b"cam/1/a"),
        (None, b""),
        (Some(long.as_str()), long.as_bytes()),
    ];
    let mut kept = Vec::new();
    for (i, (id, expected)) in cases.into_iter().enumerate() {
        let caller = connect(port, id).expect("the decider admits every caller");
        let (socket, peer) = listener
            .accept_timeout(accept_timeout())
            .expect("accept the caller");
        let seen = log.lock().unwrap()[i].clone();
        assert_eq!(seen.stream_id, expected, "case {i}: the stream ID bytes");
        assert_eq!(seen.peer, peer, "case {i}: the address accept reports");
        assert_eq!(seen.peer.ip(), Ipv4Addr::LOCALHOST, "case {i}");
        assert_eq!(
            seen.peer.port(),
            caller.local_addr().expect("local_addr").port(),
            "case {i}: the caller's own port"
        );
        assert_eq!(seen.version, 5, "case {i}: the handshake version");
        kept.push((caller, socket));
    }
    assert_eq!(log.lock().unwrap().len(), 3, "one decision per caller");
}

#[cfg(feature = "mbedtls")]
#[test]
fn a_v4_caller_meets_the_decider_and_a_passphrase_listener_still_refuses_it() {
    use crate::common::raw_handshake::{HsOutcome, HsVersion, RawCaller};
    require_loopback!();
    let log = Log::default();
    let mut b = SrtListenerBuilder::new();
    b.passphrase(tst_srt::Passphrase::new("amber-secret-123").unwrap());
    {
        let log = log.clone();
        b.decider(move |hs| {
            record(&log, hs);
            Some(ListenRule::Accept)
        });
    }
    let Loopback { mut listener, port } = Loopback::bind_with(b);
    assert_eq!(
        RawCaller::handshake(port, HsVersion::V4, &[], scaled(Duration::from_secs(3))),
        HsOutcome::Shutdown,
        "a v4 caller is refused wherever a passphrase applies"
    );
    let seen = log.lock().unwrap().clone();
    assert!(!seen.is_empty(), "the decider was asked");
    assert!(
        seen.iter()
            .all(|s| s.version == 4 && s.stream_id.is_empty()),
        "{seen:?}"
    );
    assert!(
        matches!(
            listener.accept_timeout(scaled(Duration::from_secs(1))),
            Err(AcceptError::TimedOut)
        ),
        "a refused caller must not reach accept"
    );
}

#[cfg(feature = "mbedtls")]
#[test]
fn accept_with_from_a_decider_admits_the_right_passphrase_and_refuses_a_wrong_one() {
    require_loopback!();
    const SECRET: &str = "amber-secret-123";
    let Loopback { mut listener, port } = with_decider(|hs| {
        (hs.stream_id() == b"amber").then(|| ListenRule::AcceptWith {
            passphrase: tst_srt::Passphrase::new(SECRET).unwrap(),
        })
    });
    let caller = |passphrase: Option<&str>| {
        let mut b = SrtSocketBuilder::new();
        b.connect_timeout(scaled(Duration::from_secs(3)))
            .stream_id(StreamId::new("amber").unwrap());
        if let Some(p) = passphrase {
            b.passphrase(tst_srt::Passphrase::new(p).unwrap());
        }
        b.connect(("127.0.0.1", port))
    };
    let _ok = caller(Some(SECRET)).expect("the right passphrase connects");
    let (socket, _) = listener
        .accept_timeout(scaled(Duration::from_secs(3)))
        .expect("accept");
    assert_eq!(socket.stream_id(), Some("amber"));
    assert_rejected(caller(Some("other-secret-456")), RejectReason::BadSecret);
    assert_rejected(caller(None), RejectReason::Unsecure);
}

#[test]
fn a_panicking_decider_refuses_with_fallback_and_the_next_caller_is_admitted() {
    require_loopback!();
    let Loopback { mut listener, port } = with_decider(|hs| {
        assert_ne!(hs.stream_id(), b"boom", "the decider panics");
        Some(ListenRule::Accept)
    });
    assert_rejected(connect(port, Some("boom")), RejectReason::Fallback);
    let _next = connect(port, Some("next")).expect("the same closure admits the next caller");
    let (socket, _) = listener
        .accept_timeout(accept_timeout())
        .expect("accept the next caller");
    assert_eq!(socket.stream_id(), Some("next"));
}

#[test]
fn a_panicking_deciders_payload_is_dropped() {
    require_loopback!();
    let dropped = Arc::new(AtomicBool::new(false));
    let Loopback { listener, port } = {
        let dropped = dropped.clone();
        with_decider(move |_| std::panic::panic_any(DropFlag(dropped.clone())))
    };
    assert_rejected(connect(port, Some("boom")), RejectReason::Fallback);
    assert!(
        dropped.load(Ordering::SeqCst),
        "the hook drops a panic's payload, not leaks it"
    );
    drop(listener);
}

/// A panic payload whose `Drop` panics.
struct PanicsWhenDropped;

impl Drop for PanicsWhenDropped {
    fn drop(&mut self) {
        panic!("the payload's drop panics");
    }
}

#[test]
fn a_panic_payload_whose_drop_panics_still_refuses_with_fallback() {
    require_loopback!();
    let Loopback { mut listener, port } = with_decider(|hs| {
        if hs.stream_id() == b"boom" {
            std::panic::panic_any(PanicsWhenDropped);
        }
        Some(ListenRule::Accept)
    });
    assert_rejected(connect(port, Some("boom")), RejectReason::Fallback);
    let _next = connect(port, Some("next")).expect("the same closure admits the next caller");
    let (socket, _) = listener
        .accept_timeout(accept_timeout())
        .expect("accept the next caller");
    assert_eq!(socket.stream_id(), Some("next"));
}

#[test]
fn a_decider_reject_code_libsrt_cannot_send_refuses_with_fallback() {
    require_loopback!();
    let Loopback { listener, port } = with_decider(|hs| match hs.stream_id() {
        b"max" => Some(ListenRule::Reject(RejectReason::Other(i32::MAX))),
        b"internal" => Some(ListenRule::Reject(RejectReason::BadSecret)),
        _ => Some(ListenRule::Reject(RejectReason::Other(2042))),
    });
    assert_rejected(connect(port, Some("max")), RejectReason::Fallback);
    assert_rejected(connect(port, Some("internal")), RejectReason::Fallback);
    assert_rejected(connect(port, Some("user")), RejectReason::Other(2042));
    drop(listener);
}

#[test]
fn the_decider_runs_once_per_admitted_caller_and_once_per_fast_reject() {
    require_loopback!();
    let counts = Counts::default();
    let Loopback { mut listener, port } = {
        let counts = counts.clone();
        with_decider(move |hs| {
            count(&counts, hs);
            Some(if hs.stream_id() == b"in" {
                ListenRule::Accept
            } else {
                ListenRule::Reject(RejectReason::Forbidden)
            })
        })
    };
    let _in = connect(port, Some("in")).expect("in connects");
    listener
        .accept_timeout(accept_timeout())
        .expect("accept in");
    assert_eq!(calls(&counts, b"in"), 1);
    // One decision per refused connect, once a slow one may count twice.
    let mut fast = true;
    for n in 1..=3 {
        fast &= refused_before_a_resend(port, "out", RejectReason::Forbidden);
        assert_calls(&counts, b"out", n, fast);
    }
}

#[test]
fn a_closed_listener_releases_its_decider() {
    require_loopback!();
    // The builder is dropped by `bind_with`, so the listener holds the only
    // reference.
    let dropped = Arc::new(AtomicBool::new(false));
    let Loopback { listener, .. } = {
        let flag = DropFlag(dropped.clone());
        with_decider(move |_| {
            let _owned = &flag;
            None
        })
    };
    assert!(!dropped.load(Ordering::SeqCst));
    listener.close();
    assert!(
        dropped.load(Ordering::SeqCst),
        "the decider is released when close() returns"
    );

    // A decider that holds its own listener's rules: a cycle through the
    // listener's table, which close() still breaks.
    let dropped = Arc::new(AtomicBool::new(false));
    let slot: Arc<Mutex<Option<ListenRules>>> = Arc::default();
    let Loopback { listener, .. } = {
        let flag = DropFlag(dropped.clone());
        let slot = slot.clone();
        with_decider(move |_| {
            let _owned = (&flag, slot.lock().unwrap().is_some());
            None
        })
    };
    *slot.lock().unwrap() = Some(listener.rules());
    listener.close();
    assert!(
        dropped.load(Ordering::SeqCst),
        "a decider in a cycle with its rules is released when close() returns"
    );
}

#[test]
fn rules_edits_inside_the_decider_return_at_once() {
    require_loopback!();
    let slot: Arc<Mutex<Option<ListenRules>>> = Arc::default();
    let inside: Arc<Mutex<Option<(Duration, String)>>> = Arc::default();
    let Loopback { mut listener, port } = {
        let (slot, inside) = (slot.clone(), inside.clone());
        with_decider(move |_| {
            let rules = slot.lock().unwrap().clone().expect("slot filled");
            let mut slowest = Duration::ZERO;
            let mut timed = |edit: &mut dyn FnMut()| {
                let t = Instant::now();
                edit();
                slowest = slowest.max(t.elapsed());
            };
            timed(&mut || rules.set("a", ListenRule::Accept).unwrap());
            timed(&mut || rules.set_default(ListenRule::Accept).unwrap());
            timed(&mut || assert!(rules.remove("a")));
            timed(&mut || rules.clear());
            timed(&mut || assert_eq!(rules.len(), 0));
            let mut shown = String::new();
            timed(&mut || shown = format!("{rules:?}"));
            *inside.lock().unwrap() = Some((slowest, shown));
            Some(ListenRule::Accept)
        })
    };
    *slot.lock().unwrap() = Some(listener.rules());
    let _caller = connect(port, Some("edit")).expect("the caller connects");
    let (slowest, shown) = inside
        .lock()
        .unwrap()
        .clone()
        .expect("the decider finished its edits");
    assert!(
        slowest < scaled(Duration::from_secs(1)),
        "an edit inside the decider took {slowest:?}"
    );
    assert!(shown.contains("decider: true"), "{shown}");
    listener.accept_timeout(accept_timeout()).expect("accept");
    // Break the cycle the slot makes.
    slot.lock().unwrap().take();
}

/// A decider that dials: the dial waits on its own socket, not on the
/// receive thread the decider runs on, so a dial to a silent port ends at
/// its 300 ms timeout (not at libsrt's next once-a-second look at it). The
/// caller the decider decided on then connects, and a second caller right
/// after it: the failed dial's close did not hold the port.
#[test]
fn a_dial_inside_a_decider_ends_at_its_connect_timeout() {
    require_loopback!();
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind a silent socket");
    let dead = silent.local_addr().expect("silent address");
    let inside: Arc<Mutex<Option<(Duration, String)>>> = Arc::default();
    let Loopback { mut listener, port } = {
        let inside = inside.clone();
        with_decider(move |hs| {
            if hs.stream_id() == b"dial" {
                let started = Instant::now();
                let r = SrtSocketBuilder::new()
                    .connect_timeout(Duration::from_millis(300))
                    .connect(dead);
                *inside.lock().unwrap() = Some((started.elapsed(), format!("{:?}", r.err())));
            }
            Some(ListenRule::Accept)
        })
    };
    let _first = connect(port, Some("dial")).expect("the caller the decider dialled for connects");
    let (took, outcome) = inside.lock().unwrap().clone().expect("the decider dialled");
    assert_eq!(outcome, format!("{:?}", Some(SrtConnectError::TimedOut)));
    assert!(
        (Duration::from_millis(290)..=Duration::from_millis(700)).contains(&took),
        "the dial inside the decider ended {took:?} after it began, its timeout is 300 ms"
    );
    let started = Instant::now();
    let _second = connect(port, Some("next")).expect("a second caller connects");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the second caller took {:?}",
        started.elapsed()
    );
    listener
        .accept_timeout(accept_timeout())
        .expect("accept the first");
    listener
        .accept_timeout(accept_timeout())
        .expect("accept the second");
    drop(silent);
}

/// Cancels the slot when dropped, so a failed assertion never leaves the
/// accept parked.
struct CancelOnDrop(Arc<CancelSlot>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[test]
fn a_decider_on_the_config_decides_for_accept_one_cancellable() {
    require_loopback!();
    let port = reserve_port();
    let mut cfg = SrtListenerConfig::default();
    cfg.decider = Some(ListenDecider::new(|hs| match hs.stream_id() {
        b"deny" => Some(ListenRule::Reject(RejectReason::Forbidden)),
        b"allow" => Some(ListenRule::Accept),
        _ => None,
    }));
    let slot = Arc::new(CancelSlot::new());
    let _cancel_on_failure = CancelOnDrop(slot.clone());
    let (accepted_tx, accepted) = std::sync::mpsc::channel();
    {
        let slot = slot.clone();
        std::thread::spawn(move || {
            let _ = accepted_tx.send(SrtListener::accept_one_cancellable(
                &cfg,
                &format!("127.0.0.1:{port}"),
                &slot,
            ));
        });
    }

    // The accept thread binds first: retry a dial that found nobody.
    let deadline = Instant::now() + scaled(Duration::from_secs(5));
    let deny = loop {
        let mut b = SrtSocketBuilder::new();
        b.connect_timeout(Duration::from_millis(300))
            .stream_id(StreamId::new("deny").unwrap());
        match b.connect(("127.0.0.1", port)) {
            Err(SrtConnectError::TimedOut) if Instant::now() < deadline => {}
            r => break r,
        }
    };
    assert_rejected(deny, RejectReason::Forbidden);
    let mut allow = connect(port, Some("allow")).expect("allow connects");
    allow.send(b"allow").expect("send");
    // A failure here drops `_cancel_on_failure`, which ends the accept.
    let mut transport = accepted
        .recv_timeout(scaled(Duration::from_secs(10)))
        .expect("accept_one_cancellable returns")
        .expect("accept_one_cancellable returns the admitted caller");
    let mut buf = [0u8; 1500];
    let n = transport.recv_bytes(&mut buf).expect("recv");
    assert_eq!(&buf[..n], b"allow", "the transport is the allow caller's");
}

#[test]
fn an_initial_default_rule_libsrt_cannot_send_is_refused_at_bind() {
    require_loopback!();
    for bad in [RejectReason::BadSecret, RejectReason::Other(i32::MAX)] {
        let mut b = SrtListenerBuilder::new();
        b.default_rule(ListenRule::Reject(bad));
        let e = b.bind("127.0.0.1:0").expect_err("refused at bind");
        assert!(matches!(e, BindError::InvalidOption(_)), "{bad:?}: {e:?}");
        // Before the address is looked at.
        let e = b.bind("no port").expect_err("refused");
        assert!(matches!(e, BindError::InvalidOption(_)), "{bad:?}: {e:?}");
    }

    let mut b = SrtListenerBuilder::new();
    b.default_rule(ListenRule::Reject(RejectReason::Forbidden));
    let Loopback { mut listener, port } = Loopback::bind_with(b);
    assert_rejected(connect(port, Some("cam")), RejectReason::Forbidden);
    listener.rules().set_default(ListenRule::Accept).unwrap();
    let _cam = connect(port, Some("cam")).expect("the replaced default admits cam");
    listener
        .accept_timeout(accept_timeout())
        .expect("accept cam");
}
