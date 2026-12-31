//! A receive over SRT keeps what libsrt still holds in order when the
//! sender closes right after its last send.
//!
//! Every sender here closes with the sender preset's 5 s linger, so all it
//! sent reaches the receiving side; these tests watch what that side hands
//! out. A receive shell reads the closed connection on until libsrt holds
//! nothing more (at most one latency + 50 ms), then ends as before:
//! `TransportBroken`, then `EndOfStream`. With the vendored libsrt (the
//! `libsrt_source_fixups` cfg) nothing is lost on loopback; a system libsrt
//! drops the message a receive was waiting for when the close arrived, at
//! most one per close. CI builds the vendored libsrt only, so the branches
//! for a system libsrt run only in a local build that links one.

use std::sync::mpsc;
use std::time::{Duration, Instant};
use tst_core::transport::{RecvTransport, TransportError};
use tst_pipeline::{Receiver, ReceiverConfig, ShellErrorKind};
use tst_srt::{
    RecvError, SrtListenerBuilder, SrtSocket, SrtSocketConfig, SrtSocketState, SrtTransport,
};
use tst_test_helpers::timing::scaled;

use crate::common::AcceptHandle;

/// A read that has not ended by then has hung: the watchdog cancels it.
const WATCHDOG: Duration = Duration::from_secs(10);

/// Seven TS packets; each carries the message's number in bytes 4..8 and
/// its own index in byte 8.
pub(crate) fn numbered(n: u32) -> Vec<u8> {
    let mut message = Vec::with_capacity(7 * 188);
    for index in 0..7u8 {
        let mut packet = [0xffu8; 188];
        packet[..4].copy_from_slice(&[0x47, 0x01, 0x00, 0x10 | (index & 0x0f)]);
        packet[4..8].copy_from_slice(&n.to_be_bytes());
        packet[8] = index;
        message.extend_from_slice(&packet);
    }
    message
}

/// The message number a packet of [`numbered`] carries.
pub(crate) fn number_of(packet: &[u8]) -> u32 {
    u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]])
}

/// The listener's side: a receiver at `latency`, with `recv_timeout` if any.
fn listener(latency: Duration, recv_timeout: Option<Duration>) -> crate::common::Loopback {
    let mut builder = SrtListenerBuilder::new();
    builder.latency(latency);
    if let Some(t) = recv_timeout {
        builder.recv_timeout(t);
    }
    crate::common::Loopback::bind_with(builder)
}

/// What a sender did: when it sent each message and when it closed.
struct Sent {
    sent_at: Vec<Instant>,
    closed_at: Instant,
    dropped: u64,
}

/// Dial `port` with the sender preset at `latency`, wait until `receiver`
/// holds the connection, send `count` numbered messages from `first` on,
/// `spacing` apart, and close right after the last.
fn send_and_close<R: Send + 'static>(
    receiver: &AcceptHandle<R>,
    port: u16,
    latency: Duration,
    first: u32,
    count: u32,
    spacing: Duration,
) -> Sent {
    let mut config = SrtSocketConfig::sender_defaults();
    config.latency = Some(latency);
    let mut socket = SrtSocket::connect_with(&config, ("127.0.0.1", port)).expect("connect");
    receiver.wait_accepted(|| socket.state());
    let mut sent_at = Vec::with_capacity(count as usize);
    for n in first..first + count {
        if !sent_at.is_empty() {
            std::thread::sleep(spacing);
        }
        socket.send(&numbered(n)).expect("send");
        sent_at.push(Instant::now());
    }
    let dropped = socket.stats().map_or(0, |s| s.packets_dropped_send_side);
    socket.close();
    Sent {
        sent_at,
        closed_at: Instant::now(),
        dropped,
    }
}

/// Runs `fire` (a cancel) unless dropped within `after`, so a receive that
/// never ends fails its test instead of hanging the binary.
pub(crate) struct Watchdog {
    _disarm: mpsc::Sender<()>,
}

