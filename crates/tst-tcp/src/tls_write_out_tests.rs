//! The write-out of a `tcps://` close against a receiver that writes, or
//! floods, stalls, resets or has ended its side, while the records wait for
//! room.

#[path = "../tests/support/certs.rs"]
pub(crate) mod certs;
#[path = "../tests/support/small_window.rs"]
pub(crate) mod small_window;

use std::cell::Cell;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tst_core::cancel::CANCEL_POLL_INTERVAL;
use tst_core::transport::{BrokenCause, RecvTransport, Transport, TransportError};
use tst_test_helpers::timing::scaled;

use super::{
    DISCARD_PASS, TlsStream, WRITE_OUT_STEP, accept_tls, drain_unread, step_for_test,
    waits_for_test, write_what_fits, wrote_out_at_for_test,
};
use crate::close::{CLOSE_DISCARD_CAP, close_in_order};
use crate::transport::InnerStream;
use crate::{TcpConfig, TcpTransport};
use certs::Certs;

const BOUND: Duration = Duration::from_millis(250);

/// A sender connected to a receiver on a small window, and a handle of the
/// receiver's socket for [`hold_records`]; `receiver` runs the receiver on
/// its own thread, with another handle.
fn sender_to<R: Send + 'static>(
    receiver: impl FnOnce(TcpTransport, TcpStream) -> R + Send + 'static,
) -> (TcpTransport, TcpStream, thread::JoinHandle<R>) {
    sender_with("", receiver)
}

/// As [`sender_to`], with `query` added to the sender's URL.
fn sender_with<R: Send + 'static>(
    query: &str,
    receiver: impl FnOnce(TcpTransport, TcpStream) -> R + Send + 'static,
) -> (TcpTransport, TcpStream, thread::JoinHandle<R>) {
    sender_on(query, Some(4096), receiver)
}

/// As [`sender_with`], the receiver's send buffer `sndbuf` or, for `None`,
/// the system's own.
fn sender_on<R: Send + 'static>(
    query: &str,
    sndbuf: Option<usize>,
    receiver: impl FnOnce(TcpTransport, TcpStream) -> R + Send + 'static,
) -> (TcpTransport, TcpStream, thread::JoinHandle<R>) {
    let certs = Certs::new();
    let l = small_window::small_window_listener();
    let url = certs.url(l.local_addr().unwrap().port()) + query;
    let server = certs.server.clone();
    let (handle, handed) = mpsc::channel();
    let rx = thread::spawn(move || {
        let (s, addr) = l.accept().expect("accept");
        handle.send(s.try_clone().expect("a handle")).unwrap();
        if let Some(bytes) = sndbuf {
            socket2::SockRef::from(&s)
                .set_send_buffer_size(bytes)
                .expect("SO_SNDBUF");
        }
        let raw = s.try_clone().expect("a second handle");
        let t = accept_tls(s, addr, &TcpConfig::default(), server).expect("accept_tls");
        receiver(t, raw)
    });
    let t = TcpTransport::connect(&url).expect("connect");
    (t, handed.recv().expect("the receiver's handle"), rx)
}

/// Send until three sends in all have found no room, so rustls holds
/// records; the bytes accepted.
#[cfg(target_os = "linux")]
fn send_until_refused(t: &mut TcpTransport) -> usize {
    let until = Instant::now() + scaled(Duration::from_secs(20));
    let (mut accepted, mut refused) = (0, 0);
    while refused < 3 {
        assert!(
            Instant::now() < until,
            "{refused} refusals after {accepted}"
        );
        match t.send_bytes(&[0x47; 1316]) {
            Ok(()) => accepted += 1316,
            Err(TransportError::Backpressure { .. }) => refused += usize::from(accepted > 0),
            Err(e) => panic!("send after {accepted} bytes: {e:?}"),
        }
    }
    accepted
}

