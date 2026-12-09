//! A request whose request line or a header holds a control byte other than
//! HT is answered `400 Bad Request`, with its CSeq only when that is clean
//! digits, and nothing of it is echoed: the request parser refuses it, so no
//! handler copies its URI or a header into a reply (RFC 2326 section 15.1,
//! RFC 7826 section 20.1: header text is `TEXT` and `LWS`, and `TEXT` is
//! any octet but the control characters). The CR LF that ends a line and a
//! folded line are no control bytes inside a value; a body and an
//! interleaved frame are no header text. The connection serves the next
//! request.

use tst_rtp::{RtspServer, RtspServerBuilder};

use crate::fixtures::raw_rtsp::try_header;
use crate::fixtures::raw_rtsp_publisher::{RawPublisher, SDP_MP2T, frame};
use crate::udp_media::started;

/// A plain server with `udp_media`'s mounts, and its `/live` URI.
fn server() -> (RtspServer, u16, String) {
    let server = started(RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap());
    let port = server.local_addr().unwrap().port();
    (server, port, format!("rtsp://127.0.0.1:{port}/live"))
}

/// The request every case sends behind the one it tests, in the same write.
fn next(base: &str) -> String {
    format!("OPTIONS {base} RTSP/1.0\r\nCSeq: 9\r\n\r\n")
}

/// The first `count` reply heads that `bytes`, written at once on a fresh
/// connection, are answered with.
fn replies(port: u16, bytes: &[u8], count: usize) -> Vec<String> {
    let mut publisher = RawPublisher::connect(port);
    publisher.write_raw(bytes);
    let text = publisher.read_responses(count);
    text.split_inclusive("\r\n\r\n")
        .take(count)
        .map(str::to_owned)
        .collect()
}

/// A reply head's status code and `CSeq`.
fn status_and_cseq(head: &str) -> (&str, Option<&str>) {
    let status = head.split_whitespace().nth(1).unwrap_or_default();
    (status, try_header(head, "CSeq"))
}

/// Each place a reply echoes what a request sent: the request URI (the
/// DESCRIBE reply's `Content-Base`, the PLAY reply's `RTP-Info` after a
/// SETUP), the `CSeq` and a `Timestamp`. A bare CR or LF in any of them is a
/// 400 that carries no byte of the injected text, not one bare CR or LF.
#[test]
fn a_bare_cr_or_lf_in_a_request_is_400_and_nothing_of_it_is_echoed() {
    let (_server, port, base) = server();
    for (request, cseq) in [
        (
            format!("DESCRIBE {base}/trackID=0\rInjected:cb RTSP/1.0\r\nCSeq: 1\r\n\r\n"),
            Some("1"),
        ),
        (
            format!("DESCRIBE {base}/trackID=0\nInjected:cb RTSP/1.0\r\nCSeq: 1\r\n\r\n"),
            Some("1"),
        ),
        (
            format!(
                "SETUP {base}/trackID=0\rInjected:setup RTSP/1.0\r\nCSeq: 1\r\n\
                 Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
            ),
            Some("1"),
        ),
        (
            format!("OPTIONS {base} RTSP/1.0\r\nCSeq: 1\rInjected: cr\r\n\r\n"),
            None,
        ),
        (
            format!("OPTIONS {base} RTSP/1.0\r\nCSeq: 2\nInjected: lf\r\n\r\n"),
            None,
        ),
        (
            format!("OPTIONS {base} RTSP/1.0\r\nCSeq: 3\r\nTimestamp: 1\rInjected: ts\r\n\r\n"),
            Some("3"),
        ),
    ] {
        let heads = replies(port, format!("{request}{}", next(&base)).as_bytes(), 2);
        assert_eq!(
            status_and_cseq(&heads[0]),
            ("400", cseq),
            "{request:?}: {heads:?}"
        );
        let wire = heads.concat();
        assert!(!wire.contains("Injected"), "{request:?}: {heads:?}");
        assert_eq!(
            wire.matches('\r').count(),
            wire.matches("\r\n").count(),
            "a bare CR in {heads:?}"
        );
        assert_eq!(
            wire.matches('\n').count(),
            wire.matches("\r\n").count(),
            "a bare LF in {heads:?}"
        );
        assert_eq!(
            status_and_cseq(&heads[1]),
            ("200", Some("9")),
            "{request:?}: {heads:?}"
        );
    }
}

