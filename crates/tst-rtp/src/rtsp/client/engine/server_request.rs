//! A request the server sends on the control connection: as much of it as
//! the client reads, and the reply it gets.

use crate::rtsp::message::first_clean_cseq;

/// The longest `CSeq` that is echoed: the digits of a 64-bit count. A
/// longer one is answered without `CSeq`, so a reply stays a few dozen
/// bytes whatever the request carried.
const MAX_ECHOED_CSEQ_DIGITS: usize = 20;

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
    /// method uppercase letters and underscores. `None` for anything else,
    /// a reply included.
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
        let is_token =
            !method.is_empty() && method.bytes().all(|b| b.is_ascii_uppercase() || b == b'_');
        if !is_token || uri.is_empty() || parts.next().is_some() {
            return None;
        }
        let asked = match method {
            "OPTIONS" | "GET_PARAMETER" => Asked::Liveness,
            "ANNOUNCE" if notice_code(head).as_deref() == Some("5402") => Asked::Teardown,
            "REDIRECT" => Asked::Redirect {
                location: header_value(head, "location")
                    .filter(|l| !l.is_empty() && !l.contains(char::is_control))
                    .map(|l| without_userinfo(&l)),
            },
            _ => Asked::Other,
        };
        Some(Self {
            asked,
            session: header_value(head, "session")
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

/// The value of the first header `name` (lowercase) in `head`, the message
/// up to its `CRLFCRLF`. A line that starts with a space or a tab continues
/// the header before it, joined with one space, as the crate's header
/// parsers read it.
fn header_value(head: &str, name: &str) -> Option<String> {
    let mut lines = head.split("\r\n").skip(1).peekable();
    while let Some(line) = lines.next() {
        let Some((n, v)) = line.split_once(':') else {
            continue;
        };
        if line.starts_with([' ', '\t']) || !n.trim().eq_ignore_ascii_case(name) {
            continue;
        }
        let mut value = v.to_string();
        while let Some(more) = lines.next_if(|l| l.starts_with([' ', '\t'])) {
            value.push(' ');
            value.push_str(more.trim_start_matches([' ', '\t']));
        }
        return Some(value.trim().to_string());
    }
    None
}

/// The code of the request's `Notice` header: the header's first word.
fn notice_code(head: &str) -> Option<String> {
    let notice = header_value(head, "notice")?;
    notice.split_whitespace().next().map(str::to_string)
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
            "options * RTSP/1.0\r\n\r\n",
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
        // No location to follow: absent, empty, or one with a control
        // character in it.
        assert_eq!(location(""), None);
        assert_eq!(location("rtsp://other/x\ny"), None);
        assert_eq!(
            parsed("REDIRECT rtsp://h/x RTSP/1.0\r\nCSeq: 3\r\n\r\n").asked,
            Asked::Redirect { location: None }
        );
    }
}
