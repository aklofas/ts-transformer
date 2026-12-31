//! What the two pending-keeping shells do at their end over a transport
//! that bounds the sends of an end ([`Transport::begin_end`]), and what
//! `finish` reports.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tst_core::mpegts::common::Pts90khz;
use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
use tst_core::transport::{BrokenCause, Transport, TransportCancel, TransportError};
use tst_test_helpers::timing::scaled;

use crate::ending::testing::{ReportingCancel, wait_for};
use crate::mux_sender::{MuxSender, MuxSenderError, MuxSenderErrorSource};
use crate::reconnect::{ManagedTransport, ReconnectPolicy};
use crate::sender::{Sender, SenderConfig, SenderError, SenderErrorSource, TsFramingError};
use crate::shell_error::ShellErrorKind;

/// Every call on the transport, in order.
type Calls = Arc<Mutex<Vec<&'static str>>>;

fn calls(c: &Calls) -> Vec<&'static str> {
    c.lock().unwrap().clone()
}

fn refused(msg: &str) -> TransportError {
    TransportError::Backpressure {
        msg: msg.into(),
        errno_code: None,
    }
}

fn broken(msg: &str) -> TransportError {
    TransportError::Broken {
        msg: msg.into(),
        errno_code: Some(104),
        cause: BrokenCause::Unspecified,
    }
}

/// A transport whose sends before the end are refused with `before`, so the
/// shell keeps them. `at_end` answers a send after `begin_end`, `ended` is
/// what its `finish` returns, `opts_in` what `begin_end` answers.
struct Script {
    calls: Calls,
    cancel: Arc<ReportingCancel>,
    opts_in: bool,
    began: bool,
    alive: bool,
    before: TransportError,
    at_end: Box<dyn FnMut() -> Result<(), TransportError> + Send>,
    ended: Result<(), TransportError>,
    /// The library's wake lands inside `finish`.
    woken_in_finish: bool,
}

impl Script {
    fn new(at_end: impl FnMut() -> Result<(), TransportError> + Send + 'static) -> Self {
        Self {
            calls: Calls::default(),
            cancel: Arc::default(),
            opts_in: true,
            began: false,
            alive: true,
            before: refused("full"),
            at_end: Box::new(at_end),
            ended: Ok(()),
            woken_in_finish: false,
        }
    }

    fn ended(mut self, r: Result<(), TransportError>) -> Self {
        self.ended = r;
        self
    }
}

impl Transport for Script {
    fn send_bytes(&mut self, _: &[u8]) -> Result<(), TransportError> {
        self.calls.lock().unwrap().push("send");
        if self.cancel.is_cancelled() {
            return Err(TransportError::ExplicitClose);
        }
        if self.began {
            (self.at_end)()
        } else {
            Err(self.before.clone())
        }
    }
    fn max_payload(&self) -> usize {
        1316
    }
    fn is_alive(&self) -> bool {
        self.alive
    }
    fn begin_end(&mut self, left: Option<Duration>) -> bool {
        self.calls.lock().unwrap().push(match left {
            None => "begin_end",
            Some(_) => "begin_end within a wrapper's budget",
        });
        self.began = self.opts_in;
        self.opts_in
    }
    fn close(&mut self) {
        self.calls.lock().unwrap().push("close");
    }
    fn finish(&mut self) -> Result<(), TransportError> {
        self.calls.lock().unwrap().push("finish");
        if self.woken_in_finish {
            self.cancel.wake();
        }
        self.ended.clone()
    }
    fn abandon(&mut self) {
        self.calls.lock().unwrap().push("abandon");
    }
    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        Some(Arc::clone(&self.cancel) as Arc<dyn TransportCancel + Send + Sync>)
    }
}

fn ts_packets(n: usize) -> Vec<u8> {
    let mut v = Vec::new();
    for _ in 0..n {
        v.push(0x47);
        v.extend([0u8; 187]);
    }
    v
}