/// NUL, SOH, VT, FF, ESC, US and DEL inside a header value: each a 400 with
/// the clean CSeq, and the next request is served.
#[test]
fn each_control_byte_but_ht_in_a_header_value_is_400() {
    let (_server, port, base) = server();
    for byte in [0x00u8, 0x01, 0x0b, 0x0c, 0x1b, 0x1f, 0x7f] {
        let mut request =
            format!("OPTIONS {base} RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: a").into_bytes();
        request.push(byte);
        request.extend_from_slice(b"b\r\n\r\n");
        request.extend_from_slice(next(&base).as_bytes());
        let heads = replies(port, &request, 2);
        assert_eq!(
            status_and_cseq(&heads[0]),
            ("400", Some("1")),
            "{byte:#04x}: {heads:?}"
        );
        assert_eq!(
            status_and_cseq(&heads[1]),
            ("200", Some("9")),
            "{byte:#04x}: {heads:?}"
        );
    }
}

/// HT is the one control byte a value may hold, and a folded line (CR LF
/// followed by SP or HT) is one value: each request is served.
#[test]
fn a_tab_inside_a_value_and_a_folded_header_are_served() {
    let (_server, port, base) = server();
    for header in [
        "User-Agent: a\tb",
        "User-Agent: a\r\n\tb",
        "User-Agent: a\r\n   b",
    ] {
        let request = format!("OPTIONS {base} RTSP/1.0\r\nCSeq: 1\r\n{header}\r\n\r\n");
        let heads = replies(port, format!("{request}{}", next(&base)).as_bytes(), 2);
        assert_eq!(
            status_and_cseq(&heads[0]),
            ("200", Some("1")),
            "{header:?}: {heads:?}"
        );
        assert_eq!(
            status_and_cseq(&heads[1]),
            ("200", Some("9")),
            "{header:?}: {heads:?}"
        );
    }
}

/// A refused request is framed as any other: its `Content-Length` body
/// leaves with it, so the request behind it is read at its first byte. The
/// body here is itself a request (CSeq 5): framing that moved would answer
/// it.
#[test]
fn a_refused_request_takes_its_body_with_it() {
    let (_server, port, base) = server();
    let body = format!("OPTIONS {base} RTSP/1.0\r\nCSeq: 5\r\n\r\n");
    let request = format!(
        "OPTIONS {base} RTSP/1.0\r\nCSeq: 1\r\nX-Note: a\rb\r\nContent-Length: {}\r\n\r\n{body}{}",
        body.len(),
        next(&base)
    );
    let heads = replies(port, request.as_bytes(), 2);
    assert_eq!(status_and_cseq(&heads[0]), ("400", Some("1")), "{heads:?}");
    assert_eq!(status_and_cseq(&heads[1]), ("200", Some("9")), "{heads:?}");
}

/// A body and an interleaved frame are no header text: an SDP whose lines
/// end in a bare LF is announced, and a frame of binary data (CR, LF, NUL,
/// ESC, DEL) between two requests is passed over as before.
#[test]
fn a_body_and_an_interleaved_frame_are_no_header_text() {
    let (_server, port, base) = server();
    let mut publisher = RawPublisher::connect(port);
    assert_eq!(
        publisher.announce("/pub", &SDP_MP2T.replace("\r\n", "\n")),
        200
    );

    let mut bytes = next(&base).into_bytes();
    bytes.extend(frame(1, b"\r\n\0\x1b\x7f\r\r\n\r\n"));
    bytes.extend_from_slice(next(&base).as_bytes());
    let heads = replies(port, &bytes, 2);
    assert_eq!(status_and_cseq(&heads[0]), ("200", Some("9")), "{heads:?}");
    assert_eq!(status_and_cseq(&heads[1]), ("200", Some("9")), "{heads:?}");
}
