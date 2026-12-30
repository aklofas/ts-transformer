//! Scheme-neutral URL parsing shared by every tst-* transport crate:
//! `srt://`, `rtp://`/`rtsp(s)://`, `udp://`, `tcp(s)://`, `rist://`,
//! `hls(s)://`.
//!
//! See [the module docs](super) for the URL shape we accept.

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use thiserror::Error;

/// A parsed URL with no scheme-specific interpretation applied.
///
/// Lifetime-borrows from the input string for the small fields; the query
/// vector owns its key/value pairs because percent-decoding may produce
/// new strings.
#[must_use]
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedUrl<'a> {
    /// Scheme as written in the URL (e.g., `"srt"`, `"rtp"`, `"rtsp"`,
    /// `"rtsps"`). Returned verbatim — the parser does NOT case-fold;
    /// callers that need case-insensitive comparison should use
    /// `eq_ignore_ascii_case` or canonicalize at their layer.
    ///
    /// Text before the first `://` that is not a scheme by RFC 3986 (a
    /// letter, then letters, digits, `+`, `-`, `.`) reads `<redacted>`: it
    /// is the head of a malformed URL and can hold a secret.
    pub scheme: &'a str,
    /// `user` from `user[:password]@host` — None when no userinfo present.
    /// Verbatim (not percent-decoded); see [`percent_decode`].
    pub username: Option<&'a str>,
    /// `password` from `user:password@host` — None when no `:` in userinfo.
    /// Verbatim (not percent-decoded); see [`percent_decode`].
    pub password: Option<&'a str>,
    /// Host, with IPv6 brackets stripped (`::1` not `[::1]`).
    pub host: &'a str,
    /// Port — None when the URL omits it (`scheme://host/path`).
    pub port: Option<u16>,
    /// Path, including the leading `/`. Empty string when the URL has no path.
    pub path: &'a str,
    /// Query pairs in URL order. Last-occurrence wins is the caller's
    /// responsibility. Values are percent-decoded.
    pub query: Vec<(Cow<'a, str>, Cow<'a, str>)>,
}

/// Errors that may arise from [`parse_url`] / [`parse_host_port`].
#[derive(Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum UrlError {
    /// `://` separator missing.
    #[error("URL missing '://' separator")]
    MissingSchemeSeparator,
    /// Scheme component is empty (e.g., `"://host"`).
    #[error("URL has empty scheme before '://'")]
    EmptyScheme,
    /// Port couldn't be parsed as a u16.
    #[error("invalid port '{got}': {detail}")]
    InvalidPort { got: String, detail: String },
    /// IPv6 host opened with `[` but never closed with `]`.
    #[error("URL has '[' but no matching ']' in host")]
    UnclosedIpv6Bracket,
    /// IPv6 literal had unexpected content after the closing `]`.
    /// E.g. `[::1]garbage` rather than `[::1]:port` or `[::1]`.
    #[error("malformed IPv6 literal: unexpected '{got}' after ']'")]
    MalformedIpv6Literal { got: String },
    /// A `%XY` percent-escape was malformed (non-hex, truncated).
    #[error("malformed percent-encoding in URL: {detail}")]
    BadPercentEncoding { detail: String },
    /// Host string is empty in a context where it must be present
    /// (caller's responsibility to call this; `parse_url` itself accepts
    /// empty hosts and leaves the policy to the caller).
    #[error("URL must include a host")]
    MissingHost,
    /// Port is absent in a context where it must be present (e.g.
    /// [`parse_host_port`] requires a port). Distinct from
    /// [`Self::InvalidPort`] which fires when a port string is present
    /// but unparseable.
    #[error("URL must include a port")]
    MissingPort,
    /// The URL's scheme is not one the parser accepts. `expected` carries
    /// the accepted spelling with its quoting, e.g. `'tcp' or 'tcps'`.
    #[error("URL scheme must be {expected}, got '{got}'")]
    BadScheme { expected: &'static str, got: String },
    /// The host is unusable; the message is the caller's full text.
    #[error("{0}")]
    BadHost(String),
    /// The host name did not resolve.
    #[error("could not resolve host '{host}': {detail}")]
    HostResolve { host: String, detail: String },
    /// A query value could not be parsed for its key.
    #[error("query param '{key}' has invalid value '{}': {detail}", super::redact::shown_value(.key, .value))]
    BadQueryValue {
        key: String,
        value: String,
        detail: String,
    },
    /// A query key the scheme does not define, under a rejecting policy.
    #[error("unknown URL key '{key}'")]
    UnknownQueryKey { key: String },
    /// A transport rule refused the URL; the message is the rule's text.
    #[error("{0}")]
    Rejected(String),
}

/// Prints every field, with the password and secret query values redacted.
///
/// A password holding a raw `/` or `?` after a numeric prefix
/// (`rtsp://u:12345/tail@h`) parses as a port followed by a path or a query,
/// so an `@` after the authority marks those fields as possible credential
/// text, the way [`redact_url`](super::redact_url) reads any later `@` as
/// the end of the userinfo: the host, the port, the path and every query pair
/// up to the last one holding an `@` print as `<redacted>`.
impl<'a> core::fmt::Debug for ParsedUrl<'a> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use super::redact::REDACTED;
        let password = self.password.map(|_| REDACTED);
        let hidden_pairs = self
            .query
            .iter()
            .rposition(|(k, v)| k.contains('@') || v.contains('@'))
            .map_or(0, |i| i + 1);
        let tail = hidden_pairs > 0 || self.path.contains('@');
        let host = if tail { REDACTED } else { self.host };
        let redacted_port = Some(REDACTED);
        let port: &dyn core::fmt::Debug = if tail && self.port.is_some() {
            &redacted_port
        } else {
            &self.port
        };
        let path = if tail && !self.path.is_empty() {
            REDACTED
        } else {
            self.path
        };
        let query: Vec<(&str, &str)> = self
            .query
            .iter()
            .enumerate()
            .map(|(i, (k, v))| {
                if i < hidden_pairs {
                    (REDACTED, REDACTED)
                } else {
                    (k.as_ref(), super::redact::shown_value(k, v))
                }
            })
            .collect();
        f.debug_struct("ParsedUrl")
            .field("scheme", &self.scheme)
            .field("username", &self.username)
            .field("password", &password)
            .field("host", &host)
            .field("port", port)
            .field("path", &path)
            .field("query", &query)
            .finish()
    }
}