impl Watchdog {
    pub(crate) fn arm(after: Duration, fire: impl FnOnce() + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            if rx.recv_timeout(after) == Err(mpsc::RecvTimeoutError::Timeout) {
                fire();
            }
        });
        Self { _disarm: tx }
    }
}

/// [`Watchdog`] over a socket's cancel.
fn watch(socket: &SrtSocket) -> Watchdog {
    let cancel = socket.cancel_handle();
    Watchdog::arm(scaled(WATCHDOG), move || cancel.cancel())
}

/// What a receive shell handed out, read to its end and one call past it.
#[derive(Default)]
struct Read {
    /// One entry per packet: the number of the message it belongs to.
    packets: Vec<u32>,
    /// When each message's first packet came out.
    arrived_at: Vec<(u32, Instant)>,
    /// When each `Backpressure` answer came.
    backpressure: Vec<Instant>,
    first_end: Option<ShellErrorKind>,
    /// When the first end came.
    ended_at: Option<Instant>,
    after_end: Option<ShellErrorKind>,
    /// libsrt's receive-side drop count, last read while the link was up.
    dropped: u64,
}

impl Read {
    fn messages(&self) -> Vec<u32> {
        let mut m = self.packets.clone();
        m.dedup();
        m
    }
}

/// Read `socket` through a `Receiver` shell until its first end, then once
/// more.
fn read_to_the_end(socket: SrtSocket) -> Read {
    let _watchdog = watch(&socket);
    let mut rx = Receiver::new(SrtTransport::new(socket), ReceiverConfig::default());
    let mut read = Read::default();
    loop {
        match rx.next_packet() {
            Ok(packet) => {
                let n = number_of(&packet);
                if read.packets.last() != Some(&n) {
                    read.arrived_at.push((n, Instant::now()));
                    if let Ok(s) = rx.transport().stats() {
                        read.dropped = s.packets_dropped_recv_side;
                    }
                }
                read.packets.push(n);
            }
            Err(e) if e.kind == ShellErrorKind::Backpressure => {
                read.backpressure.push(Instant::now());
            }
            Err(e) => {
                read.first_end = Some(e.kind);
                read.ended_at = Some(Instant::now());
                break;
            }
        }
    }
    read.after_end = rx.next_packet().err().map(|e| e.kind);
    read
}

/// Every message in `range` came out whole and in order; without the
/// vendored libsrt's fixup at most one is missing.
fn assert_all_in_order(read: &Read, sent: &Sent, range: std::ops::Range<u32>, what: &str) {
    let messages = read.messages();
    let missing: Vec<u32> = range.clone().filter(|n| !messages.contains(n)).collect();
    let counters = format!(
        "libsrt drops: receive side {}, send side {}",
        read.dropped, sent.dropped
    );
    assert!(
        messages.windows(2).all(|w| w[0] < w[1]),
        "{what}: messages out of order or repeated: {messages:?}; {counters}"
    );
    for n in &messages {
        let whole = read.packets.iter().filter(|p| *p == n).count();
        assert_eq!(whole, 7, "{what}: message {n} came out in {whole} packets");
    }
    let allowed = if cfg!(libsrt_source_fixups) { 0 } else { 1 };
    assert!(
        missing.len() <= allowed,
        "{what}: {} of {} messages lost ({missing:?}; at most {allowed} allowed); {counters}",
        missing.len(),
        range.len()
    );
}

/// The ends a broken SRT link reads in a shell: `TransportBroken` once,
/// then `EndOfStream`.
fn assert_broken_then_end(read: &Read, what: &str) {
    assert_eq!(
        read.first_end,
        Some(ShellErrorKind::TransportBroken),
        "{what}: the first end"
    );
    assert_eq!(
        read.after_end,
        Some(ShellErrorKind::EndOfStream),
        "{what}: the end after it"
    );
}