/// A `Sender` that holds `bundles` refused bundles; the calls it made on
/// the way are cleared.
fn sender(t: Script, bundles: usize) -> (Sender<Script>, Calls) {
    let log = Arc::clone(&t.calls);
    let mut s = Sender::new(t, SenderConfig::default());
    if bundles > 0 {
        s.send_ts(&ts_packets(7 * bundles)).unwrap_err();
    }
    log.lock().unwrap().clear();
    (s, log)
}

fn video_config() -> MuxerConfig {
    let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
    prog.add_video(0x1011, VideoCodec::H264);
    let mut b = MuxerConfig::builder();
    b.add_program(prog.build());
    b.build().expect("config")
}

/// A `MuxSender` that holds `chunks` refused chunks, each one frame's.
fn mux_sender(t: Script, chunks: usize) -> (MuxSender<Script>, Calls) {
    let log = Arc::clone(&t.calls);
    let m = MuxSender::new(t, video_config()).expect("mux sender");
    if chunks > 0 {
        // One access unit whose TS fills `chunks` messages of seven packets,
        // the last one partly.
        let mut au = vec![0, 0, 0, 1, 0x65];
        au.resize((chunks - 1) * 1316 + 200, 0x88);
        m.send_video(&au, Pts90khz::new(0), true).unwrap_err();
        assert_eq!(m.stats().pending_chunks_queued, chunks as u64);
    }
    log.lock().unwrap().clear();
    (m, log)
}

fn source(e: SenderError) -> TransportError {
    match e.source {
        SenderErrorSource::Transport(t) => t,
        other => panic!("not a transport error: {other:?}"),
    }
}

fn mux_source(e: MuxSenderError) -> TransportError {
    match e.source {
        MuxSenderErrorSource::Transport(t) => t,
        other => panic!("not a transport error: {other:?}"),
    }
}

#[test]
fn finish_tells_the_transport_that_the_end_begins_before_its_first_send() {
    let (mut s, log) = sender(Script::new(|| Ok(())), 2);
    s.finish().expect("the transport takes both");
    assert_eq!(calls(&log), ["begin_end", "send", "send", "finish"]);
    let (m, log) = mux_sender(Script::new(|| Ok(())), 2);
    m.finish().expect("the transport takes both");
    assert_eq!(calls(&log), ["begin_end", "send", "send", "finish"]);
}

#[test]
fn close_and_drop_tell_the_transport_that_the_end_begins_before_their_first_send() {
    let want = ["begin_end", "send", "send", "close"];
    let (mut s, log) = sender(Script::new(|| Ok(())), 2);
    s.close();
    assert_eq!(calls(&log), want, "Sender::close");
    let (s, log) = sender(Script::new(|| Ok(())), 2);
    drop(s);
    assert_eq!(calls(&log), want, "Sender's drop");
    let (m, log) = mux_sender(Script::new(|| Ok(())), 2);
    m.close();
    assert_eq!(calls(&log), want, "MuxSender::close");
    let (m, log) = mux_sender(Script::new(|| Ok(())), 2);
    drop(m);
    assert_eq!(calls(&log), want, "MuxSender's drop");
}

/// Also after the library's wake, which latches the same handle.
#[test]
fn an_end_after_the_callers_cancel_does_not_begin_an_end() {
    type Fire = fn(&dyn TransportCancel);
    let fires: [Fire; 2] = [|c| c.cancel(), |c| c.wake()];
    for fire in fires {
        for how in ["finish", "close", "drop"] {
            let (mut s, log) = sender(Script::new(|| Ok(())), 2);
            fire(&*s.cancel_handle().unwrap());
            match how {
                "finish" => assert_eq!(s.finish().unwrap_err().kind, ShellErrorKind::Closed),
                "close" => s.close(),
                _ => drop(s),
            }
            let end = if how == "finish" { "finish" } else { "abandon" };
            assert_eq!(calls(&log), ["send", end], "Sender, {how}");

            let (m, log) = mux_sender(Script::new(|| Ok(())), 2);
            fire(&*m.cancel_handle().unwrap());
            match how {
                "finish" => assert_eq!(m.finish().unwrap_err().kind, ShellErrorKind::Closed),
                "close" => m.close(),
                _ => drop(m),
            }
            assert_eq!(calls(&log), ["send", end], "MuxSender, {how}");
        }
    }
}