impl UrlError {
    /// This error with every key, value and free-text detail taken from the
    /// URL replaced by `<redacted>`; the variant is unchanged. A parser calls
    /// it on a failed parse when
    /// [`query_may_hold_userinfo`](super::query_may_hold_userinfo) holds for
    /// the input, since that text may then be the tail of a password.
    #[must_use]
    pub fn withhold_text(self) -> Self {
        use super::redact::REDACTED;
        match self {
            Self::BadQueryValue { .. } => Self::BadQueryValue {
                key: REDACTED.into(),
                value: REDACTED.into(),
                detail: REDACTED.into(),
            },
            Self::UnknownQueryKey { .. } => Self::UnknownQueryKey {
                key: REDACTED.into(),
            },
            Self::Rejected(_) => Self::Rejected(REDACTED.into()),
            // `parse_url` names no key in a percent-decoding error for such
            // input; the offset it reports is not URL text.
            other => other,
        }
    }

    /// `self`, passed through [`withhold_text`](Self::withhold_text) when
    /// [`query_may_hold_userinfo`](super::query_may_hold_userinfo) holds for
    /// `url`, the text that failed to parse.
    #[must_use]
    pub fn withheld_for(self, url: &str) -> Self {
        if super::redact::query_may_hold_userinfo(url) {
            self.withhold_text()
        } else {
            self
        }
    }
}

/// Same shape as a derived `Debug`, except a secret query value is redacted.
impl core::fmt::Debug for UrlError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MissingSchemeSeparator => f.write_str("MissingSchemeSeparator"),
            Self::EmptyScheme => f.write_str("EmptyScheme"),
            Self::InvalidPort { got, detail } => f
                .debug_struct("InvalidPort")
                .field("got", got)
                .field("detail", detail)
                .finish(),
            Self::UnclosedIpv6Bracket => f.write_str("UnclosedIpv6Bracket"),
            Self::MalformedIpv6Literal { got } => f
                .debug_struct("MalformedIpv6Literal")
                .field("got", got)
                .finish(),
            Self::BadPercentEncoding { detail } => f
                .debug_struct("BadPercentEncoding")
                .field("detail", detail)
                .finish(),
            Self::MissingHost => f.write_str("MissingHost"),
            Self::MissingPort => f.write_str("MissingPort"),
            Self::BadScheme { expected, got } => f
                .debug_struct("BadScheme")
                .field("expected", expected)
                .field("got", got)
                .finish(),
            Self::BadHost(m) => f.debug_tuple("BadHost").field(m).finish(),
            Self::HostResolve { host, detail } => f
                .debug_struct("HostResolve")
                .field("host", host)
                .field("detail", detail)
                .finish(),
            Self::BadQueryValue { key, value, detail } => f
                .debug_struct("BadQueryValue")
                .field("key", key)
                .field("value", &super::redact::shown_value(key, value))
                .field("detail", detail)
                .finish(),
            Self::UnknownQueryKey { key } => {
                f.debug_struct("UnknownQueryKey").field("key", key).finish()
            }
            Self::Rejected(m) => f.debug_tuple("Rejected").field(m).finish(),
        }
    }
}

/// Whether `s` is a scheme by RFC 3986 section 3.1: a letter, then letters,
/// digits, `+`, `-` and `.`.
fn is_scheme(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Parse a URL of shape `scheme://[user[:password]@]host[:port][/path][?query]`.
///
/// The function performs structural splitting only — it does NOT validate
/// that the scheme is one we support, or that any query keys are recognized.
/// Callers (per-transport-crate URL parsers) layer their own scheme-acceptance
/// + key recognition on top.
///
/// Path and host are returned verbatim (callers parse host into IP address
/// via [`parse_host_port`] when needed). Query values are percent-decoded;
/// path and host strings are returned verbatim.
///
/// When [`query_may_hold_userinfo`](super::query_may_hold_userinfo) holds for
/// `s`, an error names no query key. Scheme text that is no scheme is not
/// returned ([`ParsedUrl::scheme`]).
pub fn parse_url(s: &str) -> Result<ParsedUrl<'_>, UrlError> {
    // Split scheme from rest at first `://`.
    let sep = s.find("://").ok_or(UrlError::MissingSchemeSeparator)?;
    let scheme = &s[..sep];
    if scheme.is_empty() {
        return Err(UrlError::EmptyScheme);
    }
    // Text that is no scheme is the head of a malformed URL (a slash missing
    // after the scheme, a `://` further on) and can hold its password or its
    // query: a caller's refusal of the scheme must not print it.
    let scheme = if is_scheme(scheme) {
        scheme
    } else {
        super::redact::REDACTED
    };
    let rest = &s[sep + 3..];

    // Split off path (first `/` outside any userinfo `@`) and query (first `?`).
    let (authority_with_userinfo, path, query_raw) = split_path_query(rest);

    // Split userinfo from authority on `@`.
    let (userinfo_opt, host_port) = match authority_with_userinfo.rfind('@') {
        Some(at) => (
            Some(&authority_with_userinfo[..at]),
            &authority_with_userinfo[at + 1..],
        ),
        None => (None, authority_with_userinfo),
    };
    let (username, password) = match userinfo_opt {
        None => (None, None),
        Some(u) => match u.find(':') {
            Some(c) => (Some(&u[..c]), Some(&u[c + 1..])),
            None => (Some(u), None),
        },
    };

    // Split host[:port], handling IPv6 brackets.
    let (host, port) = split_host_port(host_port)?;

    let query = match query_raw {
        Some(q) => parse_query(q, !super::redact::query_may_hold_userinfo(s))?,
        None => Vec::new(),
    };

    Ok(ParsedUrl {
        scheme,
        username,
        password,
        host,
        port,
        path,
        query,
    })
}

