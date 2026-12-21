//! `SrtSocket::state()` on a live loopback pair: what a caller reads while
//! connected, after the peer closes and after its own cancel.

use std::time::{Duration, Instant};
use tst_srt::{RecvError, SrtSocket, SrtSocketBuilder, SrtSocketState};
use tst_test_helpers::timing::scaled;

/// A connected pair: (caller, accepted, listener). The listener stays open:
/// closing it is not what these tests are about.
fn pair() -> (SrtSocket, SrtSocket, tst_srt::SrtListener) {
    let mut lb = crate::common::Loopback::bind();
    let port = lb.port;
    let caller = std::thread::spawn(move || {
        SrtSocketBuilder::new()
            .latency(Duration::from_millis(120))
            .recv_timeout(Duration::from_millis(100))
            .connect(format!("127.0.0.1:{port}"))
            .expect("connect")
    });
    let (accepted, _) = lb
        .listener
        .accept_timeout(Duration::from_secs(5))
        .expect("accept");
    (caller.join().expect("caller thread"), accepted, lb.listener)
}

/// Poll `sock.state()` until it reads `want`, at most `within`.
fn wait_for_state(sock: &SrtSocket, want: SrtSocketState, within: Duration) -> SrtSocketState {
    let deadline = Instant::now() + within;
    loop {
        let now = sock.state();
        if now == want || Instant::now() > deadline {
            return now;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn state_reads_connected_on_a_fresh_pair() {
    require_loopback!();
    let (caller, accepted, _listener) = pair();
    assert_eq!(caller.state(), SrtSocketState::Connected);
    assert_eq!(accepted.state(), SrtSocketState::Connected);
}

#[test]
fn state_reads_closed_once_the_peer_closes() {
    require_loopback!();
    let (mut caller, mut accepted, _listener) = pair();
    // A close within about 1 ms of the accept is not seen by a blocking
    // caller until its peer idle timeout (see `SrtSocket::state`), so the
    // peer proves the link first with traffic.
    let mut buf = [0u8; 1500];
    for _ in 0..50 {
        accepted.send(&[0x47u8; 1316]).expect("send");
        match caller.recv(&mut buf) {
            Ok(_) => break,
            Err(tst_srt::RecvError::TimedOut) => {}
            Err(e) => panic!("recv: {e:?}"),
        }
    }
    accepted.close();
    // libsrt keeps a closed peer's socket `Broken` while data it sent is
    // unread, and closes it about a second after the last read: keep reading.
    let deadline = Instant::now() + scaled(Duration::from_secs(3));
    while caller.state() != SrtSocketState::Closed && Instant::now() < deadline {
        let _ = caller.recv(&mut buf);
    }
    assert_eq!(caller.state(), SrtSocketState::Closed);
}

#[test]
fn state_reads_broken_while_data_sent_before_the_peers_close_is_unread() {
    require_loopback!();
    let (mut caller, mut accepted, _listener) = pair();
    // libsrt refuses options on a broken socket, so the timeouts are set now.
    let read_within = Some(scaled(Duration::from_secs(2)));
    caller
        .set_recv_timeout(read_within)
        .expect("caller timeout");
    accepted
        .set_recv_timeout(read_within)
        .expect("accepted timeout");
    // Data sent or a close made within about 1 ms of the accept can miss a
    // blocking caller (see `SrtSocket::close`): one message each way first.
    let mut buf = [0u8; 1500];
    caller.send(&[0x47u8; 188]).expect("caller send");
    accepted.recv(&mut buf).expect("accepted recv");
    accepted.send(&[0x47u8; 188]).expect("accepted send");
    caller.recv(&mut buf).expect("caller recv");

    // The peer sends messages the caller does not read, then closes once
    // they are in the caller's receive buffer.
    const UNREAD: usize = 5;
    let arrived = || caller.stats().expect("stats").packets_received;
    let before = arrived();
    for _ in 0..UNREAD {
        accepted.send(&[0x47u8; 188]).expect("send");
    }
    let deadline = Instant::now() + scaled(Duration::from_secs(3));
    while arrived() < before + UNREAD as u64 {
        assert!(
            Instant::now() < deadline,
            "the messages never reached the caller"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    accepted.close();

    let got = wait_for_state(
        &caller,
        SrtSocketState::Broken,
        scaled(Duration::from_secs(3)),
    );
    assert_eq!(got, SrtSocketState::Broken, "after the peer's close");

    // What the peer sent before its close is still handed out, each message
    // when it is due: until then `recv` fails at once, so the reading goes on
    // until the state reads `Closed`. The state already reads `Broken` here
    // (waited for above), so the loop can run while it does.
    let deadline = Instant::now() + scaled(Duration::from_secs(3));
    let mut read = 0;
    while caller.state() == SrtSocketState::Broken {
        assert!(Instant::now() < deadline, "still Broken after {read} reads");
        match caller.recv(&mut buf) {
            Ok(_) => read += 1,
            Err(RecvError::ConnectionBroken) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => panic!("recv after the peer's close: {e:?}"),
        }
    }
    assert_eq!(read, UNREAD, "messages read after the peer's close");
    assert_eq!(
        caller.state(),
        SrtSocketState::Closed,
        "once the data is read"
    );
}

#[test]
fn state_reads_closed_after_a_local_cancel() {
    require_loopback!();
    let (caller, _accepted, _listener) = pair();
    caller.cancel_handle().cancel();
    // No wait: the cancel's own latch answers, before libsrt is asked.
    assert_eq!(caller.state(), SrtSocketState::Closed);
}
