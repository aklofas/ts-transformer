//! The write-out of a `tcps://` close against a receiver that writes, or
//! floods, stalls, resets or has ended its side, while the records wait for
//! room.

#[path = "../tests/support/certs.rs"]
mod certs;
#[path = "../tests/support/small_window.rs"]
mod small_window;

use std::cell::Cell;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tst_core::transport::{BrokenCause, RecvTransport, Transport, TransportError};
use tst_test_helpers::timing::scaled;

use super::{DISCARD_PASS, WRITE_OUT_STEP, accept_tls, step_for_test, waits_for_test};
use crate::close::{CLOSE_DISCARD_CAP, close_in_order};
use crate::transport::InnerStream;
use crate::{TcpConfig, TcpTransport};
use certs::Certs;

const BOUND: Duration = Duration::from_millis(250);

/// A sender connected to a receiver on a small window; `receiver` runs the
/// receiver on its own thread, with a second handle of its socket.
fn sender_to<R: Send + 'static>(
    receiver: impl FnOnce(TcpTransport, TcpStream) -> R + Send + 'static,
) -> (TcpTransport, thread::JoinHandle<R>) {
    sender_with("", receiver)
}

/// As [`sender_to`], with `query` added to the sender's URL.
fn sender_with<R: Send + 'static>(
    query: &str,
    receiver: impl FnOnce(TcpTransport, TcpStream) -> R + Send + 'static,
) -> (TcpTransport, thread::JoinHandle<R>) {
    sender_on(query, Some(4096), receiver)
}

/// As [`sender_with`], the receiver's send buffer `sndbuf` or, for `None`,
/// the system's own.
fn sender_on<R: Send + 'static>(
    query: &str,
    sndbuf: Option<usize>,
    receiver: impl FnOnce(TcpTransport, TcpStream) -> R + Send + 'static,
) -> (TcpTransport, thread::JoinHandle<R>) {
    let certs = Certs::new();
    let l = small_window::small_window_listener();
    let url = certs.url(l.local_addr().unwrap().port()) + query;
    let server = certs.server.clone();
    let rx = thread::spawn(move || {
        let (s, addr) = l.accept().expect("accept");
        if let Some(bytes) = sndbuf {
            socket2::SockRef::from(&s)
                .set_send_buffer_size(bytes)
                .expect("SO_SNDBUF");
        }
        let raw = s.try_clone().expect("a second handle");
        let t = accept_tls(s, addr, &TcpConfig::default(), server).expect("accept_tls");
        receiver(t, raw)
    });
    (TcpTransport::connect(&url).expect("connect"), rx)
}

/// Send until three sends in all have found no room, so rustls holds
/// records; the bytes accepted.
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
    let (mut t, rx) = sender_on(query, sndbuf, move |mut t, _raw| {
        let mut buf = vec![0u8; 64 * 1024];
        // The session tickets go out at the second read.
        let mut got = t.recv_bytes(&mut buf).expect("first read");
        got += t.recv_bytes(&mut buf).expect("second read");
        close_began.recv().expect("the close began");
        let mut wrote = 0;
        while wrote < size {
            match t.send_bytes(&[0x5A; 16 * 1024]) {
                Ok(()) => wrote += 16 * 1024,
                Err(TransportError::Backpressure { .. }) => {}
                Err(_) => break,
            }
        }
        loop {
            match t.recv_bytes(&mut buf) {
                Ok(n) => got += n,
                Err(e) => return (wrote, got, e),
            }
        }
    });
    let accepted = send_until_refused(&mut t);
    before();
    closing.send(()).unwrap();
    let t0 = Instant::now();
    let lost = close_in_order(&mut t.inner, bound, &|| false, false).map(|l| l.to_string());
    let took = t0.elapsed();
    drop(t);
    let (wrote, got, end) = rx.join().expect("receiver");
    let what = format!(
        "the close took {took:?} and reported {lost:?}; the receiver wrote {wrote} bytes and \
         read {got} of {accepted}, then {end:?}"
    );
    eprintln!("{what}");
    assert_eq!(lost, None, "{what}");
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
    let (mut t, rx) = sender_to(move |mut t, raw| {
        t.recv_bytes(&mut [0u8; 4096]).expect("first read");
        told_to_shut.recv().expect("the sender filled up");
        raw.shutdown(Shutdown::Write).expect("shutdown");
        is_shut.send(()).unwrap();
        let _ = released.recv();
    });
    send_until_refused(&mut t);
    shut.send(()).unwrap();
    shut_done.recv().expect("the receiver shut its side");
    let before = waits_for_test();
    let t0 = Instant::now();
    let ended = Transport::finish(&mut t);
    let took = t0.elapsed();
    let waits = waits_for_test() - before;
    let _ = release.send(());
    rx.join().expect("receiver");
    let what = format!("finish took {took:?} with {waits} waits and returned {ended:?}");
    eprintln!("{what}");
    assert!(
        matches!(&ended, Err(TransportError::Broken { msg, .. }) if msg.contains("TLS records")),
        "{what}"
    );
    assert!(took >= BOUND - Duration::from_millis(10), "{what}");
    assert!(took <= scaled(BOUND + Duration::from_millis(100)), "{what}");
    // One wait a step, or two where a hang-up shortens the wait.
    let steps = took.as_millis() / WRITE_OUT_STEP.as_millis();
    assert!(waits <= 2 * steps as usize + 10, "{what}");
}