#[test]
fn a_drop_while_a_panic_unwinds_makes_one_attempt() {
    let unwind_with = |held: Box<dyn std::any::Any>| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = held;
            panic!("the caller's panic");
        }))
        .unwrap_err();
    };
    let (s, log) = sender(Script::new(|| Ok(())), 2);
    unwind_with(Box::new(s));
    assert_eq!(calls(&log), ["send", "close"]);
    let (m, log) = mux_sender(Script::new(|| Ok(())), 2);
    unwind_with(Box::new(m));
    assert_eq!(calls(&log), ["send", "close"]);
}

/// A binding's close, its implicit drop and its retire after a caught panic
/// wake the transport first, so none of them begins an end.
#[test]
fn a_bindings_ends_do_not_begin_an_end() {
    use crate::binding::owned::{Close, HandleState, Owned};
    struct Shell(Sender<Script>);
    impl Close for Shell {
        type Error = core::convert::Infallible;
        fn close(&mut self) -> Result<(), Self::Error> {
            self.0.close();
            Ok(())
        }
    }
    let owned = || {
        let (s, log) = sender(Script::new(|| Ok(())), 2);
        let cancel = s.cancel_handle().unwrap();
        (Owned::new(Shell(s), cancel, ()), log)
    };
    let (o, log) = owned();
    o.close().expect("close");
    assert_eq!(calls(&log), ["send", "close"], "close");
    let (o, log) = owned();
    drop(o);
    assert_eq!(calls(&log), ["send", "close"], "implicit drop");
    let (o, log) = owned();
    let r = o.with_mut(|_| panic!("inside a binding's call"));
    assert!(matches!(r, Err(HandleState::Panicked { .. })), "{r:?}");
    assert_eq!(calls(&log), ["send", "close"], "the retire after a panic");
}

/// The transport takes one message at the end and then no more.
fn takes_one_then_refuses() -> impl FnMut() -> Result<(), TransportError> {
    let mut left = 1;
    move || {
        if left == 0 {
            return Err(refused("no room"));
        }
        left -= 1;
        Ok(())
    }
}

#[test]
fn finish_names_the_bundles_it_did_not_send() {
    let (mut s, log) = sender(Script::new(takes_one_then_refuses()), 4);
    let e = s.finish().unwrap_err();
    assert_eq!(e.kind, ShellErrorKind::Backpressure);
    assert_eq!(
        source(e),
        refused("the receiver did not keep up: 3 bundles were not sent")
    );
    assert_eq!(calls(&log), ["begin_end", "send", "send", "finish"]);

    let (mut s, _) = sender(Script::new(takes_one_then_refuses()), 2);
    assert_eq!(
        source(s.finish().unwrap_err()),
        refused("the receiver did not keep up: 1 bundle was not sent")
    );

    let (m, _) = mux_sender(Script::new(takes_one_then_refuses()), 4);
    let e = m.finish().unwrap_err();
    assert_eq!(e.kind, ShellErrorKind::Backpressure);
    assert_eq!(
        mux_source(e),
        refused("the receiver did not keep up: 3 chunks were not sent")
    );
}

/// The framer's last packets are a bundle too, also when an earlier one was
/// refused and they were never offered.
#[test]
fn finish_counts_the_partial_bundle_it_never_offered() {
    let t = Script::new(|| Err(refused("no room")));
    let log = Arc::clone(&t.calls);
    let mut s = Sender::new(t, SenderConfig::default());
    s.send_ts(&ts_packets(9)).unwrap_err();
    log.lock().unwrap().clear();
    assert_eq!(
        source(s.finish().unwrap_err()),
        refused("the receiver did not keep up: 2 bundles were not sent")
    );
    assert_eq!(calls(&log), ["begin_end", "send", "finish"]);
}