/// A receive shell with no receive timeout gets all 100 messages of a
/// sender that closes right after its last one, at 120 ms and at 1 000 ms
/// latency, then reads `TransportBroken` and `EndOfStream`.
#[test]
fn a_receive_shell_keeps_the_tail_when_the_sender_closes_after_its_last_send() {
    require_loopback!();
    for latency_ms in [120, 1_000] {
        let latency = Duration::from_millis(latency_ms);
        let lb = listener(latency, None);
        let port = lb.port;
        let receiver = lb.spawn_accept(read_to_the_end);
        receiver.wait_ready();
        let sent = send_and_close(&receiver, port, latency, 0, 100, Duration::from_millis(10));
        let read = receiver.join();
        let what = format!("{latency_ms} ms latency");
        assert_all_in_order(&read, &sent, 0..100, &what);
        assert_broken_then_end(&read, &what);
    }
}

/// How late the sender's datagrams reach the receiver in
/// [`a_receive_shell_with_nothing_held_reports_the_break_at_once`].
const SENDER_DELAY: Duration = Duration::from_millis(200);

/// A receive shell that has nothing left to read when the sender closes
/// reports the break at once instead of reading on until libsrt removes
/// the socket. The sender (1 000 ms latency) sends five messages and
/// closes once every one is due; all five come out, and `TransportBroken`
/// comes within 600 ms of the close (measured: 0.2 s with the rule, 1 s
/// without).
///
/// The sender's datagrams, its close among them, reach the receiver
/// [`SENDER_DELAY`] late through a relay. The sender's close, in this
/// process, wakes libsrt's clean-up at once; without the delay that pass
/// nearly always finds the receiving socket already broken with nothing
/// held and removes it, so the receive ends at once whatever the rule
/// under test does. With the delay the pass runs before the break
/// arrives, and the next one comes about a second later.
#[test]
fn a_receive_shell_with_nothing_held_reports_the_break_at_once() {
    require_loopback!();
    let latency = Duration::from_millis(1_000);
    let lb = listener(latency, None);
    let relay = crate::relay::Relay::start_with_delay(
        std::net::SocketAddr::from(([127, 0, 0, 1], lb.port)),
        SENDER_DELAY,
    );
    let receiver = lb.spawn_accept(read_to_the_end);
    receiver.wait_ready();
    let mut config = SrtSocketConfig::sender_defaults();
    config.latency = Some(latency);
    let mut socket = SrtSocket::connect_with(&config, relay.addr()).expect("connect");
    receiver.wait_accepted(|| socket.state());
    let mut sent_at = Vec::new();
    for n in 0..5 {
        socket.send(&numbered(n)).expect("send");
        sent_at.push(Instant::now());
    }
    // Part of the setup, not a wait for the reader: every message is due
    // before the close, and one that is due is handed out at once, whether
    // or not the reader has taken it yet.
    std::thread::sleep(latency + SENDER_DELAY + Duration::from_millis(200));
    let dropped = socket.stats().map_or(0, |s| s.packets_dropped_send_side);
    let closed_at = Instant::now();
    socket.close();
    let sent = Sent {
        sent_at,
        closed_at,
        dropped,
    };
    let read = receiver.join();
    assert_all_in_order(&read, &sent, 0..5, "nothing held");
    assert_broken_then_end(&read, "nothing held");
    let after_close = read
        .ended_at
        .expect("the read ended")
        .saturating_duration_since(sent.closed_at);
    assert!(
        after_close <= Duration::from_millis(600),
        "the break came {after_close:?} after the close: with nothing held there is nothing \
         to wait for"
    );
}

