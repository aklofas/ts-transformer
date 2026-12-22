//! The write-out of a `tcps://` close against a receiver that writes, or
//! has ended its side, while the records wait for room.

#[path = "../tests/support/certs.rs"]
mod certs;
#[path = "../tests/support/small_window.rs"]
mod small_window;

use std::net::{Shutdown, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tst_core::transport::{BrokenCause, RecvTransport, Transport, TransportError};
use tst_test_helpers::timing::scaled;

use super::{WRITE_OUT_STEP, accept_tls, step_for_test, waits_for_test};
use crate::{TcpConfig, TcpTransport};
use certs::Certs;

const BOUND: Duration = Duration::from_millis(250);

/// A sender connected to a receiver on a small window; `receiver` runs the
/// receiver on its own thread, with a second handle of its socket.
fn sender_to<R: Send + 'static>(
    receiver: impl FnOnce(TcpTransport, TcpStream) -> R + Send + 'static,
) -> (TcpTransport, thread::JoinHandle<R>) {
    let certs = Certs::new();
    let l = small_window::small_window_listener();
    let url = certs.url(l.local_addr().unwrap().port());
    let server = certs.server.clone();
    let rx = thread::spawn(move || {
        let (s, addr) = l.accept().expect("accept");
        socket2::SockRef::from(&s)
            .set_send_buffer_size(4096)
            .expect("SO_SNDBUF");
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
    let (closing, close_began) = mpsc::channel::<()>();
    let (mut t, rx) = sender_to(move |mut t, _raw| {
        let mut buf = vec![0u8; 64 * 1024];
        // The session tickets go out at the second read.
        let mut got = t.recv_bytes(&mut buf).expect("first read");
        got += t.recv_bytes(&mut buf).expect("second read");
        close_began.recv().expect("the close began");
        let mut wrote = 0;
        while wrote < 256 << 10 {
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
    step_for_test(Duration::from_secs(10));
    closing.send(()).unwrap();
    let t0 = Instant::now();
    let ended = Transport::finish(&mut t);
    let took = t0.elapsed();
    drop(t);
    let (wrote, got, end) = rx.join().expect("receiver");
    let what = format!(
        "finish took {took:?} and returned {ended:?}; the receiver wrote {wrote} bytes and read \
         {got} of {accepted}, then {end:?}"
    );
    eprintln!("{what}");
    assert!(ended.is_ok(), "{what}");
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