#[test]
fn finish_names_bundles_and_unacknowledged_bytes_together() {
    let unacknowledged = || {
        Err(refused(
            "the receiver did not keep up: 86584 bytes are not yet acknowledged and may still arrive",
        ))
    };
    let (mut s, _) = sender(
        Script::new(takes_one_then_refuses()).ended(unacknowledged()),
        3,
    );
    assert_eq!(
        source(s.finish().unwrap_err()),
        refused(
            "the receiver did not keep up: 2 bundles were not sent; \
             86584 bytes are not yet acknowledged and may still arrive"
        )
    );
    // Nothing pending: the transport's sentence as it is.
    let (mut s, _) = sender(Script::new(|| Ok(())).ended(unacknowledged()), 1);
    assert_eq!(Err(source(s.finish().unwrap_err())), unacknowledged());
    let (m, _) = mux_sender(
        Script::new(takes_one_then_refuses()).ended(unacknowledged()),
        3,
    );
    assert_eq!(
        mux_source(m.finish().unwrap_err()),
        refused(
            "the receiver did not keep up: 2 chunks were not sent; \
             86584 bytes are not yet acknowledged and may still arrive"
        )
    );
}

/// The first that applies: a latched cancel with something left, a failed
/// connection (or the transport's own other error), time that ran out,
/// input that ended inside a packet.
#[test]
fn finish_reports_the_first_of_cancel_failure_time_and_tail() {
    // A wake from another thread lands while the end waits: the send
    // answers by the transport's own reason, the cancel is the report.
    for sent in [refused("no room"), broken("reset")] {
        let t = Script::new(|| Ok(()));
        let cancel = Arc::clone(&t.cancel);
        let t = Script {
            at_end: Box::new(move || {
                cancel.wake();
                Err(sent.clone())
            }),
            ..t
        }
        .ended(Err(broken("lost")));
        let (mut s, _) = sender(t, 2);
        assert_eq!(
            source(s.finish().unwrap_err()),
            TransportError::ExplicitClose
        );
    }

    // The connection failed: also when only the transport's end saw it, and
    // the count is in the text.
    for (sent, ended) in [
        (broken("reset"), Ok(())),
        (broken("reset"), Err(refused("late"))),
        (refused("no room"), Err(broken("reset"))),
    ] {
        let (mut s, _) = sender(Script::new(move || Err(sent.clone())).ended(ended), 2);
        let e = s.finish().unwrap_err();
        assert_eq!(e.kind, ShellErrorKind::TransportBroken);
        assert_eq!(source(e), broken("reset; 2 bundles were not sent"));
    }

    // Any other transport error keeps its kind.
    let too_large = TransportError::TooLarge {
        len: 1316,
        max: 188,
    };
    let answer = too_large.clone();
    let (mut s, _) = sender(Script::new(move || Err(answer.clone())), 2);
    assert_eq!(source(s.finish().unwrap_err()), too_large);

    // Time ran out, and a partial packet is left as well.
    let mut input = ts_packets(7);
    input.extend(&ts_packets(1)[..100]);
    let t = Script::new(|| Err(refused("no room")));
    let mut s = Sender::new(t, SenderConfig::default());
    s.send_ts(&input).unwrap_err();
    assert_eq!(s.finish().unwrap_err().kind, ShellErrorKind::Backpressure);

    // Everything went out but the input ended inside a packet, also after
    // a cancel: nothing the end could have sent is left.
    for cancelled in [false, true] {
        let mut s = Sender::new(Script::new(|| Ok(())), SenderConfig::default());
        s.send_ts(&ts_packets(1)[..100]).unwrap();
        if cancelled {
            s.cancel_handle().unwrap().cancel();
        }
        let e = s.finish().unwrap_err();
        assert!(
            matches!(
                e.source,
                SenderErrorSource::Framing(TsFramingError::UnsentTail { bytes: 100 })
            ),
            "{e:?}"
        );
    }
}

