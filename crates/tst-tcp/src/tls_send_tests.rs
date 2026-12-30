//! A `tcps://` send that finds rustls's queue of unwritten records at its
//! limit while the receiver takes nothing.

use std::io::Write;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use tst_core::transport::{BrokenCause, RecvTransport, Transport, TransportError};
use tst_test_helpers::timing::scaled;

use super::write_out_tests::certs::Certs;
use super::{TlsStream, accept_tls, drain_unread, is_poll_timeout, write_what_fits};
use crate::transport::InnerStream;
use crate::{TcpConfig, TcpTransport};

/// What waits to be read at the sender when its send finds the queue full.
#[derive(Clone, Copy, Debug)]
enum Unread {
    /// The session tickets a TLS 1.3 receiver writes after the handshake,
    /// which a sender that only sends never reads.
    SessionTickets,
    /// The end of the receiver's own stream: it shut its write side and
    /// goes on reading.
    EndOfFile,
}

/// One look at what waits unread on `sock`: `Some(0)` at the peer's end of
/// file, `None` when nothing has arrived yet.
fn waiting(sock: &TcpStream) -> Option<usize> {
    match sock.peek(&mut [0u8; 1]) {
        Ok(n) => Some(n),
        Err(e) if is_poll_timeout(&e) => {
            thread::sleep(Duration::from_millis(1));
            None
        }
        Err(e) => panic!("peek: {e}"),
    }
}

/// rustls takes no plaintext while its queue of unwritten records is at its
/// limit, and its stream answers such a write with 0 when the flush before
/// it found no room and a read then brought something. That is a full queue
/// on a connection that is whole, not the peer's end: the send answers
/// `Backpressure`, the transport stays alive, and once the receiver reads on
/// it gets every byte.
fn a_send_over_a_full_record_queue_is_backpressure(unread: Unread) {
    let long = scaled(Duration::from_secs(20));
    let certs = Certs::new();
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = certs.url(l.local_addr().unwrap().port());
    let config = certs.server.clone();
    let accept = thread::spawn(move || {
        let (s, addr) = l.accept().expect("accept");
        let raw = s.try_clone().expect("a second handle");
        let mut t = accept_tls(s, addr, &TcpConfig::default(), config).expect("accept_tls");
        let mut buf = [0u8; 16];
        let n = t.recv_bytes(&mut buf).expect("the first message");
        assert_eq!(&buf[..n], b"ping");
        (t, raw)
    });
    let mut sender = TcpTransport::connect(&url).expect("connect");
    sender.send_bytes(b"ping").expect("the first message");
    let (mut receiver, receiver_raw) = accept.join().expect("the receiver");

    let InnerStream::Tls(tls) = &mut sender.inner else {
        panic!("a tcps:// sender");
    };
    let TlsStream::Client(s) = &mut **tls else {
        panic!("a connected stream");
    };
    // What the send will find to read is in place before the buffers fill:
    // a segment from the receiver can bring the sender room.
    let until = Instant::now() + long;
    match unread {
        Unread::SessionTickets => {
            while waiting(s.sock.get_ref()).is_none() {
                assert!(Instant::now() < until, "the session tickets did not arrive");
            }
        }
        Unread::EndOfFile => {
            receiver_raw.shutdown(Shutdown::Write).expect("shutdown");
            loop {
                assert!(
                    Instant::now() < until,
                    "the receiver's end of file did not arrive"
                );
                match waiting(s.sock.get_ref()) {
                    Some(0) => break,
                    // The session tickets, ahead of the end.
                    Some(_) => drain_unread(&mut s.conn, &mut s.sock),
                    None => {}
                }
            }
        }
    }

    // Records until the kernel takes no more: the receiver reads nothing.
    let chunk = [0x47u8; 16 * 1024];
    let mut accepted = 0usize;
    let mut refused = 0;
    let until = Instant::now() + long;
    while refused < 5 {
        assert!(Instant::now() < until, "the kernel still takes records");
        let (took, failed) = write_what_fits(&mut s.conn, &mut s.sock);
        assert!(failed.is_none(), "{failed:?}");
        if !s.conn.wants_write() {
            accepted += s.conn.writer().write(&chunk).expect("plaintext");
            refused = 0;
            continue;
        }
        refused = if took { 0 } else { refused + 1 };
        thread::sleep(Duration::from_millis(10));
    }
    // And plaintext until rustls takes no more: its queue is at its limit.
    loop {
        match s.conn.writer().write(&chunk).expect("plaintext") {
            0 => break,
            n => accepted += n,
        }
    }

    let sent = sender.send_bytes(&[0x47; 1316]);
    assert!(
        !matches!(sent, Ok(())),
        "{unread:?}: the row's precondition is not met: there was room for the send"
    );
    assert!(
        matches!(sent, Err(TransportError::Backpressure { .. })),
        "{unread:?}: a send over a full record queue returned {sent:?}"
    );
    assert!(
        Transport::is_alive(&sender),
        "{unread:?}: the transport reads dead after {sent:?}"
    );

    let reading = thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        let mut got = 0usize;
        loop {
            match receiver.recv_bytes(&mut buf) {
                Ok(n) => {
                    assert!(buf[..n].iter().all(|b| *b == 0x47), "not what was sent");
                    got += n;
                }
                Err(e) => return (got, e),
            }
        }
    });
    let until = Instant::now() + long;
    loop {
        match sender.send_bytes(&[0x47; 1316]) {
            Ok(()) => break,
            Err(TransportError::Backpressure { .. }) => assert!(
                Instant::now() < until,
                "{unread:?}: no send went once the receiver read on"
            ),
            Err(e) => panic!("{unread:?}: a send once the receiver read on: {e:?}"),
        }
    }
    accepted += 1316;
    Transport::close(&mut sender);
    let (got, end) = reading.join().expect("the receiver's reads");
    assert!(
        matches!(
            end,
            TransportError::Broken {
                cause: BrokenCause::CleanEof,
                ..
            }
        ),
        "{unread:?}: the receiver read {got} of {accepted} bytes, then {end:?}"
    );
    assert_eq!(got, accepted, "{unread:?}: the receiver's bytes");
}

#[test]
fn a_send_over_a_full_record_queue_with_tickets_unread_is_backpressure_loopback() {
    a_send_over_a_full_record_queue_is_backpressure(Unread::SessionTickets);
}

#[test]
fn a_send_over_a_full_record_queue_after_the_receivers_end_of_file_is_backpressure_loopback() {
    a_send_over_a_full_record_queue_is_backpressure(Unread::EndOfFile);
}
