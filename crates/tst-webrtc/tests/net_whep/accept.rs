//! Connections that end before the server's accept thread takes them.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use tst_test_helpers::capability::skip_unless_required;
use tst_test_helpers::timing::scaled;
use tst_webrtc::WhepServer;

use crate::fixtures::parse_response;

const REQUEST: &[u8] = b"OPTIONS /cam HTTP/1.1\r\n\r\n";

/// The connections reset in the queue. An accept loop that waited after
/// each, 50 ms and doubling to 1 s, would take 4.55 s for them.
const RESETS: usize = 8;

/// A connection to the server whose reads wait for at most `within`. Set
/// here, before the server can end it: macOS refuses a socket option on a
/// connection that has ended.
fn connect(addr: SocketAddr, within: Duration) -> TcpStream {
    let s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(within)).unwrap();
    s
}

/// The status `s` is answered with, or what came instead.
fn status(mut s: TcpStream) -> Result<u16, String> {
    let mut raw = Vec::new();
    match s.read_to_end(&mut raw) {
        Ok(_) => parse_response(&raw)
            .map(|(status, ..)| status)
            .ok_or_else(|| format!("no HTTP response: {raw:?}")),
        Err(e) => Err(format!("no answer: {e}")),
    }
}

/// Clients that reset their connections while the accept thread reads
/// another's request neither end the thread nor hold up the next client.
/// macOS hands such a connection out of an IPv6 listener's queue without an
/// address; elsewhere it comes with one and its first read fails.
#[test]
fn connections_reset_in_the_queue_do_not_hold_up_the_next_request() {
    let srv = match WhepServer::bind("whep://[::1]:0") {
        Ok(srv) => srv,
        Err(e) => return skip_unless_required("IPV6", format!("no IPv6 loopback bind: {e}")),
    };
    let addr: SocketAddr = srv.local_addr();

    // The accept thread takes connections in order and waits for the rest
    // of this one's request, so those below stay in the queue.
    let mut first = connect(addr, Duration::from_secs(5));
    let (head, rest) = REQUEST.split_at(REQUEST.len() - 2);
    first.write_all(head).unwrap();
    for _ in 0..RESETS {
        let gone = TcpStream::connect(addr).unwrap();
        socket2::SockRef::from(&gone)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(gone);
    }
    // Loopback delivers in order: once this one is connected, the resets
    // before it have reached the listener.
    let bound = scaled(Duration::from_secs(2));
    let mut next = connect(addr, bound);
    next.write_all(REQUEST).unwrap();

    first.write_all(rest).unwrap();
    assert_eq!(status(first), Ok(204));
    let asked = Instant::now();
    let answer = status(next);
    let after = asked.elapsed();
    assert!(
        answer == Ok(204) && after < bound,
        "the request behind {RESETS} reset connections: {answer:?} after {after:?}"
    );
    // The server still takes connections.
    TcpStream::connect(addr).expect("the signalling port is open");
}
