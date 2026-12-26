//! Raw-socket RTSP client helpers for server tests that must do what
//! `RtspClient` will not: leave without TEARDOWN, skip keepalives, hold a
//! connection idle. Blocking std sockets; every read is bounded by the
//! caller's `set_read_timeout`.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};

pub use tst_test_helpers::timing::scaled;

/// One H.264 program on PID 0x1011 — the mount config every server test uses.
pub fn make_muxer_cfg() -> MuxerConfig {
    let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
    prog.add_video(0x1011, VideoCodec::H264);
    let mut b = MuxerConfig::builder();
    b.add_program(prog.build());
    b.build().unwrap()
}

/// Write one request, read until the end of the response head (CRLFCRLF).
/// Panics with the server's behaviour in the message if it closes first.
/// Generic over the stream so the raw publisher fixture can drive it over
/// a rustls client stream as well as a plain `TcpStream`.
pub fn request<S: Read + Write>(tcp: &mut S, req: &str) -> String {
    request_bytes(tcp, req.as_bytes())
}

/// [`request`] for a request whose body is not UTF-8 (a hostile SDP).
pub fn request_bytes<S: Read + Write>(tcp: &mut S, req: &[u8]) -> String {
    tcp.write_all(req).expect("request written");
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = tcp
            .read(&mut chunk)
            .expect("server answered within the read timeout");
        assert!(
            n > 0,
            "server closed the connection before answering {:?}",
            String::from_utf8_lossy(req)
        );
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// `method path` on `127.0.0.1:port` with `Session: sid`; returns the
/// response head.
pub fn in_session<S: Read + Write>(
    tcp: &mut S,
    port: u16,
    method: &str,
    path: &str,
    cseq: u32,
    sid: &str,
) -> String {
    request(
        tcp,
        &format!(
            "{method} rtsp://127.0.0.1:{port}{path} RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {sid}\r\n\r\n"
        ),
    )
}

/// The value of header `name` (case-insensitive), trimmed, if present.
pub fn try_header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
    response.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// The value of header `name` (case-insensitive), trimmed.
pub fn header<'a>(response: &'a str, name: &str) -> &'a str {
    try_header(response, name).unwrap_or_else(|| panic!("no {name} header in {response:?}"))
}

/// `Session:` value without its `;timeout=` parameter.
pub fn session_id(response: &str) -> String {
    header(response, "Session")
        .split(';')
        .next()
        .unwrap()
        .trim()
        .to_owned()
}

/// A reader's interleaved SETUP of `path` (with `session` if given).
pub fn setup_reader<S: Read + Write>(
    tcp: &mut S,
    port: u16,
    path: &str,
    cseq: u32,
    session: &str,
) -> String {
    let session = if session.is_empty() {
        String::new()
    } else {
        format!("Session: {session}\r\n")
    };
    request(
        tcp,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}{path}/trackID=0 RTSP/1.0\r\nCSeq: {cseq}\r\n\
             {session}Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    )
}

/// What a TCP-interleaved reader's connection carries next.
pub enum Wire {
    /// A `$` frame on this channel.
    Frame(u8),
    /// An RTSP reply (no body).
    Reply(String),
    /// Nothing within the socket's read timeout.
    Quiet,
}

/// Reads `$` frames and RTSP replies off one connection, in order.
#[derive(Default)]
pub struct WireReader {
    buf: Vec<u8>,
}

impl WireReader {
    pub fn next<S: Read>(&mut self, tcp: &mut S) -> Wire {
        loop {
            if self.buf.first() == Some(&b'$') {
                if self.buf.len() >= 4 {
                    let len = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
                    if self.buf.len() >= 4 + len {
                        let ch = self.buf[1];
                        self.buf.drain(..4 + len);
                        return Wire::Frame(ch);
                    }
                }
            } else if let Some(end) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let reply = String::from_utf8_lossy(&self.buf[..end + 4]).into_owned();
                self.buf.drain(..end + 4);
                return Wire::Reply(reply);
            }
            let mut chunk = [0u8; 4096];
            match tcp.read(&mut chunk) {
                Ok(0) => panic!("the server closed the connection"),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(_) => return Wire::Quiet,
            }
        }
    }

    /// The next RTSP reply, skipping media frames.
    pub fn reply<S: Read>(&mut self, tcp: &mut S) -> String {
        let deadline = Instant::now() + scaled(Duration::from_secs(5));
        while Instant::now() < deadline {
            if let Wire::Reply(r) = self.next(tcp) {
                return r;
            }
        }
        panic!("no reply within the deadline");
    }
}
