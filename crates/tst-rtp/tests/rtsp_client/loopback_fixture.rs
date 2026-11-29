//! The shared loopback RTSP fixture's own behaviour, which the client tests
//! that use it depend on.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use crate::fixtures::raw_rtsp::scaled;
use crate::fixtures::rtsp_loopback_server::*;

/// Two requests that arrive in one read are both answered: a client that
/// writes a request behind another (a ping behind a caller's request, a
/// TEARDOWN behind a reply) is not left waiting for a further read.
#[test]
fn the_loopback_fixture_answers_coalesced_requests() {
    let h = FixtureHandle::spawn(FixtureConfig::default());
    let uri = format!("rtsp://127.0.0.1:{}/test", h.port);
    let mut sock = TcpStream::connect(("127.0.0.1", h.port)).unwrap();
    sock.write_all(
        format!(
            "OPTIONS {uri} RTSP/1.0\r\nCSeq: 1\r\n\r\nOPTIONS {uri} RTSP/1.0\r\nCSeq: 2\r\n\r\n"
        )
        .as_bytes(),
    )
    .unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let deadline = Instant::now() + scaled(Duration::from_secs(5));
    let mut seen = Vec::new();
    let mut buf = [0u8; 4096];
    while !String::from_utf8_lossy(&seen).contains("CSeq: 2\r\n") && Instant::now() < deadline {
        match sock.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => seen.extend_from_slice(&buf[..n]),
            Err(_) => {}
        }
    }
    let seen = String::from_utf8_lossy(&seen);
    assert_eq!(
        seen.matches("RTSP/1.0 200 OK\r\n").count(),
        2,
        "both requests answered without a further write: {seen:?}"
    );
    assert!(
        seen.contains("CSeq: 1\r\n") && seen.contains("CSeq: 2\r\n"),
        "{seen:?}"
    );
}
