//! A request the server sends on the control connection: as much of it as
//! the client reads, and the reply it gets.

use crate::rtsp::message::{first_clean_cseq, headers_as_parsed, is_method_token};

/// The longest `CSeq` that is echoed: the digits of a 64-bit count. A
/// longer one is answered without `CSeq`, so a reply stays a few dozen
/// bytes whatever the request carried.
const MAX_ECHOED_CSEQ_DIGITS: usize = 20;

/// The longest first word read as a method: more than twice the longest
/// method of RTSP 1.0 and 2.0 (`GET_PARAMETER`, 13 bytes).
const MAX_METHOD_LEN: usize = 32;

/// What a server's request asks of the client.
// No `Debug` outside the tests: a redirect's location can carry a token.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(super) enum Asked {
    /// `OPTIONS` or `GET_PARAMETER`: is the client there.
    Liveness,
    /// The server is ending the session: an `ANNOUNCE` whose `Notice`
    /// header carries the code 5402.
    Teardown,
    /// `REDIRECT` (RFC 2326 section 10.10, RFC 7826 section 13.10): the
    /// service goes on at `location`, if the request names one.
    Redirect { location: Option<String> },
    /// A method the client does not implement.
    Other,
}

/// A server's request.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(super) struct ServerRequest {
    pub asked: Asked,
    /// The session the request names, without its parameters.
    pub session: Option<String>,
    /// The request's version, which the reply is written in.
    version: &'static str,
    /// The `CSeq` the reply echoes: only one of digits, and not too many.
    cseq: Option<String>,
}

impl ServerRequest {
    /// Read `msg`, one complete RTSP message, as a server's request: its
    /// first line is `METHOD SP URI SP RTSP/1.0` (or `RTSP/2.0`), the
    /// method a token of at most 32 bytes (RFC 2326 section 6.1:
    /// `extension-method = token`). `None` for anything else,
    /// a reply included, and for a header block the crate's parsers refuse
    /// (a line that is no header, a second `CSeq` or `Session`): such a
    /// message is not acted on.
    pub(super) fn parse(msg: &[u8]) -> Option<Self> {
        let header_end = msg
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or(msg.len());
        let head = std::str::from_utf8(msg.get(..header_end)?).ok()?;
        let mut parts = head.split("\r\n").next()?.split(' ');
        let (method, uri, version) = (parts.next()?, parts.next()?, parts.next()?);
        let version = match version {
            "RTSP/1.0" => "RTSP/1.0",
            "RTSP/2.0" => "RTSP/2.0",
            _ => return None,
        };
        if method.len() > MAX_METHOD_LEN
            || !is_method_token(method)
            || uri.is_empty()
            || parts.next().is_some()
        {
            return None;
        }
        let headers = headers_as_parsed(head)?;
        // The code of the `Notice` header: its first word.
        let notice = || headers.get("notice")?.split_whitespace().next();
        let asked = match method {
            "OPTIONS" | "GET_PARAMETER" => Asked::Liveness,
            "ANNOUNCE" if notice() == Some("5402") => Asked::Teardown,
            "REDIRECT" => Asked::Redirect {
                location: headers
                    .get("location")
                    .filter(|l| !l.is_empty() && !l.contains(char::is_control))
                    .map(|l| without_userinfo(l)),
            },
            _ => Asked::Other,
        };
        Some(Self {
            asked,
            session: headers
                .get("session")
                .map(|s| s.split(';').next().unwrap_or_default().trim().to_string()),
            version,
            cseq: first_clean_cseq(head).filter(|c| c.len() <= MAX_ECHOED_CSEQ_DIGITS),
        })
    }

    /// The reply: `200 OK` to everything the client acts on or answers,
    /// `501 Not Implemented` to the rest, in the request's version, with the
    /// request's `CSeq` when it is one to echo and no other header.
    pub(super) fn reply(&self) -> Vec<u8> {
        let status = match self.asked {
            Asked::Other => "501 Not Implemented",
            _ => "200 OK",
        };
        let mut out = format!("{} {status}\r\n", self.version);
        if let Some(cseq) = &self.cseq {
            out.push_str("CSeq: ");
            out.push_str(cseq);
            out.push_str("\r\n");
        }
        out.push_str("\r\n");
        out.into_bytes()
    }
}

