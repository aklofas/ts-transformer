//! A dial waits for its outcome on libsrt's event set, not inside a
//! blocking connect: what the listener does right after the accept reaches
//! the caller at once, the connect timeout is kept to the poll, and a
//! rejection libsrt cannot name is not taken for a connection.

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tst_srt::error::SrtErrno;
use tst_srt::{RecvError, SrtConnectError, SrtSocketBuilder};

use crate::common::{Loopback, park_deadline};

const ROUNDS: usize = 10;

/// How soon after the dial returns the caller must have seen a close the
/// listener made right after its accept. Measured at most 11.4 ms; libsrt
/// itself sees it only about 5.1 s later when the dial does not.
const CLOSE_SEEN_WITHIN: Duration = Duration::from_secs(1);

/// The listener closes each connection the moment it accepts it. The
/// caller sees that at the dial or at a send within [`CLOSE_SEEN_WITHIN`]
/// of the dial's return. The one error the dial may end with is libsrt's
/// "socket closed during operation": libsrt removed the broken socket
/// before the dial read its outcome.
#[test]
fn close_right_after_accept_reaches_the_caller_within_a_poll() {
    require_loopback!();
    for round in 0..ROUNDS {
        let lb = Loopback::bind();
        let port = lb.port;
        let accept = lb.spawn_accept(drop);
        accept.wait_ready();

        let dialled = SrtSocketBuilder::new()
            .connect_timeout(Duration::from_secs(3))
            .connect(format!("127.0.0.1:{port}"));
        let returned = Instant::now();
        match dialled {
            Ok(mut socket) => {
                let seen = loop {
                    if socket.send(&[0x47; 188]).is_err() {
                        break Some(returned.elapsed());
                    }
                    if returned.elapsed() >= CLOSE_SEEN_WITHIN {
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                };
                assert!(
                    seen.is_some(),
                    "round {round}: every send succeeded for {CLOSE_SEEN_WITHIN:?} after the \
                     dial returned, the listener had closed at once"
                );
            }
            Err(SrtConnectError::Other { kind, message })
                if kind == SrtErrno::Setup
                    && message == "Connection setup failure: socket closed during operation" => {}
            Err(e) => panic!("round {round}: the dial failed: {e:?}"),
        }
        accept.join();
    }
}

/// The listener sends one message the moment it accepts, and keeps the
/// connection open until the caller has read. The caller's first receive
/// gets it, every round.
#[test]
fn a_lone_message_right_after_accept_reaches_the_caller() {
    require_loopback!();
    for round in 0..ROUNDS {
        let lb = Loopback::bind();
        let port = lb.port;
        let read = Arc::new(AtomicBool::new(false));
        let peer_read = Arc::clone(&read);
        let accept = lb.spawn_accept(move |mut sock| {
            let sent = sock.send(b"the one message");
            let deadline = Instant::now() + park_deadline();
            while !peer_read.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            sent.map(drop).map_err(|e| format!("{e:?}"))
        });
        accept.wait_ready();

        let mut socket = SrtSocketBuilder::new()
            .connect_timeout(Duration::from_secs(3))
            .recv_timeout(Duration::from_secs(2))
            .connect(format!("127.0.0.1:{port}"))
            .unwrap_or_else(|e| panic!("round {round}: connect: {e:?}"));
        let mut buf = [0u8; 1500];
        let got = socket.recv(&mut buf);
        read.store(true, Ordering::SeqCst);
        assert_eq!(accept.join(), Ok(()), "round {round}: the listener's send");
        match got {
            Ok(n) => assert_eq!(&buf[..n], b"the one message", "round {round}"),
            Err(RecvError::TimedOut) => {
                panic!("round {round}: the message sent right after the accept never arrived")
            }
            Err(e) => panic!("round {round}: recv: {e:?}"),
        }
    }
}

/// A dial nothing answers ends at its connect timeout, not at libsrt's
/// next once-a-second look at it. Measured 302 to 312 ms for 300 ms.
#[test]
fn a_300_ms_connect_timeout_ends_at_its_timeout() {
    require_loopback!();
    let silent = UdpSocket::bind("127.0.0.1:0").expect("bind a silent socket");
    let addr = silent.local_addr().expect("silent address");
    let started = Instant::now();
    let result = SrtSocketBuilder::new()
        .connect_timeout(Duration::from_millis(300))
        .connect(addr);
    let took = started.elapsed();
    assert!(
        matches!(result, Err(SrtConnectError::TimedOut)),
        "expected TimedOut, got {result:?}"
    );
    assert!(
        (Duration::from_millis(290)..=Duration::from_millis(700)).contains(&took),
        "the dial ended {took:?} after it began, the timeout is 300 ms"
    );
    drop(silent);
}

/// The length of a handshake control packet: a 16-byte header and the
/// 48-byte handshake body.
const HANDSHAKE_LEN: usize = 64;

/// A peer that answers the caller's first handshake (the induction) with a
/// handshake whose request type is a rejection, 1000 + `code`, addressed to
/// the caller's socket id. Returns the address to dial and the peer's
/// thread, which yields whether it answered.
fn rejecting_peer(code: u32) -> (SocketAddr, std::thread::JoinHandle<Result<(), String>>) {
    let peer = UdpSocket::bind("127.0.0.1:0").expect("bind the scripted peer");
    let addr = peer.local_addr().expect("scripted peer address");
    peer.set_read_timeout(Some(park_deadline()))
        .expect("read timeout");
    let thread = std::thread::spawn(move || {
        let mut buf = [0u8; 1500];
        let (n, from) = peer
            .recv_from(&mut buf)
            .map_err(|e| format!("no induction: {e}"))?;
        let word = |i: usize| u32::from_be_bytes(buf[i * 4..i * 4 + 4].try_into().unwrap());
        // A control packet (the top bit of the first word) of type
        // handshake (0), long enough to carry the body.
        if n < HANDSHAKE_LEN || word(0) & 0xFFFF_0000 != 0x8000_0000 {
            return Err(format!(
                "not a handshake: {n} bytes, first word {:#x}",
                word(0)
            ));
        }
        // The body's seventh word is the sender's socket id.
        let caller_id = word(4 + 6);
        let mut reply = [0u8; HANDSHAKE_LEN];
        let words: [u32; 16] = [
            0x8000_0000, // control, handshake
            0,           // type-specific information
            0,           // timestamp
            caller_id,   // destination socket id
            5,           // version
            0,           // encryption and extension fields
            0,           // initial sequence number
            1500,        // MTU
            8192,        // flow window
            1000 + code, // request type: a rejection
            0x0102_0304, // this peer's socket id
            0,           // cookie
            0,
            0,
            0,
            0, // peer address
        ];
        for (i, w) in words.iter().enumerate() {
            reply[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        peer.send_to(&reply, from)
            .map_err(|e| format!("reply: {e}"))?;
        Ok(())
    });
    (addr, thread)
}

/// A rejection whose code this libsrt does not know reads reason 0, the
/// same reason a connection the peer closed at once reads. It is still a
/// failed dial: libsrt says the socket never connected.
#[test]
fn a_rejection_with_an_unknown_code_is_not_a_connection() {
    require_loopback!();
    // Below the server-defined codes (1000 and up) and past every reason
    // libsrt defines: 17 is `SRT_REJ_CRYPTO` in a libsrt built with its AEAD
    // preview, so the last code below 1000 stands for any unknown one.
    let (addr, peer) = rejecting_peer(999);
    let started = Instant::now();
    let result = SrtSocketBuilder::new()
        .connect_timeout(Duration::from_secs(3))
        .connect(addr);
    let took = started.elapsed();
    assert_eq!(peer.join().expect("scripted peer"), Ok(()));
    assert!(
        matches!(result, Err(SrtConnectError::Other { .. })),
        "expected the rejection as Other, got {result:?}"
    );
    assert!(
        took < Duration::from_millis(500),
        "the rejected dial took {took:?}"
    );
}