#[test]
fn a_mux_sender_close_delivers_what_is_pending() {
    let taken = Arc::new(Mutex::new(0));
    let t = {
        let taken = Arc::clone(&taken);
        Script::new(move || {
            *taken.lock().unwrap() += 1;
            Ok(())
        })
    };
    let cancel = Arc::clone(&t.cancel);
    let (m, _) = mux_sender(t, 3);
    m.close();
    assert_eq!(*taken.lock().unwrap(), 3, "every pending chunk went out");
    assert!(
        cancel.is_cancelled(),
        "a closed sender's handle reads cancelled"
    );
}

/// A `close` finds a send, or a `finish`, of another thread inside the
/// transport: it wakes it and does not wait for its bound. The parked call
/// answers what its transport reports for the wake.
#[test]
fn a_mux_sender_close_still_frees_a_call_parked_on_another_thread() {
    for (by_finish, woken, want) in [
        (false, TransportError::ExplicitClose, ShellErrorKind::Closed),
        (true, TransportError::ExplicitClose, ShellErrorKind::Closed),
        (false, broken("cancelled"), ShellErrorKind::TransportBroken),
    ] {
        let parked = Arc::new(AtomicBool::new(false));
        let t = Script::new(|| Ok(()));
        let (cancel, flag) = (Arc::clone(&t.cancel), Arc::clone(&parked));
        let t = Script {
            at_end: Box::new(move || {
                flag.store(true, Ordering::SeqCst);
                wait_for("the wake", || cancel.is_cancelled());
                Err(woken.clone())
            }),
            // Without `finish` the parked call is a plain send.
            began: !by_finish,
            ..t
        };
        let (m, log) = if by_finish {
            mux_sender(t, 2)
        } else {
            mux_sender(t, 0)
        };
        let m = Arc::new(m);
        let other = {
            let m = Arc::clone(&m);
            std::thread::spawn(move || {
                if by_finish {
                    m.finish()
                } else {
                    m.send_video(&[0, 0, 0, 1, 0x65, 0x88], Pts90khz::new(0), true)
                }
            })
        };
        wait_for("the call parked", || parked.load(Ordering::SeqCst));
        m.close();
        let e = other.join().unwrap().unwrap_err();
        assert_eq!(e.kind, want, "by finish {by_finish}");
        // The close that woke it made no attempt of its own to wait.
        let begins = calls(&log).iter().filter(|c| **c == "begin_end").count();
        assert_eq!(begins, usize::from(by_finish));
    }
}

#[test]
#[tracing_test::traced_test]
fn a_close_that_leaves_bundles_warns_once() {
    let warned = |what: &'static str, want: usize| {
        logs_assert(move |lines: &[&str]| {
            let n = lines
                .iter()
                .filter(|l| l.contains("WARN") && l.contains(what))
                .count();
            if n == want {
                Ok(())
            } else {
                Err(format!("{n} warnings with {what}, not {want}"))
            }
        });
    };
    let full = || Script::new(|| Err(refused("no room")));
    let (mut s, _) = sender(full(), 3);
    s.close();
    s.close();
    drop(s);
    warned("bundles=3", 1);
    drop(sender(full(), 4).0);
    warned("bundles=4", 1);
    let (m, _) = mux_sender(full(), 5);
    m.close();
    m.close();
    drop(m);
    warned("chunks=5", 1);
    drop(mux_sender(full(), 6).0);
    warned("chunks=6", 1);

    // `finish` reports and logs nothing; a clean close has nothing to say.
    let (mut s, _) = sender(full(), 7);
    s.finish().unwrap_err();
    drop(s);
    warned("bundles=7", 0);
    warned("WARN", 4);
    let (m, _) = mux_sender(Script::new(|| Ok(())), 2);
    m.close();
    warned("WARN", 4);
}

