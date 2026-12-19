//! `SrtSocket::state()` on a live loopback pair: what a caller reads while
//! connected, after the peer closes and after its own cancel.

use std::time::{Duration, Instant};
use tst_srt::{SrtSocket, SrtSocketBuilder, SrtSocketState};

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
    let deadline = Instant::now() + Duration::from_secs(3);
    while caller.state() != SrtSocketState::Closed && Instant::now() < deadline {
        let _ = caller.recv(&mut buf);
    }
    assert_eq!(caller.state(), SrtSocketState::Closed);
}

#[test]
fn state_reads_closed_after_a_local_cancel() {
    require_loopback!();
    let (caller, _accepted, _listener) = pair();
    caller.cancel_handle().cancel();
    let got = wait_for_state(&caller, SrtSocketState::Closed, Duration::from_secs(1));
    assert_eq!(got, SrtSocketState::Closed);
}