/// `location` without a user name and password: of `scheme://authority`,
/// what the authority holds up to its last `@` is cut. The path and the
/// query stay as the server sent them.
fn without_userinfo(location: &str) -> String {
    let Some((scheme, rest)) = location.split_once("://") else {
        return location.to_string();
    };
    let authority_len = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_len);
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    format!("{scheme}://{host}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(msg: &str) -> ServerRequest {
        ServerRequest::parse(msg.as_bytes()).unwrap_or_else(|| panic!("no request: {msg:?}"))
    }

    #[test]
    fn a_reply_and_a_malformed_first_line_are_no_request() {
        for msg in [
            "RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n",
            "RTSP/1.0 404 Not Found\r\n\r\n",
            "OPTIONS * RTSP/1.1\r\n\r\n",
            "OPTIONS  RTSP/1.0\r\n\r\n",
            "OPTIONS * RTSP/1.0 x\r\n\r\n",
            "OPTIONS *\r\n\r\n",
            " OPTIONS * RTSP/1.0\r\n\r\n",
            "",
        ] {
            assert_eq!(ServerRequest::parse(msg.as_bytes()), None, "{msg:?}");
        }
        assert_eq!(ServerRequest::parse(b"OPTIONS \xff RTSP/1.0\r\n\r\n"), None);
    }

    /// RFC 2326 section 6.1: a method is a `token`, so an extension method
    /// may hold digits, a hyphen, lower-case letters and the other token
    /// characters. Each is a request the client does not implement.
    #[test]
    fn an_extension_method_of_any_token_characters_is_a_request() {
        for method in [
            "X-KEEPALIVE",
            "GET_PARAMETER2",
            "m3u8",
            "options",
            "PLAY.NOTIFY",
            "!#$%&'*+-.^_`|~",
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ012345",
        ] {
            let msg = format!("{method} rtsp://h/x RTSP/1.0\r\nCSeq: 9\r\n\r\n");
            assert_eq!(parsed(&msg).asked, Asked::Other, "{method:?}");
        }
    }

    /// A first word that is no token, or a longer one than any method, is
    /// no request.
    #[test]
    fn a_first_word_that_is_no_method_token_is_no_request() {
        for method in [
            "RTSP/1.0",
            "OPT(IONS",
            "OPT)IONS",
            "A<B",
            "A>B",
            "A@B",
            "A,B",
            "A;B",
            "A:B",
            "A\\B",
            "A\"B",
            "A[B",
            "A]B",
            "A?B",
            "A=B",
            "A{B",
            "A}B",
            "A\tB",
            "A\u{7f}B",
            "A\u{1}B",
            "OPTI\u{d6}NS",
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456",
        ] {
            let msg = format!("{method} rtsp://h/x RTSP/1.0\r\nCSeq: 9\r\n\r\n");
            assert_eq!(ServerRequest::parse(msg.as_bytes()), None, "{method:?}");
        }
    }

    /// A header block the crate's request parser refuses is no request,
    /// whatever its first line asks: a continuation line with no header
    /// before it, a line without a colon, a second `CSeq` or `Session`.
    #[test]
    fn a_header_block_the_request_parser_refuses_is_no_request() {
        use crate::rtsp::message::RtspRequest;

        for headers in [
            " X: y\r\nCSeq: 3",
            "\tLocation: rtsp://first/x\r\nCSeq: 3",
            " and more\r\nCSeq: 3",
            "CSeq: 3\r\nno colon here",
            "CSeq: 3\r\nCSeq: 4",
            "CSeq: 3\r\nSession: a\r\nSession: b",
        ] {
            let block = format!("{headers}\r\nLocation: rtsp://other/x\r\n\r\n");
            let known = format!("OPTIONS rtsp://h/x RTSP/1.0\r\n{block}");
            assert!(RtspRequest::parse(known.as_bytes()).is_err(), "{headers:?}");
            for method in ["REDIRECT", "ANNOUNCE", "OPTIONS", "SET_PARAMETER"] {
                let msg = format!("{method} rtsp://h/x RTSP/1.0\r\n{block}");
                assert_eq!(
                    ServerRequest::parse(msg.as_bytes()),
                    None,
                    "{method} {headers:?}"
                );
            }
        }
        // A repeated header that may repeat is read as the parser reads
        // it: the values joined.
        assert_eq!(
            parsed("REDIRECT rtsp://h/x RTSP/1.0\r\nLocation: rtsp://a/x\r\nLocation: rtsp://b/x\r\n\r\n")
                .asked,
            Asked::Redirect {
                location: Some("rtsp://a/x, rtsp://b/x".to_string())
            }
        );
    }

    /// A server's request whose request line or a header holds a control
    /// byte other than HT is no request, as the crate's request parser
    /// refuses it: nothing in it is acted on and no reply is written. HT
    /// inside a value is no control byte.
    #[test]
    fn a_control_byte_in_a_server_request_makes_it_no_request() {
        for msg in [
            "OPTIONS rtsp://h/x\rInjected RTSP/1.0\r\nCSeq: 3\r\n\r\n",
            "OPTIONS rtsp://h/x RTSP/1.0\r\nCSeq: 3\r\nSession: s\rInjected: x\r\n\r\n",
            "ANNOUNCE rtsp://h/x RTSP/1.0\r\nCSeq: 3\r\nNotice: 5402\nInjected\r\n\r\n",
            "REDIRECT rtsp://h/x RTSP/1.0\r\nCSeq: 3\r\nLocation: rtsp://a/x\r\nX: \u{1b}[2J\r\n\r\n",
            "REDIRECT rtsp://h/x RTSP/1.0\r\nCSeq: 3\u{0}\r\nLocation: rtsp://a/x\r\n\r\n",
        ] {
            assert_eq!(ServerRequest::parse(msg.as_bytes()), None, "{msg:?}");
        }
        assert_eq!(
            parsed("OPTIONS rtsp://h/x RTSP/1.0\r\nCSeq: 3\r\nX: a\tb\r\n\r\n").asked,
            Asked::Liveness
        );
    }

    #[test]
    fn only_a_notice_of_code_5402_is_the_teardown() {
        let notice = |value: &str| {
            parsed(&format!(
                "ANNOUNCE rtsp://h/x RTSP/1.0\r\nCSeq: 1\r\nNotice: {value}\r\nSession: abc;timeout=60\r\n\r\n"
            ))
        };
        let teardown = notice("5402 \"Server-Initiated TEARDOWN\"");
        assert_eq!(teardown.asked, Asked::Teardown);
        assert_eq!(teardown.session.as_deref(), Some("abc"));
        assert_eq!(notice("5402").asked, Asked::Teardown);
        for other in ["2101 \"End-of-Stream Reached\"", "54020", "x 5402", ""] {
            assert_eq!(notice(other).asked, Asked::Other, "{other:?}");
        }
        // A folded header is read as the crate's parsers read it.
        assert_eq!(
            parsed("ANNOUNCE rtsp://h/x RTSP/1.0\r\nNotice:\r\n 5402 \"x\"\r\n\r\n").asked,
            Asked::Teardown
        );
        assert_eq!(
            parsed("ANNOUNCE rtsp://h/x RTSP/1.0\r\nCSeq: 1\r\n\r\n").asked,
            Asked::Other
        );
    }

    #[test]
    fn a_redirect_location_loses_its_userinfo_and_nothing_else() {
        let location = |value: &str| match parsed(&format!(
            "REDIRECT rtsp://h/x RTSP/1.0\r\nCSeq: 3\r\nLocation: {value}\r\n\r\n"
        ))
        .asked
        {
            Asked::Redirect { location } => location,
            other => panic!("{other:?}"),
        };
        for (sent, kept) in [
            ("rtsp://user:pw@other/x", "rtsp://other/x"),
            (
                "rtsp://user@other:8554/x?token=a@b",
                "rtsp://other:8554/x?token=a@b",
            ),
            ("rtsp://a@b@other/x", "rtsp://other/x"),
            ("rtsp://other/p@th?k=v#f", "rtsp://other/p@th?k=v#f"),
            ("rtsps://other", "rtsps://other"),
            ("other/x", "other/x"),
        ] {
            assert_eq!(location(sent).as_deref(), Some(kept), "{sent}");
        }
        // No location to follow: absent, empty, or one with HT in it, the
        // one control character a header may carry. Any other refuses the
        // whole request.
        assert_eq!(location(""), None);
        assert_eq!(location("rtsp://other/x\ty"), None);
        assert_eq!(
            ServerRequest::parse(
                b"REDIRECT rtsp://h/x RTSP/1.0\r\nCSeq: 3\r\nLocation: rtsp://other/x\ny\r\n\r\n"
            ),
            None
        );
        assert_eq!(
            parsed("REDIRECT rtsp://h/x RTSP/1.0\r\nCSeq: 3\r\n\r\n").asked,
            Asked::Redirect { location: None }
        );
    }
}