/// Split `authority[/path][?query]` into the three components. Path
/// component includes the leading `/`. Query is the substring after `?`,
/// not yet decoded.
fn split_path_query(rest: &str) -> (&str, &str, Option<&str>) {
    // Find `?` first so that a `/` inside a query value is not mistaken
    // for the path separator. Per RFC 3986 §3, query starts at the first
    // `?` after authority.
    let (pre_query, query) = match rest.find('?') {
        Some(q) => (&rest[..q], Some(&rest[q + 1..])),
        None => (rest, None),
    };
    let (authority, path) = match pre_query.find('/') {
        Some(p) => (&pre_query[..p], &pre_query[p..]),
        None => (pre_query, ""),
    };
    (authority, path, query)
}

/// Split `host[:port]` into host (without IPv6 brackets) and optional port.
fn split_host_port(s: &str) -> Result<(&str, Option<u16>), UrlError> {
    if let Some(rest) = s.strip_prefix('[') {
        // IPv6 literal: `[v6]:port` or `[v6]`.
        let close = rest.find(']').ok_or(UrlError::UnclosedIpv6Bracket)?;
        let host = &rest[..close];
        let after = &rest[close + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            Some(parse_port(p)?)
        } else if after.is_empty() {
            None
        } else {
            return Err(UrlError::MalformedIpv6Literal {
                got: "<redacted>".to_string(),
            });
        };
        Ok((host, port))
    } else {
        // IPv4 or domain — last `:` is the port separator.
        match s.rfind(':') {
            Some(c) => Ok((&s[..c], Some(parse_port(&s[c + 1..])?))),
            None => Ok((s, None)),
        }
    }
}

/// Parse a port from a decimal string. Returns [`UrlError::InvalidPort`]
/// on parse failure or out-of-range value.
///
/// `got` is always `<redacted>`: a malformed userinfo such as `u:pa/ss@h`
/// or `u:123456/ss@h` splits the password into the "port"; `detail` still
/// says what was wrong.
fn parse_port(s: &str) -> Result<u16, UrlError> {
    s.parse::<u16>().map_err(|e| UrlError::InvalidPort {
        got: "<redacted>".to_string(),
        detail: e.to_string(),
    })
}

/// A single decoded query pair: `(key, value)`.
type QueryPair<'a> = (Cow<'a, str>, Cow<'a, str>);

/// Parse `key=value&key=value` into a vector of decoded pairs.
/// Order is preserved (caller decides last-wins / first-wins semantics).
/// A percent-decoding error names the key only when `name_keys` is set.
fn parse_query(q: &str, name_keys: bool) -> Result<Vec<QueryPair<'_>>, UrlError> {
    let mut out = Vec::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.find('=') {
            Some(i) => (&pair[..i], &pair[i + 1..]),
            None => (pair, ""),
        };
        // The value may be a passphrase, so the error names the key only.
        let k = percent_decode(k).map_err(|e| with_detail_suffix(e, " in a query key"))?;
        let v = percent_decode(v).map_err(|e| {
            if name_keys {
                with_detail_suffix(e, &format!(" in the value of query key '{k}'"))
            } else {
                with_detail_suffix(e, " in the value of a query key")
            }
        })?;
        out.push((k, v));
    }
    Ok(out)
}

/// Append `suffix` to a percent-decoding error's detail; other errors pass through.
fn with_detail_suffix(e: UrlError, suffix: &str) -> UrlError {
    match e {
        UrlError::BadPercentEncoding { mut detail } => {
            detail.push_str(suffix);
            UrlError::BadPercentEncoding { detail }
        }
        other => other,
    }
}

/// Decode the RFC 6874 §2 zone delimiter of a bracket-stripped IPv6 literal.
///
/// In a URI the zone separator `%` is written `%25`, so `[fe80::1%25eth0]`
/// names the interface-scoped address `fe80::1%eth0`. Only a host that
/// contains `:` (an IPv6 literal) is touched, and only its first `%25`;
/// every other input is returned borrowed and unchanged.
pub fn decode_ipv6_zone(host: &str) -> Cow<'_, str> {
    if host.contains(':')
        && let Some(i) = host.find("%25")
    {
        let mut out = String::with_capacity(host.len());
        out.push_str(&host[..i]);
        out.push('%');
        out.push_str(&host[i + 3..]);
        return Cow::Owned(out);
    }
    Cow::Borrowed(host)
}

/// Percent-decode a string. Returns `Cow::Borrowed` when no `%` appears
/// (the fast path); otherwise allocates. Invalid `%XY` sequences return
/// `Err(UrlError::BadPercentEncoding)`.
///
/// [`parse_url`] applies this to query keys and values only. `ParsedUrl`'s
/// `username` / `password` are the raw authority slices; a scheme that
/// accepts userinfo (`rtsp(s)://` — `srt://` rejects it) decodes them with
/// this function so `rtsp://user:p%40ss@host` carries the password `p@ss`
/// (the only way to express `@ : / ? #` in a URL credential).
pub fn percent_decode(s: &str) -> Result<Cow<'_, str>, UrlError> {
    if !s.contains('%') {
        return Ok(Cow::Borrowed(s));
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(UrlError::BadPercentEncoding {
                    detail: format!("percent escape at offset {i} needs exactly 2 hex digits"),
                });
            }
            let h = hex_nibble(bytes[i + 1], i)?;
            let l = hex_nibble(bytes[i + 2], i)?;
            out.push((h << 4) | l);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map(Cow::Owned)
        .map_err(|e| UrlError::BadPercentEncoding {
            detail: format!(
                "percent-decoded bytes are not valid UTF-8 (first bad byte at offset {})",
                e.utf8_error().valid_up_to()
            ),
        })
}

fn hex_nibble(b: u8, escape_offset: usize) -> Result<u8, UrlError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(UrlError::BadPercentEncoding {
            detail: format!("percent escape at offset {escape_offset} has a non-hex digit"),
        }),
    }
}

/// Parse a literal `IP:port` pair. The IP must be a literal IPv4 or
/// bracketed IPv6 address — domain names return [`UrlError::InvalidPort`]
/// because DNS resolution is the caller's responsibility.
///
/// Examples:
/// - `192.168.1.10:5004` → `([192.168.1.10], 5004)`
/// - `[2001:db8::1]:5004` → `([2001:db8::1], 5004)`
pub fn parse_host_port(s: &str) -> Result<(IpAddr, u16), UrlError> {
    let (host, port) = split_host_port(s)?;
    let port = port.ok_or(UrlError::MissingPort)?;
    let ip: IpAddr =
        host.parse()
            .map_err(|e: core::net::AddrParseError| UrlError::InvalidPort {
                got: "<redacted>".to_string(),
                detail: format!("expected literal IPv4 or IPv6 address: {e}"),
            })?;
    Ok((ip, port))
}