/// Send until rustls holds records that stay held while the receiver, which
/// must read no more, writes or ends its side; the bytes accepted. `raw` is
/// a handle of the receiver's socket.
///
/// The receiver's own segments can bring room: macOS enlarges even a
/// receive buffer of a set size when it works out the window to send, up to
/// about 320 KiB. So the receiver writes here as it will during the close,
/// and the sender fills what that opened, until it opens nothing. What it
/// writes is not TLS; the sender discards it under its session, so a
/// receiver that writes records later has written its session tickets
/// before.
fn hold_records(t: &mut TcpTransport, raw: TcpStream) -> usize {
    let mut accepted = fill(t);
    if let InnerStream::Tls(s) = &mut t.inner {
        // The session tickets: discarded unread, they would leave the two
        // sessions out of step.
        match &mut **s {
            TlsStream::Client(s) => drain_unread(&mut s.conn, &mut s.sock),
            TlsStream::Server(s) => drain_unread(&mut s.conn, &mut s.sock),
        }
    }
    let until = Instant::now() + scaled(Duration::from_secs(20));
    let mut quiet = 0;
    while quiet < 2 {
        for size in std::iter::repeat_n(1, 64).chain(std::iter::repeat_n(16 * 1024, 16)) {
            // The socket's own timeout ends a write that finds no room.
            let mut left = (&raw).write(&vec![0x5A; size]).unwrap_or(0);
            while left > 0 {
                assert!(Instant::now() < until, "the receiver's writes got stuck");
                match discard(t) {
                    0 => thread::sleep(Duration::from_micros(50)),
                    n => left = left.saturating_sub(n),
                }
            }
        }
        // A refusal takes a whole tick, time for the last segments.
        quiet += 1;
        while let Some(sent) = send_if_nothing_is_held(t) {
            assert!(Instant::now() < until, "still room after {accepted} bytes");
            (accepted, quiet) = (accepted + sent, 0);
        }
        discard(t);
    }
    accepted
}

/// Send until rustls holds records for a tick; the bytes accepted.
fn fill(t: &mut TcpTransport) -> usize {
    let until = Instant::now() + scaled(Duration::from_secs(20));
    let mut accepted = 0;
    while let Some(sent) = send_if_nothing_is_held(t) {
        assert!(Instant::now() < until, "still room after {accepted} bytes");
        accepted += sent;
    }
    accepted
}

