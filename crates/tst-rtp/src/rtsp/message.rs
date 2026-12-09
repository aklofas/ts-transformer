//! Hand-rolled RTSP wire-format parse/serialize, scoped to the subset we
//! use: OPTIONS / DESCRIBE / SETUP / PLAY / PAUSE / TEARDOWN.
//!
//! The parser is intentionally minimal — it handles the response shape that
//! real RTSP cameras send, without pulling in a general-purpose RTSP library.
//! If real-camera quirks surface that require broader spec coverage, extend
//! [`RtspResponse::parse`] in place.

use std::borrow::Cow;
use std::collections::HashMap;

use bytes::Bytes;

use crate::error::RtspError;
use crate::url::RtspVersion;

/// Maximum allowed RTSP request body (Content-Length) in bytes.
///
/// RTSP request bodies are small in normal use (SDP offers for ANNOUNCE,
/// GET_PARAMETER bodies, etc.). Capping at 1 MiB is generous for any
/// legitimate client while preventing a single unauthenticated connection
/// from declaring a multi-GB body and driving the process to OOM.
pub(crate) const MAX_RTSP_BODY_BYTES: usize = 1024 * 1024; // 1 MiB

/// Maximum length of an RTSP message's header block (its request or status
/// line and headers, up to the terminating `CRLFCRLF`); a longer one is
/// rejected, whether or not its terminator has arrived.
///
/// This is the single coherent cap shared by every code path that buffers raw
/// RTSP text off a socket: the server session loop (which also frames a
/// publisher's interleaved stream) and the client engine. It guards against a
/// peer that dribbles header bytes for ever, with or without a terminator at
/// their end. It does not bound the body: the declared body is capped
/// separately at [`MAX_RTSP_BODY_BYTES`] (1 MiB), so the message a buffer
/// waits for is at most 64 KiB + 4 + 1 MiB long.
///
/// 64 KiB is generous for any legitimate set of RTSP headers (typical
/// OPTIONS / DESCRIBE / SETUP responses are well under 2 KiB in total).
pub(crate) const MAX_RTSP_MESSAGE_BYTES: usize = 64 * 1024; // 64 KiB

/// Strictly interpret a `Content-Length` header value (already trimmed by the
/// header parser) into a body length, rejecting hostile inputs.
///
/// - absent → `Ok(0)` (no body)
/// - present but non-`1*DIGIT` (e.g. `nope`, `+5`, `5x`) → `Err`
/// - present and overflows `usize` → `Err`
/// - present and `> MAX_RTSP_BODY_BYTES` → `Err`
///
/// Returning a silent `0` for a malformed/oversized value would let the
/// remaining declared-body bytes desync the framing (request smuggling), so
/// every non-clean value is an error. Per RFC 7826 Content-Length is
/// `1*DIGIT`, so we reject any non-ASCII-digit byte (Rust's `usize::from_str`
/// would otherwise accept a leading `+`).
pub(crate) fn parse_content_length(value: Option<&str>) -> Result<usize, &'static str> {
    let Some(raw) = value else {
        return Ok(0);
    };
    let digits = raw.trim();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err("unparseable Content-Length");
    }
    let n: usize = digits.parse().map_err(|_| "unparseable Content-Length")?;
    if n > MAX_RTSP_BODY_BYTES {
        return Err("Content-Length exceeds maximum");
    }
    Ok(n)
}

/// `value` as a number when it is digits alone (`1*DIGIT`): `str::parse`
/// would also take a leading `+`.
fn parse_digits<T: std::str::FromStr>(value: &str) -> Option<T> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// Split raw RTSP header text (everything before the terminating CRLFCRLF) into
/// its logical lines: the start line, then one line per header.
///
/// A physical line ends at `\r\n` exactly, never at a bare `\n`. One that
/// starts with a space or a tab continues the header before it (RFC 2326
/// section 15.1 `LWS`, RFC 7826 section 20.1) and is joined to it with one
/// space. The start line is never continued: a line of that shape right
/// behind it is yielded as it stands, and [`header_field`] refuses it.
///
/// Every reader of headers MUST go through this tokenizer and through
/// [`header_field`]: the framer's `Content-Length` scan, both
/// [`HashMap`] parsers ([`RtspResponse::parse`]/[`RtspRequest::parse`]) and
/// the classifier of an unparseable request. Two readers that split or join
/// lines differently give the framer a `Content-Length` the parser does not
/// see, the seed of a request-smuggle.
fn header_lines(header_text: &str) -> impl Iterator<Item = Cow<'_, str>> {
    let mut physical = header_text.split("\r\n").enumerate().peekable();
    std::iter::from_fn(move || {
        let (index, first) = physical.next()?;
        let mut line = Cow::Borrowed(first);
        // The start line (index 0) takes no continuation.
        while let Some((_, more)) =
            physical.next_if(|(_, l)| index > 0 && l.starts_with([' ', '\t']))
        {
            let line = line.to_mut();
            line.push(' ');
            line.push_str(more.trim_start_matches([' ', '\t']));
        }
        Some(line)
    })
}

/// One line of [`header_lines`] as a header's name and value, both trimmed.
/// `None` for a line that is no header: one without a colon, or one that
/// starts with a space or a tab (a continuation with no header before it).
fn header_field(line: &str) -> Option<(&str, &str)> {
    if line.starts_with([' ', '\t']) {
        return None;
    }
    let (name, value) = line.split_once(':')?;
    Some((name.trim(), value.trim()))
}

/// The headers of a header block, names in lower case: `lines` are
/// [`header_lines`]' lines behind the start line. The error is the detail
/// both parsers refuse the message with: a line that is no header, or a
/// header [`insert_header_strict`] takes only once.
fn read_headers<'a>(
    lines: impl Iterator<Item = Cow<'a, str>>,
) -> Result<HashMap<String, String>, &'static str> {
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = header_field(&line).ok_or("malformed header line")?;
        insert_header_strict(&mut headers, name.to_ascii_lowercase(), value.to_string())?;
    }
    Ok(headers)
}

/// The headers of a request, as [`RtspRequest::parse`] reads them (names in
/// lower case); `None` for a head it refuses: a line that is no header, a
/// repeated single-valued header, a control byte inside a line
/// ([`request_head_holds_control_byte`]). `header_text` is the message up to
/// its `CRLFCRLF`, start line included. For a reader of a request whose
/// method that parser does not take, so that it acts on no head that parser
/// refuses.
pub(crate) fn headers_as_parsed(header_text: &str) -> Option<HashMap<String, String>> {
    if request_head_holds_control_byte(header_text) {
        return None;
    }
    read_headers(header_lines(header_text).skip(1)).ok()
}

/// Whether a request's head (`header_text`: up to its `CRLFCRLF`, request
/// line included) holds a control byte other than HT inside a line. RFC 2326
/// section 15.1 and RFC 7826 section 20.1 give a header value `TEXT` and
/// `LWS` alone, `TEXT` being any octet but a control character (0x00 to
/// 0x1F and 0x7F), and a request URI has none either. The CR LF that ends a
/// line or folds one is no such byte; a CR or an LF that ends no line is.
/// Lines end at CR LF exactly, as in [`header_lines`].
///
/// The one rule of every reader of a request: [`RtspRequest::parse`] and the
/// classifier of a request it refuses on the server, [`headers_as_parsed`]
/// for the client's reading of a server's request. A request that holds such
/// a byte is refused whole, so no handler copies one into a reply.
fn request_head_holds_control_byte(header_text: &str) -> bool {
    header_text
        .split("\r\n")
        .any(|line| line.bytes().any(|b| b.is_ascii_control() && b != b'\t'))
}

/// Scan raw RTSP header text (everything before the terminating CRLFCRLF,
/// start line included) for the `Content-Length` value, applying the same
/// strict rules as [`parse_content_length`] plus duplicate-header rejection.
///
/// Used by the framing decision, which scans header lines directly
/// rather than building a [`HashMap`]. Tokenizes via [`header_lines`] and
/// [`header_field`] and skips the start line, as both parsers do, so it
/// agrees byte-for-byte with the HashMap parsers' view: a start line that
/// reads like a header declares no body. Returns the strict
/// body length on success, or an error detail string on a
/// malformed/oversized/duplicate Content-Length.
pub(crate) fn content_length_from_header_text(header_text: &str) -> Result<usize, &'static str> {
    let mut found = None;
    for line in header_lines(header_text).skip(1) {
        let Some((name, value)) = header_field(&line) else {
            continue;
        };
        // Case-insensitive "content-length" name without allocating per line.
        if name.eq_ignore_ascii_case("content-length") {
            if found.is_some() {
                return Err("duplicate Content-Length header");
            }
            found = Some(parse_content_length(Some(value)));
        }
    }
    found.unwrap_or(Ok(0))
}

/// The value of a message's first `CSeq` header when it is a clean
/// `1*DIGIT`, else `None`: the only `CSeq` that is echoed into an answer to
/// a message we did not parse, never a value we would have to sanitize
/// before putting it on the wire. `header_text` is the message up to its
/// `CRLFCRLF`, start line included.
#[cfg_attr(not(feature = "rtsp-server"), allow(dead_code))]
pub(crate) fn first_clean_cseq(header_text: &str) -> Option<String> {
    let cseq = header_lines(header_text).skip(1).find_map(|line| {
        let (name, value) = header_field(&line)?;
        name.eq_ignore_ascii_case("cseq").then(|| value.to_string())
    })?;
    (!cseq.is_empty() && cseq.bytes().all(|b| b.is_ascii_digit())).then_some(cseq)
}