/// What a `finish` that wrote out took.
struct Finished {
    took: Duration,
    waits: usize,
    ended: Result<(), TransportError>,
}

impl Finished {
    fn of(t: &mut TcpTransport) -> Self {
        let before = waits_for_test();
        let t0 = Instant::now();
        let ended = Transport::finish(t);
        Self {
            took: t0.elapsed(),
            waits: waits_for_test() - before,
            ended,
        }
    }

    /// The waits stay near one a step, with the passes the discard limit
    /// leaves room for before it.
    fn assert_few_waits(&self, what: &str) {
        let steps = (self.took.as_millis() / WRITE_OUT_STEP.as_millis()) as usize;
        // Follows the constants; `single_bytes_reach_the_discard_limit_after_4096_passes_loopback`
        // pins what a pass counts.
        let most = 2 * steps + CLOSE_DISCARD_CAP / DISCARD_PASS + 20;
        eprintln!(
            "{what}: {} waits in {:?}, at most {most}; {:?}",
            self.waits, self.took, self.ended
        );
        assert!(
            self.waits <= most,
            "{what}: {} waits in {:?}, at most {most}",
            self.waits,
            self.took
        );
    }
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
    let (mut t, rx) = sender_with("&sndbuf=4096", move |mut t, raw| {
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
    // The first record alone, for the receiver's first read; then as much
    // as rustls holds.
    t.send_bytes(&[0x47; 1316]).expect("send");
    t.send_bytes(&[0x47; 60 * 1024]).expect("one large send");
    closing.send(()).unwrap();
    let end = Finished::of(&mut t);
    drop(t);
    rx.join().expect("receiver");
    end.assert_few_waits("a flood with a slow taker");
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
    let (mut t, rx) = sender_to(move |mut t, raw| {
        t.recv_bytes(&mut [0u8; 4096]).expect("first read");
        close_began.recv().expect("the close began");
        // Past the close's own first read, which still reads as TLS.
        thread::sleep(Duration::from_millis(30));
        raw.set_nonblocking(false).unwrap();
        raw.set_nodelay(true).unwrap();
        flood(raw, &[0x5A]);
    });
    send_until_refused(&mut t);
    closing.send(()).unwrap();
    let end = Finished::of(&mut t);
    drop(t);
    rx.join().expect("receiver");
    end.assert_few_waits("single bytes");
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
/// the close: with all of them written the close goes on to its read-on,
/// and the row would judge that instead. `wrote` is what the receiver wrote
/// meanwhile. What the close did, for the row's own messages.
fn close_with_records_held(
    t: &mut TcpTransport,
    stop: &dyn Fn() -> bool,
    wrote: &Cell<usize>,
) -> String {
    let before = waits_for_test();
    let t0 = Instant::now();
    let lost = close_in_order(&mut t.inner, AMPLE, stop, false).map(|l| l.to_string());
    let (took, waits) = (t0.elapsed(), waits_for_test() - before);
    // What the close left unread, until nothing more comes.
    let (mut unread, mut quiet) = (0, 0);
    while quiet < 5 {
        match discard(t) {
            0 => quiet += 1,
            n => (unread, quiet) = (unread + n, 0),
        }
        thread::sleep(Duration::from_millis(2));
    }
    let what = format!(
        "the close took {took:?} with {waits} waits of its write-out and read {} of the {} \
         bytes the receiver wrote; records left: {lost:?}",
        wrote.get().saturating_sub(unread),
        wrote.get()
    );
    eprintln!("{what}");
    assert!(
        lost.as_ref().is_some_and(|l| l.contains("TLS records")),
        "the row's precondition is not met, its records found room during the close: {what}"
    );
    what
}

/// Read and discard what has arrived at the sender, under TLS; the bytes.
fn discard(t: &mut TcpTransport) -> usize {
    match &mut t.inner {
        InnerStream::Tls(s) => s.sock_mut().discard_arrived().unwrap_or(0),
        _ => 0,
    }
}

/// A sender whose records found no room, and a receiver that has read once
/// and reads no more, with a second handle of its socket.
///
/// The receiver's own segments can bring room: macOS enlarges even a
/// receive buffer of a set size when it works out the window to send, up to
/// about 320 KiB. So the receiver writes here as it will during the close,
/// and the sender fills what that opened, until it opens nothing.
fn sender_and_silent_receiver(
    query: &str,
    sndbuf: Option<usize>,
) -> (TcpTransport, TcpTransport, TcpStream) {
    let (mut t, rx) = sender_on(query, sndbuf, |mut t, raw| {
        t.recv_bytes(&mut [0u8; 4096]).expect("first read");
        raw.set_nonblocking(false).unwrap();
        raw.set_nodelay(true).unwrap();
        (t, raw)
    });
    t.send_bytes(&[0x47; 1316])
        .expect("the receiver's first read");
    let (receiver, raw) = rx.join().expect("receiver");
    let until = Instant::now() + scaled(Duration::from_secs(20));
    let mut quiet = 0;
    while quiet < 2 {
        assert!(
            Instant::now() < until,
            "the receiver's writes kept making room"
        );
        for _ in 0..64 {
            (&raw).write_all(&[0x5A]).expect("a byte");
            discard(&mut t);
        }
        raw.set_nonblocking(true).unwrap();
        let mut wrote = 0;
        while wrote < 256 << 10 {
            assert!(Instant::now() < until, "the receiver wrote {wrote}");
            wrote += (&raw).write(&[0x5A; 16 * 1024]).unwrap_or(0);
            discard(&mut t);
        }
        raw.set_nonblocking(false).unwrap();
        // Large sends, so that much is held and a little room is not enough.
        // A refusal takes a whole tick, time for the last segments.
        quiet += 1;
        while t.send_bytes(&[0x47; 60 * 1024]).is_ok() {
            quiet = 0;
        }
        discard(&mut t);
    }
    (t, receiver, raw)
}

/// A wait never outlasts the time the close has left, however long the
/// step.
#[test]
fn a_wait_of_the_write_out_ends_with_the_close_loopback() {
    let (release, released) = mpsc::channel::<()>();
    let (mut t, rx) = sender_to(move |mut t, _raw| {
        t.recv_bytes(&mut [0u8; 4096]).expect("first read");
        let _ = released.recv();
    });
    send_until_refused(&mut t);
    step_for_test(Duration::from_secs(3));
    let end = Finished::of(&mut t);
    let _ = release.send(());
    rx.join().expect("receiver");
    assert!(
        end.took <= scaled(BOUND + Duration::from_millis(100)),
        "finish took {:?}",
        end.took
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
    let (mut t, rx) = sender_to(move |mut t, mut raw| {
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
    let end = Finished::of(&mut t);
    let _ = release.send(());
    rx.join().expect("receiver");
    eprintln!("{} waits in {:?}: {:?}", end.waits, end.took, end.ended);
    assert_eq!(end.ended, Ok(()), "the last records were not written");
    // The room comes at 30 ms and the read-on waits one bound after the
    // records: a write only at the deadline would make it two bounds.
    let most = scaled(BOUND + Duration::from_millis(180));
    assert!(end.took <= most, "finish took {:?}", end.took);
}

/// A reset while the write-out waits is reported as the reset: the write
/// after the wait meets it before a read could take it from the socket.
/// (Linux: its error codes.)
#[cfg(target_os = "linux")]
#[test]
fn a_reset_during_the_write_out_is_reported_as_one_loopback() {
    let (closing, close_began) = mpsc::channel::<()>();
    let (mut t, rx) = sender_to(move |mut t, raw| {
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
    let end = Finished::of(&mut t);
    rx.join().expect("receiver");
    assert!(
        matches!(
            &end.ended,
            Err(TransportError::Broken {
                errno_code: Some(libc::ECONNRESET),
                ..
            })
        ),
        "after {:?}: {:?}",
        end.took,
        end.ended
    );
}