/// Check the value of a server's `cors_origin` setting, which goes into every
/// response as `Access-Control-Allow-Origin`: `*`, or one origin written
/// exactly as a browser serializes it, because the browser compares the two
/// byte for byte and any other spelling would match no page. `Err` holds the
/// reason and never the value.
///
/// An origin is `http://host[:port]` or `https://host[:port]`:
///
/// - the scheme and the host in lower case;
/// - the host a name of ASCII letters, digits, `-`, `.` and `_` (an
///   internationalised name in its `xn--` form, which is not verified), an
///   IPv4 address as four decimal numbers without leading zeros, or an IPv6
///   address in brackets in its shortest form (RFC 5952), an IPv4-mapped one
///   in hexadecimal too (`[::ffff:a00:5]`);
/// - no default port (`:443` on https, `:80` on http), and no leading zeros
///   in any other;
/// - nothing else: no path, no trailing slash, no query, fragment or
///   userinfo, no list of origins, no `null`, no whitespace and no control
///   character.
pub fn check_cors_origin(origin: &str) -> Result<(), &'static str> {
    const FORM: &str = "expected `*` or one origin, `http(s)://host[:port]` with no path";
    const CASE: &str = "expected the host in lower case, as a browser sends it";
    const IPV4: &str = "expected an IPv4 host as four decimal numbers without leading zeros, \
                        as a browser sends it";
    const IPV6: &str = "expected the IPv6 host in its shortest form, as a browser sends it";
    const ZEROS: &str = "expected the port without leading zeros, as a browser sends it";
    const HTTPS_PORT: &str = "expected an https origin without `:443`, as a browser sends it";
    const HTTP_PORT: &str = "expected an http origin without `:80`, as a browser sends it";
    if origin == "*" {
        return Ok(());
    }
    let (authority, default_port, no_default_port) =
        if let Some(rest) = origin.strip_prefix("https://") {
            (rest, 443, HTTPS_PORT)
        } else if let Some(rest) = origin.strip_prefix("http://") {
            (rest, 80, HTTP_PORT)
        } else {
            return Err(FORM);
        };
    let (host, ipv6, port) = match authority.strip_prefix('[') {
        Some(rest) => {
            let (host, after) = rest.split_once(']').ok_or(FORM)?;
            let port = match after {
                "" => None,
                _ => Some(after.strip_prefix(':').ok_or(FORM)?),
            };
            (
                host,
                Some(host.parse::<Ipv6Addr>().map_err(|_| FORM)?),
                port,
            )
        }
        None => {
            let (host, port) = match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            };
            let named = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_');
            if host.is_empty() || !host.bytes().all(named) {
                return Err(FORM);
            }
            (host, None, port)
        }
    };
    if let Some(port) = port {
        // `u16::from_str` alone would take a leading `+`.
        if !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(FORM);
        }
        if port.parse::<u16>().map_err(|_| FORM)? == default_port {
            return Err(no_default_port);
        }
        if port.len() > 1 && port.starts_with('0') {
            return Err(ZEROS);
        }
    }
    if host.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(CASE);
    }
    match ipv6 {
        Some(ip) if host != browser_ipv6(ip) => Err(IPV6),
        None if browser_reads_ipv4(host) && host.parse::<Ipv4Addr>().is_err() => Err(IPV4),
        _ => Ok(()),
    }
}

/// An IPv6 address as a browser writes it: as `Display` does, but for an
/// IPv4-mapped one, whose end `Display` writes as an IPv4 address.
fn browser_ipv6(ip: Ipv6Addr) -> String {
    match ip.to_ipv4_mapped() {
        Some(_) => {
            let [.., high, low] = ip.segments();
            alloc::format!("::ffff:{high:x}:{low:x}")
        }
        None => alloc::format!("{ip}"),
    }
}

/// Whether a browser takes a host in lower case for an IPv4 address: its last
/// label, a trailing dot aside, is a decimal or a `0x` number.
fn browser_reads_ipv4(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    let last = host.rsplit('.').next().unwrap_or(host);
    match last.strip_prefix("0x") {
        Some(hex) => hex.bytes().all(|b| b.is_ascii_hexdigit()),
        None => !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()),
    }
}

/// IPv4 multicast: `224.0.0.0/4` (RFC 5771). Delegates to
/// [`Ipv4Addr::is_multicast`] from `std`; named function exposed to
/// match the `is_multicast_v6` shape for callers that work generically
/// over IP family.
#[must_use]
pub fn is_multicast_v4(addr: Ipv4Addr) -> bool {
    addr.is_multicast()
}

/// IPv6 multicast: `ff00::/8` (RFC 4291 §2.7). Delegates to
/// [`Ipv6Addr::is_multicast`] from `std`.
#[must_use]
pub fn is_multicast_v6(addr: Ipv6Addr) -> bool {
    addr.is_multicast()
}

// ============================================================
// Scheme-neutral URL query helpers (shared by tst-udp / tst-tcp / tst-rist)
// ============================================================

/// Ceiling on byte-size query parameters (`rcvbuf`, `sndbuf`, `pkt_size`).
///
/// 256 MiB covers any realistic socket-buffer request while rejecting
/// values that would cause a huge downstream allocation (e.g. `sndbuf=999T`).
pub const MAX_BYTE_SIZE: usize = 256 * 1024 * 1024;

/// Parse a byte-size URL query value, accepting plain decimals and the
/// suffixes `K`/`k` (×1 024) and `M`/`m` (×1 048 576). Returns `Ok(bytes)`
/// or `Err(detail)` where `detail` is suitable for a `BadQueryValue.detail`
/// field.
///
/// Values above [`MAX_BYTE_SIZE`] are rejected even if the arithmetic fits.
/// Callers are responsible for attaching the key/value context to the error.
pub fn parse_byte_size(value: &str) -> Result<usize, String> {
    let (num, mul) = match value.chars().last() {
        Some('K') | Some('k') => (&value[..value.len() - 1], 1024usize),
        Some('M') | Some('m') => (&value[..value.len() - 1], 1024 * 1024),
        _ => (value, 1usize),
    };
    let n: usize = num
        .parse()
        .map_err(|e: core::num::ParseIntError| e.to_string())?;
    let bytes = n
        .checked_mul(mul)
        .ok_or_else(|| alloc::string::String::from("byte size overflows usize"))?;
    if bytes > MAX_BYTE_SIZE {
        return Err(alloc::format!(
            "byte size {bytes} exceeds maximum {MAX_BYTE_SIZE}"
        ));
    }
    Ok(bytes)
}