/// A send that meets the break with nothing held closes the socket there,
/// as on a send-only transport: a receive on the same transport then reads
/// `Closed` at once. The link goes silent through a muted relay, so libsrt
/// breaks the connection at its idle timeout (about 5 s) with no close
/// anywhere in the process, and the socket still reads `Broken`, holding
/// nothing, when the send meets the break.
#[test]
fn a_send_that_meets_the_break_with_nothing_held_closes_the_socket() {
    require_loopback!();
    let mut lb = listener(Duration::from_millis(120), None);
    let relay = crate::relay::Relay::start(std::net::SocketAddr::from(([127, 0, 0, 1], lb.port)));
    let ours = SrtSocket::connect_with(&SrtSocketConfig::default(), relay.addr()).expect("connect");
    let (_peer, _) = lb
        .listener
        .accept_timeout(scaled(WATCHDOG))
        .expect("accept");
    let _watchdog = watch(&ours);
    let mut transport = SrtTransport::new(ours);
    assert_eq!(relay.mute_existing(), 1, "the relay's flows");
    let at_the_break = loop {
        match tst_core::transport::Transport::send_bytes(&mut transport, &numbered(0)) {
            Ok(()) => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => break e,
        }
    };
    assert!(
        matches!(at_the_break, TransportError::Broken { .. }),
        "the send that met the break: {at_the_break:?}"
    );
    let mut buf = [0u8; 1500];
    let after = transport.recv_bytes(&mut buf);
    assert!(
        matches!(after, Err(TransportError::Closed)),
        "the receive after the send's break: {after:?}"
    );
}

/// The read on after the close waits for the NEGOTIATED latency: the
/// receiver asks for 120 ms, the sender for 1 000 ms, and every message
/// still comes out, the last about a second after it was sent.
#[test]
fn the_drain_waits_for_the_negotiated_latency() {
    require_loopback!();
    let lb = listener(Duration::from_millis(120), None);
    let port = lb.port;
    let receiver = lb.spawn_accept(read_to_the_end);
    receiver.wait_ready();
    let sent = send_and_close(
        &receiver,
        port,
        Duration::from_millis(1_000),
        0,
        20,
        Duration::from_millis(10),
    );
    let read = receiver.join();
    assert_all_in_order(&read, &sent, 0..20, "negotiated latency");
    assert_broken_then_end(&read, "negotiated latency");
    let (last, at) = *read.arrived_at.last().expect("a message arrived");
    let held = at.saturating_duration_since(sent.sent_at[last as usize]);
    assert!(
        held >= Duration::from_millis(900),
        "message {last} came out {held:?} after it was sent: the latency in effect is 1 000 ms"
    );
}

/// With a 200 ms receive timeout, the read on after the close answers
/// `Backpressure` each time the timeout passes without a message and goes
/// on at the next call: m1 and m2 (1 000 ms latency) come out about a
/// second after the close, with several `Backpressure` answers before.
#[test]
fn a_receive_timeout_inside_the_drain_answers_backpressure_and_resumes() {
    require_loopback!();
    let lb = listener(Duration::from_millis(120), Some(Duration::from_millis(200)));
    let port = lb.port;
    let receiver = lb.spawn_accept(read_to_the_end);
    receiver.wait_ready();
    let sent = send_and_close(
        &receiver,
        port,
        Duration::from_millis(1_000),
        1,
        2,
        Duration::from_millis(10),
    );
    let read = receiver.join();
    assert_all_in_order(&read, &sent, 1..3, "200 ms receive timeout");
    assert_broken_then_end(&read, "200 ms receive timeout");
    let m2_at = read
        .arrived_at
        .iter()
        .find(|(n, _)| *n == 2)
        .map(|(_, at)| *at)
        .expect("m2 arrived");
    // The link breaks within a few ms of the close; count from 10 ms on.
    let after_break = read
        .backpressure
        .iter()
        .filter(|at| **at > sent.closed_at + Duration::from_millis(10) && **at < m2_at)
        .count();
    assert!(
        after_break >= 2,
        "{after_break} Backpressure answers between the break and m2 \
         ({:?} after the close): the timeout must be kept while libsrt holds m2",
        m2_at.saturating_duration_since(sent.closed_at)
    );
}