/// Send 60 KiB once rustls holds nothing, or `None` when that takes a tick:
/// it then takes the send whole and holds what finds no room, so much is
/// held and a little room is not enough. With records still held it could
/// take a part, and such a send does not return before it has room.
fn send_if_nothing_is_held(t: &mut TcpTransport) -> Option<usize> {
    const SEND: usize = 60 * 1024;
    let until = Instant::now() + CANCEL_POLL_INTERVAL;
    loop {
        let InnerStream::Tls(s) = &mut t.inner else {
            panic!("a tcps:// sender");
        };
        let (_, failed) = match &mut **s {
            TlsStream::Client(s) => write_what_fits(&mut s.conn, &mut s.sock),
            TlsStream::Server(s) => write_what_fits(&mut s.conn, &mut s.sock),
        };
        assert!(failed.is_none(), "{failed:?}");
        if !s.holds_unwritten() {
            t.send_bytes(&[0x47; SEND]).expect("a send");
            return Some(SEND);
        }
        if Instant::now() >= until {
            return None;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

/// Read and discard what has arrived at the sender, under TLS; the bytes.
fn discard(t: &mut TcpTransport) -> usize {
    match &mut t.inner {
        InnerStream::Tls(s) => s.sock_mut().discard_arrived().ok().flatten().unwrap_or(0),
        _ => 0,
    }
}

/// What an ordinary close did.
#[derive(Debug)]
struct Closed {
    took: Duration,
    /// How long its write-out took of that, and its waits.
    write_out: Duration,
    waits: usize,
    lost: Option<String>,
    // Only the Linux rows read it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    errno_code: Option<i32>,
    began: Instant,
}

impl Closed {
    fn of(t: &mut TcpTransport) -> Self {
        Self::within(t, BOUND, &|| false)
    }

    fn within(t: &mut TcpTransport, bound: Duration, stop: &dyn Fn() -> bool) -> Self {
        let before = waits_for_test();
        let began = Instant::now();
        let lost = close_in_order(&mut t.inner, bound, stop, false);
        let took = began.elapsed();
        let wrote_out = wrote_out_at_for_test().expect("the close wrote out");
        Self {
            took,
            write_out: wrote_out - began,
            waits: waits_for_test() - before,
            errno_code: lost.as_ref().and_then(|l| l.errno_code),
            lost: lost.map(|l| l.to_string()),
            began,
        }
    }

    /// The precondition of a row whose records must find no room for the
    /// whole close: with all of them written the close goes on to its
    /// read-on, and the row would judge that instead.
    fn assert_records_left(&self, more: &str) {
        assert!(
            self.lost
                .as_ref()
                .is_some_and(|l| l.contains("TLS records")),
            "the row's precondition is not met, its records found room during the close: \
             {self:?}; {more}"
        );
    }
}

/// The step only limits one wait: with a step longer than the bound, a
/// receiver that writes 256 KiB before it reads on is drained as its bytes
/// arrive, and gets every byte, then `close_notify`.
#[test]
fn the_write_out_reads_as_bytes_arrive_not_once_a_step_loopback() {
    a_receiver_that_writes_first_gets_every_byte(256 << 10, "", Some(4096), BOUND, || {
        step_for_test(Duration::from_secs(10));
    });
}

/// Past the discard limit the write-out still reads what arrives: a
/// receiver that takes nothing gets rid of 4 MiB more than the limit, far
/// more than the buffers hold. The writes run in the close's own `stop`,
/// once a pass, so no other thread's pace decides.
#[test]
fn past_the_discard_limit_the_write_out_still_reads_loopback() {
    const MORE: usize = 4 << 20;
    let (mut t, _receiver, raw) = sender_and_silent_receiver("&rcvbuf=65536", Some(256 << 10));
    raw.set_nonblocking(true).unwrap();
    step_for_test(Duration::ZERO);
    let wrote = Cell::new(0);
    let stop = || {
        if let Ok(n) = (&raw).write(&[0x5A; 64 * 1024]) {
            wrote.set(wrote.get() + n);
        }
        wrote.get() >= CLOSE_DISCARD_CAP + MORE
    };
    let what = close_with_records_held(&mut t, &stop, &wrote);
    assert!(wrote.get() >= CLOSE_DISCARD_CAP + MORE, "{what}");
}

/// A receiver that writes 2 or 8 MiB before it reads on gets every byte,
/// on small buffers and on those the system sizes.
#[test]
fn a_receiver_that_writes_a_few_mib_first_gets_every_byte_loopback() {
    for mib in [2, 8] {
        for (query, sndbuf) in [("&rcvbuf=65536", Some(4096)), ("", None)] {
            a_receiver_that_writes_first_gets_every_byte(mib << 20, query, sndbuf, LONG, || {});
        }
    }
}

/// Up to the discard limit the write-out reads as bytes arrive: with a step
/// longer than the bound, a receiver that writes 12 MiB first gets every
/// byte. A lower limit would leave it waiting for a step.
#[test]
fn twelve_mib_written_first_stay_within_the_discard_limit_loopback() {
    a_receiver_that_writes_first_gets_every_byte(12 << 20, "", Some(256 << 10), LONG, || {
        step_for_test(Duration::from_secs(10));
    });
}

/// The longest bound a close can have, for rows the limit must decide.
const LONG: Duration = Duration::from_secs(5);

/// More time than the rows need that end the close themselves.
const AMPLE: Duration = Duration::from_secs(10);

/// The records stay held until the receiver has written, so the write-out
/// reads all of it but what the buffers hold at its end.
///
/// `query` is added to the sender's URL and `sndbuf` is the receiver's send
/// buffer (`None`: the system's); `before` runs before the close, whose
/// bound is `bound`.
fn a_receiver_that_writes_first_gets_every_byte(
    size: usize,
    query: &str,
    sndbuf: Option<usize>,
    bound: Duration,
    before: impl FnOnce(),
) {
    let (closing, close_began) = mpsc::channel::<()>();
    let (stalls, stalled) = mpsc::channel::<()>();
    let (mut t, handle, rx) = sender_on(query, sndbuf, move |mut t, _raw| {
        let mut buf = vec![0u8; 64 * 1024];
        // The session tickets go out at the second read.
        let mut got = t.recv_bytes(&mut buf).expect("first read");
        got += t.recv_bytes(&mut buf).expect("second read");
        stalls.send(()).unwrap();
        close_began.recv().expect("the close began");
        let mut wrote = 0;
        while wrote < size {
            match t.send_bytes(&[0x5A; 16 * 1024]) {
                Ok(()) => wrote += 16 * 1024,
                Err(TransportError::Backpressure { .. }) => {}
                Err(_) => break,
            }
        }
        let written = Instant::now();
        loop {
            match t.recv_bytes(&mut buf) {
                Ok(n) => got += n,
                Err(e) => return (wrote, written, got, e),
            }
        }
    });
    let mut accepted = fill(&mut t);
    stalled.recv().expect("the receiver stalled");
    accepted += hold_records(&mut t, handle);
    before();
    closing.send(()).unwrap();
    let closed = Closed::within(&mut t, bound, &|| false);
    drop(t);
    let (wrote, written, got, end) = rx.join().expect("receiver");
    let written = written - closed.began;
    let what = format!(
        "{closed:?}; the receiver wrote {wrote} bytes in {written:?} and read {got} of \
         {accepted}, then {end:?}"
    );
    eprintln!("{what}");
    assert_eq!(closed.lost, None, "{what}");
    assert!(
        closed.write_out >= written,
        "the row's precondition is not met, its records found room before the receiver had \
         written: {what}"
    );
    assert_eq!(got, accepted, "{what}");
    assert!(
        matches!(
            end,
            TransportError::Broken {
                cause: BrokenCause::CleanEof,
                ..
            }
        ),
        "{what}"
    );
}

/// A receiver that has shut its write side and reads nothing: its socket
/// reads as readable for ever, and the write-out, once it has read the
/// end, waits for room alone. It ends at its bound after few waits.
#[test]
fn the_write_out_waits_for_room_alone_after_the_receivers_end_loopback() {
    let (shut, told_to_shut) = mpsc::channel::<()>();
    let (is_shut, shut_done) = mpsc::channel::<()>();
    let (release, released) = mpsc::channel::<()>();
    let (mut t, handle, rx) = sender_to(move |mut t, raw| {
        t.recv_bytes(&mut [0u8; 4096]).expect("first read");
        told_to_shut.recv().expect("the sender filled up");
        raw.shutdown(Shutdown::Write).expect("shutdown");
        is_shut.send(()).unwrap();
        let _ = released.recv();
    });
    hold_records(&mut t, handle);
    shut.send(()).unwrap();
    shut_done.recv().expect("the receiver shut its side");
    let closed = Closed::of(&mut t);
    let _ = release.send(());
    rx.join().expect("receiver");
    eprintln!("{closed:?}");
    closed.assert_records_left("the receiver only ended its side");
    let took = closed.took;
    assert!(took >= BOUND - Duration::from_millis(10), "{closed:?}");
    assert!(
        took <= scaled(BOUND + Duration::from_millis(100)),
        "{closed:?}"
    );
    // One wait a step, or two where a hang-up shortens the wait.
    let steps = took.as_millis() / WRITE_OUT_STEP.as_millis();
    assert!(closed.waits <= 2 * steps as usize + 10, "{closed:?}");
}

/// The waits stay near one a step, with the passes the discard limit
/// leaves room for before it.
fn assert_few_waits(what: &str, closed: &Closed) {
    let steps = (closed.took.as_millis() / WRITE_OUT_STEP.as_millis()) as usize;
    // Follows the constants; `single_bytes_reach_the_discard_limit_after_4096_passes_loopback`
    // pins what a pass counts.
    let most = 2 * steps + CLOSE_DISCARD_CAP / DISCARD_PASS + 20;
    eprintln!("{what}: at most {most} waits; {closed:?}");
    assert!(
        closed.waits <= most,
        "{what}: at most {most} waits; {closed:?}"
    );
}

/// Write `chunk` to `s` again and again until a write fails.
fn flood(mut s: TcpStream, chunk: &[u8]) {
    while s.write_all(chunk).is_ok() {}
}

/// A receiver that floods the sender and takes a little now and then keeps
/// the write-out going; past the discard limit its bytes no longer end the
/// waits, so it does not keep the closing thread busy for as long.
#[test]
fn a_flooding_receiver_that_takes_a_little_gets_one_pass_a_step_loopback() {
    let (closing, close_began) = mpsc::channel::<()>();
    let (mut t, handle, rx) = sender_with("&sndbuf=4096", move |mut t, raw| {
        t.recv_bytes(&mut [0u8; 1]).expect("first read");
        socket2::SockRef::from(&raw)
            .set_send_buffer_size(256 * 1024)
            .expect("SO_SNDBUF");
        raw.set_nonblocking(false).unwrap();
        close_began.recv().expect("the close began");
        thread::sleep(Duration::from_millis(30));
        let writing = raw.try_clone().expect("a third handle");
        let writer = thread::spawn(move || flood(writing, &[0x5A; 16 * 1024]));
        let mut raw = raw;
        let mut buf = [0u8; 4096];
        while matches!(raw.read(&mut buf), Ok(n) if n > 0) {
            thread::sleep(Duration::from_millis(40));
        }
        let _ = raw.shutdown(Shutdown::Both);
        writer.join().expect("writer");
    });
    // The first record alone, for the receiver's first read.
    t.send_bytes(&[0x47; 1316]).expect("send");
    hold_records(&mut t, handle);
    closing.send(()).unwrap();
    let end = Closed::of(&mut t);
    drop(t);
    rx.join().expect("receiver");
    assert!(
        end.write_out >= BOUND - Duration::from_millis(10),
        "the row's precondition is not met, its records found room before the flood had gone \
         on for the bound: {end:?}"
    );
    assert_few_waits("a flood with a slow taker", &end);
    // The receive buffers this rests on keep their set size on Linux.
    if cfg!(target_os = "linux") {
        assert!(end.took > 2 * BOUND, "it ended after {:?}", end.took);
    }
}

/// One byte a write makes many passes of few bytes, so each pass counts
/// against the limit as more than it read.
#[test]
fn a_receiver_that_writes_single_bytes_gets_one_pass_a_step_loopback() {
    let (closing, close_began) = mpsc::channel::<()>();
    let (mut t, handle, rx) = sender_to(move |mut t, raw| {
        t.recv_bytes(&mut [0u8; 4096]).expect("first read");
        close_began.recv().expect("the close began");
        // Past the close's own first read, which still reads as TLS.
        thread::sleep(Duration::from_millis(30));
        raw.set_nonblocking(false).unwrap();
        raw.set_nodelay(true).unwrap();
        flood(raw, &[0x5A]);
    });
    hold_records(&mut t, handle);
    closing.send(()).unwrap();
    let end = Closed::of(&mut t);
    drop(t);
    rx.join().expect("receiver");
    end.assert_records_left("the receiver only wrote");
    assert_few_waits("single bytes", &end);
}

/// The write-out's own limit in passes: 4 096, whatever the constants say.
/// Fewer cut off a receiver that writes small pieces first, more cost the
/// closing thread time.
///
/// The bytes are written in the close's own `stop`, one before every second
/// wait, so no other thread's pace decides the count. Until the limit that
/// wait ends when its byte arrives, however long the step; past it the byte
/// ends no wait, and every such wait lasts its whole step. A held-up thread
/// makes a wait longer, never shorter.
#[test]
fn single_bytes_reach_the_discard_limit_after_4096_passes_loopback() {
    const PASSES: usize = 4096;
    const PAST: usize = 5;
    const STEP: Duration = Duration::from_millis(40);
    let (mut t, _receiver, raw) = sender_and_silent_receiver("", Some(4096));
    let (calls, wrote) = (Cell::new(0usize), Cell::new(0));
    let (waiting, woken) = (Cell::new(None::<Instant>), Cell::new(0));
    let stop = || {
        if calls.get() == 2 * (PASSES + PAST) {
            return true;
        }
        let call = calls.replace(calls.get() + 1);
        // The passes that have read a byte before this call.
        let read = call / 2;
        if call % 2 == 1 {
            // Before the read; the wait after it finds nothing and must end.
            if let Some(since) = waiting.take() {
                // Half the step: Windows can end a wait a little early.
                woken.set(woken.get() + usize::from(since.elapsed() < STEP / 2));
            }
            step_for_test(Duration::ZERO);
            return false;
        }
        (&raw).write_all(&[0x5A]).expect("a byte");
        wrote.set(wrote.get() + 1);
        if read < PASSES {
            step_for_test(AMPLE);
        } else {
            step_for_test(STEP);
            waiting.set(Some(Instant::now()));
        }
        false
    };
    let what = close_with_records_held(&mut t, &stop, &wrote);
    let (read, woken) = (calls.get() / 2, woken.get());
    let what = format!("{read} passes, {woken} of the waits past the limit ended early; {what}");
    eprintln!("{what}");
    assert_eq!(
        read,
        PASSES + PAST,
        "the limit came sooner, or the time ran out: {what}"
    );
    assert_eq!(woken, 0, "the limit came later: {what}");
}

/// Close `t`, whose records must find no room until `stop` or the time ends
/// the close. `wrote` is what the receiver wrote meanwhile. What the close
/// did, for the row's own messages.
fn close_with_records_held(
    t: &mut TcpTransport,
    stop: &dyn Fn() -> bool,
    wrote: &Cell<usize>,
) -> String {
    let closed = Closed::within(t, AMPLE, stop);
    // What the close left unread, until nothing more comes.
    let (mut unread, mut quiet) = (0, 0);
    while quiet < 5 {
        match discard(t) {
            0 => quiet += 1,
            n => (unread, quiet) = (unread + n, 0),
        }
        thread::sleep(Duration::from_millis(2));
    }
    let read = format!(
        "it read {} of the {} bytes the receiver wrote",
        wrote.get().saturating_sub(unread),
        wrote.get()
    );
    eprintln!("{closed:?}; {read}");
    closed.assert_records_left(&read);
    format!("{closed:?}; {read}")
}

/// A sender whose records found no room, and a receiver that has read once
/// and reads no more, with a second handle of its socket.
fn sender_and_silent_receiver(
    query: &str,
    sndbuf: Option<usize>,
) -> (TcpTransport, TcpTransport, TcpStream) {
    let (mut t, handle, rx) = sender_on(query, sndbuf, |mut t, raw| {
        t.recv_bytes(&mut [0u8; 4096]).expect("first read");
        raw.set_nonblocking(false).unwrap();
        raw.set_nodelay(true).unwrap();
        (t, raw)
    });
    hold_records(&mut t, handle);
    let (receiver, raw) = rx.join().expect("receiver");
    (t, receiver, raw)
}

/// A close that gives up with records left has read what arrived by then:
/// bytes left unread would make the descriptor's close a reset, and the
/// receiver would lose what the kernel still held for it as well. The
/// receiver writes in the close's own `stop`, behind the write-out's first
/// reading, and the stop then ends the close.
#[test]
fn a_close_that_gives_up_with_records_left_has_read_what_arrived_loopback() {
    let (mut t, _receiver, raw) = sender_and_silent_receiver("", Some(4096));
    let InnerStream::Tls(s) = &mut t.inner else {
        panic!("a tcps:// sender");
    };
    let ours = s.sock_mut().get_ref().try_clone().expect("a handle");
    let wrote = Cell::new(false);
    let stop = || {
        if !wrote.replace(true) {
            (&raw).write_all(&[0x5A; 64]).expect("the receiver's write");
            let until = Instant::now() + scaled(Duration::from_secs(10));
            while !matches!(ours.peek(&mut [0u8; 1]), Ok(1)) {
                assert!(
                    Instant::now() < until,
                    "the receiver's bytes did not arrive"
                );
                thread::sleep(Duration::from_millis(1));
            }
        }
        true
    };
    let closed = Closed::within(&mut t, AMPLE, &stop);
    closed.assert_records_left("the receiver wrote 64 bytes in the first stop");
    assert!(wrote.get(), "the close never asked its stop: {closed:?}");
    assert_eq!(
        discard(&mut t),
        0,
        "bytes that had arrived were left unread: {closed:?}"
    );
}

/// A wait never outlasts the time the close has left, however long the
/// step.
#[test]
fn a_wait_of_the_write_out_ends_with_the_close_loopback() {
    let (release, released) = mpsc::channel::<()>();
    let (mut t, handle, rx) = sender_to(move |mut t, _raw| {
        t.recv_bytes(&mut [0u8; 4096]).expect("first read");
        let _ = released.recv();
    });
    hold_records(&mut t, handle);
    step_for_test(Duration::from_secs(3));
    let end = Closed::of(&mut t);
    let _ = release.send(());
    rx.join().expect("receiver");
    end.assert_records_left("the receiver was silent");
    assert!(
        end.took <= scaled(BOUND + Duration::from_millis(100)),
        "{end:?}"
    );
}

/// The kernel takes bytes before it calls the socket writable (Linux, on a
/// large send buffer), so the write-out writes after every wait: a receiver
/// that makes a little room and stalls again has given enough for the last
/// records.
#[cfg(target_os = "linux")]
#[test]
fn a_little_room_is_enough_for_the_last_records_loopback() {
    let (closing, close_began) = mpsc::channel::<()>();
    let (release, released) = mpsc::channel::<()>();
    let (mut t, _, rx) = sender_to(move |mut t, mut raw| {
        t.recv_bytes(&mut [0u8; 4096]).expect("first read");
        close_began.recv().expect("the close began");
        thread::sleep(Duration::from_millis(30));
        raw.set_nonblocking(false).unwrap();
        raw.read_exact(&mut vec![0u8; 128 * 1024])
            .expect("a little");
        let _ = released.recv();
    });
    send_until_refused(&mut t);
    closing.send(()).unwrap();
    let end = Closed::of(&mut t);
    let _ = release.send(());
    rx.join().expect("receiver");
    eprintln!("{end:?}");
    assert_eq!(end.lost, None, "the last records were not written: {end:?}");
    assert!(
        end.waits > 0,
        "the row's precondition is not met, its records had room before the close: {end:?}"
    );
    // The room comes at 30 ms and the read-on waits one bound after the
    // records: a write only at the deadline would make it two bounds.
    let most = scaled(BOUND + Duration::from_millis(180));
    assert!(end.took <= most, "{end:?}");
}

/// A reset while the write-out waits is reported as the reset: the write
/// after the wait meets it before a read could take it from the socket.
/// (Linux: its error codes.)
#[cfg(target_os = "linux")]
#[test]
fn a_reset_during_the_write_out_is_reported_as_one_loopback() {
    let (closing, close_began) = mpsc::channel::<()>();
    let (mut t, _, rx) = sender_to(move |mut t, raw| {
        t.recv_bytes(&mut [0u8; 4096]).expect("first read");
        close_began.recv().expect("the close began");
        thread::sleep(Duration::from_millis(50));
        socket2::SockRef::from(&raw)
            .set_linger(Some(Duration::ZERO))
            .expect("SO_LINGER");
        drop(raw);
        // Without `t`'s own shutdown, which would end the stream in order.
        drop(std::mem::replace(&mut t.inner, InnerStream::Closed));
    });
    send_until_refused(&mut t);
    closing.send(()).unwrap();
    let end = Closed::of(&mut t);
    rx.join().expect("receiver");
    end.assert_records_left("the receiver reset the connection");
    assert_eq!(end.errno_code, Some(libc::ECONNRESET), "{end:?}");
}