/// Parse a boolean URL query value. Accepts `1`/`true`/`yes`/`on` (true) and
/// `0`/`false`/`no`/`off` (false). Returns `Err(detail)` for anything else.
pub fn parse_bool_query(value: &str) -> Result<bool, String> {
    match value {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(alloc::string::String::from(
            "expected one of: 1/0/true/false/yes/no/on/off",
        )),
    }
}

/// Parse an integer URL query value into any type that implements
/// [`core::str::FromStr`]. Returns `Err(detail)` on parse failure.
pub fn parse_int_query<T>(value: &str) -> Result<T, String>
where
    T: core::str::FromStr,
    T::Err: core::fmt::Display,
{
    value.parse().map_err(|e: T::Err| e.to_string())
}

fn bad_value(key: &str, value: &str, detail: String) -> UrlError {
    UrlError::BadQueryValue {
        key: key.into(),
        value: value.into(),
        detail,
    }
}

/// [`parse_byte_size`] for the query key `key`, failing with
/// [`UrlError::BadQueryValue`] carrying the same detail text.
pub fn parse_size(key: &str, value: &str) -> Result<usize, UrlError> {
    parse_byte_size(value).map_err(|d| bad_value(key, value, d))
}

/// [`parse_bool_query`] for the query key `key`, failing with
/// [`UrlError::BadQueryValue`] carrying the same detail text.
pub fn parse_bool(key: &str, value: &str) -> Result<bool, UrlError> {
    parse_bool_query(value).map_err(|d| bad_value(key, value, d))
}