#[test]
fn a_second_finish_after_a_failed_one_is_closed() {
    const TEXT: &str = "the sender has ended; its first finish() reported why";
    type Refusal = fn() -> Result<(), TransportError>;
    let failures: [Refusal; 3] = [
        || Err(refused("no room")),
        || Err(broken("reset")),
        || Err(TransportError::ExplicitClose),
    ];
    for failure in failures {
        let (mut s, log) = sender(Script::new(failure), 2);
        s.finish().unwrap_err();
        let before = calls(&log);
        for _ in 0..2 {
            let e = s.finish().unwrap_err();
            assert_eq!(e.kind, ShellErrorKind::Closed);
            assert!(e.to_string().ends_with(TEXT), "{e}");
            let b = crate::binding::kind::BindingError::from(e);
            assert_eq!(b.kind, crate::binding::kind::BindingErrorKind::Closed);
            assert_eq!(b.detail, TEXT);
        }
        assert_eq!(calls(&log), before, "a second finish does nothing");

        let (m, log) = mux_sender(Script::new(failure), 2);
        m.finish().unwrap_err();
        let before = calls(&log);
        let e = m.finish().unwrap_err();
        assert_eq!(e.kind, ShellErrorKind::Closed);
        assert!(e.to_string().ends_with(TEXT), "{e}");
        assert_eq!(crate::binding::kind::BindingError::from(e).detail, TEXT);
        assert_eq!(calls(&log), before, "a second finish does nothing");
    }
    // The transport's end reported it, and the input's.
    let (mut s, _) = sender(Script::new(|| Ok(())).ended(Err(broken("lost"))), 1);
    s.finish().unwrap_err();
    assert_eq!(s.finish().unwrap_err().kind, ShellErrorKind::Closed);
    let mut s = Sender::new(Script::new(|| Ok(())), SenderConfig::default());
    s.send_ts(&ts_packets(1)[..100]).unwrap();
    s.finish().unwrap_err();
    assert_eq!(s.finish().unwrap_err().kind, ShellErrorKind::Closed);
}

/// A transport whose send met the loss reports it once and answers `Closed`
/// from then on. That is no close of the caller's. An RTSP push whose
/// client thread is gone answers `Closed` without having reported anything.
#[test]
fn a_finish_after_a_send_that_lost_the_connection_is_broken_with_the_count() {
    fn lost(msg: &str) -> TransportError {
        TransportError::Broken {
            msg: msg.into(),
            errno_code: None,
            cause: BrokenCause::Unspecified,
        }
    }
    let rows: [(Result<(), TransportError>, TransportError, TransportError); 4] = [
        (
            Ok(()),
            lost("the transport had failed before the end; 2 bundles were not sent"),
            lost("the transport had failed before the end; 2 chunks were not sent"),
        ),
        (
            Err(TransportError::Closed),
            lost("the transport had failed before the end; 2 bundles were not sent"),
            lost("the transport had failed before the end; 2 chunks were not sent"),
        ),
        // The transport knows more than the shell.
        (
            Err(broken("9 bytes were lost")),
            broken("9 bytes were lost; 2 bundles were not sent"),
            broken("9 bytes were lost; 2 chunks were not sent"),
        ),
        (
            Err(TransportError::ExplicitClose),
            TransportError::ExplicitClose,
            TransportError::ExplicitClose,
        ),
    ];
    for (ended, bundles, chunks) in rows {
        for before in [broken("reset"), TransportError::Closed] {
            let script = || Script {
                before: before.clone(),
                ..Script::new(|| Err(TransportError::Closed)).ended(ended.clone())
            };
            let (mut s, _) = sender(script(), 2);
            assert_eq!(source(s.finish().unwrap_err()), bundles);
            assert_eq!(s.finish().unwrap_err().kind, ShellErrorKind::Closed);
            let (m, _) = mux_sender(script(), 2);
            assert_eq!(mux_source(m.finish().unwrap_err()), chunks);
            assert_eq!(m.finish().unwrap_err().kind, ShellErrorKind::Closed);

            // The caller's cancel, before or after the loss, still wins.
            let (mut s, _) = sender(script(), 2);
            s.cancel_handle().unwrap().cancel();
            assert_eq!(
                source(s.finish().unwrap_err()),
                TransportError::ExplicitClose
            );
        }
    }
    // Nothing was held: there is nothing to report.
    let (mut s, _) = sender(Script::new(|| Err(TransportError::Closed)), 0);
    s.finish().unwrap();
}

