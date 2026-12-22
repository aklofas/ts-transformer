//! The receive step of a `tcps://` connection when the client's last
//! handshake message and its first data arrive in one read, and what a
//! receiver reads that comes back only after the sender has gone.

use std::io::Write;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tst_core::transport::{BrokenCause, RecvTransport, Transport, TransportError};
use tst_test_helpers::timing::scaled;

use super::write_out_tests::certs::Certs;
use super::{TlsStream, accept_tls, is_poll_timeout, write_what_fits};
use crate::transport::InnerStream;
use crate::{TcpConfig, TcpTransport};

fn tls(t: &mut TcpTransport) -> &mut TlsStream {
    match &mut t.inner {
        InnerStream::Tls(s) => s,
        _ => panic!("a tcps:// transport"),
    }
}

/// The TLS records of application data (the client's `Finished` is one from
/// the outside) that have arrived whole and wait unread.
fn arrived_records(raw: &TcpStream) -> usize {
    let mut buf = [0u8; 4096];
    let mut left = match raw.peek(&mut buf) {
        Ok(n) => &buf[..n],
        Err(e) if is_poll_timeout(&e) => &buf[..0],
        Err(e) => panic!("peek: {e}"),
    };
    let mut records = 0;
    while let [kind, _, _, hi, lo, rest @ ..] = left {
        let len = usize::from(u16::from_be_bytes([*hi, *lo]));
        if rest.len() < len {
            break;
        }
        records += usize::from(*kind == 23);
        left = &rest[len..];
    }
    records
}

/// An accepted server whose own handshake flight is out and that has read
/// nothing since, while the client's `Finished` and its first message
/// `ping` wait together in the server's socket. With it a handle of that
/// socket, and the client.
fn server_with_finished_and_ping_waiting() -> (TcpTransport, TcpStream, TcpTransport) {
    let certs = Certs::new();
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = certs.url(l.local_addr().unwrap().port());
    let (connected, client) = mpsc::channel();
    let dial = thread::spawn(move || {
        let mut t = TcpTransport::connect(&url).expect("connect");
        t.send_bytes(b"ping").expect("the first message");
        connected.send(t).unwrap();
    });
    let (s, addr) = l.accept().expect("accept");
    let raw = s.try_clone().expect("a second handle");
    let mut server =
        accept_tls(s, addr, &TcpConfig::default(), certs.server.clone()).expect("accept_tls");
    let until = Instant::now() + scaled(Duration::from_secs(20));
    while !tls(&mut server).holds_unwritten() {
        assert!(Instant::now() < until, "no ClientHello");
        match tls(&mut server).handshake_step() {
            Ok(_) => {}
            Err(e) if is_poll_timeout(&e) => {}
            Err(e) => panic!("the handshake: {e}"),
        }
    }
    let TlsStream::Server(s) = tls(&mut server) else {
        panic!("an accepted stream");
    };
    let (_, failed) = write_what_fits(&mut s.conn, &mut s.sock);
    assert!(failed.is_none(), "{failed:?}");
    assert!(!s.conn.wants_write(), "the server's flight is not out");
    let client = client
        .recv_timeout(scaled(Duration::from_secs(20)))
        .expect("the client connected and sent");
    dial.join().expect("the client's thread");
    while arrived_records(&raw) < 2 {
        assert!(Instant::now() < until, "Finished and ping did not arrive");
        thread::sleep(Duration::from_millis(1));
    }
    (server, raw, client)
}

/// The session tickets rustls queues when it reads the client's `Finished`
/// go out with the read that returned the first message, not at the next
/// receive: the client may be gone by then, and data sent to a closed
/// socket draws a reset, which on Windows takes the unread end of the
/// stream with it.
#[test]
fn a_read_of_finished_and_data_leaves_no_ticket_queued_loopback() {
    let (mut server, _raw, _client) = server_with_finished_and_ping_waiting();
    let mut buf = [0u8; 16];
    let n = tls(&mut server).read(&mut buf).expect("one read");
    assert_eq!(&buf[..n], b"ping");
    assert!(
        !tls(&mut server).holds_unwritten(),
        "the first message was returned with records still queued"
    );
}