/// Two-phase framing decision for a read buffer that begins with an RTSP message
/// (status/request line + headers + optional body). This is the single shared
/// implementation of the body-aware cap policy used by the client engine and
/// the server session request loop, so the two agree byte-for-byte:
///
/// - **Before the terminator** — no `CRLFCRLF` yet: the headers are still
///   accumulating. If they have already exceeded [`MAX_RTSP_MESSAGE_BYTES`]
///   (64 KiB) without terminating, the peer is malformed/adversarial →
///   [`RtspFraming::HeadersTooLong`]. Otherwise [`RtspFraming::NeedMore`].
/// - **After the terminator** — `CRLFCRLF` seen: a header block longer than
///   [`MAX_RTSP_MESSAGE_BYTES`] is [`RtspFraming::HeadersTooLong`] here too.
///   Otherwise parse the (already-bounded) `Content-Length`
///   via the strict shared scanner. A malformed/duplicate/over-cap
///   (> [`MAX_RTSP_BODY_BYTES`]) value is fatal →
///   [`RtspFraming::BadContentLength`]. Otherwise the exact end is
///   `header_end + 4 + content_length` (≤ 64 KiB + 1 MiB); if the buffer is
///   short → [`RtspFraming::NeedMore`], else [`RtspFraming::Complete`].
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtspFraming {
    /// Within bounds but incomplete — keep reading.
    NeedMore,
    /// The header block exceeded [`MAX_RTSP_MESSAGE_BYTES`], terminated or not — reject.
    HeadersTooLong,
    /// The header block (through `CRLFCRLF`) is not UTF-8; it ends `skip`
    /// bytes in. The client engine resyncs past it; every other caller rejects.
    NonUtf8Headers { skip: usize },
    /// A malformed/duplicate/over-cap `Content-Length` — reject.
    BadContentLength(&'static str),
    /// `header + CRLFCRLF + Content-Length` overflowed `usize` (unreachable
    /// under the caps above; checked anyway).
    BodyOffsetOverflow,
    /// A full message is present; `total_len` bytes (header + CRLFCRLF + body)
    /// belong to it.
    Complete { total_len: usize },
}

/// Apply the body-aware two-phase cap policy to a buffer that begins with an
/// RTSP message. See [`RtspFraming`] for the outcomes.
//
// `#[doc(hidden)] pub` (with `RtspFraming`) so the fuzz workspace's
// `rtsp_server_publish_framing` and `rtsp_client_pump_framing` targets frame
// bytes the way the server session loop and the client engine do. Not part of
// the crate's stable public API.
#[doc(hidden)]
pub fn rtsp_frame_decision(buf: &[u8]) -> RtspFraming {
    RtspFrameScanner::default().decide(buf)
}

/// [`rtsp_frame_decision`] for a buffer that grows between calls: it gives
/// the same decision for the same bytes, but looks for the `CRLFCRLF` in the
/// new bytes only and, once the header block is in, keeps the message's
/// length, so a header or a body that arrives one byte per read is searched
/// once in all, not once per read.
///
/// A scanner describes ONE message: the caller shows it the same buffer head
/// with bytes appended, and starts from a new scanner once bytes have left
/// the front of its buffer. Both callers keep a scanner from one read to the
/// next only while its message is incomplete.
#[derive(Debug, Default)]
pub(crate) struct RtspFrameScanner {
    /// No header terminator starts before this offset.
    from: usize,
    /// Header block, terminator and body, once the header block is in and
    /// accepted.
    total_len: Option<usize>,
}

impl RtspFrameScanner {
    /// The decision for `buf`: the buffer of the previous call, if any, with
    /// bytes appended.
    pub(crate) fn decide(&mut self, buf: &[u8]) -> RtspFraming {
        let total_len = match self.total_len {
            Some(total_len) => total_len,
            None => {
                let unsearched = buf.get(self.from..).unwrap_or_default();
                let found = unsearched.windows(4).position(|w| w == b"\r\n\r\n");
                #[cfg(test)]
                scanned::add(found.map_or(unsearched.len().saturating_sub(3), |at| at + 1));
                let Some(at) = found else {
                    // A terminator can start in the last three bytes and end
                    // in bytes still to come.
                    self.from = buf.len().saturating_sub(3);
                    // Before the terminator: still accumulating headers.
                    if buf.len() > MAX_RTSP_MESSAGE_BYTES {
                        return RtspFraming::HeadersTooLong;
                    }
                    return RtspFraming::NeedMore;
                };
                // Only an accepted header block is kept: after a refusal the
                // next call finds this terminator again and judges again.
                match message_len(buf, self.from + at) {
                    Ok(total_len) => *self.total_len.insert(total_len),
                    Err(refusal) => return refusal,
                }
            }
        };
        if buf.len() < total_len {
            return RtspFraming::NeedMore;
        }
        RtspFraming::Complete { total_len }
    }
}

/// The length of the message at the head of `buf` (header block, terminator
/// and declared body), its header block ending at `header_end`; or why the
/// header block is refused.
fn message_len(buf: &[u8], header_end: usize) -> Result<usize, RtspFraming> {
    // The same ceiling once the terminator is in: a header block that ended
    // in the read that carried it past 64 KiB is still too long.
    if header_end > MAX_RTSP_MESSAGE_BYTES {
        return Err(RtspFraming::HeadersTooLong);
    }
    #[cfg(test)]
    scanned::add(header_end);
    // After the terminator: parse the declared body length via the strict shared scanner.
    let Ok(header_text) = core::str::from_utf8(&buf[..header_end]) else {
        return Err(RtspFraming::NonUtf8Headers {
            skip: header_end + 4,
        });
    };
    let content_length =
        content_length_from_header_text(header_text).map_err(RtspFraming::BadContentLength)?;
    // Exact end = header + CRLFCRLF + declared body. Checked so a near-usize::MAX
    // header_end can't wrap (content_length ≤ 1 MiB).
    header_end
        .checked_add(4)
        .and_then(|e| e.checked_add(content_length))
        .ok_or(RtspFraming::BodyOffsetOverflow)
}

/// The decisions one [`RtspFrameScanner`] gives a buffer that arrives in two
/// reads: `buf[..split]`, then all of `buf`. Each equals
/// [`rtsp_frame_decision`] of the same bytes.
//
// `#[doc(hidden)] pub` so the fuzz workspace's `rtsp_client_pump_framing`
// target can hold the scanner to that. Not part of the crate's stable public
// API.
#[doc(hidden)]
pub fn rtsp_frame_decisions_in_two_reads(buf: &[u8], split: usize) -> [RtspFraming; 2] {
    let mut scanner = RtspFrameScanner::default();
    let first = scanner.decide(buf.get(..split).unwrap_or(buf));
    [first, scanner.decide(buf)]
}

/// The work [`RtspFrameScanner`] has done on this thread, in bytes: offsets
/// tried as the start of a header terminator, plus header blocks read for
/// their length. A test reads it to see that a byte is not looked at again
/// at every read.
#[cfg(test)]
pub(crate) mod scanned {
    use std::cell::Cell;

    thread_local! {
        static BYTES: Cell<u64> = const { Cell::new(0) };
    }

    pub(super) fn add(n: usize) {
        BYTES.with(|c| c.set(c.get() + n as u64));
    }

    pub(crate) fn bytes() -> u64 {
        BYTES.with(Cell::get)
    }
}

/// Whether `method` is a `token` (RFC 2326 sections 6.1 and 15.1, RFC 7826
/// section 20.1: `extension-method = token`, one or more characters of
/// US-ASCII but control characters, the space and the separators
/// `( ) < > @ , ; : \ " / [ ] ? = { }`). The one method rule of the server's
/// classifier and the client's reading of a server's request.
pub(crate) fn is_method_token(method: &str) -> bool {
    !method.is_empty()
        && method
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"()<>@,;:\\\"/[]?={}".contains(&b))
}

/// What the server answers when a buffer holds a COMPLETE request frame
/// (per [`rtsp_frame_decision`]) that [`RtspRequest::parse`] nevertheless
/// rejects: `501 Not Implemented` for a well-formed request line whose
/// method, any [`is_method_token`], we do not implement (`SET_PARAMETER`,
/// `REDIRECT`, `X-KEEPALIVE`, …) in a head without a control byte
/// ([`request_head_holds_control_byte`]), `400 Bad Request` for everything else. `cseq` echoes the
/// request's `CSeq` only when it is present and a clean `1*DIGIT` value —
/// never a value we would have to sanitize before putting it on the wire.
/// `headers` are the request's headers as [`RtspRequest::parse`] reads them
/// ([`headers_as_parsed`]), from which the server honours `Timestamp` and
/// `Connection` as on a parsed request's reply; `None` for a head that
/// reader refuses (a control byte, a line that is no header, a second
/// `CSeq` or `Session`), of which nothing is honoured.
///
/// Only the server session loop constructs one, hence `rtsp-server`-gated
/// (the client never answers a request — this struct would be dead code in
/// a client-only, `--no-default-features` build).
#[cfg(feature = "rtsp-server")]
pub(crate) struct UnparseableRequestReply {
    pub(crate) status: u16,
    pub(crate) reason: &'static str,
    pub(crate) cseq: Option<String>,
    pub(crate) headers: Option<HashMap<String, String>>,
}

/// Classify a complete-but-unparseable request frame. See
/// [`UnparseableRequestReply`]. Never fails: garbage classifies as 400.
#[cfg(feature = "rtsp-server")]
pub(crate) fn classify_unparseable_request(frame: &[u8]) -> UnparseableRequestReply {
    let bad_request = |cseq, headers| UnparseableRequestReply {
        status: 400,
        reason: "Bad Request",
        cseq,
        headers,
    };
    let header_end = frame
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(frame.len());
    let Ok(header_text) = core::str::from_utf8(&frame[..header_end]) else {
        return bad_request(None, None);
    };
    let request_line = header_lines(header_text).next().unwrap_or_default();
    let cseq = first_clean_cseq(header_text);
    if request_head_holds_control_byte(header_text) {
        return bad_request(cseq, None);
    }
    let headers = headers_as_parsed(header_text);
    let mut parts = request_line.splitn(3, ' ');
    let method = parts.next().unwrap_or("");
    let has_uri = parts.next().is_some_and(|u| !u.is_empty());
    let known_version = matches!(parts.next(), Some("RTSP/1.0") | Some("RTSP/2.0"));
    let method_is_token = is_method_token(method);
    let implemented = matches!(
        method,
        "OPTIONS"
            | "DESCRIBE"
            | "ANNOUNCE"
            | "SETUP"
            | "PLAY"
            | "RECORD"
            | "PAUSE"
            | "TEARDOWN"
            | "GET_PARAMETER"
    );
    if known_version && has_uri && method_is_token && !implemented {
        UnparseableRequestReply {
            status: 501,
            reason: "Not Implemented",
            cseq,
            headers,
        }
    } else {
        bad_request(cseq, headers)
    }
}

/// Insert a parsed header. A repeated name follows RFC 7230 §3.2.2 list
/// semantics — the values are joined with `", "` — so a `WWW-Authenticate:`
/// a camera sends as two lines (Digest + Basic, RFC 7235 §4.1) reaches
/// `parse_challenges` as one multi-challenge string instead of last-wins
/// (which kept whichever scheme came LAST and downgraded Digest to Basic).
///
/// Three headers are single-valued and a repeat is rejected outright:
/// `Content-Length` (a classic request-smuggling vector a last-wins map
/// would hide), `CSeq` (RFC 7826 §18.20) and `Session` (§18.49).
fn insert_header_strict(
    headers: &mut HashMap<String, String>,
    name: String,
    value: String,
) -> Result<(), &'static str> {
    use std::collections::hash_map::Entry;
    match headers.entry(name) {
        Entry::Vacant(slot) => {
            slot.insert(value);
        }
        Entry::Occupied(mut slot) => match slot.key().as_str() {
            "content-length" => return Err("duplicate Content-Length header"),
            "cseq" => return Err("duplicate CSeq header"),
            "session" => return Err("duplicate Session header"),
            _ => {
                let joined = slot.get_mut();
                joined.push_str(", ");
                joined.push_str(&value);
            }
        },
    }
    Ok(())
}

/// Reject a header NAME or VALUE that carries a byte which would let it
/// break out of its single header line — closing the RTSP header/request
/// injection vector (a caller-supplied User-Agent, an Authorization built
/// from credentials, or a custom header containing `\r\n` would otherwise be
/// serialized verbatim and smuggle an attacker-chosen header or whole
/// request onto the wire).
///
/// Per RFC 7826 §5.1 a header field-value is visible ASCII plus SP/HT on a
/// single CRLF-terminated line. We hard-reject (never silently strip —
/// stripping hides the attack) any:
/// - CR (`\r`) or LF (`\n`) — the line terminators that enable injection;
/// - NUL (`\0`) — truncation hazard for C-string intermediaries;
/// - any other ASCII control byte (`< 0x20`, plus DEL `0x7f`).
///
/// SP (0x20) and HT (0x09) are intentionally *not* control bytes here only
/// in values; in names we also forbid them (a header name has no spaces).
/// We treat HT conservatively as forbidden in both: none of the headers we
/// emit (CSeq, User-Agent, Session, Authorization, Transport, …) legitimately
/// contain a tab, and allowing it widens the wire surface for no benefit.
pub(crate) fn validate_header_field(s: &str, detail: &'static str) -> Result<(), RtspError> {
    if s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(RtspError::InvalidHeader { detail });
    }
    Ok(())
}