/// [`parse_int_query`] for the query key `key`, failing with
/// [`UrlError::BadQueryValue`] carrying the same detail text.
pub fn parse_int<T>(key: &str, value: &str) -> Result<T, UrlError>
where
    T: core::str::FromStr,
    T::Err: core::fmt::Display,
{
    parse_int_query(value).map_err(|d| bad_value(key, value, d))
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::ToString;

    /// A raw `?` in a numeric-prefix password puts the password's tail in
    /// the query; the percent-decoding error must not name it as a key.
    #[test]
    fn percent_error_withholds_a_key_that_may_be_a_password_tail() {
        for url in [
            "srt://u:12345?secret-tail=x%zz@h:1",
            "srt://u:12345?pa%zzss@h:1",
        ] {
            assert!(super::super::query_may_hold_userinfo(url));
            let e = super::parse_url(url).unwrap_err();
            assert!(matches!(e, super::UrlError::BadPercentEncoding { .. }));
            for text in [e.to_string(), format!("{e:?}")] {
                assert!(!text.contains("secret-tail"), "{text}");
                assert!(!text.contains("pa"), "{text}");
            }
        }
        // Without an `@` after the query the key is still named.
        let e = super::parse_url("srt://h:1?latency=x%zz").unwrap_err();
        assert!(e.to_string().contains("'latency'"), "{e}");
    }

    #[test]
    fn withhold_text_redacts_query_text_and_keeps_the_variant() {
        use super::UrlError;
        let e = UrlError::BadQueryValue {
            key: "secret-tail".into(),
            value: "hunter2".into(),
            detail: "hunter2 is bad".into(),
        }
        .withhold_text();
        assert!(matches!(e, UrlError::BadQueryValue { .. }));
        let e2 = UrlError::UnknownQueryKey {
            key: "secret-tail".into(),
        }
        .withhold_text();
        assert!(matches!(e2, UrlError::UnknownQueryKey { .. }));
        let e3 = UrlError::Rejected("got hunter2".to_string()).withhold_text();
        for text in [
            e.to_string(),
            format!("{e:?}"),
            e2.to_string(),
            format!("{e2:?}"),
            e3.to_string(),
            format!("{e3:?}"),
        ] {
            assert!(!text.contains("secret-tail"), "{text}");
            assert!(!text.contains("hunter2"), "{text}");
        }
    }

    #[test]
    fn malformed_escapes_never_echo_the_value() {
        for url in [
            "srt://127.0.0.1:9000?passphrase=example-secret%",
            "srt://127.0.0.1:9000?passphrase=example-secret%zz",
            "srt://127.0.0.1:9000?passphrase=example-secret%FF",
            "rtsp://user:example-secret%@127.0.0.1/x",
        ] {
            let e = super::parse_url(url)
                .map(|p| {
                    p.password
                        .map(super::percent_decode)
                        .transpose()
                        .map(|_| ())
                })
                .and_then(|r| r);
            let e = e.unwrap_err();
            for text in [e.to_string(), format!("{e:?}")] {
                assert!(!text.contains("example-secret"), "{text}");
                assert!(!text.contains('z'), "{text}");
            }
        }
    }

    use super::*;

    #[test]
    fn typed_parsers_carry_key_value_and_the_old_detail() {
        assert_eq!(parse_size("rcvbuf", "4M"), Ok(4 << 20));
        assert_eq!(parse_bool("x", "on"), Ok(true));
        assert_eq!(parse_int::<u16>("n", "7"), Ok(7));
        assert_eq!(
            parse_bool("x", "maybe"),
            Err(UrlError::BadQueryValue {
                key: "x".into(),
                value: "maybe".into(),
                detail: "expected one of: 1/0/true/false/yes/no/on/off".into(),
            })
        );
        let e = parse_int::<u8>("n", "300").unwrap_err();
        let UrlError::BadQueryValue { detail, .. } = &e else {
            panic!("{e:?}")
        };
        assert_eq!(Some(detail.clone()), parse_int_query::<u8>("300").err());
        assert!(parse_size("s", "999M").is_err());
    }

    #[test]
    fn new_variants_render_their_text() {
        let e = UrlError::BadScheme {
            expected: "'tcp' or 'tcps'",
            got: "x".into(),
        };
        assert_eq!(e.to_string(), "URL scheme must be 'tcp' or 'tcps', got 'x'");
        assert_eq!(
            UrlError::UnknownQueryKey { key: "k".into() }.to_string(),
            "unknown URL key 'k'"
        );
        assert_eq!(UrlError::Rejected("no".into()).to_string(), "no");
        assert_eq!(UrlError::BadHost("bad".into()).to_string(), "bad");
        assert_eq!(
            UrlError::HostResolve {
                host: "h".into(),
                detail: "d".into()
            }
            .to_string(),
            "could not resolve host 'h': d"
        );
    }

    #[test]
    fn parse_url_scheme_host_port() {
        let u = parse_url("srt://example.com:9000").unwrap();
        assert_eq!(u.scheme, "srt");
        assert_eq!(u.host, "example.com");
        assert_eq!(u.port, Some(9000));
        assert_eq!(u.username, None);
        assert_eq!(u.password, None);
        assert_eq!(u.path, "");
        assert!(u.query.is_empty());
    }

    /// RFC 6874 §2: in a URI the zone delimiter is written "%25".
    #[test]
    fn ipv6_zone_id_is_decoded() {
        assert_eq!(decode_ipv6_zone("fe80::1%25eth0"), "fe80::1%eth0");
        assert!(matches!(decode_ipv6_zone("::1"), Cow::Borrowed("::1")));
        assert_eq!(decode_ipv6_zone("fe80::1%eth0"), "fe80::1%eth0");
        assert_eq!(decode_ipv6_zone("camera.local"), "camera.local");
    }

    #[test]
    fn parse_url_userinfo_is_verbatim_and_percent_decode_is_the_caller_step() {
        let u = parse_url("rtsp://u:p%40ss@h/x").unwrap();
        assert_eq!(u.password, Some("p%40ss"));
        assert_eq!(percent_decode(u.password.unwrap()).unwrap(), "p@ss");
        assert!(matches!(
            percent_decode("p%zz"),
            Err(UrlError::BadPercentEncoding { .. })
        ));
    }

    #[test]
    fn parse_url_no_port() {
        let u = parse_url("rtsp://camera.lan").unwrap();
        assert_eq!(u.scheme, "rtsp");
        assert_eq!(u.host, "camera.lan");
        assert_eq!(u.port, None);
    }

    #[test]
    fn parse_url_missing_separator_rejected() {
        let err = parse_url("srt:host:9000").unwrap_err();
        assert!(matches!(err, UrlError::MissingSchemeSeparator));
    }

    /// The text before the first `://` is the scheme only when it is one by
    /// RFC 3986 (a letter, then letters, digits, `+`, `-`, `.`). A URL with
    /// a slash missing after its scheme and a `://` further on puts its
    /// userinfo or its query there: `scheme` then reads `<redacted>`, so no
    /// refusal of the scheme and no rendering of the parse can show it.
    #[test]
    fn parse_url_withholds_scheme_text_that_is_no_scheme() {
        for url in [
            "hls:/127.0.0.1:8080?auth_pass=PRIVATE&cors_origin=https://ui.example",
            "rtsp:/user:PRIVATE@camera.lan/https://ui.example",
            "PRIVATE secret://h:1",
            "1PRIVATE://h:1",
            "-PRIVATE://h:1",
            "PRIVATE\u{e9}://h:1",
        ] {
            let parsed = parse_url(url).unwrap();
            assert_eq!(parsed.scheme, "<redacted>", "{url}");
            let shown = format!("{parsed:?}");
            assert!(!shown.contains("PRIVATE"), "{url}: {shown}");
        }
        for (url, scheme) in [
            ("srt://h:1", "srt"),
            ("RTSP://h:1", "RTSP"),
            ("a1+b-c.d://h:1", "a1+b-c.d"),
            ("x://h:1", "x"),
        ] {
            assert_eq!(parse_url(url).unwrap().scheme, scheme, "{url}");
        }
    }

    #[test]
    fn parse_url_empty_scheme_rejected() {
        let err = parse_url("://host:9000").unwrap_err();
        assert!(matches!(err, UrlError::EmptyScheme));
    }

    #[test]
    fn invalid_port_error_never_echoes_a_password() {
        let msg = parse_url("rtsp://u:pa/ss@h/x").unwrap_err().to_string();
        assert!(!msg.contains("pa"), "{msg}");
        assert!(!msg.contains("ss"), "{msg}");
        assert!(msg.contains("<redacted>"), "{msg}");
        // A numeric password prefix reads as an overflowing port: also hidden.
        let msg = parse_url("rtsp://u:98765432109876543210/ss@h/x")
            .unwrap_err()
            .to_string();
        assert!(!msg.contains("98765"), "{msg}");
        assert!(msg.contains("number too large"), "{msg}");
        let msg = parse_url("srt://host:99999").unwrap_err().to_string();
        assert!(
            msg.contains("<redacted>") && msg.contains("number too large"),
            "{msg}"
        );
    }

    #[test]
    fn host_port_and_ipv6_errors_never_echo_the_host() {
        let msg = parse_host_port("u:hunter2:80").unwrap_err().to_string();
        assert!(!msg.contains("hunter2"), "{msg}");
        let msg = parse_url("rtp://[::1]hunter2").unwrap_err().to_string();
        assert!(!msg.contains("hunter2"), "{msg}");
    }

    #[test]
    fn bad_query_value_hides_a_secret_value() {
        let e = bad_value("passphrase", "hunter2", "too short".into());
        assert!(!e.to_string().contains("hunter2"), "{e}");
        let e = bad_value("latency", "abc", "not a number".into());
        assert!(e.to_string().contains("'abc'"), "{e}");
    }

    #[test]
    fn parse_url_invalid_port_rejected() {
        let err = parse_url("srt://host:99999").unwrap_err();
        assert!(matches!(err, UrlError::InvalidPort { .. }));
    }

    #[test]
    fn parse_url_with_userinfo() {
        let u = parse_url("rtsp://alice:secret@cam.lan:554/h264").unwrap();
        assert_eq!(u.username, Some("alice"));
        assert_eq!(u.password, Some("secret"));
        assert_eq!(u.host, "cam.lan");
        assert_eq!(u.port, Some(554));
        assert_eq!(u.path, "/h264");
    }

    #[test]
    fn parse_url_with_username_only() {
        let u = parse_url("rtsp://alice@cam.lan/h264").unwrap();
        assert_eq!(u.username, Some("alice"));
        assert_eq!(u.password, None);
    }

    #[test]
    fn parse_url_path_only() {
        let u = parse_url("rtsp://cam.lan:554/main/sub").unwrap();
        assert_eq!(u.path, "/main/sub");
    }

    #[test]
    fn parse_url_ipv6_bracketed() {
        let u = parse_url("rtp://[2001:db8::1]:5004/").unwrap();
        assert_eq!(u.host, "2001:db8::1");
        assert_eq!(u.port, Some(5004));
        assert_eq!(u.path, "/");
    }

    #[test]
    fn parse_url_ipv6_no_port() {
        let u = parse_url("rtp://[::1]").unwrap();
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, None);
    }

    #[test]
    fn parse_url_ipv6_unclosed_bracket_rejected() {
        let err = parse_url("rtp://[::1:5004").unwrap_err();
        assert!(matches!(err, UrlError::UnclosedIpv6Bracket));
    }

    #[test]
    fn parse_url_query_pairs() {
        let u = parse_url("srt://h:9000?streamid=front&latency=200").unwrap();
        assert_eq!(u.query.len(), 2);
        assert_eq!(u.query[0].0.as_ref(), "streamid");
        assert_eq!(u.query[0].1.as_ref(), "front");
        assert_eq!(u.query[1].0.as_ref(), "latency");
        assert_eq!(u.query[1].1.as_ref(), "200");
    }

    #[test]
    fn parse_url_query_value_percent_decoded() {
        // `%20` → space, `%3D` → `=` inside a value.
        let u = parse_url("srt://h:9000?passphrase=hello%20world%3Dx").unwrap();
        assert_eq!(u.query[0].0.as_ref(), "passphrase");
        assert_eq!(u.query[0].1.as_ref(), "hello world=x");
    }

    #[test]
    fn parse_url_query_value_without_eq() {
        // `?flag&latency=200` — flag has no `=`, value is empty.
        let u = parse_url("srt://h:9000?flag&latency=200").unwrap();
        assert_eq!(u.query[0].0.as_ref(), "flag");
        assert_eq!(u.query[0].1.as_ref(), "");
        assert_eq!(u.query[1].0.as_ref(), "latency");
        assert_eq!(u.query[1].1.as_ref(), "200");
    }

    #[test]
    fn parse_url_query_bad_percent_rejected() {
        let err = parse_url("srt://h:9000?key=%ZZ").unwrap_err();
        assert!(matches!(err, UrlError::BadPercentEncoding { .. }));
    }

    #[test]
    fn parse_url_query_truncated_percent_rejected() {
        let err = parse_url("srt://h:9000?key=%2").unwrap_err();
        assert!(matches!(err, UrlError::BadPercentEncoding { .. }));
    }

    #[test]
    fn parse_url_query_value_non_utf8_rejected() {
        // %FE and %FF are valid hex but never start a valid UTF-8 sequence.
        let err = parse_url("srt://h:9000?key=%FE%FF").unwrap_err();
        assert!(matches!(err, UrlError::BadPercentEncoding { .. }));
    }

    #[test]
    fn parse_host_port_ipv4() {
        let (ip, port) = parse_host_port("192.168.1.10:5004").unwrap();
        assert_eq!(ip, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)));
        assert_eq!(port, 5004);
    }

    #[test]
    fn parse_host_port_ipv6() {
        let (ip, port) = parse_host_port("[2001:db8::1]:5004").unwrap();
        assert_eq!(ip, IpAddr::V6("2001:db8::1".parse().unwrap()));
        assert_eq!(port, 5004);
    }

    #[test]
    fn parse_host_port_rejects_non_literal_host() {
        // parse_host_port requires a literal IP; domain names need DNS
        // resolution which is the caller's responsibility.
        let err = parse_host_port("cam.lan:554").unwrap_err();
        assert!(matches!(err, UrlError::InvalidPort { .. }));
    }

    #[test]
    fn parse_host_port_rejects_bare_ip_without_port() {
        // `parse_host_port` requires both host AND port. A bare IPv4 string
        // without `:port` should yield MissingPort (not InvalidPort).
        let err = parse_host_port("192.168.1.10").unwrap_err();
        assert!(matches!(err, UrlError::MissingPort));
    }

    #[test]
    fn a_cors_origin_is_any_or_one_http_origin() {
        for good in [
            "*",
            "https://ui.example",
            "http://10.0.0.5:8080",
            "http://localhost:3000",
            "https://xn--bcher-kva.example",
            "https://my_host.example.:1",
            "https://[2001:db8::1]",
            "http://[::1]:65535",
            // The other scheme's default port is no default here.
            "http://ui.example:443",
            "https://ui.example:80",
            "https://ui.example:4430",
            "https://ui.example:0",
            "https://[2001:db8:0:1:1:1:1:1]",
            "https://[2001:db8:0:0:1::]",
            "https://[2001:db8::1:0:0:1]",
            "https://[::ffff:a00:5]",
            "https://10.0.0.5.example",
            "https://1e2",
        ] {
            assert_eq!(check_cors_origin(good), Ok(()), "{good}");
        }
    }

    #[test]
    fn a_cors_origin_of_any_other_form_is_refused() {
        for bad in [
            "",
            "null",
            "**",
            "*.example",
            "https://*.example",
            "ui.example",
            "//ui.example",
            "ftp://ui.example",
            "HTTPS://ui.example",
            "https:ui.example",
            "https://",
            "https://:443",
            "https://ui.example/",
            "https://ui.example/path",
            "https://ui.example?q",
            "https://ui.example#f",
            "https://user@ui.example",
            "https://ui.example:",
            "https://ui.example:+80",
            "https://ui.example:65536",
            "https://ui.example:80:80",
            "https://ui example",
            " https://ui.example",
            "https://ui.example ",
            "https://ui.example\t",
            "https://a.example,https://b.example",
            "https://a.example https://b.example",
            "https://ui.example\r\nX-Evil: 1",
            "https://ui.example\n",
            "https://ui.example\0",
            "https://ui.example\u{7f}",
            "https://b\u{fc}cher.example",
            "https://ui%2eexample",
            "https://2001:db8::1",
            "https://[2001:db8::1",
            "https://[2001:db8::1]x",
            "https://[]",
            "https://[ui.example]",
            "https://[fe80::1%25eth0]",
        ] {
            let why = check_cors_origin(bad).expect_err(bad);
            assert!(!why.contains("Evil"), "{why}");
        }
    }

    /// A browser never sends these, so such a value would match no page.
    #[test]
    fn a_cors_origin_spelled_as_no_browser_spells_it_is_refused() {
        for (bad, names) in [
            ("https://UI.example", "lower case"),
            ("https://ui.examplE:8443", "lower case"),
            ("https://[2001:DB8::1]", "lower case"),
            ("https://ui.example:443", "without `:443`"),
            ("https://ui.example:0443", "without `:443`"),
            ("https://[2001:db8::1]:443", "without `:443`"),
            ("http://ui.example:80", "without `:80`"),
            ("http://10.0.0.5:80", "without `:80`"),
            ("http://[::1]:80", "without `:80`"),
            ("https://ui.example:08080", "leading zeros"),
            ("https://[2001:db8::1]:08443", "leading zeros"),
            ("https://ui.example:00", "leading zeros"),
            ("https://[2001:0db8::1]", "shortest form"),
            ("https://[2001:db8:0:0:0:0:0:1]", "shortest form"),
            ("https://[2001:db8:0:0:1::1]:8443", "shortest form"),
            // A browser writes an IPv4-mapped address in hexadecimal.
            ("https://[::ffff:10.0.0.5]", "shortest form"),
            ("http://010.0.0.5", "four decimal numbers"),
            ("http://10.5", "four decimal numbers"),
            ("http://10.0.0.5.", "four decimal numbers"),
            ("http://0x7f000001", "four decimal numbers"),
            ("http://10.0.0.256", "four decimal numbers"),
        ] {
            let why = check_cors_origin(bad).expect_err(bad);
            assert!(why.contains(names), "{bad}: {why}");
        }
    }

    #[test]
    fn is_multicast_v4_classifies_correctly() {
        assert!(is_multicast_v4(Ipv4Addr::new(239, 0, 0, 1)));
        assert!(is_multicast_v4(Ipv4Addr::new(224, 0, 0, 1)));
        assert!(!is_multicast_v4(Ipv4Addr::new(192, 168, 1, 1)));
        assert!(!is_multicast_v4(Ipv4Addr::new(240, 0, 0, 1))); // class E
    }

    #[test]
    fn is_multicast_v6_classifies_correctly() {
        assert!(is_multicast_v6("ff00::1".parse().unwrap()));
        assert!(is_multicast_v6("ff05::1".parse().unwrap()));
        assert!(!is_multicast_v6("2001:db8::1".parse().unwrap()));
        assert!(!is_multicast_v6("::1".parse().unwrap()));
    }

    #[test]
    fn parse_url_ipv6_trailing_garbage_rejected() {
        let err = parse_url("rtp://[::1]garbage").unwrap_err();
        assert!(matches!(err, UrlError::MalformedIpv6Literal { .. }));
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn debug_of_a_parsed_url_redacts_the_password_and_secret_values() {
        let p = parse_url("srt://u:pw-sentinel@h:1?passphrase=pp-sentinel&latency=5").unwrap();
        let d = alloc::format!("{p:?}");
        assert!(
            !d.contains("pw-sentinel") && !d.contains("pp-sentinel"),
            "{d}"
        );
        for kept in ["\"u\"", "passphrase", "latency", "\"5\""] {
            assert!(d.contains(kept), "{kept} missing from {d}");
        }
    }

    #[test]
    fn debug_hides_a_password_tail_split_into_the_path_or_query() {
        for url in [
            "rtsp://u:12345/tail-sentinel@h",
            "rtsp://u:12345?tail-sentinel@h",
            "rtsp://u:12345?head-sentinel&tail@h",
            "rtsp://u:12345/tail-sentinel@h?latency=5",
            "srt://u:p@ss-sentinel/word@h",
            "srt://u:p@ss-sentinel:12/w@h",
            "rtsp://u:secret-sentinel:12345/tail@h",
            "rtsp://u:secret-sentinel:12345?x=tail@h",
        ] {
            let p = parse_url(url).unwrap();
            let d = alloc::format!("{p:?}");
            assert!(
                !d.contains("12345") && !d.contains("sentinel"),
                "{url}: {d}"
            );
        }
        let d = alloc::format!(
            "{:?}",
            parse_url("rtsp://u:12345/tail@h?latency=5").unwrap()
        );
        for kept in ["latency", "\"5\""] {
            assert!(d.contains(kept), "{kept} missing from {d}");
        }
    }

    #[test]
    fn debug_of_an_ordinary_url_is_unchanged() {
        let d = alloc::format!(
            "{:?}",
            parse_url("rtsp://cam@h:554/live?latency=5").unwrap()
        );
        assert_eq!(
            d,
            "ParsedUrl { scheme: \"rtsp\", username: Some(\"cam\"), password: None, host: \"h\", \
             port: Some(554), path: \"/live\", query: [(\"latency\", \"5\")] }"
        );
    }

    #[test]
    fn debug_of_a_bad_query_value_redacts_a_secret_value() {
        let d = alloc::format!("{:?}", bad_value("passphrase", "hunter2", "x".into()));
        assert!(!d.contains("hunter2") && d.contains("<redacted>"), "{d}");
        let d = alloc::format!("{:?}", bad_value("latency", "hunter2", "x".into()));
        assert!(d.contains("hunter2"), "{d}");
    }

    #[test]
    fn parsed_url_fields_are_unchanged() {
        assert_eq!(
            parse_url("srt://u:p@h:1/x?latency=5").unwrap(),
            ParsedUrl {
                scheme: "srt",
                username: Some("u"),
                password: Some("p"),
                host: "h",
                port: Some(1),
                path: "/x",
                query: alloc::vec![(Cow::Borrowed("latency"), Cow::Borrowed("5"))],
            }
        );
    }
}