/// Nothing was lost: the transport's owner had closed it. What the
/// transport's own end reports still stands.
#[test]
fn a_finish_over_a_transport_closed_before_the_shell_took_it_is_closed() {
    let rows = [
        (Ok(()), TransportError::Closed, TransportError::Closed),
        (
            Err(TransportError::Closed),
            TransportError::Closed,
            TransportError::Closed,
        ),
        (
            Err(broken("9 bytes were lost")),
            broken("9 bytes were lost; 1 bundle was not sent"),
            broken("9 bytes were lost; 1 chunk was not sent"),
        ),
    ];
    for (ended, bundle, chunk) in rows {
        let script = || Script {
            alive: false,
            before: TransportError::Closed,
            ..Script::new(|| Err(TransportError::Closed)).ended(ended.clone())
        };
        let mut s = Sender::new(script(), SenderConfig::default());
        let e = s.send_ts(&ts_packets(7)).unwrap_err();
        assert_eq!(source(e), TransportError::Closed);
        assert_eq!(source(s.finish().unwrap_err()), bundle);
        assert_eq!(s.finish().unwrap_err().kind, ShellErrorKind::Closed);

        let m = MuxSender::new(script(), video_config()).expect("mux sender");
        let e = m
            .send_video(&[0, 0, 0, 1, 0x65, 0x88], Pts90khz::new(0), true)
            .unwrap_err();
        assert_eq!(mux_source(e), TransportError::Closed);
        assert_eq!(mux_source(m.finish().unwrap_err()), chunk);
        assert_eq!(m.finish().unwrap_err().kind, ShellErrorKind::Closed);
    }
}

/// After a `finish` that succeeded, and after a `close` that lost data.
#[test]
fn a_second_finish_after_a_good_one_and_a_finish_after_a_close_are_ok() {
    let (mut s, _) = sender(Script::new(|| Ok(())), 1);
    s.finish().unwrap();
    s.finish().unwrap();
    let (mut s, _) = sender(Script::new(|| Err(refused("no room"))), 1);
    s.close();
    s.finish().unwrap();
    let (m, _) = mux_sender(Script::new(|| Ok(())), 1);
    m.finish().unwrap();
    m.finish().unwrap();
    let (m, _) = mux_sender(Script::new(|| Err(refused("no room"))), 1);
    m.close();
    m.finish().unwrap();
}

/// A transport that keeps the default gets the one attempt it always got.
#[test]
fn a_transport_without_a_bound_gets_one_attempt() {
    let t = Script {
        opts_in: false,
        ..Script::new(|| Ok(()))
    };
    let (mut s, log) = sender(t, 3);
    let e = s.finish().unwrap_err();
    assert_eq!(calls(&log), ["begin_end", "send", "finish"]);
    assert_eq!(
        source(e),
        refused("the receiver did not keep up: 3 bundles were not sent")
    );
}

/// A cancel that lands while the transport ends is the transport's to
/// report; time that had run out before it stays the reason.
#[test]
fn a_cancel_inside_the_transports_end_is_reported_by_the_transport() {
    type Refusal = fn() -> Result<(), TransportError>;
    let rows: [(Refusal, Result<(), TransportError>, ShellErrorKind); 4] = [
        (
            || Err(broken("reset")),
            Err(TransportError::ExplicitClose),
            ShellErrorKind::Closed,
        ),
        (
            || Ok(()),
            Err(TransportError::ExplicitClose),
            ShellErrorKind::Closed,
        ),
        (
            || Err(refused("no room")),
            Err(TransportError::ExplicitClose),
            ShellErrorKind::Closed,
        ),
        (
            || Err(refused("no room")),
            Ok(()),
            ShellErrorKind::Backpressure,
        ),
    ];
    for (at_end, ended, want) in rows {
        let script = || Script {
            woken_in_finish: true,
            ..Script::new(at_end).ended(ended.clone())
        };
        let (mut s, _) = sender(script(), 2);
        assert_eq!(s.finish().unwrap_err().kind, want);
        let (m, _) = mux_sender(script(), 2);
        assert_eq!(m.finish().unwrap_err().kind, want);
    }
}