/// Read a raw socket the documented way: `recv` until an error, and after
/// a `ConnectionBroken` read on until `state()` reads `Closed`, pausing
/// 5 ms after each. Returns the message numbers read.
fn read_on_until_closed(socket: &mut SrtSocket, latch: &crate::common::ParkLatch) -> Vec<u32> {
    let mut buf = [0u8; 1500];
    let mut got = Vec::new();
    loop {
        match socket.recv(&mut buf) {
            Ok(n) => got.push(number_of(&buf[..n])),
            Err(RecvError::ConnectionBroken) if socket.state() != SrtSocketState::Closed => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(RecvError::TimedOut) => {}
            Err(_) => return got,
        }
        latch.bump();
    }
}

/// A build told to compile the vendored libsrt carries its source fixups,
/// so the tests that need them run instead of being ignored.
#[test]
#[cfg_attr(
    not(libsrt_vendored_forced),
    ignore = "the build may link a system libsrt"
)]
fn a_vendored_libsrt_build_carries_its_source_fixups() {
    #[cfg(not(libsrt_source_fixups))]
    panic!(
        "SRT_FORCE_VENDORED or SRT_NO_PKG_CONFIG is set, yet the build has no libsrt_source_fixups"
    );
}

/// A raw `SrtSocket::recv` waiting when the close arrives keeps the message
/// libsrt holds: the documented read-on loop gets it at its play time. A
/// system libsrt drops it.
#[test]
#[cfg_attr(not(libsrt_source_fixups), ignore = "needs the vendored libsrt build")]
fn a_receive_waiting_at_the_close_keeps_its_message() {
    require_loopback!();
    let latency = Duration::from_millis(1_000);
    let mut lb = listener(latency, None);
    let mut config = SrtSocketConfig::sender_defaults();
    config.latency = Some(latency);
    let mut sender = SrtSocket::connect_with(&config, ("127.0.0.1", lb.port)).expect("connect");
    let (mut socket, _) = lb
        .listener
        .accept_timeout(scaled(WATCHDOG))
        .expect("accept");
    let _watchdog = watch(&socket);
    let latch = crate::common::ParkLatch::default();
    let reader = {
        let latch = latch.clone();
        latch
            .clone()
            .park(move || read_on_until_closed(&mut socket, &latch))
    };
    latch.assert_parked();
    sender.send(&numbered(7)).expect("send");
    sender.close();
    let got = reader.join().expect("the reader");
    assert_eq!(
        got,
        vec![7],
        "the message the waiting receive was woken for"
    );
}

/// A blocking receive whose timeout (10 ms) is shorter than the latency
/// (120 ms) hands each message out at its play time, never sooner: no
/// message comes out less than 100 ms after it was sent.
#[test]
#[cfg_attr(not(libsrt_source_fixups), ignore = "needs the vendored libsrt build")]
fn a_short_receive_timeout_does_not_hand_out_before_play_time() {
    require_loopback!();
    let latency = Duration::from_millis(120);
    let lb = listener(latency, Some(Duration::from_millis(10)));
    let port = lb.port;
    let receiver = lb.spawn_accept(|mut socket| {
        let _watchdog = watch(&socket);
        let mut buf = [0u8; 1500];
        let mut arrived = Vec::new();
        while arrived.len() < 20 {
            match socket.recv(&mut buf) {
                Ok(n) => arrived.push((number_of(&buf[..n]), Instant::now())),
                Err(RecvError::TimedOut) => {}
                Err(e) => panic!("after {} messages: {e:?}", arrived.len()),
            }
        }
        arrived
    });
    receiver.wait_ready();
    let mut config = SrtSocketConfig::sender_defaults();
    config.latency = Some(latency);
    let mut sender = SrtSocket::connect_with(&config, ("127.0.0.1", port)).expect("connect");
    let mut sent_at = Vec::new();
    for n in 0..20u32 {
        std::thread::sleep(Duration::from_millis(10));
        sender.send(&numbered(n)).expect("send");
        sent_at.push(Instant::now());
    }
    let arrived = receiver.join();
    sender.close();
    for (n, at) in arrived {
        let held = at.saturating_duration_since(sent_at[n as usize]);
        assert!(
            held >= Duration::from_millis(100),
            "message {n} came out {held:?} after it was sent, before its play time (120 ms)"
        );
    }
}

