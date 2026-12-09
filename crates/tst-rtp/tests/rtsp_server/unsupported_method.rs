//! A complete request the server cannot parse — an RTSP method we
//! don't implement, or a malformed request line — gets an answer (501 or
//! 400) and is drained, so the requests queued behind it are served.
//! Before the fix `RtspRequest::parse`'s error was treated as "need more
//! bytes": the bad request stayed at the head of the read buffer, every
//! later request piled up behind it, and the connection sat silent until
//! the 30 s idle timeout.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::fixtures::raw_rtsp::scaled;
use tst_rtp::RtspServer;

/// Per-read patience for a response. Not a latency assertion: any answer
/// inside this window passes; only the pre-fix silence (until the 30 s idle
/// timeout) fails.
fn read_timeout() -> Duration {
    scaled(Duration::from_secs(10))
}

/// Read one complete RTSP message head (through CRLFCRLF). Panics when
/// nothing arrives within the socket's read timeout — that silence is the
/// bug this file pins. The timeout is generous (10 s, scaled up under the
/// sanitizers) because under ThreadSanitizer the
/// server's first response has taken over 2 s on a loaded runner.
fn read_head(tcp: &mut TcpStream, what: &str) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = tcp
            .read(&mut chunk)
            .unwrap_or_else(|e| panic!("no response to {what} within {:?}: {e}", read_timeout()));
        assert!(
            n > 0,
            "server closed the connection instead of answering {what}"
        );
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn connect(server: &RtspServer) -> TcpStream {
    let port = server.local_addr().unwrap().port();
    let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_nodelay(true).unwrap();
    // Both timeouts before the first write: once the server rejects and
    // closes, a setsockopt on the reset socket fails with EINVAL on macOS.
    tcp.set_write_timeout(Some(read_timeout())).unwrap();
    tcp.set_read_timeout(Some(read_timeout())).unwrap();
    tcp
}

fn assert_status_and_cseq(head: &str, status: &str, cseq: &str) {
    assert!(
        head.starts_with(status),
        "expected a response starting with {status:?}, got:\n{head}"
    );
    let needle = format!("cseq: {cseq}\r\n");
    assert!(
        head.to_ascii_lowercase().contains(&needle),
        "response must echo CSeq {cseq}, got:\n{head}"
    );
}

/// `SET_PARAMETER` is a real RTSP method we do not implement → 501 with the
/// request's CSeq, and the OPTIONS behind it is served normally.
#[test]
fn unsupported_method_gets_501_and_the_next_request_is_served() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    server.start().unwrap();
    let mut tcp = connect(&server);

    tcp.write_all(b"SET_PARAMETER rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 1\r\n\r\n")
        .unwrap();
    let first = read_head(&mut tcp, "SET_PARAMETER");
    assert_status_and_cseq(&first, "RTSP/1.0 501 ", "1");

    tcp.write_all(b"OPTIONS rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 2\r\n\r\n")
        .unwrap();
    let second = read_head(&mut tcp, "OPTIONS after the rejected request");
    assert_status_and_cseq(&second, "RTSP/1.0 200 OK", "2");
    server.stop().ok();
}

/// An extension method is any `token` (RFC 2326 section 6.1): one with a
/// hyphen, a digit or a dot is a method we do not implement → 501 with the
/// request's CSeq, and the request behind it is served.
#[test]
fn an_extension_method_of_any_token_characters_gets_501_and_the_next_request_is_served() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    server.start().unwrap();
    let mut tcp = connect(&server);

    for (cseq, method) in ["X-KEEPALIVE", "SETUP2", "FOO.BAR"].into_iter().enumerate() {
        let cseq = (2 * cseq + 1).to_string();
        let req = format!("{method} rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n");
        tcp.write_all(req.as_bytes()).unwrap();
        let first = read_head(&mut tcp, method);
        assert_status_and_cseq(&first, "RTSP/1.0 501 ", &cseq);

        let next = (cseq.parse::<u32>().unwrap() + 1).to_string();
        let req = format!("OPTIONS rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: {next}\r\n\r\n");
        tcp.write_all(req.as_bytes()).unwrap();
        let second = read_head(&mut tcp, "OPTIONS after the extension method");
        assert_status_and_cseq(&second, "RTSP/1.0 200 OK", &next);
    }
    server.stop().ok();
}

/// The heads of the next `count` messages on `tcp`, in order, however the
/// reads split them.
fn read_heads(tcp: &mut TcpStream, count: usize) -> Vec<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let mut heads = Vec::new();
    while heads.len() < count {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head: Vec<u8> = buf.drain(..end + 4).collect();
            heads.push(String::from_utf8_lossy(&head).into_owned());
            continue;
        }
        let n = tcp.read(&mut chunk).unwrap_or_else(|e| {
            panic!(
                "reply {} of {count} did not come: {e}; got {heads:?}",
                heads.len() + 1
            )
        });
        assert!(n > 0, "server closed the connection; got {heads:?}");
        buf.extend_from_slice(&chunk[..n]);
    }
    heads
}

/// A first line that reads like a `Content-Length` header is no header: the
/// message ends at its blank line, it is answered 400, and the request
/// behind it is read as a request, not as a body.
#[test]
fn a_start_line_that_reads_as_content_length_frames_no_body() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    server.start().unwrap();
    let mut tcp = connect(&server);

    let options = b"OPTIONS rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 2\r\n\r\n";
    let mut wire = format!("Content-Length: {}\r\nCSeq: 1\r\n\r\n", options.len()).into_bytes();
    wire.extend_from_slice(options);
    wire.extend_from_slice(b"OPTIONS rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 3\r\n\r\n");
    tcp.write_all(&wire).unwrap();

    let heads = read_heads(&mut tcp, 3);
    assert_status_and_cseq(&heads[0], "RTSP/1.0 400 ", "1");
    assert_status_and_cseq(&heads[1], "RTSP/1.0 200 OK", "2");
    assert_status_and_cseq(&heads[2], "RTSP/1.0 200 OK", "3");
    server.stop().ok();
}

/// A request line that is not `<METHOD> <uri> RTSP/x.y` → 400, CSeq still
/// echoed when it is a clean number, and the connection keeps serving.
#[test]
fn malformed_request_line_gets_400_and_the_next_request_is_served() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    server.start().unwrap();
    let mut tcp = connect(&server);

    tcp.write_all(b"NOT AN RTSP REQUEST LINE\r\nCSeq: 7\r\n\r\n")
        .unwrap();
    let first = read_head(&mut tcp, "the malformed request");
    assert_status_and_cseq(&first, "RTSP/1.0 400 ", "7");

    tcp.write_all(b"OPTIONS rtsp://127.0.0.1/live RTSP/1.0\r\nCSeq: 8\r\n\r\n")
        .unwrap();
    let second = read_head(&mut tcp, "OPTIONS after the malformed request");
    assert_status_and_cseq(&second, "RTSP/1.0 200 OK", "8");
    server.stop().ok();
}