/// An RTSP request we construct on the client side.
///
/// Wraps a method + URI + version + headers + body and serializes to the
/// canonical CRLF-terminated wire format via [`RtspRequest::encode`]. The
/// headers we always set on production traffic (CSeq, User-Agent,
/// Session-if-present, Authorization-if-present) are added by the caller
/// via [`RtspRequest::header`] rather than baked in here, so this type
/// stays a pure data carrier.
#[derive(Debug, Clone)]
pub struct RtspRequest {
    pub method: RtspMethod,
    pub uri: String,
    pub version: RtspVersion,
    pub headers: HashMap<String, String>,
    pub body: Bytes,
}

/// An RTSP method we send. Bound to the subset we implement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RtspMethod {
    Options,
    Describe,
    Announce,
    Setup,
    Play,
    Record,
    Pause,
    Teardown,
    GetParameter,
}

/// Append `Name: value\r\n`, upper-casing the first character of each
/// dash-separated word of the name.
fn append_header_line(out: &mut Vec<u8>, name: &str, value: &str) {
    for (i, segment) in name.split('-').enumerate() {
        if i > 0 {
            out.push(b'-');
        }
        let mut chars = segment.chars();
        if let Some(c) = chars.next() {
            for ch in c.to_uppercase() {
                out.extend_from_slice(ch.to_string().as_bytes());
            }
            for ch in chars {
                out.extend_from_slice(ch.to_string().as_bytes());
            }
        }
    }
    out.extend_from_slice(b": ");
    out.extend_from_slice(value.as_bytes());
    out.extend_from_slice(b"\r\n");
}

impl RtspMethod {
    /// The method's token on the wire (and in the Digest `method:uri` hash).
    pub(crate) fn wire_token(self) -> &'static str {
        match self {
            RtspMethod::Options => "OPTIONS",
            RtspMethod::Describe => "DESCRIBE",
            RtspMethod::Announce => "ANNOUNCE",
            RtspMethod::Setup => "SETUP",
            RtspMethod::Play => "PLAY",
            RtspMethod::Record => "RECORD",
            RtspMethod::Pause => "PAUSE",
            RtspMethod::Teardown => "TEARDOWN",
            RtspMethod::GetParameter => "GET_PARAMETER",
        }
    }
}

/// An RTSP response we receive on the client side.
#[derive(Debug, Clone)]
pub struct RtspResponse {
    pub version: RtspVersion,
    pub status: u16,
    pub reason: String,
    pub headers: HashMap<String, String>,
    pub body: Bytes,
}

impl RtspRequest {
    pub fn new(method: RtspMethod, uri: impl Into<String>, version: RtspVersion) -> Self {
        Self {
            method,
            uri: uri.into(),
            version,
            headers: HashMap::new(),
            body: Bytes::new(),
        }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.insert(name.to_ascii_lowercase(), value.into());
        self
    }

    pub fn body(mut self, body: Bytes) -> Self {
        self.body = body;
        self
    }

    /// Validate every header name and value, then serialize to wire bytes.
    ///
    /// This is the injection-safe serialization path used by all real send
    /// sites in the client: it rejects any request-line URI or header
    /// name/value carrying CR, LF, NUL, or another ASCII control byte (see
    /// [`validate_header_field`]) before producing a single byte, so a
    /// malicious User-Agent / Authorization (built from caller credentials) /
    /// custom header / request URI can never smuggle a second header or a
    /// whole request onto the wire.
    ///
    /// The request URI is validated too — not just headers — because the
    /// SETUP/PLAY request-line URI can derive from a server-provided SDP
    /// control URL (`a=control:` in the DESCRIBE response). From a hostile
    /// server, a CRLF there would split the request line exactly
    /// like a header CRLF. This serializer is THE injection-safe path and is
    /// complete on its own — it does not rely on an upstream URL parser for
    /// the security property.
    ///
    /// # Errors
    ///
    /// - [`RtspError::InvalidHeader`] if the request URI, any header name, or
    ///   any header value contains a forbidden control byte. No bytes are
    ///   written in that case.
    pub(crate) fn encode_checked(&self) -> Result<Bytes, RtspError> {
        validate_header_field(&self.uri, "request URI contains a control byte")?;
        for (k, v) in &self.headers {
            validate_header_field(k, "header name contains a control byte")?;
            validate_header_field(v, "header value contains a control byte")?;
        }
        Ok(self.encode())
    }

    /// Serialize to bytes ready to write to the TCP stream.
    ///
    /// This is the raw, infallible serializer; it does *not* validate header
    /// names/values. Production send paths use the crate-internal
    /// `encode_checked`, which validates against header injection first. Prefer
    /// that on any path where a header value derives from caller/credential input.
    pub fn encode(&self) -> Bytes {
        let mut out = Vec::with_capacity(256 + self.body.len());
        out.extend_from_slice(self.method.wire_token().as_bytes());
        out.push(b' ');
        out.extend_from_slice(self.uri.as_bytes());
        out.push(b' ');
        out.extend_from_slice(self.version.wire_str().as_bytes());
        out.extend_from_slice(b"\r\n");
        for (k, v) in &self.headers {
            append_header_line(&mut out, k, v);
        }
        if !self.body.is_empty() && !self.headers.contains_key("content-length") {
            out.extend_from_slice(b"Content-Length: ");
            out.extend_from_slice(self.body.len().to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&self.body);
        Bytes::from(out)
    }
}

impl RtspResponse {
    /// Parse an RTSP response from a byte slice. Returns the parsed
    /// response plus the number of bytes consumed, or
    /// [`RtspError::BadResponse`] if the bytes don't form a complete
    /// well-formed response.
    ///
    /// Hand-rolled parser, scoped to the OPTIONS / DESCRIBE / SETUP /
    /// PLAY / PAUSE / TEARDOWN subset. If real-camera quirks surface,
    /// extend this parser.
    pub fn parse(input: &[u8]) -> Result<(Self, usize), RtspError> {
        // Find end of status line + headers (CRLFCRLF).
        let header_end =
            input
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or(RtspError::BadResponse {
                    detail: "no header terminator",
                })?;
        let header_text =
            std::str::from_utf8(&input[..header_end]).map_err(|_| RtspError::BadResponse {
                detail: "non-UTF8 headers",
            })?;
        let mut lines = header_lines(header_text);
        let status_line = lines.next().ok_or(RtspError::BadResponse {
            detail: "empty status line",
        })?;

        let mut parts = status_line.splitn(3, ' ');
        let version_str = parts.next().ok_or(RtspError::BadResponse {
            detail: "missing version",
        })?;
        let code_str = parts.next().ok_or(RtspError::BadResponse {
            detail: "missing status code",
        })?;
        let reason = parts.next().unwrap_or("").to_string();
        let version = match version_str {
            "RTSP/1.0" => RtspVersion::V1_0,
            "RTSP/2.0" => RtspVersion::V2_0,
            _ => {
                return Err(RtspError::BadResponse {
                    detail: "unrecognized RTSP version",
                });
            }
        };
        // Three digits, the first of them the class (RFC 2326 section 7.1.1,
        // `extension-code = 3DIGIT`): `0200` is no success.
        let status = match code_str.parse::<u16>() {
            Ok(status) if code_str.len() == 3 && (100..=599).contains(&status) => status,
            Ok(_) => {
                return Err(RtspError::BadResponse {
                    detail: "status code out of range",
                });
            }
            Err(_) => {
                return Err(RtspError::BadResponse {
                    detail: "non-numeric status code",
                });
            }
        };

        let headers = read_headers(lines).map_err(|detail| RtspError::BadResponse { detail })?;

        let content_length =
            parse_content_length(headers.get("content-length").map(String::as_str))
                .map_err(|detail| RtspError::BadResponse { detail })?;
        let body_start = header_end + 4;
        let body_end = body_start
            .checked_add(content_length)
            .ok_or(RtspError::BadResponse {
                detail: "Content-Length body offset overflow",
            })?;
        if input.len() < body_end {
            return Err(RtspError::BadResponse {
                detail: "truncated body (Content-Length larger than available)",
            });
        }
        let body = Bytes::copy_from_slice(&input[body_start..body_end]);
        Ok((
            Self {
                version,
                status,
                reason,
                headers,
                body,
            },
            body_end,
        ))
    }

    pub fn cseq(&self) -> Option<u32> {
        parse_digits(self.headers.get("cseq")?.trim())
    }

    pub fn session_id(&self) -> Option<&str> {
        let raw = self.headers.get("session")?;
        // Format: 12345678;timeout=60 — strip the ;timeout= suffix.
        Some(raw.split(';').next().unwrap().trim())
    }

    pub fn session_timeout_secs(&self) -> Option<u64> {
        let raw = self.headers.get("session")?;
        // The parameter's name in any case, with or without space around
        // its `=` (RFC 7826 section 20.2.3).
        for part in raw.split(';').skip(1) {
            if let Some((name, value)) = part.split_once('=')
                && name.trim().eq_ignore_ascii_case("timeout")
            {
                return parse_digits(value.trim());
            }
        }
        None
    }

