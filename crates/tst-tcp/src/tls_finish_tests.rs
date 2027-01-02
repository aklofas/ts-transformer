//! What `finish` answers over `tcps://` when the receiver takes every byte
//! of the close and then ends its side, on a system that gives no count of
//! unsent bytes: the stall mark alone decides whether a reset is reported.
//! The count is switched off here, so the rows run on every system.

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tst_core::transport::{BrokenCause, RecvTransport, Transport, TransportError};
use tst_pipeline::{Sender, SenderConfig, SenderErrorSource};
use tst_test_helpers::timing::scaled;

use super::{InnerStream, TcpTransport};
use crate::TcpConfig;
use crate::tls::write_out_tests::certs::Certs;
use crate::tls::write_out_tests::small_window;

/// How a receiver that has read the stream to its end ends its own side.
#[derive(Clone, Copy, Debug)]
enum ReceiverEnd {
    Reset,
    InOrder,
}

/// One close and what went on around it.
struct Row {
    answer: Result<(), TransportError>,
    /// Whether the receiver had begun its end before `finish` returned.
    receiver_ended_first: bool,
    what: String,
}

fn holds_records(t: &TcpTransport) -> bool {
    match &t.inner {
        InnerStream::Tls(s) => s.holds_unwritten(),
        _ => panic!("a tcps:// sender"),
    }
}

/// Send until rustls has taken a send whole and still holds part of it: the
/// kernel's send buffer was full, yet no write came back short. The bytes
/// accepted.
fn send_until_records_are_held(t: &mut TcpTransport) -> usize {
    const SEND: usize = 60 * 1024;
    let until = Instant::now() + scaled(Duration::from_secs(20));
    let mut accepted = 0;
    loop {
        assert!(Instant::now() < until, "still room after {accepted} bytes");
        // With nothing of a send held rustls takes the whole send, whatever
        // the socket then takes of it. (Before the first send it holds the
        // end of its handshake.)
        t.send_bytes(&[0x47; SEND]).expect("a send");
        accepted += SEND;
        if holds_records(t) {
            return accepted;
        }
    }
}

/// A `tcps://` sender ends through `finish` while its receiver, which has
/// read nothing until then, takes every byte and the `close_notify` and
/// ends its side as `end` says. With `held` the close begins with TLS
/// records rustls still holds, after a last send that did not set the stall
/// mark; without, everything sent is in the kernel.
fn close_to_a_receiver_that_takes_everything(held: bool, end: ReceiverEnd, finish: Finish) -> Row {
    crate::close::no_count_for_test();
    let certs = Certs::new();
    let l = small_window::small_window_listener();
    // A small send buffer: the less the close has to write out, the
    // further it stays from its bound on a slow machine.
    let url = format!("{}&sndbuf=65536", certs.url(l.local_addr().unwrap().port()));
    let server = certs.server.clone();
    let (closing, close_begins) = mpsc::channel::<()>();
    let rx = thread::spawn(move || {
        let (s, addr) = l.accept().expect("accept");
        if matches!(end, ReceiverEnd::Reset) {
            // Set while the connection is whole: its close is then a reset.
            socket2::SockRef::from(&s)
                .set_linger(Some(Duration::ZERO))
                .expect("SO_LINGER");
        }
        let mut t =
            crate::tls::accept_tls(s, addr, &TcpConfig::default(), server).expect("accept_tls");
        let mut buf = vec![0u8; 64 * 1024];
        // The sender's connect waits for this side of the handshake.
        let until = Instant::now() + scaled(Duration::from_secs(20));
        loop {
            match t.drive_tls_handshake() {
                Ok(()) => break,
                Err(TransportError::Backpressure { .. }) if Instant::now() < until => {}
                Err(e) => panic!("the receiver's handshake: {e:?}"),
            }
        }
        let mut got = 0;
        // No read before the close: what the kernel took may end inside a
        // record, whose rest the sender writes at its close.
        close_begins.recv().expect("the close begins");
        let last = loop {
            match t.recv_bytes(&mut buf) {
                Ok(n) => got += n,
                Err(e) => break e,
            }
        };
        let ended = Instant::now();
        match end {
            // Not `t`'s own shutdown, which would end the stream in order.
            ReceiverEnd::Reset => drop(std::mem::replace(&mut t.inner, InnerStream::Closed)),
            ReceiverEnd::InOrder => Transport::close(&mut t),
        }
        (got, last, ended)
    });
    let mut t = TcpTransport::connect(&url).expect("connect");
    let accepted = if held {
        send_until_records_are_held(&mut t)
    } else {
        t.send_bytes(&[0x47; 1316]).expect("a send");
        1316
    };
    assert_eq!(
        holds_records(&t),
        held,
        "the row's precondition is not met: rustls holds records or not, after {accepted} bytes"
    );
    assert!(
        !t.stalled,
        "the row's precondition is not met: the last send set the stall mark itself"
    );
    closing.send(()).unwrap();
    let began = Instant::now();
    let answer = finish(t);
    let finished = Instant::now();
    let (got, last, receiver_ended) = rx.join().expect("receiver");
    let what = format!(
        "the sends accepted {accepted} bytes (records held when the close began: {held}); the \
         receiver read {got} of them, then {last:?}, and began its end ({end:?}) {:?} after the \
         close began; finish took {:?} and returned {answer:?}",
        receiver_ended.saturating_duration_since(began),
        finished - began,
    );
    eprintln!("{what}");
    assert!(
        matches!(
            last,
            TransportError::Broken {
                cause: BrokenCause::CleanEof,
                ..
            }
        ) && got == accepted,
        "the row's precondition is not met, the receiver did not read the whole stream and its \
         end: {what}"
    );
    Row {
        answer,
        receiver_ended_first: receiver_ended <= finished,
        what,
    }
}