/// A write of the queued tickets that fails does not cost the caller the
/// message already decoded; the next receive reports it.
#[test]
fn a_failed_write_of_the_tickets_keeps_the_first_message_loopback() {
    let (mut server, raw, _client) = server_with_finished_and_ping_waiting();
    raw.shutdown(Shutdown::Write).expect("shutdown");
    let mut buf = [0u8; 16];
    let n = tls(&mut server).read(&mut buf).expect("one read");
    assert_eq!(&buf[..n], b"ping");
    let next = tls(&mut server).read(&mut buf);
    assert!(
        matches!(&next, Err(e) if !is_poll_timeout(e)),
        "the failed write was not reported: {next:?}"
    );
}

/// With the send buffer full the first message is returned at once, not
/// after a wait for room, and the tickets stay queued.
#[test]
fn a_full_send_buffer_does_not_hold_up_the_first_message_loopback() {
    const WAIT: Duration = Duration::from_secs(20);
    let (mut server, _raw, _client) = server_with_finished_and_ping_waiting();
    let sock = tls(&mut server).sock_mut();
    // The client reads nothing, so what it is sent need not be TLS.
    let mut refused = 0;
    while refused < 5 {
        let mut full: &TcpStream = sock.begin_no_wait().expect("non-blocking");
        let mut took = false;
        for size in [64 * 1024, 1] {
            loop {
                match full.write(&vec![0; size]) {
                    Ok(_) => took = true,
                    Err(e) if is_poll_timeout(&e) => break,
                    Err(e) => panic!("filling: {e}"),
                }
            }
        }
        sock.end_no_wait();
        refused = if took { 0 } else { refused + 1 };
        thread::sleep(Duration::from_millis(10));
    }
    // A write that waited would take this long.
    assert!(sock.set_wait(WAIT).is_ok(), "the socket's timeouts");
    let mut buf = [0u8; 16];
    let t0 = Instant::now();
    let n = tls(&mut server).read(&mut buf).expect("one read");
    let took = t0.elapsed();
    assert_eq!(&buf[..n], b"ping");
    assert!(took < WAIT / 2, "the read waited for room: {took:?}");
    assert!(
        tls(&mut server).holds_unwritten(),
        "the row's precondition is not met: there was room for the tickets"
    );
}

/// `close()` followed at once by `drop()`, the common shape in every binding
/// (`with`, `try`, `AutoCloseable`, `tst_*_close` and free), must still reach
/// the peer as `close_notify`, even when the peer only gets round to reading
/// after both have happened.
///
/// Two things can put a reset in its place. A server sends session tickets
/// after the handshake, which a write-only client never reads; a socket
/// closed with unread data resets the connection, so the close reads them
/// first. And a ticket the server sends only after the client has gone is
/// answered with a reset, so the server must not hold one back when it hands
/// out the first message.
#[test]
fn tcps_close_then_drop_loopback_still_reaches_the_peer_as_close_notify() {
    let certs = Certs::new();
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = certs.url(l.local_addr().unwrap().port());
    let config = certs.server.clone();
    let (ready, got_ping) = mpsc::channel();
    let (closed, client_gone) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (s, addr) = l.accept().expect("accept");
        let mut t = accept_tls(s, addr, &TcpConfig::default(), config).expect("accept_tls");
        let mut buf = [0u8; 16];
        let n = t.recv_bytes(&mut buf[..4]).expect("the first message");
        assert_eq!(&buf[..n], b"ping");
        let held = tls(&mut t).holds_unwritten();
        ready.send(()).unwrap();
        // Read only once the client has closed and dropped, so whatever its
        // kernel did then has reached this side.
        let _ = client_gone.recv();
        thread::sleep(Duration::from_millis(200));
        (held, t.recv_bytes(&mut buf))
    });

    let mut client = TcpTransport::connect(&url).expect("connect");
    client.send_bytes(b"ping").expect("the first message");
    got_ping
        .recv_timeout(scaled(Duration::from_secs(5)))
        .expect("the server did not read the first message");
    // Time for the tickets to land unread in the client's receive buffer.
    thread::sleep(Duration::from_millis(100));
    let t0 = Instant::now();
    Transport::close(&mut client);
    let took = t0.elapsed();
    drop(client);
    closed.send(()).unwrap();

    let (held, end) = server.join().expect("the server's thread");
    let what = format!(
        "the client's close took {took:?}; the server held unwritten records after the first \
         message: {held}; its next read returned {end:?}"
    );
    eprintln!("{what}");
    assert!(
        matches!(
            &end,
            Err(TransportError::Broken {
                cause: BrokenCause::CleanEof,
                ..
            })
        ),
        "the peer must see close_notify (clean EOF), not a reset: {what}"
    );
}