/// A managed transport latches its own cancel when it ends: the shell reads
/// the latch before that, or the report would be lost.
#[test]
fn a_finish_over_a_managed_transport_keeps_the_connections_report() {
    let managed = || {
        let connection = Script {
            began: true,
            ..Script::new(|| Ok(())).ended(Err(broken("lost")))
        };
        ManagedTransport::new(
            connection,
            || Err(broken("no replacement")),
            ReconnectPolicy::default(),
        )
        .expect("the policy validates")
    };
    let mut s = Sender::new(managed(), SenderConfig::default());
    s.send_ts(&ts_packets(7)).expect("sent");
    let e = s.finish().unwrap_err();
    assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{e}");

    let m = MuxSender::new(managed(), video_config()).expect("mux sender");
    m.send_video(&[0, 0, 0, 1, 0x65, 0x88], Pts90khz::new(0), true)
        .expect("sent");
    let e = m.finish().unwrap_err();
    assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{e}");
}

/// The first end decides: the cancel ends the wait of a `close` or a drop
/// that is already waiting, and the transport is closed, not abandoned.
#[test]
fn a_cancel_during_a_waiting_close_ends_the_wait_and_closes_in_order() {
    let waiting = || {
        let parked = Arc::new(AtomicBool::new(false));
        let t = Script::new(|| Ok(()));
        let (cancel, flag) = (Arc::clone(&t.cancel), Arc::clone(&parked));
        let t = Script {
            at_end: Box::new(move || {
                flag.store(true, Ordering::SeqCst);
                wait_for("the cancel", || cancel.is_cancelled());
                Err(TransportError::ExplicitClose)
            }),
            ..t
        };
        (t, parked)
    };
    let cancel_the_end =
        |end: Box<dyn FnOnce() + Send>, cancel: Arc<ReportingCancel>, parked: Arc<AtomicBool>| {
            let ending = std::thread::spawn(end);
            wait_for("the end waits", || parked.load(Ordering::SeqCst));
            cancel.cancel();
            let began = std::time::Instant::now();
            ending.join().unwrap();
            assert!(
                began.elapsed() < scaled(Duration::from_secs(1)),
                "it went on"
            );
        };
    for dropped in [false, true] {
        let (t, parked) = waiting();
        let cancel = Arc::clone(&t.cancel);
        let (mut s, log) = sender(t, 3);
        let end: Box<dyn FnOnce() + Send> = if dropped {
            Box::new(move || drop(s))
        } else {
            Box::new(move || {
                s.close();
                s.close();
            })
        };
        cancel_the_end(end, cancel, parked);
        assert_eq!(calls(&log), ["begin_end", "send", "close"], "Sender");

        let (t, parked) = waiting();
        let cancel = Arc::clone(&t.cancel);
        let (m, log) = mux_sender(t, 3);
        let end: Box<dyn FnOnce() + Send> = if dropped {
            Box::new(move || drop(m))
        } else {
            Box::new(move || m.close())
        };
        cancel_the_end(end, cancel, parked);
        assert_eq!(calls(&log), ["begin_end", "send", "close"], "MuxSender");
    }
}

/// After `begin_end` a refusal is final, so only an end may call it.
#[test]
fn a_flush_and_a_send_do_not_begin_an_end() {
    let (mut s, log) = sender(Script::new(|| Ok(())), 2);
    s.flush().unwrap_err();
    s.send_ts(&ts_packets(7)).unwrap_err();
    assert_eq!(calls(&log), ["send", "send"]);
    let (m, log) = mux_sender(Script::new(|| Ok(())), 2);
    m.send_video(&[0, 0, 0, 1, 0x65, 0x88], Pts90khz::new(3_000), true)
        .unwrap_err();
    assert_eq!(calls(&log), ["send"]);
}