fn through_the_transport(mut t: TcpTransport) -> Result<(), TransportError> {
    t.finish()
}

fn through_a_sender(t: TcpTransport) -> Result<(), TransportError> {
    let mut sender = Sender::new(t, SenderConfig::default());
    sender.finish().map_err(|e| match e.source {
        SenderErrorSource::Transport(e) => e,
        other => panic!("the sender's finish failed with {other:?}"),
    })
}

type Finish = fn(TcpTransport) -> Result<(), TransportError>;

const ENDS: [(&str, Finish); 2] = [
    ("the transport", through_the_transport),
    ("a Sender", through_a_sender),
];

/// rustls takes a send whole when its own queue has room, also when the
/// kernel's send buffer is full: no write comes back short, and the stall
/// mark stays clear. Records still held when the close begins stand for
/// that full buffer, so a reset during the close is reported where the
/// system gives no count of unsent bytes.
#[test]
fn finish_reports_a_reset_after_a_close_that_began_with_records_held_loopback() {
    for (through, finish) in ENDS {
        let row = close_to_a_receiver_that_takes_everything(true, ReceiverEnd::Reset, finish);
        match &row.answer {
            Err(TransportError::Broken {
                msg,
                cause: BrokenCause::Unspecified,
                ..
            }) if msg.starts_with("bytes the sender had not yet sent may have been lost: ") => {}
            Ok(()) if !row.receiver_ended_first => panic!(
                "the row's precondition is not met, the close ended before the receiver's \
                 reset (through {through}): {}",
                row.what
            ),
            other => panic!(
                "through {through}, finish returned {other:?} over a reset during a close that \
                 began with records held: {}",
                row.what
            ),
        }
    }
}

/// The records held decide only what a reset means: a receiver that takes
/// them and ends in order has the whole stream, and `finish` says so.
#[test]
fn finish_after_records_were_held_and_the_receivers_end_of_file_returns_ok_loopback() {
    for (through, finish) in ENDS {
        let row = close_to_a_receiver_that_takes_everything(true, ReceiverEnd::InOrder, finish);
        assert!(
            row.answer.is_ok(),
            "through {through}, finish failed although the receiver read every byte and ended \
             in order: {}",
            row.what
        );
    }
}

/// With nothing held and a last send that met no full buffer, the answers
/// stay as they were: `Ok` after the receiver's end of file, and `Ok` after
/// its reset too where the system gives no count (nothing tells such a
/// sender that bytes were lost).
#[test]
fn finish_with_no_records_held_answers_as_before_loopback() {
    for (through, finish) in ENDS {
        for end in [ReceiverEnd::InOrder, ReceiverEnd::Reset] {
            let row = close_to_a_receiver_that_takes_everything(false, end, finish);
            assert!(
                row.answer.is_ok(),
                "through {through}, finish failed with no records held and no stalled send \
                 ({end:?}): {}",
                row.what
            );
        }
    }
}