    /// Serialize the response to wire bytes ready to write to the TCP
    /// stream. Mirrors [`RtspRequest::encode`] on the server side.
    ///
    /// Emits the status line, then headers (one per CRLF line, with the
    /// header name title-cased dash-segment-wise for cosmetic
    /// compatibility — RFC 7826 §5.1.1 declares headers case-insensitive
    /// but some IP cameras do not honor that), then a blank line, then
    /// the body (if any). Content-Length is *not* auto-injected: callers
    /// that emit a body (the DESCRIBE handler's SDP) set it themselves.
    pub fn encode(&self) -> Bytes {
        let mut buf = Vec::with_capacity(256 + self.body.len());
        // Status line.
        buf.extend_from_slice(self.version.wire_str().as_bytes());
        buf.push(b' ');
        buf.extend_from_slice(self.status.to_string().as_bytes());
        buf.push(b' ');
        buf.extend_from_slice(self.reason.as_bytes());
        buf.extend_from_slice(b"\r\n");
        // Headers.
        for (k, v) in &self.headers {
            append_header_line(&mut buf, k, v);
        }
        buf.extend_from_slice(b"\r\n");
        if !self.body.is_empty() {
            buf.extend_from_slice(&self.body);
        }
        Bytes::from(buf)
    }
}

impl RtspRequest {
    /// Parse an RTSP request from wire bytes. Returns the parsed request
    /// plus the number of bytes consumed (including any Content-Length
    /// body). Mirrors [`RtspResponse::parse`] on the server side.
    ///
    /// # Errors
    /// - [`RtspError::BadResponse`] (reused for request-side malformed
    ///   text; there is no separate `BadRequest` variant).
    pub fn parse(input: &[u8]) -> Result<(Self, usize), RtspError> {
        // 1. Find CRLFCRLF terminating headers.
        let header_end =
            input
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or(RtspError::BadResponse {
                    detail: "no CRLFCRLF terminating request headers",
                })?;
        let header_bytes = &input[..header_end];
        let header_text =
            std::str::from_utf8(header_bytes).map_err(|_| RtspError::BadResponse {
                detail: "non-UTF8 RTSP request",
            })?;
        // A control byte inside the request line or a header refuses the
        // whole request, so no handler echoes one into a reply.
        if request_head_holds_control_byte(header_text) {
            return Err(RtspError::BadResponse {
                detail: "control byte in the request line or a header",
            });
        }

        // 2. Parse request line: "METHOD URI VERSION".
        let mut lines = header_lines(header_text);
        let request_line = lines.next().ok_or(RtspError::BadResponse {
            detail: "empty request",
        })?;
        let mut parts = request_line.splitn(3, ' ');
        let method_str = parts.next().ok_or(RtspError::BadResponse {
            detail: "no method in request line",
        })?;
        let uri = parts
            .next()
            .ok_or(RtspError::BadResponse {
                detail: "no URI in request line",
            })?
            .to_string();
        let version_str = parts.next().ok_or(RtspError::BadResponse {
            detail: "no version in request line",
        })?;

        let method = match method_str {
            "OPTIONS" => RtspMethod::Options,
            "DESCRIBE" => RtspMethod::Describe,
            "ANNOUNCE" => RtspMethod::Announce,
            "SETUP" => RtspMethod::Setup,
            "PLAY" => RtspMethod::Play,
            "RECORD" => RtspMethod::Record,
            "PAUSE" => RtspMethod::Pause,
            "TEARDOWN" => RtspMethod::Teardown,
            "GET_PARAMETER" => RtspMethod::GetParameter,
            _ => {
                return Err(RtspError::BadResponse {
                    detail: "unsupported RTSP method",
                });
            }
        };
        let version = match version_str {
            "RTSP/1.0" => RtspVersion::V1_0,
            "RTSP/2.0" => RtspVersion::V2_0,
            _ => {
                return Err(RtspError::BadResponse {
                    detail: "unsupported RTSP version",
                });
            }
        };

        // 3. Parse headers.
        let headers = read_headers(lines).map_err(|detail| RtspError::BadResponse { detail })?;

        // 4. Read body per Content-Length, if any.
        //
        // Hard cap: RTSP requests from push-side clients have at most a small
        // SDP/SDP-offer body. Anything larger is either malformed or an attempt
        // to drive unbounded memory use (OOM DoS). An unparseable, oversized,
        // or duplicate Content-Length is rejected at parse time (not silently
        // coerced to 0, which would desync the framing) so the session loop can
        // send 413/400 and close without buffering.
        let content_length =
            parse_content_length(headers.get("content-length").map(String::as_str))
                .map_err(|detail| RtspError::BadResponse { detail })?;
        let body_start = header_end + 4;
        // Checked addition guards against a body offset wrapping usize.
        let body_end = body_start
            .checked_add(content_length)
            .ok_or(RtspError::BadResponse {
                detail: "Content-Length body offset overflow",
            })?;
        if input.len() < body_end {
            return Err(RtspError::BadResponse {
                detail: "truncated body",
            });
        }
        let body = Bytes::copy_from_slice(&input[body_start..body_end]);

        Ok((
            Self {
                method,
                uri,
                version,
                headers,
                body,
            },
            body_end,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Request and response serializers share one casing rule for header
    /// names: the first character of each dash segment is upper-cased.
    #[test]
    fn header_names_are_title_cased_per_dash_segment() {
        let names = ["cseq", "www-authenticate", "x-é-custom", "a--b", "rtp-info"];
        let mut req = RtspRequest::new(RtspMethod::Options, "rtsp://h/p", RtspVersion::V1_0);
        let mut resp = RtspResponse {
            version: RtspVersion::V1_0,
            status: 200,
            reason: "OK".into(),
            headers: HashMap::new(),
            body: Bytes::new(),
        };
        for n in names {
            req = req.header(n, "v");
            resp.headers.insert(n.into(), "v".into());
        }
        let expect = [
            "Cseq: v",
            "Www-Authenticate: v",
            "X-\u{c9}-Custom: v",
            "A--B: v",
            "Rtp-Info: v",
        ];
        for wire in [req.encode(), resp.encode()] {
            let text = String::from_utf8(wire.to_vec()).unwrap();
            let mut got: Vec<&str> = text
                .split("\r\n")
                .skip(1)
                .filter(|l| !l.is_empty())
                .collect();
            got.sort_unstable();
            let mut want = expect.to_vec();
            want.sort_unstable();
            assert_eq!(got, want);
        }
    }

    /// The framing classifier over one corpus; this table is the contract
    /// each caller keeps.
    #[test]
    fn framing_decisions_are_pinned() {
        let ok: &[u8] = b"RTSP/1.0 200 OK\r\nContent-Length: 3\r\n\r\nabc";
        let non_utf8: &[u8] = b"RTSP/1.0 200 OK\r\nX: \xff\r\n\r\n";
        let bad_cl: &[u8] = b"RTSP/1.0 200 OK\r\nContent-Length: nope\r\n\r\n";
        let mut long = b"RTSP/1.0 200 OK\r\nX: ".to_vec();
        long.resize(MAX_RTSP_MESSAGE_BYTES + 1, b'a');

        assert_eq!(
            rtsp_frame_decision(ok),
            RtspFraming::Complete {
                total_len: ok.len()
            }
        );
        assert_eq!(
            rtsp_frame_decision(&ok[..ok.len() - 1]),
            RtspFraming::NeedMore
        );
        assert_eq!(
            rtsp_frame_decision(non_utf8),
            RtspFraming::NonUtf8Headers {
                skip: non_utf8.len()
            }
        );
        assert!(matches!(
            rtsp_frame_decision(bad_cl),
            RtspFraming::BadContentLength(_)
        ));
        assert_eq!(rtsp_frame_decision(&long), RtspFraming::HeadersTooLong);
    }

    /// A header and a body that arrive one byte per read: every offset is
    /// tried once as the terminator's start and the header block is read
    /// once for its length, where a decision taken from scratch at every
    /// read costs the square of the header.
    #[test]
    fn the_scanner_searches_each_header_byte_a_bounded_number_of_times() {
        let mut msg = b"RTSP/1.0 200 OK\r\nContent-Length: 300\r\nX-Pad: ".to_vec();
        msg.resize(60_000, b'v');
        msg.extend_from_slice(b"\r\n\r\n");
        msg.extend(std::iter::repeat_n(b'b', 300));
        let before = scanned::bytes();
        let mut scanner = RtspFrameScanner::default();
        for end in 1..msg.len() {
            assert_eq!(scanner.decide(&msg[..end]), RtspFraming::NeedMore, "{end}");
        }
        assert_eq!(
            scanner.decide(&msg),
            RtspFraming::Complete {
                total_len: msg.len()
            }
        );
        let scanned = scanned::bytes() - before;
        assert!(scanned <= 2 * msg.len() as u64, "{scanned}");
    }

    /// One scanner shown a buffer piece by piece decides every prefix as
    /// the one-shot decision does, a refusal included: a refusal is judged
    /// again at each call, never kept. The last `tail` bytes of each input
    /// arrive in pieces of 1, 3, 7 and 4 096 bytes.
    #[test]
    fn the_scanner_agrees_with_the_one_shot_decision_for_every_split() {
        fn header_block(len: usize) -> Vec<u8> {
            let mut h = b"RTSP/1.0 200 OK\r\nX: ".to_vec();
            h.resize(len, b'a');
            h
        }
        fn terminated(len: usize) -> Vec<u8> {
            let mut h = header_block(len);
            h.extend_from_slice(b"\r\n\r\nRTSP/1.0 200 OK\r\n\r\n");
            h
        }
        let cap = MAX_RTSP_MESSAGE_BYTES;
        let corpus: Vec<(&str, Vec<u8>, usize)> = vec![
            (
                "complete",
                b"RTSP/1.0 200 OK\r\nContent-Length: 3\r\n\r\nabc".to_vec(),
                usize::MAX,
            ),
            (
                "one byte short",
                b"RTSP/1.0 200 OK\r\nContent-Length: 3\r\n\r\nab".to_vec(),
                usize::MAX,
            ),
            (
                "no body",
                b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n".to_vec(),
                usize::MAX,
            ),
            (
                "two messages",
                b"RTSP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nokRTSP/1.0 200 OK\r\n\r\n".to_vec(),
                usize::MAX,
            ),
            (
                "a terminator in the body",
                b"RTSP/1.0 200 OK\r\nContent-Length: 6\r\n\r\n\r\n\r\nab".to_vec(),
                usize::MAX,
            ),
            (
                "carriage returns before the terminator",
                b"RTSP/1.0 200 OK\r\r\n\r\r\n\r\n\r\n".to_vec(),
                usize::MAX,
            ),
            (
                "non-UTF-8",
                b"RTSP/1.0 200 OK\r\nX: \xff\r\n\r\ntail".to_vec(),
                usize::MAX,
            ),
            (
                "bad Content-Length",
                b"RTSP/1.0 200 OK\r\nContent-Length: nope\r\n\r\ntail".to_vec(),
                usize::MAX,
            ),
            (
                "duplicate Content-Length",
                b"RTSP/1.0 200 OK\r\nContent-Length: 3\r\nContent-Length: 3\r\n\r\nabc".to_vec(),
                usize::MAX,
            ),
            (
                "Content-Length over the body cap",
                b"RTSP/1.0 200 OK\r\nContent-Length: 1048577\r\n\r\nabc".to_vec(),
                usize::MAX,
            ),
            ("over the cap, unterminated", header_block(cap + 9), 16),
            ("over the cap, terminated", terminated(cap + 1), 40),
            // Whole, these three are complete; byte by byte their
            // unterminated prefix is past the cap first.
            ("a header block of the cap's length", terminated(cap), 40),
            ("one byte under the cap", terminated(cap - 1), 40),
            ("two bytes under the cap", terminated(cap - 2), 40),
        ];
        for (name, input, tail) in &corpus {
            let start = input.len().saturating_sub(*tail);
            for piece in [1, 3, 7, 4096] {
                let mut scanner = RtspFrameScanner::default();
                let mut end = start;
                loop {
                    assert_eq!(
                        scanner.decide(&input[..end]),
                        rtsp_frame_decision(&input[..end]),
                        "{name}: {end} of {} bytes in pieces of {piece}",
                        input.len()
                    );
                    if end == input.len() {
                        break;
                    }
                    end = (end + piece).min(input.len());
                }
            }
        }
        // The rows above do reach a refusal that later bytes lift.
        let lifted = terminated(cap - 1);
        assert_eq!(
            rtsp_frame_decision(&lifted[..cap + 1]),
            RtspFraming::HeadersTooLong
        );
        assert!(matches!(
            rtsp_frame_decision(&lifted),
            RtspFraming::Complete { .. }
        ));
    }

    /// The header ceiling holds whether or not the terminator has arrived:
    /// a header block that ends in CRLFCRLF past 64 KiB is refused like an
    /// unterminated one; a block of exactly 64 KiB plus its terminator
    /// frames.
    #[test]
    fn the_header_ceiling_applies_to_a_terminated_header_block() {
        let mut over = b"OPTIONS rtsp://h/ RTSP/1.0\r\nX: ".to_vec();
        over.resize(MAX_RTSP_MESSAGE_BYTES + 1, b'a');
        over.extend_from_slice(b"\r\n\r\n");
        assert_eq!(rtsp_frame_decision(&over), RtspFraming::HeadersTooLong);

        let mut at = b"OPTIONS rtsp://h/ RTSP/1.0\r\nX: ".to_vec();
        at.resize(MAX_RTSP_MESSAGE_BYTES, b'a');
        at.extend_from_slice(b"\r\n\r\n");
        assert_eq!(
            rtsp_frame_decision(&at),
            RtspFraming::Complete {
                total_len: at.len()
            }
        );
    }

    #[test]
    fn encode_options_request() {
        let req = RtspRequest::new(RtspMethod::Options, "rtsp://cam/h264", RtspVersion::V1_0)
            .header("cseq", "1")
            .header("user-agent", "tst-rtp/0.1");
        let bytes = req.encode();
        let s = std::str::from_utf8(&bytes).unwrap();
        assert!(s.starts_with("OPTIONS rtsp://cam/h264 RTSP/1.0\r\n"));
        assert!(s.contains("Cseq: 1\r\n") || s.contains("CSeq: 1\r\n"));
        assert!(s.ends_with("\r\n\r\n"));
    }

    #[test]
    fn parse_200_options_response() {
        let raw = b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nPublic: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN\r\n\r\n";
        let (resp, consumed) = RtspResponse::parse(raw).unwrap();
        assert_eq!(consumed, raw.len());
        assert_eq!(resp.status, 200);
        assert_eq!(resp.reason, "OK");
        assert_eq!(resp.version, RtspVersion::V1_0);
        assert_eq!(resp.cseq(), Some(1));
        assert_eq!(
            resp.headers.get("public").unwrap(),
            "OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN"
        );
    }

    #[test]
    fn parse_session_id_and_timeout() {
        let raw = b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: 12345678;timeout=60\r\n\r\n";
        let (resp, _) = RtspResponse::parse(raw).unwrap();
        assert_eq!(resp.session_id(), Some("12345678"));
        assert_eq!(resp.session_timeout_secs(), Some(60));
    }

    #[test]
    fn parse_response_with_body() {
        let body = b"v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=test\r\n";
        let mut raw = format!(
            "RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        raw.extend_from_slice(body);
        let (resp, consumed) = RtspResponse::parse(&raw).unwrap();
        assert_eq!(consumed, raw.len());
        assert_eq!(resp.body.as_ref(), body);
    }

    #[test]
    fn parse_truncated_body_errors() {
        let raw = b"RTSP/1.0 200 OK\r\nContent-Length: 100\r\n\r\nshort";
        let e = RtspResponse::parse(raw).unwrap_err();
        assert!(matches!(e, RtspError::BadResponse { .. }));
    }

    #[test]
    fn parse_rejects_unknown_version() {
        let raw = b"RTSP/3.0 200 OK\r\nCSeq: 1\r\n\r\n";
        let e = RtspResponse::parse(raw).unwrap_err();
        assert!(matches!(e, RtspError::BadResponse { .. }));
    }

    // --- Folded headers (RFC 2326 section 15.1 `LWS`, RFC 7826 section 20.1) ---

    /// The header text of `raw`: everything before its `CRLFCRLF`.
    fn header_text(raw: &[u8]) -> &str {
        let end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        std::str::from_utf8(&raw[..end]).unwrap()
    }

    /// RFC 7826 section 20.1: "RTSP header values can be folded onto
    /// multiple lines if the continuation line begins with a space or
    /// horizontal tab. All linear whitespace, including folding, has the
    /// same semantics as SP."
    #[test]
    fn folded_header_is_unfolded_by_parser_and_scanner_alike() {
        let raw: &[u8] = b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nPublic: OPTIONS,\r\n DESCRIBE,\r\n\t \tSETUP\r\nContent-Length:\r\n\t2\r\n\r\nok";
        let (resp, consumed) = RtspResponse::parse(raw).unwrap();
        assert_eq!(resp.headers["public"], "OPTIONS, DESCRIBE, SETUP");
        assert_eq!(resp.cseq(), Some(3));
        assert_eq!(&resp.body[..], b"ok");
        assert_eq!(consumed, raw.len());
        assert_eq!(
            rtsp_frame_decision(raw),
            RtspFraming::Complete {
                total_len: raw.len()
            }
        );
    }

    /// A line that starts with a space or a tab belongs to the header
    /// before it, whatever it looks like: no reader takes a `Content-Length`
    /// from it, so the framer and the parsers cannot be made to disagree on
    /// where the message ends.
    #[test]
    fn a_fold_cannot_hide_a_second_content_length() {
        for (headers, body_len) in [
            ("X: a\r\n Content-Length: 5", 0),
            ("X: a\r\n\tContent-Length: 5", 0),
            ("Content-Length: 2\r\nX: a\r\n Content-Length: 5", 2),
            ("X: a\r\n Content-Length: 5\r\nContent-Length: 2", 2),
        ] {
            let folded_x = "a Content-Length: 5";
            let reply = format!("RTSP/1.0 200 OK\r\nCSeq: 1\r\n{headers}\r\n\r\nHELLO");
            let request =
                format!("OPTIONS rtsp://h/ RTSP/1.0\r\nCSeq: 1\r\n{headers}\r\n\r\nHELLO");
            let total_len = reply.len() - 5 + body_len;
            assert_eq!(
                content_length_from_header_text(header_text(reply.as_bytes())),
                Ok(body_len),
                "{headers:?}"
            );
            assert_eq!(
                rtsp_frame_decision(reply.as_bytes()),
                RtspFraming::Complete { total_len },
                "{headers:?}"
            );
            let (resp, consumed) = RtspResponse::parse(reply.as_bytes()).unwrap();
            assert_eq!(resp.headers["x"], folded_x, "{headers:?}");
            assert_eq!((consumed, resp.body.len()), (total_len, body_len));
            let (req, consumed) = RtspRequest::parse(request.as_bytes()).unwrap();
            assert_eq!(req.headers["x"], folded_x, "{headers:?}");
            assert_eq!(
                (consumed, req.body.len()),
                (request.len() - 5 + body_len, body_len)
            );
        }
    }

    #[test]
    fn a_folded_content_length_is_read_alike_by_the_framer_and_both_parsers() {
        for folded in ["Content-Length:\r\n\t2", "Content-Length: \r\n 2\r\n "] {
            let reply = format!("RTSP/1.0 200 OK\r\nCSeq: 1\r\n{folded}\r\n\r\nokNEXT");
            let request =
                format!("ANNOUNCE rtsp://h/ RTSP/1.0\r\nCSeq: 1\r\n{folded}\r\n\r\nokNEXT");
            assert_eq!(
                content_length_from_header_text(header_text(reply.as_bytes())),
                Ok(2)
            );
            for (raw, parsed) in [
                (
                    &reply,
                    RtspResponse::parse(reply.as_bytes()).map(|(r, n)| (r.body, n)),
                ),
                (
                    &request,
                    RtspRequest::parse(request.as_bytes()).map(|(r, n)| (r.body, n)),
                ),
            ] {
                let total_len = raw.len() - 4;
                assert_eq!(
                    rtsp_frame_decision(raw.as_bytes()),
                    RtspFraming::Complete { total_len },
                    "{folded:?}"
                );
                let (body, consumed) = parsed.unwrap();
                assert_eq!((&body[..], consumed), (&b"ok"[..], total_len), "{folded:?}");
            }
        }
        // A folded duplicate is still a duplicate, for all three.
        let twice: &[u8] =
            b"RTSP/1.0 200 OK\r\nContent-Length: 2\r\nContent-Length:\r\n 2\r\n\r\nok";
        assert_eq!(
            rtsp_frame_decision(twice),
            RtspFraming::BadContentLength("duplicate Content-Length header")
        );
        assert!(RtspResponse::parse(twice).is_err());
    }

    /// The start line cannot be continued: a line that starts with a space
    /// or a tab right after it is no header and no part of the start line.
    /// Both parsers refuse the message, and the framer takes no
    /// `Content-Length` from such a line.
    #[test]
    fn a_continuation_as_the_first_header_line_stays_malformed() {
        for first in [
            "\tDESCRIBE",
            " and more",
            " X: y",
            "\tContent-Length: 5",
            " X: y\r\n z",
        ] {
            let reply = format!("RTSP/1.0 200 OK\r\n{first}\r\nCSeq: 1\r\n\r\nHELLO");
            let request = format!("OPTIONS rtsp://h/ RTSP/1.0\r\n{first}\r\nCSeq: 1\r\n\r\nHELLO");
            assert!(
                matches!(
                    RtspResponse::parse(reply.as_bytes()),
                    Err(RtspError::BadResponse {
                        detail: "malformed header line"
                    })
                ),
                "{first:?}"
            );
            assert!(
                matches!(
                    RtspRequest::parse(request.as_bytes()),
                    Err(RtspError::BadResponse {
                        detail: "malformed header line"
                    })
                ),
                "{first:?}"
            );
            assert_eq!(
                rtsp_frame_decision(reply.as_bytes()),
                RtspFraming::Complete {
                    total_len: reply.len() - 5
                },
                "{first:?}"
            );
        }
    }

    /// RFC 2326 section 7.1.1 and RFC 7826 section 20.2.2: a status code is
    /// three digits (`extension-code = 3DIGIT`), its first digit the class,
    /// 1 to 5.
    #[test]
    fn status_code_outside_100_to_599_is_rejected() {
        for code in ["42", "600", "1000", "099", "0200", "999", "00200"] {
            let raw = format!("RTSP/1.0 {code} OK\r\nCSeq: 1\r\n\r\n");
            assert!(
                matches!(
                    RtspResponse::parse(raw.as_bytes()),
                    Err(RtspError::BadResponse {
                        detail: "status code out of range"
                    })
                ),
                "{code}"
            );
        }
        for code in ["+200", "2 0", "", "20x", "\u{0662}00"] {
            let raw = format!("RTSP/1.0 {code} OK\r\nCSeq: 1\r\n\r\n");
            assert!(RtspResponse::parse(raw.as_bytes()).is_err(), "{code:?}");
        }
        for code in [100u16, 200, 404, 454, 599] {
            let raw = format!("RTSP/1.0 {code} OK\r\nCSeq: 1\r\n\r\n");
            assert_eq!(RtspResponse::parse(raw.as_bytes()).unwrap().0.status, code);
        }
    }

    /// RFC 2326 section 12.37: `Session = "Session" ":" session-id
    /// [ ";" "timeout" "=" delta-seconds ]`; a quoted string of the grammar
    /// is case-insensitive, and RFC 7826 section 20.2.3 allows whitespace
    /// around its `;` and `=`.
    #[test]
    fn session_timeout_parameter_is_case_and_space_tolerant() {
        for session in [
            "abc;timeout=10",
            "abc;Timeout=10",
            "abc; timeout = 10",
            "abc;TIMEOUT=10;x=y",
            "abc ;x=y;\ttimeout\t=\t10",
        ] {
            let raw = format!("RTSP/1.0 200 OK\r\nCSeq: 1\r\nSession: {session}\r\n\r\n");
            let (resp, _) = RtspResponse::parse(raw.as_bytes()).unwrap();
            assert_eq!(resp.session_timeout_secs(), Some(10), "{session:?}");
            assert_eq!(resp.session_id(), Some("abc"), "{session:?}");
        }
        for session in [
            "abc",
            "abc;timeout",
            "abc;timeout=",
            "abc;timeouts=10",
            "abc;x=timeout=10",
        ] {
            let raw = format!("RTSP/1.0 200 OK\r\nCSeq: 1\r\nSession: {session}\r\n\r\n");
            let (resp, _) = RtspResponse::parse(raw.as_bytes()).unwrap();
            assert_eq!(resp.session_timeout_secs(), None, "{session:?}");
        }
    }

    /// `CSeq` and the `Session` timeout are digits alone (RFC 7826 section
    /// 20.2.3: `cseq-nr = 1*9DIGIT`, `delta-seconds = 1*19DIGIT`): a sign,
    /// as `str::parse` would take, is no value.
    #[test]
    fn the_reply_cseq_and_session_timeout_are_digits_only() {
        let reply = |headers: &str| {
            let raw = format!("RTSP/1.0 200 OK\r\n{headers}\r\n\r\n");
            RtspResponse::parse(raw.as_bytes()).unwrap().0
        };
        assert_eq!(reply("CSeq: 7").cseq(), Some(7));
        assert_eq!(reply("CSeq: 007").cseq(), Some(7));
        for cseq in ["+7", "-7", "7x", "", "4294967296"] {
            assert_eq!(reply(&format!("CSeq: {cseq}")).cseq(), None, "{cseq:?}");
        }
        assert_eq!(
            reply("CSeq: 1\r\nSession: abc;timeout=10").session_timeout_secs(),
            Some(10)
        );
        for timeout in ["+10", "-10", " +10", "1e3", ""] {
            let r = reply(&format!("CSeq: 1\r\nSession: abc;timeout={timeout}"));
            assert_eq!(r.session_timeout_secs(), None, "{timeout:?}");
        }
    }

    /// The first `CSeq` header decides, and only a value of digits alone
    /// is handed out.
    #[test]
    fn first_clean_cseq_reads_only_digits() {
        let cseq = |headers: &str| first_clean_cseq(&format!("OPTIONS * RTSP/1.0\r\n{headers}"));
        assert_eq!(cseq("CSeq: 7").as_deref(), Some("7"));
        assert_eq!(cseq("X: y\r\ncseq:0042 ").as_deref(), Some("0042"));
        assert_eq!(cseq("CSeq:\r\n 7").as_deref(), Some("7"));
        for dirty in [
            "CSeq: 9x",
            "CSeq: +9",
            "CSeq: 9 9",
            "CSeq: 9\r\n 9",
            "CSeq:",
            "X: y",
            "",
            // The first `CSeq` header decides, clean or not.
            "CSeq: 9x\r\nCSeq: 7",
            // Part of the header before it, not a `CSeq`.
            "X: y\r\n CSeq: 7",
        ] {
            assert_eq!(cseq(dirty), None, "{dirty:?}");
        }
        assert_eq!(cseq("CSeq: 7\r\nCSeq: 8").as_deref(), Some("7"));
        // The start line is no header.
        assert_eq!(first_clean_cseq("CSeq: 7"), None);
    }

    // --- Strict Content-Length (adversarial) ---

    #[test]
    fn parse_rejects_unparseable_content_length() {
        // A non-numeric Content-Length must NOT silently become a 0-length
        // body (request-smuggling / desync); it must error.
        let raw = b"RTSP/1.0 200 OK\r\nContent-Length: nope\r\n\r\n";
        let e = RtspResponse::parse(raw).unwrap_err();
        assert!(matches!(e, RtspError::BadResponse { .. }));
    }

    #[test]
    fn parse_rejects_oversized_content_length() {
        // u64::MAX overflows usize parse on 32-bit and exceeds the cap on
        // 64-bit; either way must error, never wrap to 0.
        let raw = b"RTSP/1.0 200 OK\r\nContent-Length: 18446744073709551615\r\n\r\n";
        let e = RtspResponse::parse(raw).unwrap_err();
        assert!(matches!(e, RtspError::BadResponse { .. }));
    }

    #[test]
    fn parse_rejects_content_length_over_cap() {
        let raw = format!(
            "RTSP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_RTSP_BODY_BYTES + 1
        )
        .into_bytes();
        let e = RtspResponse::parse(&raw).unwrap_err();
        assert!(matches!(e, RtspError::BadResponse { .. }));
    }

    #[test]
    fn parse_rejects_duplicate_content_length() {
        // Two Content-Length headers — classic smuggling vector. Must error,
        // not last-wins into a HashMap.
        let raw = b"RTSP/1.0 200 OK\r\nContent-Length: 5\r\nContent-Length: 0\r\n\r\nHELLO";
        let e = RtspResponse::parse(raw).unwrap_err();
        assert!(matches!(e, RtspError::BadResponse { .. }));
    }

    /// A 401 whose `WWW-Authenticate` arrives as two header lines
    /// (Digest first, Basic second — RFC 7235 §4.1) must not collapse to
    /// the LAST line. With a last-wins `HashMap` insert only the Basic
    /// line would survive and `build_authorization` would put
    /// `user:password` on the wire base64-encoded.
    #[test]
    fn two_line_www_authenticate_keeps_digest() {
        use crate::rtsp::auth::build_authorization;
        use secrecy::SecretString;

        let raw = b"RTSP/1.0 401 Unauthorized\r\n\
                    CSeq: 2\r\n\
                    WWW-Authenticate: Digest realm=\"r\", nonce=\"n\"\r\n\
                    WWW-Authenticate: Basic realm=\"r\"\r\n\
                    \r\n";
        let (resp, _) = RtspResponse::parse(raw).unwrap();
        let www = resp
            .headers
            .get("www-authenticate")
            .expect("header present");
        assert_eq!(www, "Digest realm=\"r\", nonce=\"n\", Basic realm=\"r\"");
        let header = build_authorization(
            RtspMethod::Describe,
            "rtsp://cam/x",
            www,
            "u",
            &SecretString::new("p".into()),
            1,
            crate::rtsp::auth::AuthSchemes::Automatic,
            Some(&[7; 16]),
            b"",
        )
        .unwrap();
        assert!(
            header.starts_with("Digest "),
            "expected Digest, got {header:?}"
        );
    }

    /// The joined value must still yield Digest when Basic is listed FIRST:
    /// `parse_challenges` has to recognise `Digest realm=…` as a new scheme,
    /// not as a parameter named `Digest realm` of the Basic challenge.
    #[test]
    fn two_line_www_authenticate_basic_first_still_prefers_digest() {
        use crate::rtsp::auth::build_authorization;
        use secrecy::SecretString;

        let raw = b"RTSP/1.0 401 Unauthorized\r\n\
                    CSeq: 2\r\n\
                    WWW-Authenticate: Basic realm=\"r\"\r\n\
                    WWW-Authenticate: Digest realm=\"r\", nonce=\"n\"\r\n\
                    \r\n";
        let (resp, _) = RtspResponse::parse(raw).unwrap();
        let www = resp.headers.get("www-authenticate").unwrap();
        let header = build_authorization(
            RtspMethod::Describe,
            "rtsp://cam/x",
            www,
            "u",
            &SecretString::new("p".into()),
            1,
            crate::rtsp::auth::AuthSchemes::Automatic,
            Some(&[7; 16]),
            b"",
        )
        .unwrap();
        assert!(
            header.starts_with("Digest "),
            "expected Digest, got {header:?}"
        );
    }

    /// `Session` is single-valued (RFC 7826 §18.49): a repeated `Session:`
    /// would otherwise join into an id no server issued.
    #[test]
    fn parse_rejects_duplicate_session() {
        let raw = b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: abc\r\nSession: def\r\n\r\n";
        let e = RtspResponse::parse(raw).unwrap_err();
        assert!(
            matches!(
                e,
                RtspError::BadResponse {
                    detail: "duplicate Session header"
                }
            ),
            "got {e:?}"
        );
    }

    // Every `rtsp_frame_decision` caller reads the body length through
    // `content_length_from_header_text`. Lock its behavior across every
    // branch here, on header text that starts with its start line as the
    // framer passes it.
    #[test]
    fn content_length_from_header_text_strict() {
        let cl = |headers: &str| {
            content_length_from_header_text(&format!("RTSP/1.0 200 OK\r\n{headers}"))
        };
        assert_eq!(cl("CSeq: 1").unwrap(), 0);
        assert_eq!(cl("Content-Length: 5").unwrap(), 5);
        // Case-insensitive header name.
        assert_eq!(cl("content-length: 7").unwrap(), 7);
        assert!(cl("Content-Length: nope").is_err());
        assert!(cl("Content-Length: 18446744073709551615").is_err());
        assert!(cl(&format!("Content-Length: {}", MAX_RTSP_BODY_BYTES + 1)).is_err());
        assert!(cl("Content-Length: 5\r\nContent-Length: 0").is_err());
    }

    /// The start line is no header, whatever it reads like: a first line
    /// `Content-Length: 5` declares no body, as neither parser reads a
    /// header from it. The framer the server's read loop and the client
    /// share ends such a message at its blank line.
    #[test]
    fn a_start_line_that_reads_as_content_length_declares_no_body() {
        for first in [
            "Content-Length: 5",
            "content-length:5",
            "Content-Length: nope",
        ] {
            let head = format!("{first}\r\nCSeq: 1");
            assert_eq!(content_length_from_header_text(&head), Ok(0), "{first:?}");
            let raw = format!("{head}\r\n\r\nABCDERTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n");
            assert_eq!(
                rtsp_frame_decision(raw.as_bytes()),
                RtspFraming::Complete {
                    total_len: head.len() + 4
                },
                "{first:?}"
            );
            assert!(RtspResponse::parse(raw.as_bytes()).is_err(), "{first:?}");
            assert!(RtspRequest::parse(raw.as_bytes()).is_err(), "{first:?}");
        }
        // A header behind it is still read.
        assert_eq!(
            content_length_from_header_text("Content-Length: 5\r\nContent-Length: 2"),
            Ok(2)
        );
    }

    /// The scanner must tokenize on `\r\n` exactly like the
    /// HashMap parsers — a bare-`\n`-delimited `Content-Length` is NOT a header
    /// line, so it must NOT be picked up (otherwise scanner-vs-HashMap-parser
    /// disagree → parser-differential smuggle seed).
    #[test]
    fn content_length_scanner_ignores_bare_lf_delimited_header() {
        // "X: a\nContent-Length: 5" is a SINGLE \r\n-line whose value happens to
        // contain a `\n`; the embedded "Content-Length: 5" is part of the X
        // value, not its own header. The HashMap parser sees header `x` only.
        let header_text = "RTSP/1.0 200 OK\r\nX: a\nContent-Length: 5";
        assert_eq!(
            content_length_from_header_text(header_text).unwrap(),
            0,
            "bare-LF-delimited Content-Length must not be treated as a header"
        );
        // Confirm the HashMap parser agrees (no content-length header present).
        let raw = b"RTSP/1.0 200 OK\r\nX: a\nContent-Length: 5\r\n\r\n";
        let (resp, _) = RtspResponse::parse(raw).unwrap();
        assert!(!resp.headers.contains_key("content-length"));
    }

    /// Content-Length is RFC 7826 `1*DIGIT`; a leading `+`
    /// (which `usize::from_str` would accept) must be rejected.
    #[test]
    fn content_length_rejects_leading_plus() {
        assert!(parse_content_length(Some("+5")).is_err());
        assert!(content_length_from_header_text("RTSP/1.0 200 OK\r\nContent-Length: +5").is_err());
        let raw = b"RTSP/1.0 200 OK\r\nContent-Length: +5\r\n\r\n";
        assert!(RtspResponse::parse(raw).is_err());
        let req = b"SETUP rtsp://x/y RTSP/1.0\r\nCSeq: 2\r\nContent-Length: +5\r\n\r\n";
        assert!(RtspRequest::parse(req).is_err());
    }

    // --- Reject CR/LF/NUL/control bytes in header names and values
    // (RTSP header/request injection — the "User-Agent CRLF injection") ---

    /// A header VALUE carrying a CRLF + an injected header must be rejected
    /// by the checked encode path, NOT serialized verbatim (which would
    /// smuggle an attacker-chosen `Authorization:` line onto the wire).
    #[test]
    fn encode_checked_rejects_crlf_in_value() {
        let req = RtspRequest::new(RtspMethod::Options, "rtsp://cam/h264", RtspVersion::V1_0)
            .header("cseq", "1")
            .header("user-agent", "ok\r\nAuthorization: Basic injected");
        let e = req.encode_checked().unwrap_err();
        assert!(matches!(e, RtspError::InvalidHeader { .. }));
    }

    /// A bare CR or bare LF (not a full CRLF) is equally an injection — a
    /// lone `\n` ends a header line on most servers. Reject both.
    #[test]
    fn encode_checked_rejects_bare_cr_and_lf() {
        for bad in ["ok\rx", "ok\nx"] {
            let req = RtspRequest::new(RtspMethod::Options, "rtsp://cam", RtspVersion::V1_0)
                .header("user-agent", bad);
            assert!(
                matches!(req.encode_checked(), Err(RtspError::InvalidHeader { .. })),
                "bare control byte in {bad:?} must be rejected"
            );
        }
    }

    /// A NUL or other ASCII control byte in a value is rejected (defense in
    /// depth; some intermediaries truncate at NUL).
    #[test]
    fn encode_checked_rejects_nul_and_control_in_value() {
        for bad in ["ok\0x", "ok\x07x", "ok\tx"] {
            let req = RtspRequest::new(RtspMethod::Options, "rtsp://cam", RtspVersion::V1_0)
                .header("user-agent", bad);
            assert!(
                matches!(req.encode_checked(), Err(RtspError::InvalidHeader { .. })),
                "control byte in {bad:?} must be rejected"
            );
        }
    }

    /// The injection can also ride on the Authorization header (built from
    /// caller-supplied username/realm/password) — same central check covers it.
    #[test]
    fn encode_checked_rejects_crlf_in_authorization_value() {
        let req = RtspRequest::new(RtspMethod::Describe, "rtsp://cam", RtspVersion::V1_0)
            .header("cseq", "2")
            .header("authorization", "Basic abc\r\nX-Evil: 1");
        assert!(matches!(
            req.encode_checked(),
            Err(RtspError::InvalidHeader { .. })
        ));
    }

    /// A control byte in the header NAME is rejected too (a custom-header
    /// caller could otherwise inject via the name side).
    #[test]
    fn encode_checked_rejects_control_in_name() {
        let req = RtspRequest::new(RtspMethod::Options, "rtsp://cam", RtspVersion::V1_0)
            .header("x-bad\r\nevil", "1");
        assert!(matches!(
            req.encode_checked(),
            Err(RtspError::InvalidHeader { .. })
        ));
    }

    /// Raw-wire assertion: the encoded bytes of a request whose User-Agent
    /// carries an injected CRLF must NOT contain the attacker's header. The
    /// checked path errors (nothing reaches the wire); confirm explicitly.
    #[test]
    fn encode_checked_no_injected_crlf_on_wire() {
        let req = RtspRequest::new(RtspMethod::Options, "rtsp://cam", RtspVersion::V1_0)
            .header("cseq", "1")
            .header("user-agent", "ok\r\nAuthorization: Basic injected");
        // The checked encoder must refuse to produce any bytes.
        assert!(req.encode_checked().is_err());
    }

    /// The request-line URI is validated too: a CR/LF in the URI splits the
    /// request line exactly like a header CRLF. The SETUP/PLAY URI can derive
    /// from a server-provided SDP control URL (`a=control:`), so a malicious
    /// server could inject here. The checked encoder must reject it before
    /// producing any bytes.
    #[test]
    fn encode_checked_rejects_crlf_in_request_uri() {
        let req = RtspRequest::new(
            RtspMethod::Setup,
            "rtsp://cam/track1\r\nEvil: injected",
            RtspVersion::V1_0,
        )
        .header("cseq", "2");
        let e = req.encode_checked().unwrap_err();
        assert!(matches!(e, RtspError::InvalidHeader { .. }));
        // Raw-wire: the checked encoder produces NO bytes — no split request line.
        assert!(req.encode_checked().is_err());
    }

    /// Realistic vector: a server-provided SDP control URL carrying a CRLF,
    /// after the client substitutes it as the SETUP request-line URI, is
    /// rejected before any SETUP byte is sent. This mirrors the substitution
    /// `RtspSession::setup` performs (an absolute `rtsp://` control URL is used
    /// verbatim as the request URI).
    #[test]
    fn encode_checked_rejects_malicious_sdp_control_url() {
        // Stand in for `media.control = Some("rtsp://cam/evil\r\n...")` flowing
        // into `setup_uri` and then into the SETUP request line.
        let malicious_control_url = "rtsp://cam/track1\r\nAuthorization: Basic injected";
        let req = RtspRequest::new(
            RtspMethod::Setup,
            malicious_control_url.to_string(),
            RtspVersion::V1_0,
        )
        .header("cseq", "3")
        .header("user-agent", "tst-rtp/0.1");
        assert!(matches!(
            req.encode_checked(),
            Err(RtspError::InvalidHeader { .. })
        ));
    }

    /// A clean request still encodes fine through the checked path (no false
    /// positives on normal traffic with SP/HT-free single-line values).
    #[test]
    fn encode_checked_accepts_clean_request() {
        let req = RtspRequest::new(RtspMethod::Options, "rtsp://cam/h264", RtspVersion::V1_0)
            .header("cseq", "1")
            .header("user-agent", "tst-rtp/0.1")
            .header("transport", "RTP/AVP/TCP;unicast;interleaved=0-1");
        let bytes = req.encode_checked().expect("clean request must encode");
        let s = std::str::from_utf8(&bytes).unwrap();
        assert!(s.contains("User-Agent: tst-rtp/0.1\r\n"));
    }
}

#[cfg(test)]
mod request_parse_tests {
    use super::*;

    #[test]
    fn parse_options_request() {
        let raw = b"OPTIONS rtsp://server/live RTSP/1.0\r\n\
                    CSeq: 1\r\n\
                    User-Agent: test\r\n\
                    \r\n";
        let (req, n) = RtspRequest::parse(raw).unwrap();
        assert_eq!(req.method, RtspMethod::Options);
        assert_eq!(req.uri, "rtsp://server/live");
        assert_eq!(req.headers.get("cseq").map(String::as_str), Some("1"));
        assert_eq!(n, raw.len());
    }

    #[test]
    fn parse_describe_request_no_body() {
        let raw = b"DESCRIBE rtsp://x/y RTSP/2.0\r\nCSeq: 5\r\n\r\n";
        let (req, n) = RtspRequest::parse(raw).unwrap();
        assert_eq!(req.method, RtspMethod::Describe);
        assert_eq!(req.version, RtspVersion::V2_0);
        assert_eq!(n, raw.len());
    }

    /// RFC 2326 section 15.1, RFC 7826 section 20.1: header text is `TEXT`
    /// and `LWS`, `TEXT` any octet but a control character (0x00 to 0x1F,
    /// 0x7F). A control byte other than HT in the request line or in a
    /// header line, a CR or an LF that ends no line included, refuses the
    /// request, and so does the header reader of a server's request.
    #[test]
    fn a_control_byte_inside_a_request_head_refuses_the_request() {
        let controls = (0u8..0x20).filter(|&b| b != b'\t').chain([0x7f]);
        for c in controls.map(char::from) {
            for (head, place) in [
                (
                    format!("DESCRIBE rtsp://h/live{c}x RTSP/1.0\r\nCSeq: 1"),
                    "the request URI",
                ),
                (format!("OPTIONS * RTSP/1.0\r\nCSeq: 1{c}x"), "the CSeq"),
                (
                    format!("OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: a{c}b"),
                    "a value",
                ),
                (
                    format!("OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: ab{c}"),
                    "a value's last byte",
                ),
                (
                    format!("OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: a\r\n b{c}c"),
                    "a folded value",
                ),
                (
                    format!("OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nX{c}Y: b"),
                    "a name",
                ),
            ] {
                let wire = format!("{head}\r\n\r\n");
                assert!(
                    matches!(
                        RtspRequest::parse(wire.as_bytes()),
                        Err(RtspError::BadResponse {
                            detail: "control byte in the request line or a header"
                        })
                    ),
                    "{place} {c:?}"
                );
                assert_eq!(headers_as_parsed(&head), None, "{place} {c:?}");
            }
        }
    }

    /// HT inside a value, a folded line, the CR LF that ends each line and
    /// bytes above 0x7F are no control bytes: the request is read.
    #[test]
    fn a_tab_a_fold_and_non_ascii_text_are_no_control_bytes() {
        for (header, value) in [
            ("User-Agent: a\tb", "a\tb"),
            ("User-Agent: a\r\n\tb", "a b"),
            ("User-Agent: a\r\n   b", "a b"),
            ("User-Agent: caf\u{e9}", "caf\u{e9}"),
        ] {
            let head = format!("OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n{header}");
            let (req, _) = RtspRequest::parse(format!("{head}\r\n\r\n").as_bytes())
                .unwrap_or_else(|e| panic!("{header:?}: {e}"));
            assert_eq!(req.headers["user-agent"], value, "{header:?}");
            assert_eq!(headers_as_parsed(&head).unwrap()["user-agent"], value);
        }
    }

    #[test]
    fn parse_setup_with_transport_header() {
        let raw = b"SETUP rtsp://x/y RTSP/1.0\r\n\
                    CSeq: 3\r\n\
                    Transport: RTP/AVP;unicast;client_port=5004-5005\r\n\
                    \r\n";
        let (req, _) = RtspRequest::parse(raw).unwrap();
        assert_eq!(req.method, RtspMethod::Setup);
        let t = req.headers.get("transport").unwrap();
        assert!(t.contains("client_port=5004-5005"));
    }

    #[test]
    fn parse_unsupported_method_errors() {
        let raw = b"FOOBAR rtsp://x RTSP/1.0\r\n\r\n";
        let e = RtspRequest::parse(raw).unwrap_err();
        assert!(matches!(e, RtspError::BadResponse { .. }));
    }

    #[test]
    fn parse_truncated_no_crlfcrlf_errors() {
        let raw = b"OPTIONS rtsp://x RTSP/1.0\r\nCSeq: 1\r\n";
        let e = RtspRequest::parse(raw).unwrap_err();
        assert!(matches!(e, RtspError::BadResponse { .. }));
    }

    #[test]
    fn parse_request_with_body() {
        let body = b"v=0\r\ns=test\r\n";
        let mut raw = format!(
            "SETUP rtsp://x/y RTSP/1.0\r\nCSeq: 2\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        raw.extend_from_slice(body);
        let (req, n) = RtspRequest::parse(&raw).unwrap();
        assert_eq!(req.method, RtspMethod::Setup);
        assert_eq!(req.body.as_ref(), body);
        assert_eq!(n, raw.len());
    }

    #[test]
    fn announce_and_record_parse_and_encode() {
        let (req, _) =
            RtspRequest::parse(b"ANNOUNCE rtsp://h/pub RTSP/1.0\r\nCSeq: 2\r\n\r\n").unwrap();
        assert_eq!(req.method, RtspMethod::Announce);
        let (req, _) =
            RtspRequest::parse(b"RECORD rtsp://h/pub RTSP/1.0\r\nCSeq: 4\r\n\r\n").unwrap();
        assert_eq!(req.method, RtspMethod::Record);
        let enc = RtspRequest::new(RtspMethod::Record, "rtsp://h/pub", RtspVersion::V1_0).encode();
        assert!(enc.starts_with(b"RECORD rtsp://h/pub RTSP/1.0\r\n"));
    }

    #[test]
    fn encode_response_round_trips_minimal() {
        let mut headers = HashMap::new();
        headers.insert("cseq".into(), "1".into());
        let resp = RtspResponse {
            version: RtspVersion::V1_0,
            status: 200,
            reason: "OK".into(),
            headers,
            body: Bytes::new(),
        };
        let wire = resp.encode();
        let text = std::str::from_utf8(&wire).unwrap();
        assert!(text.starts_with("RTSP/1.0 200 OK\r\n"));
        assert!(text.contains("Cseq: 1\r\n") || text.contains("CSeq: 1\r\n"));
        assert!(text.ends_with("\r\n\r\n"));
    }

    #[test]
    fn encode_response_with_body_appends_body() {
        let body = b"v=0\r\ns=test\r\n";
        let mut headers = HashMap::new();
        headers.insert("cseq".into(), "2".into());
        headers.insert("content-type".into(), "application/sdp".into());
        headers.insert("content-length".into(), body.len().to_string());
        let resp = RtspResponse {
            version: RtspVersion::V1_0,
            status: 200,
            reason: "OK".into(),
            headers,
            body: Bytes::copy_from_slice(body),
        };
        let wire = resp.encode();
        // Should end with the body bytes (not CRLFCRLF).
        assert!(wire.ends_with(body));
        // And the CRLFCRLF header terminator should be present somewhere inside.
        assert!(wire.windows(4).any(|w| w == b"\r\n\r\n"));
    }

    // --- Strict Content-Length (adversarial) ---

    #[test]
    fn request_rejects_unparseable_content_length() {
        let raw = b"SETUP rtsp://x/y RTSP/1.0\r\nCSeq: 2\r\nContent-Length: nope\r\n\r\n";
        let e = RtspRequest::parse(raw).unwrap_err();
        assert!(matches!(e, RtspError::BadResponse { .. }));
    }

    #[test]
    fn request_rejects_oversized_content_length() {
        let raw =
            b"SETUP rtsp://x/y RTSP/1.0\r\nCSeq: 2\r\nContent-Length: 18446744073709551615\r\n\r\n";
        let e = RtspRequest::parse(raw).unwrap_err();
        assert!(matches!(e, RtspError::BadResponse { .. }));
    }

    #[test]
    fn request_rejects_content_length_over_cap() {
        let raw = format!(
            "SETUP rtsp://x/y RTSP/1.0\r\nCSeq: 2\r\nContent-Length: {}\r\n\r\n",
            MAX_RTSP_BODY_BYTES + 1
        )
        .into_bytes();
        let e = RtspRequest::parse(&raw).unwrap_err();
        assert!(matches!(e, RtspError::BadResponse { .. }));
    }

    #[test]
    fn request_rejects_duplicate_content_length() {
        let raw =
            b"SETUP rtsp://x/y RTSP/1.0\r\nCSeq: 2\r\nContent-Length: 5\r\nContent-Length: 0\r\n\r\nHELLO";
        let e = RtspRequest::parse(raw).unwrap_err();
        assert!(matches!(e, RtspError::BadResponse { .. }));
    }

    /// Request side: a repeated list header is joined, not last-wins.
    #[test]
    fn request_joins_repeated_list_header() {
        let raw = b"OPTIONS rtsp://x/y RTSP/1.0\r\nCSeq: 1\r\nRequire: a\r\nRequire: b\r\n\r\n";
        let (req, _) = RtspRequest::parse(raw).unwrap();
        assert_eq!(req.headers.get("require").map(String::as_str), Some("a, b"));
    }

    /// `CSeq` is single-valued (RFC 7826 §18.20): a repeat is an error, never
    /// a joined `"1, 2"` that would be echoed into the response.
    #[test]
    fn request_rejects_duplicate_cseq() {
        let raw = b"OPTIONS rtsp://x/y RTSP/1.0\r\nCSeq: 1\r\nCSeq: 2\r\n\r\n";
        let e = RtspRequest::parse(raw).unwrap_err();
        assert!(
            matches!(
                e,
                RtspError::BadResponse {
                    detail: "duplicate CSeq header"
                }
            ),
            "got {e:?}"
        );
    }

    // `classify_unparseable_request` is `rtsp-server`-gated (only the
    // server session loop constructs a reply); its tests follow the same
    // gate so they don't reference a name absent from a client-only build.
    #[cfg(feature = "rtsp-server")]
    mod classify_tests {
        use super::*;

        #[test]
        fn classify_unimplemented_method_is_501_with_cseq() {
            let r = classify_unparseable_request(
                b"SET_PARAMETER rtsp://x/y RTSP/1.0\r\nCSeq: 1\r\n\r\n",
            );
            assert_eq!((r.status, r.reason), (501, "Not Implemented"));
            assert_eq!(r.cseq.as_deref(), Some("1"));
        }

        #[test]
        fn announce_is_no_longer_501() {
            let frame = b"ANNOUNCE rtsp://h/pub RTSP/1.0\r\nCSeq: 7\r\n\r\n";
            // A frame that parses never reaches the classifier; assert the parse succeeds.
            assert!(RtspRequest::parse(frame).is_ok());
            let r = classify_unparseable_request(
                b"SET_PARAMETER rtsp://h/pub RTSP/1.0\r\nCSeq: 7\r\n\r\n",
            );
            assert_eq!(r.status, 501);
        }

        /// RFC 2326 section 6.1: `extension-method = token`. A method of
        /// any token characters that we do not implement is a 501, a long
        /// one and a lower-case one included (methods are case-sensitive).
        #[test]
        fn classify_an_extension_method_of_any_token_characters_is_501() {
            for method in [
                "X-KEEPALIVE",
                "SETUP2",
                "FOO.BAR",
                "options",
                "!#$%&'*+-.^_`|~",
                "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
            ] {
                let frame = format!("{method} rtsp://x/y RTSP/1.0\r\nCSeq: 4\r\n\r\n");
                let r = classify_unparseable_request(frame.as_bytes());
                assert_eq!(
                    (r.status, r.cseq.as_deref()),
                    (501, Some("4")),
                    "{method:?}"
                );
            }
        }

        /// A control byte other than HT in the request line or a header is a
        /// 400 whatever the method, and only a CSeq of clean digits is
        /// echoed.
        #[test]
        fn classify_a_control_byte_in_the_head_is_400() {
            for (frame, cseq) in [
                (
                    "X-FOO rtsp://h/a\rInjected RTSP/1.0\r\nCSeq: 7\r\n\r\n",
                    Some("7"),
                ),
                (
                    "SET_PARAMETER rtsp://h/a\u{1b} RTSP/1.0\r\nCSeq: 7\r\n\r\n",
                    Some("7"),
                ),
                (
                    "SET_PARAMETER rtsp://h/a RTSP/1.0\r\nCSeq: 7\r\nX: a\nInjected: b\r\n\r\n",
                    Some("7"),
                ),
                ("OPTIONS * RTSP/1.0\r\nCSeq: 7\rInjected: cr\r\n\r\n", None),
                ("OPTIONS * RTSP/1.0\r\nCSeq: 7\nInjected: lf\r\n\r\n", None),
            ] {
                let r = classify_unparseable_request(frame.as_bytes());
                assert_eq!((r.status, r.cseq.as_deref()), (400, cseq), "{frame:?}");
            }
        }

        /// A first word that is no token is no method: 400.
        #[test]
        fn classify_a_first_word_that_is_no_token_is_400() {
            for method in [
                "RTSP/1.0",
                "OPT(IONS",
                "A<B",
                "A@B",
                "A,B",
                "A;B",
                "A:B",
                "A\\B",
                "A\"B",
                "A[B",
                "A?B",
                "A=B",
                "A{B",
                "A\tB",
                "A\u{7f}B",
                "A\u{1}B",
                "OPTI\u{d6}NS",
            ] {
                let frame = format!("{method} rtsp://x/y RTSP/1.0\r\nCSeq: 4\r\n\r\n");
                let r = classify_unparseable_request(frame.as_bytes());
                assert_eq!(
                    (r.status, r.cseq.as_deref()),
                    (400, Some("4")),
                    "{method:?}"
                );
            }
        }

        #[test]
        fn classify_garbage_request_line_is_400_with_cseq() {
            let r = classify_unparseable_request(b"NOT AN RTSP REQUEST LINE\r\nCSeq: 7\r\n\r\n");
            assert_eq!((r.status, r.reason), (400, "Bad Request"));
            assert_eq!(r.cseq.as_deref(), Some("7"));
        }

        #[test]
        fn classify_unknown_version_is_400() {
            let r = classify_unparseable_request(b"OPTIONS rtsp://x/y RTSP/3.0\r\nCSeq: 1\r\n\r\n");
            assert_eq!(r.status, 400);
        }

        #[test]
        fn classify_implemented_method_that_failed_elsewhere_is_400() {
            // Duplicate CSeq: the method is ours, the request is not well-formed.
            let r = classify_unparseable_request(
                b"OPTIONS rtsp://x/y RTSP/1.0\r\nCSeq: 1\r\nCSeq: 2\r\n\r\n",
            );
            assert_eq!(r.status, 400);
        }

        /// A request the parser refuses is classified from the same
        /// logical lines the parser read.
        #[test]
        fn classify_reads_a_folded_request_as_its_parser_does() {
            let r = classify_unparseable_request(
                b"SET_PARAMETER rtsp://x/y RTSP/1.0\r\nCSeq:\r\n\t7\r\n\r\n",
            );
            assert_eq!((r.status, r.cseq.as_deref()), (501, Some("7")));
            let r = classify_unparseable_request(
                b"SET_PARAMETER rtsp://x/y RTSP/1.0\r\nX: y\r\n CSeq: 7\r\n\r\n",
            );
            assert_eq!((r.status, r.cseq), (501, None));
            // The request line is not continued by the line behind it.
            let r = classify_unparseable_request(
                b"SET_PARAMETER rtsp://x/y\r\n RTSP/1.0\r\nCSeq: 7\r\n\r\n",
            );
            assert_eq!((r.status, r.cseq.as_deref()), (400, Some("7")));
        }

        #[test]
        fn classify_never_echoes_a_dirty_cseq() {
            let r = classify_unparseable_request(
                b"SET_PARAMETER rtsp://x/y RTSP/1.0\r\nCSeq: 1; evil\r\n\r\n",
            );
            assert_eq!(r.status, 501);
            assert_eq!(r.cseq, None);
        }

        #[test]
        fn classify_non_utf8_is_400_without_cseq() {
            let r = classify_unparseable_request(b"\xff\xfe RTSP/1.0\r\nCSeq: 1\r\n\r\n");
            assert_eq!(r.status, 400);
            assert_eq!(r.cseq, None);
        }
    }
}