/// At 0.1 ms message spacing a message often falls due in the moment the
/// close wakes the waiting receive. libsrt read it and then dropped it for
/// the break; the vendored build hands it out. Ten closes, none may lose
/// a message. A statistical pin: without that half of the fixup about one
/// close in three lost one message here.
#[test]
#[cfg_attr(not(libsrt_source_fixups), ignore = "needs the vendored libsrt build")]
fn a_message_due_as_the_close_arrives_is_handed_out() {
    require_loopback!();
    let latency = Duration::from_millis(120);
    for close in 0..10 {
        let lb = listener(latency, None);
        let port = lb.port;
        let receiver = lb.spawn_accept(read_to_the_end);
        receiver.wait_ready();
        let sent = send_and_close(
            &receiver,
            port,
            latency,
            0,
            1_000,
            Duration::from_micros(100),
        );
        let read = receiver.join();
        let what = format!("close {close} of 10 at 0.1 ms spacing");
        assert_all_in_order(&read, &sent, 0..1_000, &what);
        assert_broken_then_end(&read, &what);
    }
}

/// With a 1 ms receive timeout, the read on after the close answers
/// `Backpressure` at most once a millisecond: no answer comes sooner than
/// the timeout after its call began, and there are at most 1 200 a second
/// (about 900 measured; a call that answered at once would loop about
/// 250 000 times a second at full CPU).
#[test]
#[cfg_attr(not(libsrt_source_fixups), ignore = "needs the vendored libsrt build")]
fn a_short_receive_timeout_in_the_drain_does_not_spin() {
    require_loopback!();
    let timeout = Duration::from_millis(1);
    let lb = listener(Duration::from_millis(120), Some(timeout));
    let port = lb.port;
    let receiver = lb.spawn_accept(|socket| {
        let _watchdog = watch(&socket);
        let mut transport = SrtTransport::new(socket);
        let mut buf = [0u8; 1500];
        // (entered, returned, answered Backpressure)
        let mut calls = Vec::new();
        loop {
            let entered = Instant::now();
            let r = transport.recv_bytes(&mut buf);
            let returned = Instant::now();
            match r {
                Ok(_) => calls.push((entered, returned, false)),
                Err(TransportError::Backpressure { .. }) => calls.push((entered, returned, true)),
                Err(e) => return (calls, e, returned),
            }
        }
    });
    receiver.wait_ready();
    let sent = send_and_close(
        &receiver,
        port,
        Duration::from_millis(1_000),
        1,
        2,
        Duration::from_millis(10),
    );
    let (calls, end, ended_at) = receiver.join();
    assert!(
        matches!(end, TransportError::Broken { .. }),
        "the end: {end:?}"
    );
    // The link breaks within a few ms of the close; count from 10 ms on.
    let from = sent.closed_at + Duration::from_millis(10);
    let drain: Vec<_> = calls.iter().filter(|c| c.0 >= from).collect();
    let messages = drain.iter().filter(|c| !c.2).count();
    let answers = drain.iter().filter(|c| c.2).count();
    let early = drain
        .iter()
        .filter(|c| c.2 && c.1.duration_since(c.0) < timeout)
        .count();
    let span = ended_at.saturating_duration_since(from);
    let per_second = answers as f64 / span.as_secs_f64();
    assert_eq!(messages, 2, "both messages came out in the drain");
    assert!(
        span >= Duration::from_millis(800),
        "the drain lasted {span:?}; it holds the messages for about a second"
    );
    assert_eq!(
        early, 0,
        "{early} of {answers} Backpressure answers came sooner than the 1 ms timeout"
    );
    assert!(
        per_second <= 1_200.0,
        "{answers} Backpressure answers in {span:?} ({per_second:.0} a second)"
    );
}
