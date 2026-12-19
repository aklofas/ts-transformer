//! A socket libsrt closed after the peer's close: every call reads the
//! connection as gone, and a cancel from this side keeps the answers it has.

use std::time::{Duration, Instant};
use tst_core::transport::{RecvTransport, Transport, TransportError};
use tst_srt::error::{IoError, OptionError, SrtErrno};
use tst_srt::{
    RecvError, SendError, SrtListener, SrtSocket, SrtSocketBuilder, SrtSocketState, SrtTransport,
};

const MSG: [u8; 188] = [0x47; 188];

/// A connected pair that has carried one message each way, each read:
/// (caller, accepted, listener). A close right after accept reaches a caller
/// that connected in blocking mode only at its peer idle timeout, so the link
/// is proven first. The caller sends first: its connect has then returned,
/// and the accepted side's answer cannot land in that window either.
fn proven_pair() -> (SrtSocket, SrtSocket, SrtListener) {
    let mut lb = crate::common::Loopback::bind();
    let port = lb.port;
    let caller = std::thread::spawn(move || {
        SrtSocketBuilder::new()
            .latency(Duration::from_millis(120))
            .recv_timeout(Duration::from_secs(5))
            .connect(format!("127.0.0.1:{port}"))
            .expect("connect")
    });
    let (mut accepted, _) = lb
        .listener
        .accept_timeout(Duration::from_secs(5))
        .expect("accept");
    let mut caller = caller.join().expect("caller thread");
    let mut buf = [0u8; 1500];
    caller.send(&MSG).expect("caller send");
    assert_eq!(accepted.recv(&mut buf).expect("accepted recv"), MSG.len());
    accepted.send(&MSG).expect("accepted send");
    assert_eq!(caller.recv(&mut buf).expect("caller recv"), MSG.len());
    (caller, accepted, lb.listener)
}

/// Drop the accepted side and wait, at most 5 s, until libsrt has closed the
/// caller's socket as well.
fn close_peer_and_wait(caller: &SrtSocket, accepted: SrtSocket) {
    drop(accepted);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = caller.state();
        if state == SrtSocketState::Closed {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "libsrt did not close the caller's socket within 5 s of the peer's close: {state:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_socket_libsrt_closed_after_the_peers_close_reads_gone_from_every_call() {
    require_loopback!();
    let (mut caller, accepted, _listener) = proven_pair();
    close_peer_and_wait(&caller, accepted);

    // The size is checked before the socket's state: still too large.
    let oversized = vec![0x47u8; caller.payload_limit() + 1];
    let r = caller.send(&oversized);
    assert!(
        matches!(r, Err(SendError::PayloadTooLarge { .. })),
        "oversized send: {r:?}"
    );
    let r = caller.send(&MSG);
    assert!(matches!(r, Err(SendError::ConnectionBroken)), "send: {r:?}");
    let mut buf = [0u8; 1500];
    let r = caller.recv(&mut buf);
    assert!(matches!(r, Err(RecvError::ConnectionBroken)), "recv: {r:?}");
    let r = caller.stats();
    assert!(matches!(r, Err(IoError::SocketClosed)), "stats: {r:?}");
    let r = caller.local_addr();
    assert!(matches!(r, Err(IoError::SocketClosed)), "local_addr: {r:?}");
    // libsrt answers a socket that is not connected before it looks the id
    // up, so this one keeps its answer.
    let r = caller.peer_addr();
    assert!(
        matches!(
            r,
            Err(IoError::Other {
                kind: SrtErrno::Connection,
                ..
            })
        ),
        "peer_addr: {r:?}"
    );
    let r = caller.set_send_timeout(Some(Duration::from_secs(1)));
    assert!(
        matches!(r, Err(OptionError::InvalidState)),
        "set_send_timeout: {r:?}"
    );
    let r = caller.set_recv_timeout(Some(Duration::from_secs(1)));
    assert!(
        matches!(r, Err(OptionError::InvalidState)),
        "set_recv_timeout: {r:?}"
    );
    assert_eq!(caller.state(), SrtSocketState::Closed);
}

#[test]
fn a_cancelled_socket_keeps_its_answers() {
    require_loopback!();
    let (mut caller, _accepted, _listener) = proven_pair();
    caller.cancel_handle().cancel();

    let r = caller.send(&MSG);
    assert!(
        matches!(
            r,
            Err(SendError::Other {
                kind: SrtErrno::Notsup,
                ..
            })
        ),
        "send: {r:?}"
    );
    let mut buf = [0u8; 1500];
    let r = caller.recv(&mut buf);
    assert!(
        matches!(
            r,
            Err(RecvError::Other {
                kind: SrtErrno::Notsup,
                ..
            })
        ),
        "recv: {r:?}"
    );
    let r = caller.stats();
    assert!(
        matches!(
            r,
            Err(IoError::Other {
                kind: SrtErrno::Notsup,
                ..
            })
        ),
        "stats: {r:?}"
    );
    let r = caller.local_addr();
    assert!(
        matches!(
            r,
            Err(IoError::Other {
                kind: SrtErrno::Notsup,
                ..
            })
        ),
        "local_addr: {r:?}"
    );
    let r = caller.set_send_timeout(Some(Duration::from_secs(1)));
    assert!(
        matches!(
            r,
            Err(OptionError::Other {
                kind: SrtErrno::Notsup,
                ..
            })
        ),
        "set_send_timeout: {r:?}"
    );
    let r = caller.set_recv_timeout(Some(Duration::from_secs(1)));
    assert!(
        matches!(
            r,
            Err(OptionError::Other {
                kind: SrtErrno::Notsup,
                ..
            })
        ),
        "set_recv_timeout: {r:?}"
    );
}

/// What a transport over `caller` reports once libsrt has closed the socket:
/// the link is broken, with libsrt's connection category as its code.
fn assert_broken_with_the_connection_code(r: Result<(), TransportError>, op: &str) {
    let err = r.expect_err(op);
    assert!(
        matches!(
            &err,
            TransportError::Broken {
                msg,
                errno_code: Some(2),
                ..
            } if msg == "connection broken"
        ),
        "{op}: {err:?}"
    );
}

#[test]
fn a_transport_over_a_socket_libsrt_closed_reports_broken_with_the_connection_code() {
    require_loopback!();
    let (caller, accepted, _listener) = proven_pair();
    close_peer_and_wait(&caller, accepted);
    let mut transport = SrtTransport::new(caller);
    assert_broken_with_the_connection_code(transport.send_bytes(&MSG), "send_bytes");

    // A broken send retires the socket, so the receive needs its own pair.
    let (caller, accepted, _listener) = proven_pair();
    close_peer_and_wait(&caller, accepted);
    let mut transport = SrtTransport::new(caller);
    let mut buf = [0u8; 1500];
    assert_broken_with_the_connection_code(
        transport.recv_bytes(&mut buf).map(|_| ()),
        "recv_bytes",
    );
}
