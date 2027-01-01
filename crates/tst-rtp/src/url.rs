//! `rtp://host:port?key=value&...` URL parsing, plus `rtsp://` and
//! `rtsps://` URL parsing for the RTSP client.
//!
//! **Stability: Stable** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
//!
//! Built on the scheme-neutral [`tst_core::url::common`] helpers. The
//! `rtp://` shape is parsed by [`RtpUrl`]; the
//! `rtsp://` / `rtsps://` shapes are parsed by [`RtspUrl`] (consumed by
//! the RTSP client; see `crate::rtsp`).
//!
//! Supported `rtp://` query keys:
//!
//! | Key | Value | Default |
//! |---|---|---|
//! | `ttl` | 1..=255; applied to multicast sends only (a unicast send keeps the OS default) | 8 (multicast send) |
//! | `iface` | the IPv4 address of a local interface; multicast URLs only. An `rtp://` transport refuses an interface name (`eth0`) and any `iface` for an IPv6 group when it opens; an RTSP server's IPv6 multicast mount takes an interface name (IPv6 multicast mounts work on Unix only) | OS default |
//! | `pkt_size` | TS payload bytes per datagram, the 12-byte RTP header added on top: a positive multiple of 188 up to [`MAX_PKT_SIZE`] (65 424) (send URLs only; rejected on receive URLs) | 1316 |
//! | `ssrc` | u32 decimal or `0x`-prefixed hex | random |
//! | `pt` | 1..=127, 33 rejected (MPEG-TS) | absent — required by `H264Receiver::listen` |
//! | `recv_timeout` | positive integer milliseconds | absent — no deadline |
//! | `rcvbuf` | `SO_RCVBUF` in bytes, `K`/`M` suffixes accepted (`8M` typical for high-bitrate streams); receive URLs only. Linux clamps to `net.core.rmem_max` — a warning is logged when clamped | OS default |
//! | `sndbuf` | `SO_SNDBUF` in bytes, `K`/`M` suffixes accepted; send URLs only. Linux clamps to `net.core.wmem_max` — a warning is logged when clamped | OS default |
//! | `source` | literal IPv4/IPv6 address; receive URLs only. Accept datagrams only from this IP (any source port); others are dropped and counted in `RtpStats::source_rejected` | absent — any peer |
//!
//! Supported `rtsp[s]://` query keys:
//!
//! | Key | Value | Default |
//! |---|---|---|
//! | `transport` | `tcp` or `udp` | absent → prefer-UDP with TCP fallback |
//! | `rtsp_version` | `1.0` or `2.0` | `1.0` |
//! | `tcp_keepalive` | `SO_KEEPALIVE` idle seconds for the control TCP socket | absent → OS keepalive off |
//! | `recv_timeout` | positive integer milliseconds | absent — no deadline |
//!
//! These four keys are the client's: they are applied and never sent. Every
//! other key of an `rtsp[s]://` URL is the server's (a camera's
//! `?channel=1&subtype=0`): it travels in every request URI and in the
//! Digest `uri=`, byte for byte and never decoded
//! ([`RtspUrl::resource_query`]). So a misspelt client key is sent, not
//! refused. A raw `@` behind the `?` is refused, because it cannot be told
//! from a password that holds a `?`: write it as `%40`. A fragment (`#...`)
//! is not sent.
//!
//! `ttl` is wire-format-shared between IPv4 (`IP_MULTICAST_TTL`) and
//! IPv6 (`IPV6_MULTICAST_HOPS`). The transport applies the right
//! setsockopt based on the destination address family.

use std::net::IpAddr;
use std::time::Duration;

use secrecy::SecretString;
use thiserror::Error;
use tst_core::url::common::{
    ParsedUrl, UrlError as CoreUrlError, parse_byte_size, parse_int_query, parse_url,
    percent_decode,
};
use tst_core::url::query::{QueryKey, lookup};
use tst_core::url::query_may_hold_userinfo;

/// Default RTP payload size: 7 MPEG-TS packets per RTP packet = 1316 B, a
/// 1328-byte datagram with the RTP header (RFC 2250 §2 mandates an integral
/// multiple of 188; 7×188 matches libsrt live-mode payload, and the
/// SocketStats / transport `max_payload` shape we cascade through
/// `Transport`).
pub const DEFAULT_PKT_SIZE: usize = 1316;

/// Largest accepted `pkt_size`: 348 TS packets (65 424 B), the largest
/// 188-multiple whose datagram fits one UDP payload on IPv4 and IPv6.
pub const MAX_PKT_SIZE: usize = 65_424;

/// Largest accepted `ttl`: `u8::MAX`.
const MAX_TTL: u32 = 255;

/// MPEG-TS packet size (RFC 2250 §2).
const TS_PACKET_SIZE: usize = 188;

/// Parsed `rtp://` URL. Construction validates the scheme and query keys
/// but does NOT touch the network — interface names, host resolvability,
/// and bind permissions are checked by the `transport` layer at
/// `connect` / `listen` time.
///
/// Build one with [`RtpUrl::parse`], or with [`RtpUrl::new`] plus field
/// assignment (the fields are public and every key is optional).
#[must_use]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RtpUrl {
    /// A literal IPv4/IPv6 address. Hostnames parse here but are rejected
    /// by `RtpTransport::connect_with` / `listen_with`
    /// (`RtpConnectError::HostNotLiteral`); resolve names yourself and pass
    /// the literal.
    pub host: String,
    /// Port.
    pub port: u16,
    /// `?ttl=N` query key, or `None` to use the default. Applied to
    /// multicast sends only: a unicast send keeps the OS default.
    pub ttl: Option<u8>,
    /// `?iface=192.168.1.50` — the IPv4 address of the local interface a
    /// multicast URL sends on or joins its group on; `None` when absent.
    /// An interface name parses here and is refused when a multicast
    /// `rtp://` transport opens (`RtpConnectError::IfaceUnsupported`), as
    /// is any `iface` for an IPv6 group; a unicast URL does not use it.
    pub iface: Option<String>,
    /// `?pkt_size=N` — TS payload bytes per datagram (a positive multiple
    /// of 188, at most [`MAX_PKT_SIZE`]); the 12-byte RTP header is added
    /// on top, so a datagram is `N + 12` bytes. `RtpTransport::connect_with`
    /// holds a value set here to the same rule.
    /// `None` when the query key is absent; the send path resolves
    /// [`DEFAULT_PKT_SIZE`] at build time. Receive-side entry points
    /// reject `Some` with [`RtpUrlError::RecvPktSize`] — the knob is
    /// send-side only since the recv-ceiling change.
    pub pkt_size: Option<usize>,
    /// `?ssrc=N` — explicit SSRC; `None` means "randomize at construct".
    pub ssrc: Option<u32>,
    /// `?pt=N` — RTP payload type for elementary-stream (H.264) ingest.
    ///
    /// Range 1..=127; value 33 is rejected ("payload type 33 is MPEG-TS —
    /// use the MP2T receiver (no ?pt=)"). Absent for standard MP2T URLs.
    /// Required by [`crate::h264::H264Receiver::listen`]; rejected by the
    /// MP2T constructors (`RtpTransport::connect*` /
    /// `RtpRecvTransport::listen*`).
    pub pt: Option<u8>,
    /// Configured receive deadline (`?recv_timeout=<ms>`, milliseconds).
    /// Applied at transport construction; expiry surfaces as retryable
    /// `Backpressure`. Absent — the default — means no deadline.
    pub recv_timeout: Option<Duration>,
    /// `?rcvbuf=N` — `SO_RCVBUF` for the RTP receive socket, in bytes
    /// (`K`/`M` suffixes accepted). `None` keeps the OS default. Send-side
    /// entry points reject `Some` with [`RtpUrlError::SendRcvbuf`].
    pub rcvbuf: Option<usize>,
    /// `?sndbuf=N` — `SO_SNDBUF` for the RTP send socket, in bytes
    /// (`K`/`M` suffixes accepted). `None` keeps the OS default.
    /// Receive-side entry points reject `Some` with [`RtpUrlError::RecvSndbuf`].
    pub sndbuf: Option<usize>,
    /// `?source=<ip>` — accept RTP datagrams only from this peer IP (the
    /// source port is not checked). Others are dropped and counted in
    /// `RtpStats::source_rejected`. `None` accepts any peer. Send-side
    /// entry points reject `Some` with [`RtpUrlError::SendSource`].
    pub source: Option<IpAddr>,
}

/// Errors specific to parsing the `rtp://` and `rtsp[s]://` URL forms.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum RtpUrlError {
    /// Structural URL parse failure (delegated to `tst_core::url`).
    #[error(transparent)]
    Syntax(#[from] CoreUrlError),
    /// `rtp://` requires a port. We do not pick a default.
    #[error("rtp:// URL requires :port")]
    MissingPort,
    /// Host failed validation for the parser's use case (e.g., DNS name
    /// supplied where an IP literal is required for a server bind, or
    /// non-multicast address for a multicast group).
    #[error("bad host: {detail}")]
    BadHost { detail: String },
    /// `?pkt_size=` supplied to a receive-side entry point. The knob is
    /// send-side only: receive buffers size to the transport's
    /// deliverable ceiling automatically.
    #[error(
        "pkt_size is a send-side knob; receive buffers size to the transport's deliverable ceiling automatically — remove ?pkt_size= from receiver URLs"
    )]
    RecvPktSize,
    /// `?sndbuf=` supplied to a receive-side entry point.
    #[error("sndbuf is a send-side knob — remove ?sndbuf= from receiver URLs (use ?rcvbuf=)")]
    RecvSndbuf,
    /// `?rcvbuf=` supplied to a send-side entry point.
    #[error("rcvbuf is a receive-side knob — remove ?rcvbuf= from sender URLs (use ?sndbuf=)")]
    SendRcvbuf,
    /// `?source=` supplied to a send-side entry point.
    #[error(
        "source is a receive-side filter (accept datagrams only from that IP) — remove ?source= from sender URLs"
    )]
    SendSource,
    /// URL scheme is not the one the parser invoked accepts: anything but
    /// `rtp` for [`RtpUrl`], anything but `rtsp` / `rtsps` for [`RtspUrl`].
    #[error("unsupported scheme: {scheme}")]
    BadScheme { scheme: String },
    /// Query parameter key is recognized but its value is invalid
    /// (e.g., `?transport=quic` on an `rtsp://` URL, `?ttl=0` on an
    /// `rtp://` URL). `value` is the text as written; when the key has a
    /// range or syntax rule it is followed by the reason in parentheses.
    ///
    /// Also the refusal of an `rtsp[s]://` URL with an `@` behind its `?`
    /// ([`RtspUrl::parse`]): `key` is then `<redacted>` and `value` is
    /// `<redacted>` followed by the reason.
    #[error("bad value for query parameter {key}: {value}")]
    BadQuery { key: String, value: String },
    /// Query parameter key is not recognized. (The full set is documented
    /// in the module rustdoc tables.) An `rtp://` URL rejects an unknown
    /// key hard so typos don't silently get ignored, and so does an
    /// `rtsp[s]://` URL checked for a server bind
    /// ([`RtspUrl::validate_for_server_bind`]); an `rtsp[s]://` URL a
    /// client parses sends such a key to the server instead.
    #[error("unknown query parameter: {key}")]
    UnknownQueryKey { key: String },
}

type Applied = Result<(), RtpUrlError>;

/// What stands in an error for text taken from a URL whose query may hold
/// the tail of a password.
const WITHHELD: &str = "<redacted>";

impl RtpUrlError {
    /// This error with the key and value text taken from the URL replaced
    /// by `<redacted>`, for a URL whose query may hold the tail of a
    /// password ([`query_may_hold_userinfo`]). The variant is unchanged.
    fn withhold_text(self) -> Self {
        match self {
            Self::Syntax(e) => Self::Syntax(e.withhold_text()),
            Self::BadQuery { .. } => Self::BadQuery {
                key: WITHHELD.into(),
                value: WITHHELD.into(),
            },
            Self::UnknownQueryKey { .. } => Self::UnknownQueryKey {
                key: WITHHELD.into(),
            },
            other => other,
        }
    }

    /// `self`, withheld when `url`'s query may hold a password tail.
    fn withheld_for(self, url: &str) -> Self {
        if query_may_hold_userinfo(url) {
            self.withhold_text()
        } else {
            self
        }
    }
}

/// `BadQuery` for `key` given as `value`; a non-empty `detail` is appended
/// in parentheses.
pub(crate) fn bad_query(key: &str, value: &str, detail: &str) -> RtpUrlError {
    let value = if detail.is_empty() {
        value.to_string()
    } else {
        format!("{value} ({detail})")
    };
    RtpUrlError::BadQuery {
        key: key.to_string(),
        value,
    }
}

/// Walks `pairs` through `table` in URL order (a later duplicate wins);
/// a key the table lacks is `UnknownQueryKey`.
fn apply_pairs<C>(
    table: &[QueryKey<C, RtpUrlError>],
    cfg: &mut C,
    pairs: &[(impl AsRef<str>, impl AsRef<str>)],
) -> Applied {
    for (k, v) in pairs {
        let (k, v) = (k.as_ref(), v.as_ref());
        match lookup(table, k) {
            Some(row) => (row.apply)(cfg, k, v)?,
            None => return Err(RtpUrlError::UnknownQueryKey { key: k.to_string() }),
        }
    }
    Ok(())
}

impl RtpUrl {
    /// A URL for `host:port` with no query keys set, for building one in
    /// code instead of parsing a string. `host` must be a literal IP
    /// (multicast group or unicast destination) to be opened.
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            ..Self::default()
        }
    }

    /// Parse `rtp://host:port[?key=value&...]`.
    ///
    /// On success, all fields are validated independently — the
    /// transport layer doesn't need to re-check ranges. The `host`
    /// field is preserved as-written (no DNS resolution at this stage).
    ///
    /// # Errors
    ///
    /// Returns [`RtpUrlError`] when structural parsing fails, the scheme is
    /// not `rtp`, the port is missing, a query value is invalid, or a
    /// query key is not one of the table above. When an `@` follows the
    /// `?` (a password holding a raw `?` puts its tail in the query), the
    /// error's key and value text is `<redacted>`.
    pub fn parse(s: &str) -> Result<Self, RtpUrlError> {
        Self::parse_unredacted(s).map_err(|e| e.withheld_for(s))
    }

    fn parse_unredacted(s: &str) -> Result<Self, RtpUrlError> {
        let ParsedUrl {
            scheme,
            host,
            port,
            query,
            ..
        } = parse_url(s)?;
        if !scheme.eq_ignore_ascii_case("rtp") {
            return Err(RtpUrlError::BadScheme {
                scheme: scheme.to_string(),
            });
        }
        let port = port.ok_or(RtpUrlError::MissingPort)?;
        let mut url = Self::new(host, port);
        apply_pairs(URL_KEYS_RTP, &mut url, &query)?;
        Ok(url)
    }
}

fn parse_ttl(v: &str) -> Result<u8, String> {
    let n: u32 = v
        .parse()
        .map_err(|e: std::num::ParseIntError| e.to_string())?;
    if !(1..=MAX_TTL).contains(&n) {
        return Err(format!("must be in 1..={MAX_TTL}"));
    }
    Ok(n as u8)
}

fn parse_pkt_size(v: &str) -> Result<usize, String> {
    let n: usize = v
        .parse()
        .map_err(|e: std::num::ParseIntError| e.to_string())?;
    check_pkt_size(n)
}

/// The rule for a `pkt_size`, from the URL key or set on
/// [`RtpUrl::pkt_size`]: the refusal's text, or `n`.
pub(crate) fn check_pkt_size(n: usize) -> Result<usize, String> {
    if n == 0 || !n.is_multiple_of(TS_PACKET_SIZE) || n > MAX_PKT_SIZE {
        return Err(format!(
            "must be a positive multiple of {TS_PACKET_SIZE} no larger than {MAX_PKT_SIZE}"
        ));
    }
    Ok(n)
}

fn parse_ssrc(v: &str) -> Result<u32, String> {
    let (radix, body) = if let Some(rest) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        (16, rest)
    } else {
        (10, v)
    };
    u32::from_str_radix(body, radix).map_err(|e| e.to_string())
}

fn parse_pt(v: &str) -> Result<u8, String> {
    let n: u32 = v
        .parse()
        .map_err(|e: std::num::ParseIntError| e.to_string())?;
    if n == 33 {
        return Err("payload type 33 is MPEG-TS — use the MP2T receiver (no ?pt=)".to_string());
    }
    if !(1..=127).contains(&n) {
        return Err("must be in 1..=127 (excluding 33, which is MPEG-TS)".to_string());
    }
    Ok(n as u8)
}

fn parse_recv_timeout(v: &str) -> Result<Duration, String> {
    let ms: u64 = v
        .parse()
        .map_err(|e: std::num::ParseIntError| e.to_string())?;
    if ms == 0 {
        return Err("must be nonzero".to_string());
    }
    Ok(Duration::from_millis(ms))
}

fn set_ttl(c: &mut RtpUrl, _key: &str, v: &str) -> Applied {
    c.ttl = Some(parse_ttl(v).map_err(|d| bad_query("ttl", v, &d))?);
    Ok(())
}

fn set_iface(c: &mut RtpUrl, _key: &str, v: &str) -> Applied {
    // Interface name OR literal IPv4 (libsrt-style: `?iface=192.168.1.50`).
    // We don't restrict ASCII here; OS interface names can be Unicode on
    // some platforms.
    let has_space = v.chars().any(|c| c.is_whitespace());
    if v.is_empty() || (has_space && v.parse::<IpAddr>().is_err()) {
        return Err(bad_query("iface", v, ""));
    }
    c.iface = Some(v.to_string());
    Ok(())
}

fn set_pkt_size(c: &mut RtpUrl, _key: &str, v: &str) -> Applied {
    c.pkt_size = Some(parse_pkt_size(v).map_err(|d| bad_query("pkt_size", v, &d))?);
    Ok(())
}

fn set_ssrc(c: &mut RtpUrl, _key: &str, v: &str) -> Applied {
    c.ssrc = Some(parse_ssrc(v).map_err(|d| bad_query("ssrc", v, &d))?);
    Ok(())
}

fn set_pt(c: &mut RtpUrl, _key: &str, v: &str) -> Applied {
    c.pt = Some(parse_pt(v).map_err(|d| bad_query("pt", v, &d))?);
    Ok(())
}

fn set_recv_timeout(c: &mut RtpUrl, _key: &str, v: &str) -> Applied {
    c.recv_timeout = Some(parse_recv_timeout(v).map_err(|d| bad_query("recv_timeout", v, &d))?);
    Ok(())
}

fn set_rcvbuf(c: &mut RtpUrl, _key: &str, v: &str) -> Applied {
    c.rcvbuf = Some(parse_byte_size(v).map_err(|_| bad_query("rcvbuf", v, ""))?);
    Ok(())
}

fn set_sndbuf(c: &mut RtpUrl, _key: &str, v: &str) -> Applied {
    c.sndbuf = Some(parse_byte_size(v).map_err(|_| bad_query("sndbuf", v, ""))?);
    Ok(())
}

/// `?source=` takes a literal IP only: the filter compares peer addresses,
/// and a hostname would need a resolution policy this parser does not have.
fn set_source(c: &mut RtpUrl, _key: &str, v: &str) -> Applied {
    c.source = Some(
        v.parse::<IpAddr>()
            .map_err(|_| bad_query("source", v, ""))?,
    );
    Ok(())
}

/// The query keys an `rtp://` URL applies to an [`RtpUrl`]; the parser and
/// the generated key documentation both read this table. Unknown keys are
/// rejected. The send-only and receive-only rules are checked by the
/// transport entry points, after parsing.
#[doc(hidden)]
pub const URL_KEYS_RTP: &[QueryKey<RtpUrl, RtpUrlError>] = &[
    QueryKey::new(
        "ttl",
        &[],
        "Multicast TTL / hop limit (send)",
        "1..=255; default 8; applied to multicast sends only (a unicast send keeps the OS default)",
        set_ttl,
    ),
    QueryKey::new(
        "iface",
        &[],
        "Multicast interface",
        "the IPv4 address of a local interface; multicast URLs only. An `rtp://` transport refuses an interface name and any `iface` for an IPv6 group when it opens; an RTSP server's IPv6 multicast mount takes an interface name (IPv6 multicast mounts work on Unix only)",
        set_iface,
    ),
    QueryKey::new(
        "pkt_size",
        &[],
        "TS payload bytes per datagram (send URLs only)",
        "positive multiple of 188, at most 65 424 (348 TS packets); default 1316 (seven TS packets); the 12-byte RTP header is added on top, so a datagram is `pkt_size` + 12 bytes",
        set_pkt_size,
    ),
    QueryKey::new(
        "ssrc",
        &[],
        "Synchronization source",
        "u32 decimal or `0x` hex; default random",
        set_ssrc,
    ),
    QueryKey::new(
        "pt",
        &[],
        "Payload type for elementary-stream ingest",
        "1..=127 except 33",
        set_pt,
    ),
    QueryKey::new(
        "recv_timeout",
        &[],
        "Receive deadline",
        "milliseconds, nonzero",
        set_recv_timeout,
    ),
    QueryKey::new(
        "rcvbuf",
        &[],
        "`SO_RCVBUF` (receive URLs only)",
        "bytes, `K`/`M` suffixes",
        set_rcvbuf,
    ),
    QueryKey::new(
        "sndbuf",
        &[],
        "`SO_SNDBUF` (send URLs only)",
        "bytes, `K`/`M` suffixes",
        set_sndbuf,
    ),
    QueryKey::new(
        "source",
        &[],
        "Accept datagrams only from this peer (receive URLs only)",
        "IPv4 or IPv6 literal",
        set_source,
    ),
];

/// RTSP URL scheme — distinguishes plain RTSP from RTSP-over-TLS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RtspScheme {
    /// Plain `rtsp://` — TCP control connection without TLS.
    Rtsp,
    /// `rtsps://` — TCP control connection wrapped in rustls.
    /// Requires cargo feature `tls`; URL parses fine without the
    /// feature but `RtspClient::connect` will reject it.
    Rtsps,
}

/// Wire-format version of outgoing RTSP request lines.
///
/// Most deployed IP cameras only understand `RTSP/1.0` (RFC 2326), the
/// default. The client writes the chosen version on its request lines and
/// parses the replies of either; it sends the same headers for both.
/// `RTSP/2.0` "is not backwards compatible other than in the basic version
/// negotiation mechanism" (RFC 7826 §1), and a 2.0 server may rely on
/// headers this client neither sends nor reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RtspVersion {
    /// `RTSP/1.0` per RFC 2326.
    V1_0,
    /// `RTSP/2.0` per RFC 7826.
    V2_0,
}

impl RtspVersion {
    /// Returns the wire-format string used on outgoing request lines
    /// (e.g., `OPTIONS rtsp://cam/h264 RTSP/1.0`).
    #[must_use]
    pub(crate) fn wire_str(self) -> &'static str {
        match self {
            RtspVersion::V1_0 => "RTSP/1.0",
            RtspVersion::V2_0 => "RTSP/2.0",
        }
    }
}

/// Per-URL transport preference — what to send in the SETUP `Transport:`
/// header and how to react to a server 461 Unsupported Transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RtspTransportPref {
    /// `?transport=` absent on `rtsp://` — try UDP first; on 461,
    /// auto-fall-back to TCP-interleaved. (`rtsps://` without the key is
    /// [`ForceTcp`](Self::ForceTcp); this value there is an explicit choice
    /// to send media in the clear.)
    PreferUdp,
    /// `?transport=udp` — try UDP only; a 461 is returned as
    /// `RtspError::Protocol { code: 461, .. }`, without a TCP retry.
    ForceUdp,
    /// `?transport=tcp`, or an `rtsps://` URL without the key — skip the UDP
    /// attempt; SETUP directly with
    /// `RTP/AVP/TCP;interleaved=0-1`.
    ForceTcp,
}

/// Parsed `rtsp://` or `rtsps://` URL.
///
/// Constructed by [`RtspUrl::parse`]; consumed by the RTSP
/// client (`RtspClient::connect_with`).
///
/// Its `Debug` shows neither the password nor a value of the
/// [resource query](Self::resource_query): the names of the query's keys
/// only.
#[derive(Clone)]
pub struct RtspUrl {
    scheme: RtspScheme,
    /// The parsed text carried a query (a `?` outside a fragment, even with
    /// nothing after it). A server refuses a bind URL that has one.
    #[cfg(feature = "rtsp-server")]
    has_query: bool,
    /// The parsed text carried a fragment, which is in no field. A server
    /// refuses a bind URL that has one.
    #[cfg(feature = "rtsp-server")]
    has_fragment: bool,
    /// The query without the client's own keys: see
    /// [`Self::resource_query`].
    resource_query: Option<String>,
    /// Host as written in the URL (literal IP or domain). Parsed lazily
    /// by the RTSP client at connect time.
    pub host: String,
    /// Control-channel TCP port. Defaults to 554 for `rtsp://` and 322
    /// for `rtsps://` when the URL omits the port.
    pub port: u16,
    /// Path component including the leading `/` (empty string when the
    /// URL has no path), without the query and without a fragment. Used
    /// verbatim on the RTSP request line and for Digest `uri=`.
    pub path: String,
    /// `user` from `user[:password]@host`, if present.
    pub username: Option<String>,
    /// `password` from `user:password@host`. Wrapped in [`SecretString`]
    /// so it zeroes on drop and redacts in `Debug` output.
    pub password: Option<SecretString>,
    /// Effective transport preference; see [`RtspTransportPref`].
    pub transport_preference: RtspTransportPref,
    /// Effective RTSP wire-format version; see [`RtspVersion`].
    pub rtsp_version: RtspVersion,
    /// TCP-level `SO_KEEPALIVE` idle time for the control socket
    /// (`?tcp_keepalive=N` seconds), or `None` (default) to leave the OS
    /// keepalive off. Distinct from the RTSP-level keepalive ping
    /// cadence (`RtspClientBuilder::keepalive_interval`): this knob makes
    /// the kernel probe an idle connection so a peer that vanished
    /// without FIN/RST eventually errors the socket.
    pub tcp_keepalive: Option<Duration>,
    /// Configured receive deadline (`?recv_timeout=<ms>`, milliseconds).
    /// Applied at transport construction; expiry surfaces as retryable
    /// `Backpressure`. Client-local on rtsp URLs — never rendered to the
    /// wire.
    pub recv_timeout: Option<Duration>,
}

/// The text of an `rtsp[s]://` URL, parsed or not, as it may be shown in
/// a `Debug`, a `repr`, a `toString` or a log line: what
/// [`tst_core::url::redact_url`] hides (the password) is hidden, and so is
/// every value of the query that is not one of the client's own keys'
/// ([`URL_KEYS_RTSP`], in their plain spelling). The names of the keys
/// stay, so a reader sees what goes to the server; a part without `=`,
/// which may be a bare token, is hidden whole. `redact_url` alone knows
/// seven key names; a server's token may go under any name.
///
/// For the bindings, whose configuration objects hold the URL as text.
#[doc(hidden)]
#[must_use]
pub fn rtsp_url_for_display(url: &str) -> String {
    let redacted = tst_core::url::redact_url(url);
    let query = redacted
        .find("://")
        .and_then(|sep| redacted[sep..].find('?').map(|q| sep + q + 1));
    match query {
        Some(at) => format!("{}{}", &redacted[..at], query_names_only(&redacted[at..])),
        None => redacted,
    }
}

/// `query` with each value replaced by `<redacted>`, but for the values of
/// the client's own keys in their plain spelling; a part without `=` is
/// replaced whole, an empty part and an empty value stay.
fn query_names_only(query: &str) -> String {
    let shown = |part: &str| match part.split_once('=') {
        Some((key, value))
            if value.is_empty() || URL_KEYS_RTSP.iter().any(|row| row.canonical == key) =>
        {
            part.to_string()
        }
        Some((key, _)) => format!("{key}={WITHHELD}"),
        None if part.is_empty() => String::new(),
        None => WITHHELD.to_string(),
    };
    query.split('&').map(shown).collect::<Vec<_>>().join("&")
}

// Hand-written: a `{:?}` lands in logs and panic messages, and the query
// for the server may hold a token. Its key names are shown, no value.
impl std::fmt::Debug for RtspUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut d = f.debug_struct("RtspUrl");
        d.field("scheme", &self.scheme);
        #[cfg(feature = "rtsp-server")]
        d.field("has_query", &self.has_query)
            .field("has_fragment", &self.has_fragment);
        d.field(
            "resource_query",
            &self.resource_query.as_deref().map(query_names_only),
        )
        .field("host", &self.host)
        .field("port", &self.port)
        .field("path", &self.path)
        .field("username", &self.username)
        .field("password", &self.password)
        .field("transport_preference", &self.transport_preference)
        .field("rtsp_version", &self.rtsp_version)
        .field("tcp_keepalive", &self.tcp_keepalive)
        .field("recv_timeout", &self.recv_timeout)
        .finish()
    }
}

/// An `rtsp[s]://` URL's text, divided before anything is decoded.
struct SplitUrl<'a> {
    /// Scheme, authority and path: what `parse_url` reads.
    head: &'a str,
    /// The text behind the first `?` up to a fragment; `None` without a
    /// `?` outside a fragment.
    raw_query: Option<&'a str>,
    has_fragment: bool,
}

/// Divides `s` at its query and its fragment. The query starts at the first
/// `?` after `://`, where `parse_url` starts it. A fragment starts at the
/// first `#` in the path, which ends the path and takes a `?` behind it
/// along, or else at the first `#` in the query. A `#` before the path
/// stays where it is: the authority may hold a password with a raw `#`.
fn split_query_and_fragment(s: &str) -> SplitUrl<'_> {
    let after = s.find("://").map_or(0, |i| i + 3);
    let (head, raw_query) = match s[after..].find('?') {
        Some(q) => (&s[..after + q], Some(&s[after + q + 1..])),
        None => (s, None),
    };
    let in_path = head[after..]
        .find('/')
        .and_then(|slash| head[after + slash..].find('#').map(|h| after + slash + h));
    if let Some(hash) = in_path {
        return SplitUrl {
            head: &head[..hash],
            raw_query: None,
            has_fragment: true,
        };
    }
    match raw_query.and_then(|q| q.split_once('#')) {
        Some((query, _)) => SplitUrl {
            head,
            raw_query: Some(query),
            has_fragment: true,
        },
        None => SplitUrl {
            head,
            raw_query,
            has_fragment: false,
        },
    }
}

/// A percent-decoding error of the value of the client's key `key`, saying
/// so as `parse_url` does for a query it parses; `named` is unset for a URL
/// whose errors name no key.
fn in_value_of(e: CoreUrlError, key: &str, named: bool) -> RtpUrlError {
    RtpUrlError::Syntax(match e {
        CoreUrlError::BadPercentEncoding { mut detail } => {
            if named {
                detail.push_str(&format!(" in the value of query key '{key}'"));
            } else {
                detail.push_str(" in the value of a query key");
            }
            CoreUrlError::BadPercentEncoding { detail }
        }
        other => other,
    })
}

impl RtspUrl {
    /// Parse an `rtsp://` or `rtsps://` URL into the structured form.
    ///
    /// The client's query parameters:
    /// - `transport=tcp|udp` — see [`RtspTransportPref`]; absent ==
    ///   `PreferUdp` on `rtsp://`, `ForceTcp` on `rtsps://`.
    /// - `rtsp_version=1.0|2.0` — see [`RtspVersion`]; absent == `V1_0`.
    /// - `tcp_keepalive=N` — enable `SO_KEEPALIVE` on the control-channel
    ///   TCP socket with an `N`-second idle time; absent == OS default
    ///   (keepalive off).
    /// - `recv_timeout=N` — configured receive deadline in milliseconds
    ///   (must be nonzero); absent == no deadline.
    ///
    /// A key is one of these under any percent-encoding of its name, and
    /// its value is percent-decoded. Every other `&`-separated part of the
    /// query, an empty one included, is the server's and is kept as
    /// written ([`Self::resource_query`]): the query is "from the
    /// requester's perspective, an opaque string" (RFC 7826 §4.2). The
    /// query starts at the first `?` after `://`.
    ///
    /// A fragment is dropped, as RFC 7826 §4.2 asks of the requester: it
    /// starts at the first `#` in the path or the query. A `#` before the
    /// path is not one (a password may hold a raw `#`).
    ///
    /// # Errors
    ///
    /// Returns [`RtpUrlError`] when structural URL parsing fails
    /// ([`RtpUrlError::Syntax`]), when the scheme is not `rtsp` / `rtsps`
    /// ([`RtpUrlError::BadScheme`]), or when one of the client's keys has
    /// an invalid value ([`RtpUrlError::BadQuery`]).
    ///
    /// An `@` anywhere behind the first `?` is refused with
    /// [`RtpUrlError::BadQuery`], whose key and value text is `<redacted>`:
    /// a password holding a raw `?` puts its tail there, where it would be
    /// dialled as a port and sent as the server's query. Write an `@` in a
    /// query as `%40`, and a `?` in a password as `%3F`.
    ///
    /// A URL whose path holds a raw `@` is parsed and logged with one
    /// `warn` that shows nothing of it: `rtsp://user:123/ss@cam/live` is a
    /// legal URL whose host is `user` and port 123, which is what a password
    /// with a raw `/` after digits gives. Write a `/` in a password as
    /// `%2F`.
    pub fn parse(s: &str) -> Result<Self, RtpUrlError> {
        let parsed = Self::parse_unredacted(s);
        if !query_may_hold_userinfo(s) {
            if let Ok(url) = &parsed {
                url.log_server_keys();
                // `rtsp://user:123/ss@cam/live` is a legal URL whose host is
                // `user` and port 123 (RFC 3986): a password with a raw `/`
                // after digits dials the user name. Said without a word of
                // the URL, which may hold that password.
                if url.path.contains('@') {
                    tracing::warn!(
                        "an rtsp URL's path holds '@': if it belongs to a password, write the \
                         password's '/' as %2F"
                    );
                }
            }
            return parsed;
        }
        match parsed.map_err(RtpUrlError::withhold_text) {
            // The text of this refusal is fixed: it must not depend on what
            // the query holds, which may be a password's tail.
            Ok(_) | Err(RtpUrlError::BadQuery { .. }) => Err(RtpUrlError::BadQuery {
                key: WITHHELD.into(),
                value: format!(
                    "{WITHHELD} (an '@' behind the '?' of an rtsp URL cannot be told from a \
                     password that holds a '?': write '@' as %40 in a query and '?' as %3F in \
                     a password)"
                ),
            }),
            Err(other) => Err(other),
        }
    }

    fn parse_unredacted(s: &str) -> Result<Self, RtpUrlError> {
        let SplitUrl {
            head,
            raw_query,
            has_fragment,
        } = split_query_and_fragment(s);
        // `parse_url` sees no query, so no byte of the server's is decoded.
        let parsed = parse_url(head).map_err(RtpUrlError::Syntax)?;
        let scheme = match parsed.scheme {
            "rtsp" => RtspScheme::Rtsp,
            "rtsps" => RtspScheme::Rtsps,
            other => {
                return Err(RtpUrlError::BadScheme {
                    scheme: other.to_string(),
                });
            }
        };
        let default_port = match scheme {
            RtspScheme::Rtsp => 554,
            RtspScheme::Rtsps => 322,
        };
        let port = parsed.port.unwrap_or(default_port);

        let mut url = RtspUrl {
            scheme,
            #[cfg(feature = "rtsp-server")]
            has_query: raw_query.is_some(),
            #[cfg(feature = "rtsp-server")]
            has_fragment,
            resource_query: None,
            host: parsed.host.to_string(),
            port,
            path: parsed.path.to_string(),
            username: None,
            password: None,
            // Media over UDP leaves the TLS tunnel in the clear: an `rtsps://`
            // URL asks for TCP-interleaved unless it says `transport=udp`.
            transport_preference: match scheme {
                RtspScheme::Rtsp => RtspTransportPref::PreferUdp,
                RtspScheme::Rtsps => RtspTransportPref::ForceTcp,
            },
            rtsp_version: RtspVersion::V1_0,
            tcp_keepalive: None,
            recv_timeout: None,
        };
        #[cfg(not(feature = "rtsp-server"))]
        let _ = has_fragment;
        if let Some(query) = raw_query {
            let mut kept: Vec<&str> = Vec::new();
            for segment in query.split('&') {
                let (key, value) = segment.split_once('=').unwrap_or((segment, ""));
                // A name that does not percent-decode is no key of this
                // client's, so the segment is the server's.
                let row = percent_decode(key)
                    .ok()
                    .and_then(|key| lookup(URL_KEYS_RTSP, &key));
                match row {
                    Some(row) => {
                        let value = percent_decode(value).map_err(|e| {
                            in_value_of(e, row.canonical, !query_may_hold_userinfo(s))
                        })?;
                        (row.apply)(&mut url, row.canonical, &value)?;
                    }
                    None => kept.push(segment),
                }
            }
            // The server's segments with their separators: joining them is
            // the query with each of the client's segments and one `&`
            // beside it taken out.
            let kept = kept.join("&");
            url.resource_query = (!kept.is_empty()).then_some(kept);
        }

        // Userinfo is percent-decoded: `parse_url` hands it
        // over verbatim; the encoded form is the only way to put
        // `@ : / ? #` in a credential and every other RTSP client decodes.
        url.username = parsed
            .username
            .map(percent_decode)
            .transpose()
            .map_err(RtpUrlError::Syntax)?
            .map(|u| u.into_owned());
        url.password = parsed
            .password
            .map(percent_decode)
            .transpose()
            .map_err(RtpUrlError::Syntax)?
            .map(|p| SecretString::new(p.into_owned().into()));
        Ok(url)
    }

    /// The URL scheme (`rtsp` or `rtsps`).
    #[must_use]
    pub fn scheme(&self) -> RtspScheme {
        self.scheme
    }

    /// The query the URL carries for the server: its text behind the `?`
    /// without the client's own keys (the table in the [module
    /// docs](self)) and without a fragment, otherwise exactly as written
    /// (nothing is decoded or re-encoded, an empty `&`-separated part
    /// stays). `None` when nothing is left. It is sent in every request
    /// URI and is part of [`Self::render_no_credentials`].
    ///
    /// It never holds text of the URL's password (see [`Self::parse`]), but
    /// it may hold a secret of the server's, such as a token, under any
    /// key name. This type's `Debug` shows the names of its keys and no
    /// value; [`tst_core::url::redact_url`] hides the values of the few key
    /// names it knows and no other, so it is not enough for a URL text
    /// that carries such a query.
    #[must_use]
    pub fn resource_query(&self) -> Option<&str> {
        self.resource_query.as_deref()
    }

    /// Whether the parsed text carried a query, an empty one included.
    #[cfg(feature = "rtsp-server")]
    pub(crate) fn has_query(&self) -> bool {
        self.has_query
    }

    /// Whether the parsed text carried a fragment.
    #[cfg(feature = "rtsp-server")]
    pub(crate) fn has_fragment(&self) -> bool {
        self.has_fragment
    }

    /// One `debug` line per key the URL passes to the server, so that a
    /// misspelt client key can be found. A key's name only, never a value,
    /// and nothing of a part without `=` (a bare token).
    fn log_server_keys(&self) {
        let Some(query) = &self.resource_query else {
            return;
        };
        for segment in query.split('&') {
            if let Some((key, _)) = segment.split_once('=') {
                let key = percent_decode(key).unwrap_or(std::borrow::Cow::Borrowed(key));
                tracing::debug!(key = %key, "rtsp URL key passed to the server");
            }
        }
    }

    /// Render the URL string suitable for the Digest `uri=` parameter
    /// and the RTSP request line. Includes scheme, host, port, path and
    /// the [resource query](Self::resource_query); does NOT include user
    /// credentials, the client's own query keys or a fragment.
    ///
    /// IPv6 hosts are stored bracket-stripped (e.g., `::1`); this method
    /// re-brackets them per RFC 3986 §3.2.2 so the rendered URI is valid
    /// (e.g., `rtsp://[::1]:554/live`).
    #[must_use]
    pub fn render_no_credentials(&self) -> String {
        let scheme = match self.scheme {
            RtspScheme::Rtsp => "rtsp",
            RtspScheme::Rtsps => "rtsps",
        };
        // An IPv6 literal contains ':'; IPv4 addresses and DNS names do not.
        let host_str = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let mut out = format!("{}://{}:{}{}", scheme, host_str, self.port, self.path);
        if let Some(query) = &self.resource_query {
            out.push('?');
            out.push_str(query);
        }
        out
    }

    /// Validate the URL is appropriate for `RtspServer::bind(url)`.
    /// Rules: no key but a client's in the query (a server has no one to
    /// pass it to); host must parse as an IP literal (DNS not resolved
    /// server-side); port is permitted to be 0 (kernel-pick).
    ///
    /// # Errors
    ///
    /// Returns [`RtpUrlError::UnknownQueryKey`] naming the first key of the
    /// [resource query](Self::resource_query) when there is one, else
    /// [`RtpUrlError::BadHost`] when the URL's host is not an IP
    /// literal (e.g., a DNS name like `example.com`).
    pub fn validate_for_server_bind(&self) -> Result<(), RtpUrlError> {
        if let Some(query) = &self.resource_query {
            let first = query.split('&').next().unwrap_or_default();
            let key = first.split_once('=').map_or(first, |(key, _)| key);
            let key = percent_decode(key).unwrap_or(std::borrow::Cow::Borrowed(key));
            return Err(RtpUrlError::UnknownQueryKey {
                key: key.into_owned(),
            });
        }
        if self.host.parse::<std::net::IpAddr>().is_err() {
            return Err(RtpUrlError::BadHost {
                detail: format!("server bind requires an IP literal; got '{}'", self.host),
            });
        }
        Ok(())
    }
}

fn set_transport(c: &mut RtspUrl, _key: &str, v: &str) -> Applied {
    c.transport_preference = match v {
        "tcp" => RtspTransportPref::ForceTcp,
        "udp" => RtspTransportPref::ForceUdp,
        other => return Err(bad_query("transport", other, "")),
    };
    Ok(())
}

fn set_rtsp_version(c: &mut RtspUrl, _key: &str, v: &str) -> Applied {
    c.rtsp_version = match v {
        "1.0" => RtspVersion::V1_0,
        "2.0" => RtspVersion::V2_0,
        other => return Err(bad_query("rtsp_version", other, "")),
    };
    Ok(())
}

fn set_tcp_keepalive(c: &mut RtspUrl, _key: &str, v: &str) -> Applied {
    let secs: u64 = parse_int_query(v).map_err(|_| bad_query("tcp_keepalive", v, ""))?;
    c.tcp_keepalive = Some(Duration::from_secs(secs));
    Ok(())
}

fn set_rtsp_recv_timeout(c: &mut RtspUrl, _key: &str, v: &str) -> Applied {
    c.recv_timeout = Some(parse_recv_timeout(v).map_err(|d| bad_query("recv_timeout", v, &d))?);
    Ok(())
}

/// The query keys an `rtsp://` or `rtsps://` URL applies to an
/// [`RtspUrl`]; the parser and the generated key documentation both read
/// this table. Every other key is the server's and is sent to it
/// ([`RtspUrl::resource_query`]).
#[doc(hidden)]
pub const URL_KEYS_RTSP: &[QueryKey<RtspUrl, RtpUrlError>] = &[
    QueryKey::new(
        "transport",
        &[],
        "SETUP transport preference",
        "`tcp` or `udp`; default by scheme: `rtsp://` tries UDP first with TCP fallback, `rtsps://` uses TCP-interleaved",
        set_transport,
    ),
    QueryKey::new(
        "rtsp_version",
        &[],
        "Version written on request lines",
        "`1.0` or `2.0`; default `1.0`",
        set_rtsp_version,
    ),
    QueryKey::new(
        "tcp_keepalive",
        &[],
        "`SO_KEEPALIVE` idle time for the control socket",
        "seconds; default OS keepalive off",
        set_tcp_keepalive,
    ),
    QueryKey::new(
        "recv_timeout",
        &[],
        "Receive deadline",
        "milliseconds, nonzero",
        set_rtsp_recv_timeout,
    ),
];

/// Parsed multicast group URL used by
/// `crate::rtsp::server::RtspServer::add_multicast_mount`.
///
/// Form: `rtp://<mcast-ip>:<port>?ttl=N&iface=<interface>`.
#[cfg(feature = "rtsp-server")]
#[derive(Debug, Clone)]
pub(crate) struct MulticastGroup {
    /// Multicast destination address + port. IPv4 in `224.0.0.0/4` or
    /// IPv6 in `ff00::/8`.
    pub addr: std::net::SocketAddr,
    /// `?ttl=N` from the URL; defaults to 8 (multicast send default per
    /// the [`RtpUrl`] table).
    pub ttl: u8,
    /// `?iface=`: an IPv4 literal for an IPv4 group, an interface name for an
    /// IPv6 one; `None` to let the OS pick.
    pub iface: Option<String>,
}

#[cfg(feature = "rtsp-server")]
impl MulticastGroup {
    /// Parse a multicast group URL. Returns an error if the host is not
    /// in the IPv4 multicast range (224.0.0.0/4) or IPv6 multicast range
    /// (ff00::/8), or if the URL syntax is malformed.
    ///
    /// # Errors
    ///
    /// Returns [`RtpUrlError`] propagated from [`RtpUrl::parse`] for
    /// structural errors, [`RtpUrlError::BadHost`] when the host is not a
    /// valid IP literal or is not in a multicast range.
    pub fn parse(url: &str) -> Result<Self, RtpUrlError> {
        let rtp = RtpUrl::parse(url)?;
        let ip: std::net::IpAddr =
            rtp.host
                .parse()
                .map_err(|e: std::net::AddrParseError| RtpUrlError::BadHost {
                    detail: e.to_string(),
                })?;
        let is_mcast = match ip {
            std::net::IpAddr::V4(v) => v.is_multicast(),
            std::net::IpAddr::V6(v) => v.is_multicast(),
        };
        if !is_mcast {
            return Err(RtpUrlError::BadHost {
                detail: format!("address '{}' is not multicast", rtp.host),
            });
        }
        Ok(MulticastGroup {
            addr: std::net::SocketAddr::new(ip, rtp.port),
            ttl: rtp.ttl.unwrap_or(8),
            iface: rtp.iface,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_unicast_url() {
        let u = RtpUrl::parse("rtp://10.0.0.5:5004").unwrap();
        assert_eq!(u.host, "10.0.0.5");
        assert_eq!(u.port, 5004);
        assert!(u.ttl.is_none());
        assert!(u.iface.is_none());
        assert_eq!(u.pkt_size, None);
        assert!(u.ssrc.is_none());
    }

    #[test]
    fn parse_multicast_url_with_ttl_iface() {
        let u = RtpUrl::parse("rtp://239.10.10.1:5004?ttl=8&iface=eth0").unwrap();
        assert_eq!(u.host, "239.10.10.1");
        assert_eq!(u.ttl, Some(8));
        assert_eq!(u.iface, Some("eth0".to_string()));
    }

    #[test]
    fn parse_url_with_pkt_size_and_ssrc() {
        let u = RtpUrl::parse("rtp://239.10.10.1:5004?pkt_size=1316&ssrc=0xCAFEBABE").unwrap();
        assert_eq!(u.pkt_size, Some(1316));
        assert_eq!(u.ssrc, Some(0xCAFE_BABE));
    }

    #[test]
    fn parse_ssrc_decimal() {
        let u = RtpUrl::parse("rtp://h:5004?ssrc=4242").unwrap();
        assert_eq!(u.ssrc, Some(4242));
    }

    /// A URL with a slash missing after its scheme and a `://` further on:
    /// the text before that `://` is no scheme and can hold a secret, so the
    /// refusal names it in neither rendering. A wrong scheme is still named.
    #[test]
    fn a_malformed_scheme_text_is_withheld_from_the_refusal() {
        let refusals = [
            RtpUrl::parse("rtp:/127.0.0.1:5004?source=PRIVATE&next=https://ui.example")
                .unwrap_err(),
            // An `rtsp://` URL's query is split off first: here the password.
            RtspUrl::parse("rtsp:/user:PRIVATE@camera.lan/https://ui.example").unwrap_err(),
        ];
        for e in refusals {
            assert!(matches!(e, RtpUrlError::BadScheme { .. }), "{e:?}");
            for text in [e.to_string(), format!("{e:?}")] {
                assert!(!text.contains("PRIVATE"), "{text}");
                assert!(text.contains("<redacted>"), "{text}");
            }
        }
        let e = RtpUrl::parse("srt://h:9000").unwrap_err();
        assert_eq!(e.to_string(), "unsupported scheme: srt");
        let e = RtspUrl::parse("http://camera.lan/path").unwrap_err();
        assert_eq!(e.to_string(), "unsupported scheme: http");
    }

    #[test]
    fn rejects_non_rtp_scheme() {
        let err = RtpUrl::parse("srt://h:9000").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadScheme { .. }));
    }

    #[test]
    fn rejects_rtsp_scheme() {
        // RTSP is a separate surface, not parsed by RtpUrl.
        let err = RtpUrl::parse("rtsp://camera.lan/path").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadScheme { .. }));
    }

    #[test]
    fn rejects_missing_port() {
        let err = RtpUrl::parse("rtp://239.10.10.1").unwrap_err();
        assert!(matches!(err, RtpUrlError::MissingPort));
    }

    #[test]
    fn rejects_zero_ttl() {
        let err = RtpUrl::parse("rtp://h:5004?ttl=0").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "ttl"));
    }

    #[test]
    fn rejects_oob_ttl() {
        let err = RtpUrl::parse("rtp://h:5004?ttl=256").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "ttl"));
    }

    #[test]
    fn rejects_pkt_size_not_188_multiple() {
        let err = RtpUrl::parse("rtp://h:5004?pkt_size=1500").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "pkt_size"));
    }

    /// A raw `?` in a numeric-prefix password puts its tail in the query;
    /// no parse error may echo it.
    #[test]
    fn errors_withhold_a_query_that_may_hold_a_password_tail() {
        let rtsp = [
            "rtsp://u:12345?secret-tail@cam/live",
            "rtsp://u:12345?transport=hunter2@host",
            "rtsp://u:12345?secret-tail=x%zz@cam/live",
        ];
        let rtp = [
            "rtp://u:12345?secret-tail@host:5004",
            "rtp://u:12345?ttl=hunter2@host:5004",
        ];
        let errs = rtsp
            .iter()
            .map(|u| RtspUrl::parse(u).unwrap_err())
            .chain(rtp.iter().map(|u| RtpUrl::parse(u).unwrap_err()));
        for e in errs {
            for text in [e.to_string(), format!("{e:?}")] {
                assert!(!text.contains("secret-tail"), "{text}");
                assert!(!text.contains("hunter2"), "{text}");
            }
        }
        // Without an `@` after the query the key is still named.
        let e = RtspUrl::parse("rtsp://cam/live?transport=quic").unwrap_err();
        assert!(e.to_string().contains("transport"), "{e}");
        assert!(e.to_string().contains("quic"), "{e}");
    }

    #[test]
    fn pkt_size_ceiling_is_65424() {
        let u = RtpUrl::parse("rtp://h:5004?pkt_size=65424").unwrap();
        assert_eq!(u.pkt_size, Some(65_424));
        assert_eq!(crate::MAX_PKT_SIZE, 65_424);
        let err = RtpUrl::parse("rtp://h:5004?pkt_size=65612").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "pkt_size"));
        assert!(
            err.to_string().contains("no larger than 65424"),
            "the refusal names the ceiling: {err}"
        );
        // A 188-multiple near 2^62 is refused at parse, never sized.
        let err = RtpUrl::parse("rtp://h:5004?pkt_size=4611686018427387940").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "pkt_size"));
    }

    #[test]
    fn rejects_pkt_size_zero() {
        let err = RtpUrl::parse("rtp://h:5004?pkt_size=0").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "pkt_size"));
    }

    #[test]
    fn rejects_unknown_query_key() {
        // `latency` makes sense for srt://; for rtp:// it's a typo.
        let err = RtpUrl::parse("rtp://h:5004?latency=200").unwrap_err();
        assert!(matches!(err, RtpUrlError::UnknownQueryKey { .. }));
    }

    #[test]
    fn rejects_bad_ssrc() {
        let err = RtpUrl::parse("rtp://h:5004?ssrc=notanint").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "ssrc"));
    }

    // ── ?pt= query key tests ──────────────────────────────────────────────

    #[test]
    fn pt_96_parses_ok() {
        let u = RtpUrl::parse("rtp://127.0.0.1:5004?pt=96").unwrap();
        assert_eq!(u.pt, Some(96));
    }

    #[test]
    fn pt_1_parses_ok() {
        let u = RtpUrl::parse("rtp://127.0.0.1:5004?pt=1").unwrap();
        assert_eq!(u.pt, Some(1));
    }

    #[test]
    fn pt_127_parses_ok() {
        let u = RtpUrl::parse("rtp://127.0.0.1:5004?pt=127").unwrap();
        assert_eq!(u.pt, Some(127));
    }

    #[test]
    fn pt_absent_gives_none() {
        let u = RtpUrl::parse("rtp://127.0.0.1:5004").unwrap();
        assert_eq!(u.pt, None);
    }

    #[test]
    fn pt_33_rejected_as_mp2t() {
        let err = RtpUrl::parse("rtp://h:5004?pt=33").unwrap_err();
        assert!(
            matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "pt"),
            "expected BadQuery for pt=33, got {err:?}"
        );
        if let RtpUrlError::BadQuery { value, .. } = err {
            assert!(
                value.contains("MPEG-TS"),
                "error detail must mention MPEG-TS"
            );
        }
    }

    #[test]
    fn pt_200_rejected_out_of_range() {
        let err = RtpUrl::parse("rtp://h:5004?pt=200").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "pt"));
    }

    #[test]
    fn pt_0_rejected_out_of_range() {
        let err = RtpUrl::parse("rtp://h:5004?pt=0").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "pt"));
    }

    #[test]
    fn pt_non_numeric_rejected() {
        let err = RtpUrl::parse("rtp://h:5004?pt=h264").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "pt"));
    }

    // ── ?recv_timeout= query key tests ──────────────────────────────────────

    #[test]
    fn rtp_url_recv_timeout_query() {
        let u = RtpUrl::parse("rtp://127.0.0.1:5004?recv_timeout=15000").unwrap();
        assert_eq!(
            u.recv_timeout,
            Some(std::time::Duration::from_millis(15000))
        );
    }

    #[test]
    fn rtp_url_recv_timeout_default_none() {
        let u = RtpUrl::parse("rtp://127.0.0.1:5004").unwrap();
        assert_eq!(u.recv_timeout, None);
    }

    #[test]
    fn rtp_url_recv_timeout_zero_rejected() {
        let err = RtpUrl::parse("rtp://127.0.0.1:5004?recv_timeout=0").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "recv_timeout"));
    }

    #[test]
    fn rtp_url_recv_timeout_bad_value_rejected() {
        let err = RtpUrl::parse("rtp://127.0.0.1:5004?recv_timeout=forever").unwrap_err();
        assert!(matches!(err, RtpUrlError::BadQuery { ref key, .. } if key == "recv_timeout"));
    }

    // ── ?rcvbuf= / ?sndbuf= / ?source= query key tests ──────────────────────

    #[test]
    fn rtp_url_rcvbuf_and_sndbuf_accept_byte_size_spellings() {
        let u = RtpUrl::parse("rtp://0.0.0.0:7656?rcvbuf=8M").unwrap();
        assert_eq!(u.rcvbuf, Some(8 * 1024 * 1024));
        assert_eq!(u.sndbuf, None);
        let u = RtpUrl::parse("rtp://0.0.0.0:7656?rcvbuf=8388608").unwrap();
        assert_eq!(u.rcvbuf, Some(8_388_608));
        let u = RtpUrl::parse("rtp://10.0.0.5:7656?sndbuf=512K").unwrap();
        assert_eq!(u.sndbuf, Some(512 * 1024));
        assert_eq!(u.rcvbuf, None);
    }

    #[test]
    fn rtp_url_rcvbuf_bad_value_names_the_key() {
        let err = RtpUrl::parse("rtp://0.0.0.0:7656?rcvbuf=lots").unwrap_err();
        match err {
            RtpUrlError::BadQuery { key, value } => {
                assert_eq!(key, "rcvbuf");
                assert_eq!(value, "lots");
            }
            other => panic!("expected BadQuery for rcvbuf, got {other:?}"),
        }
    }

    #[test]
    fn rtp_url_source_parses_ip_literals() {
        let u = RtpUrl::parse("rtp://0.0.0.0:7656?source=10.0.0.5").unwrap();
        assert_eq!(u.source, Some("10.0.0.5".parse::<IpAddr>().unwrap()));
        let u = RtpUrl::parse("rtp://[::]:7656?source=fe80::1").unwrap();
        assert_eq!(u.source, Some("fe80::1".parse::<IpAddr>().unwrap()));
        let u = RtpUrl::parse("rtp://0.0.0.0:7656").unwrap();
        assert_eq!(u.source, None);
    }

    #[test]
    fn rtp_url_source_hostname_rejected_naming_the_key() {
        let err = RtpUrl::parse("rtp://0.0.0.0:7656?source=sensor.local").unwrap_err();
        match err {
            RtpUrlError::BadQuery { key, value } => {
                assert_eq!(key, "source");
                assert_eq!(value, "sensor.local");
            }
            other => panic!("expected BadQuery for source, got {other:?}"),
        }
    }

    #[test]
    fn rtp_url_unknown_key_still_rejected_next_to_new_keys() {
        let err = RtpUrl::parse("rtp://0.0.0.0:7656?rcvbuf=8M&rcvbuff=8M").unwrap_err();
        assert!(
            matches!(err, RtpUrlError::UnknownQueryKey { ref key } if key == "rcvbuff"),
            "got {err:?}"
        );
    }

    #[test]
    fn rtp_url_side_rule_errors_name_key_and_side() {
        for (err, key, side) in [
            (RtpUrlError::RecvSndbuf, "sndbuf", "send"),
            (RtpUrlError::SendRcvbuf, "rcvbuf", "receive"),
            (RtpUrlError::SendSource, "source", "receive"),
        ] {
            let msg = err.to_string();
            assert!(msg.contains(key), "{msg}");
            assert!(msg.contains(side), "{msg}");
        }
    }
}

#[cfg(test)]
mod rtsp_tests {
    use super::*;

    #[test]
    fn rtsp_url_basic_no_query() {
        let u = RtspUrl::parse("rtsp://cam.lan:554/h264").unwrap();
        assert_eq!(u.scheme(), RtspScheme::Rtsp);
        assert_eq!(u.host, "cam.lan");
        assert_eq!(u.port, 554);
        assert_eq!(u.path, "/h264");
        assert_eq!(u.transport_preference, RtspTransportPref::PreferUdp);
        assert_eq!(u.rtsp_version, RtspVersion::V1_0);
        assert!(u.username.is_none());
        assert!(u.password.is_none());
    }

    #[test]
    fn rtsps_url_defaults_to_tcp_interleaved() {
        let u = RtspUrl::parse("rtsps://cam.lan/h264").unwrap();
        assert_eq!(u.transport_preference, RtspTransportPref::ForceTcp);
        let u = RtspUrl::parse("rtsps://cam.lan/h264?transport=udp").unwrap();
        assert_eq!(u.transport_preference, RtspTransportPref::ForceUdp);
    }

    #[test]
    fn rtsps_url_default_port_322() {
        let u = RtspUrl::parse("rtsps://cam.lan/h264").unwrap();
        assert_eq!(u.scheme(), RtspScheme::Rtsps);
        assert_eq!(u.port, 322);
    }

    #[test]
    fn rtsp_url_default_port_554() {
        let u = RtspUrl::parse("rtsp://cam.lan/h264").unwrap();
        assert_eq!(u.port, 554);
    }

    #[test]
    fn rtsp_url_transport_tcp_query() {
        let u = RtspUrl::parse("rtsp://cam.lan/h264?transport=tcp").unwrap();
        assert_eq!(u.transport_preference, RtspTransportPref::ForceTcp);
    }

    #[test]
    fn rtsp_url_transport_udp_query() {
        let u = RtspUrl::parse("rtsp://cam.lan/h264?transport=udp").unwrap();
        assert_eq!(u.transport_preference, RtspTransportPref::ForceUdp);
    }

    #[test]
    fn rtsp_url_transport_bad_value_rejected() {
        let e = RtspUrl::parse("rtsp://cam.lan/h264?transport=quic").unwrap_err();
        assert!(matches!(e, RtpUrlError::BadQuery { .. }));
    }

    #[test]
    fn rtsp_url_rtsp_version_2_0() {
        let u = RtspUrl::parse("rtsp://cam.lan/h264?rtsp_version=2.0").unwrap();
        assert_eq!(u.rtsp_version, RtspVersion::V2_0);
    }

    #[test]
    fn rtsp_url_combined_query() {
        let u = RtspUrl::parse("rtsp://cam.lan/h264?transport=tcp&rtsp_version=2.0").unwrap();
        assert_eq!(u.transport_preference, RtspTransportPref::ForceTcp);
        assert_eq!(u.rtsp_version, RtspVersion::V2_0);
    }

    #[test]
    fn rtsp_url_credentials_extracted() {
        let u = RtspUrl::parse("rtsp://admin:s3cret@cam.lan/h264").unwrap();
        assert_eq!(u.username.as_deref(), Some("admin"));
        // Password is wrapped in Secret; we only check it exists.
        assert!(u.password.is_some());
    }

    /// Userinfo is percent-decoded like every other RTSP client
    /// (ffmpeg / VLC / GStreamer) — a password containing `@ : / ? #` can
    /// only be expressed encoded, and hashing the encoded form verbatim
    /// into the Digest response gives `AuthFailed` with no diagnostic.
    #[test]
    fn rtsp_url_credentials_are_percent_decoded() {
        use secrecy::ExposeSecret;
        let u = RtspUrl::parse("rtsp://u:p%40ss@h/x").unwrap();
        assert_eq!(u.username.as_deref(), Some("u"));
        assert_eq!(
            u.password.as_ref().map(|p| p.expose_secret().to_string()),
            Some("p@ss".to_string())
        );
        let u = RtspUrl::parse("rtsp://u%3Aser:p%2Fw%3F%23@h/x").unwrap();
        assert_eq!(u.username.as_deref(), Some("u:ser"));
        assert_eq!(
            u.password.as_ref().map(|p| p.expose_secret().to_string()),
            Some("p/w?#".to_string())
        );
    }

    /// The fields keep what the URL said: no `:` is no password, `:` with
    /// nothing after it is an empty one, and an empty user name is kept.
    #[test]
    fn rtsp_url_userinfo_forms_are_recorded_as_written() {
        use secrecy::ExposeSecret;
        let parts = |s: &str| {
            let u = RtspUrl::parse(s).unwrap();
            let password = u.password.as_ref().map(|p| p.expose_secret().to_string());
            (u.username, password)
        };
        let some = |s: &str| Some(s.to_string());
        assert_eq!(parts("rtsp://u@h/x"), (some("u"), None));
        assert_eq!(parts("rtsp://u:@h/x"), (some("u"), some("")));
        assert_eq!(parts("rtsp://:p@h/x"), (some(""), some("p")));
        assert_eq!(parts("rtsp://@h/x"), (some(""), None));
        assert_eq!(parts("rtsp://h/x"), (None, None));
    }

    #[test]
    fn rtsp_url_bad_percent_escape_in_password_is_rejected() {
        let e = RtspUrl::parse("rtsp://u:p%zz@h/x").unwrap_err();
        assert!(matches!(e, RtpUrlError::Syntax(_)), "got {e:?}");
    }

    #[test]
    fn an_unknown_rtsp_key_is_the_servers() {
        let u = RtspUrl::parse("rtsp://cam.lan/h264?bogus=1").unwrap();
        assert_eq!(u.resource_query(), Some("bogus=1"));
        assert_eq!(u.path, "/h264");
    }

    /// RFC 7826 §4.2: "The query is, from the requester's perspective, an
    /// opaque string and needs to be handled as such."
    #[test]
    fn an_rtsp_url_keeps_its_resource_query() {
        let u = RtspUrl::parse("rtsp://cam.lan/cam/realmonitor?channel=1&subtype=0").unwrap();
        assert_eq!(u.path, "/cam/realmonitor");
        assert_eq!(u.resource_query(), Some("channel=1&subtype=0"));
        assert_eq!(
            u.render_no_credentials(),
            "rtsp://cam.lan:554/cam/realmonitor?channel=1&subtype=0"
        );
    }

    /// What `url` keeps for the server, and its transport preference.
    fn kept(url: &str) -> (Option<String>, RtspTransportPref) {
        let u = RtspUrl::parse(url).unwrap_or_else(|e| panic!("{url}: {e:?}"));
        let rendered = u.render_no_credentials();
        match u.resource_query() {
            Some(q) => assert_eq!(rendered, format!("rtsp://h:554/live?{q}"), "{url}"),
            None => assert_eq!(rendered, "rtsp://h:554/live", "{url}"),
        }
        (
            u.resource_query().map(str::to_string),
            u.transport_preference,
        )
    }

    #[test]
    fn the_clients_keys_leave_the_query_and_the_rest_stays_byte_for_byte() {
        use RtspTransportPref::{ForceTcp, ForceUdp, PreferUdp};
        for (query, want, pref) in [
            (
                "videocodec=h264&transport=tcp&resolution=640x480",
                Some("videocodec=h264&resolution=640x480"),
                ForceTcp,
            ),
            ("transport=tcp&channel=1", Some("channel=1"), ForceTcp),
            ("channel=1&transport=tcp", Some("channel=1"), ForceTcp),
            // An empty segment is the server's, like any other.
            ("a=1&&b=2", Some("a=1&&b=2"), PreferUdp),
            ("a=1&transport=tcp&&b=2", Some("a=1&&b=2"), ForceTcp),
            ("&", Some("&"), PreferUdp),
            ("&transport=tcp", None, ForceTcp),
            ("transport=tcp&", None, ForceTcp),
            // No server value is decoded, so none can fail to decode.
            ("name=a%20b&flag", Some("name=a%20b&flag"), PreferUdp),
            ("name=100%", Some("name=100%"), PreferUdp),
            ("a=%zz", Some("a=%zz"), PreferUdp),
            // A key that does not percent-decode is no key of this client.
            ("100%", Some("100%"), PreferUdp),
            ("%zz=1", Some("%zz=1"), PreferUdp),
            ("token=abc/def", Some("token=abc/def"), PreferUdp),
            ("a=1?b=2", Some("a=1?b=2"), PreferUdp),
            ("transport=tcp", None, ForceTcp),
            ("", None, PreferUdp),
            // The later of two client keys wins and neither is kept.
            ("transport=tcp&transport=udp", None, ForceUdp),
            // A client key is found under any spelling of its name.
            ("tran%73port=tcp", None, ForceTcp),
            ("transport=tc%70", None, ForceTcp),
        ] {
            let url = format!("rtsp://h/live?{query}");
            assert_eq!(kept(&url), (want.map(str::to_string), pref), "{url}");
        }
    }

    /// The cost of an opaque query: a key the client does not know is not
    /// refused, so a typo of one of its own keys is sent instead of applied.
    #[test]
    fn a_misspelt_or_mis_cased_client_key_goes_to_the_server() {
        for query in ["transprot=tcp", "Transport=tcp"] {
            let url = format!("rtsp://h/live?{query}");
            assert_eq!(
                kept(&url),
                (Some(query.to_string()), RtspTransportPref::PreferUdp),
                "{url}"
            );
        }
    }

    #[test]
    fn a_client_key_with_a_bad_value_is_refused_beside_server_keys() {
        let e = RtspUrl::parse("rtsp://h/live?channel=1&recv_timeout=0").unwrap_err();
        assert!(
            matches!(e, RtpUrlError::BadQuery { ref key, .. } if key == "recv_timeout"),
            "{e:?}"
        );
        let e = RtspUrl::parse("rtsp://h/live?channel=1&transport=%zz").unwrap_err();
        assert!(matches!(e, RtpUrlError::Syntax(_)), "{e:?}");
        assert!(e.to_string().contains("'transport'"), "{e}");
    }

    /// RFC 7826 §4.2: "the fragment is to be stripped from the IRI by the
    /// requester and not included in the Request-URI".
    #[test]
    fn a_fragment_is_never_part_of_the_request_uri() {
        use RtspTransportPref::PreferUdp;
        let u = RtspUrl::parse("rtsp://h/live#frag").unwrap();
        assert_eq!(u.path, "/live");
        assert_eq!(u.render_no_credentials(), "rtsp://h:554/live");
        assert_eq!(
            kept("rtsp://h/live?channel=1#frag"),
            (Some("channel=1".to_string()), PreferUdp)
        );
        // A `?` behind a `#` in the path is part of the fragment.
        assert_eq!(kept("rtsp://h/live#frag?x=1"), (None, PreferUdp));
        // So a client key written behind a fragment is not applied.
        assert_eq!(kept("rtsp://h/live#frag?transport=tcp"), (None, PreferUdp));
        let u = RtspUrl::parse("rtsp://h/live#x?rtsp_version=2.0").unwrap();
        assert_eq!(u.rtsp_version, RtspVersion::V1_0);
        assert_eq!(
            kept("rtsp://h/live?a=1#x&transport=tcp"),
            (Some("a=1".to_string()), PreferUdp)
        );
        // A `#` before the path is not a fragment: a password may hold one.
        use secrecy::ExposeSecret;
        let u = RtspUrl::parse("rtsp://user:pa#ss@cam/live").unwrap();
        assert_eq!(u.host, "cam");
        assert_eq!(u.path, "/live");
        assert_eq!(
            u.password.as_ref().map(|p| p.expose_secret().to_string()),
            Some("pa#ss".to_string())
        );
        let e = RtspUrl::parse("rtsp://h:0#frag").unwrap_err();
        assert!(matches!(e, RtpUrlError::Syntax(_)), "{e:?}");
    }

    /// A raw `?` in a password puts the password's tail behind the query's
    /// `?`, where it would be dialled as a port and sent as the server's
    /// query. An `@` behind the first `?` is the mark of it, wherever it
    /// sits and whatever the rest of the query holds.
    #[test]
    fn a_password_tail_in_the_query_is_refused_and_named_nowhere() {
        for url in [
            "rtsp://user:12345?tail@cam.example/live",
            "rtsp://h/live?mail=a@b.example",
            // Nothing would be kept: the tail hides in a fragment.
            "rtsp://user:12345?#c@cam.example/live",
            "rtsp://user:12345?transport=tcp#c@cam.example/live",
            "rtsp://h/live?transport=tcp#a@b",
            "rtsp://user:12345?@cam.example/live",
            "rtsp://user:12345?transport=tcp@cam.example/live",
            "rtsp://user:12345?transport=tcp&tail@cam.example/live",
            "rtsp://user:pw@h/live?x=1#mail@b",
        ] {
            let e = RtspUrl::parse(url).expect_err(url);
            assert!(matches!(e, RtpUrlError::BadQuery { .. }), "{url}: {e:?}");
            for text in [e.to_string(), format!("{e:?}")] {
                assert!(text.contains("%40"), "{url}: {text}");
                for secret in ["12345", "tail", "mail", "example", "tcp"] {
                    assert!(!text.contains(secret), "{url}: {text}");
                }
            }
        }
        let u = RtspUrl::parse("rtsp://h/live?mail=a%40b.example").unwrap();
        assert_eq!(u.resource_query(), Some("mail=a%40b.example"));
    }

    /// Every field of every event, rendered as text.
    struct EventText(std::sync::Arc<std::sync::Mutex<String>>);

    impl tracing::field::Visit for EventText {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write as _;
            let _ = writeln!(self.0.lock().unwrap(), "{}={value:?}", field.name());
        }
    }

    impl tracing::Subscriber for EventText {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            event.record(&mut EventText(self.0.clone()));
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// A `{:?}` of a URL lands in logs and panic messages: it shows which
    /// keys go to the server and none of their values (a token is one),
    /// nor a part without `=`, which may be a bare token.
    #[test]
    fn debug_of_a_url_names_the_servers_keys_and_shows_no_value() {
        let url = "rtsp://admin:pw0rd@cam/live?token=T0KEN-A&authToken=T0KEN-B\
                   &transport=tcp&channel=CHAN-C&b4re-token&n%61me=0ther#fr4g";
        let u = RtspUrl::parse(url).unwrap();
        let text = format!("{u:?} {:#?}", u.clone());
        for shown in [
            "token=",
            "authToken=",
            "channel=",
            "n%61me=",
            "cam",
            "/live",
            "admin",
        ] {
            assert!(text.contains(shown), "{shown} is not in {text}");
        }
        for hidden in [
            "T0KEN-A",
            "T0KEN-B",
            "CHAN-C",
            "b4re-token",
            "0ther",
            "pw0rd",
            "fr4g",
        ] {
            assert!(!text.contains(hidden), "{hidden} is in {text}");
        }
        // The fields say what they said before.
        for field in ["RtspUrl", "scheme: Rtsp", "port: 554", "ForceTcp", "V1_0"] {
            assert!(text.contains(field), "{field} is not in {text}");
        }
        // The query itself is untouched.
        assert_eq!(
            u.resource_query(),
            Some("token=T0KEN-A&authToken=T0KEN-B&channel=CHAN-C&b4re-token&n%61me=0ther")
        );
    }

    /// The text form of an RTSP URL for a `repr`, a `toString` or a log
    /// line: the password and every value of a key that is not the
    /// client's own are replaced, a part without `=` too.
    #[test]
    fn an_rtsp_url_is_shown_with_the_names_of_its_keys_only() {
        for (url, shown) in [
            ("rtsp://cam/live", "rtsp://cam/live"),
            (
                "rtsp://admin:pw0rd@cam:8554/live?token=T0KEN-A&authToken=T0KEN-B&channel=1",
                "rtsp://admin:<redacted>@cam:8554/live?token=<redacted>&authToken=<redacted>&channel=<redacted>",
            ),
            // The client's own keys are no secret and say how it connects.
            (
                "rtsps://cam/live?transport=tcp&x=1&rtsp_version=2.0&tcp_keepalive=5&recv_timeout=9",
                "rtsps://cam/live?transport=tcp&x=<redacted>&rtsp_version=2.0&tcp_keepalive=5&recv_timeout=9",
            ),
            // A client key is known by its plain spelling only.
            (
                "rtsp://cam/live?tran%73port=tcp",
                "rtsp://cam/live?tran%73port=<redacted>",
            ),
            // A part without `=` may be a bare token; an empty part is none.
            ("rtsp://cam/live?b4re&&k=", "rtsp://cam/live?<redacted>&&k="),
            ("rtsp://cam/live?", "rtsp://cam/live?"),
            // A fragment behind the query goes with the part it ends.
            ("rtsp://cam/live?a=1#frag", "rtsp://cam/live?a=<redacted>"),
            ("rtsp://cam/live#frag", "rtsp://cam/live#frag"),
            // A control joined behind the query is part of its last value.
            (
                "rtsp://cam/live?channel=1&subtype=0/trackID=0",
                "rtsp://cam/live?channel=<redacted>&subtype=<redacted>",
            ),
            // A password with a raw `?` is masked whole, as `redact_url` does.
            (
                "rtsp://admin:12345?t4il@cam/live?k=v",
                "rtsp://admin:<redacted>@cam/live?k=<redacted>",
            ),
            ("not a url ?a=b", "not a url ?a=b"),
        ] {
            assert_eq!(rtsp_url_for_display(url), shown, "{url}");
        }
    }

    /// The parse logs the names of the keys it passes to the server, so a
    /// misspelt client key can be found: a name only, never a value, and
    /// nothing of a part without `=`, which may be a bare token.
    #[test]
    fn the_parse_logs_the_names_of_the_servers_keys_and_no_value() {
        let logged = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        // With a single subscriber alive, a callsite another test's thread
        // reaches first is cached as of no interest to anyone; a second
        // one makes every callsite ask each subscriber.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let parse = |url: &str| {
            tracing::subscriber::with_default(EventText(logged.clone()), || RtspUrl::parse(url))
        };
        parse("rtsp://u:pw0rd@h/live?transprot=v4lue&b4re-token&transport=tcp&n%61me=0ther")
            .unwrap();
        let text = logged.lock().unwrap().clone();
        for name in ["transprot", "name"] {
            assert!(text.contains(name), "{name} is not in {text}");
        }
        for hidden in ["v4lue", "b4re-token", "0ther", "tcp", "pw0rd"] {
            assert!(!text.contains(hidden), "{hidden} is in {text}");
        }
        // A URL that is refused for an `@` behind its `?` logs nothing.
        logged.lock().unwrap().clear();
        parse("rtsp://u:12345?t4il@h/live").unwrap_err();
        parse("rtsp://h/live?transprot=tcp#t4il@x").unwrap_err();
        assert_eq!(*logged.lock().unwrap(), "");
    }

    /// A password with a raw `/` after digits makes a legal URL that dials
    /// the user name (RFC 3986: host `u5er`, port 123, the rest a path).
    /// The parse warns of a path that holds `@`, naming nothing of the URL;
    /// the advice it gives, `%2F`, parses as the password meant.
    #[test]
    fn a_path_that_holds_an_at_sign_is_warned_about() {
        use secrecy::ExposeSecret;
        let logged = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        // As in the test above: every callsite asks each subscriber.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let parse = |url: &str| {
            logged.lock().unwrap().clear();
            let u = tracing::subscriber::with_default(EventText(logged.clone()), || {
                RtspUrl::parse(url)
            })
            .unwrap();
            (u, logged.lock().unwrap().clone())
        };
        let (u, text) = parse("rtsp://u5er:123/t4il@cam/live");
        assert_eq!((u.host.as_str(), u.port), ("u5er", 123));
        assert!(text.contains("%2F"), "no warning: {text:?}");
        for hidden in ["u5er", "123", "t4il", "cam", "live"] {
            assert!(!text.contains(hidden), "{hidden} is in {text}");
        }
        let (u, _) = parse("rtsp://u5er:123%2Ft4il@cam/live");
        assert_eq!(
            (u.host.as_str(), u.port, u.path.as_str()),
            ("cam", 554, "/live")
        );
        assert_eq!(u.username.as_deref(), Some("u5er"));
        assert_eq!(
            u.password.as_ref().map(|p| p.expose_secret()),
            Some("123/t4il")
        );
        for url in [
            "rtsp://u5er:123%2Ft4il@cam/live",
            "rtsp://u5er:pw@cam/live",
            "rtsp://cam/live",
            "rtsps://cam/a%40b",
        ] {
            let (_, text) = parse(url);
            assert_eq!(text, "", "{url}");
        }
    }

    #[test]
    fn a_resource_query_sits_beside_credentials_a_port_and_path_parameters() {
        let u = RtspUrl::parse("rtsp://user:pa%40ss@cam.example/live?channel=1").unwrap();
        assert_eq!(
            u.render_no_credentials(),
            "rtsp://cam.example:554/live?channel=1"
        );
        let u = RtspUrl::parse("rtsp://[::1]:8554/live?channel=1").unwrap();
        assert_eq!(
            u.render_no_credentials(),
            "rtsp://[::1]:8554/live?channel=1"
        );
        let u = RtspUrl::parse("rtsps://cam.example/live?channel=1").unwrap();
        assert_eq!(u.transport_preference, RtspTransportPref::ForceTcp);
        assert_eq!(u.port, 322);
        assert_eq!(u.resource_query(), Some("channel=1"));
        // RFC 7826 §20.2.1: `hier-part = "//" authority path-abempty`.
        let u = RtspUrl::parse("rtsp://cam.example?channel=1").unwrap();
        assert_eq!(u.path, "");
        assert_eq!(
            u.render_no_credentials(),
            "rtsp://cam.example:554?channel=1"
        );
        let u = RtspUrl::parse("rtsp://cam.example/live;jsessionid=1?channel=1").unwrap();
        assert_eq!(u.path, "/live;jsessionid=1");
    }

    #[test]
    fn a_bind_url_with_a_server_query_names_its_first_key() {
        for (url, key) in [
            ("rtsp://127.0.0.1:0?foo=1&bar=2", "foo"),
            ("rtsp://127.0.0.1:0?%66oo=1", "foo"),
            ("rtsp://127.0.0.1:0?transport=tcp&bar", "bar"),
            ("rtsp://example.com:8554?foo=1", "foo"),
        ] {
            let e = RtspUrl::parse(url)
                .unwrap()
                .validate_for_server_bind()
                .unwrap_err();
            assert_eq!(e, RtpUrlError::UnknownQueryKey { key: key.into() }, "{url}");
        }
        RtspUrl::parse("rtsp://127.0.0.1:0?transport=tcp")
            .unwrap()
            .validate_for_server_bind()
            .unwrap();
    }

    #[test]
    fn rtsp_url_tcp_keepalive_query() {
        let u = RtspUrl::parse("rtsp://cam.lan/h264?tcp_keepalive=30").unwrap();
        assert_eq!(u.tcp_keepalive, Some(std::time::Duration::from_secs(30)));
    }

    #[test]
    fn rtsp_url_tcp_keepalive_default_none() {
        let u = RtspUrl::parse("rtsp://cam.lan/h264").unwrap();
        assert_eq!(u.tcp_keepalive, None);
    }

    #[test]
    fn rtsp_url_tcp_keepalive_bad_value_rejected() {
        let e = RtspUrl::parse("rtsp://cam.lan/h264?tcp_keepalive=forever").unwrap_err();
        assert!(matches!(e, RtpUrlError::BadQuery { .. }));
    }

    #[test]
    fn rtsp_url_recv_timeout_query() {
        let u = RtspUrl::parse("rtsp://cam.lan/h264?recv_timeout=15000").unwrap();
        assert_eq!(
            u.recv_timeout,
            Some(std::time::Duration::from_millis(15000))
        );
    }

    #[test]
    fn rtsp_url_recv_timeout_default_none() {
        assert_eq!(
            RtspUrl::parse("rtsp://cam.lan/h264").unwrap().recv_timeout,
            None
        );
    }

    #[test]
    fn rtsp_url_recv_timeout_zero_rejected() {
        let e = RtspUrl::parse("rtsp://cam.lan/h264?recv_timeout=0").unwrap_err();
        assert!(
            e.to_string().contains("must be nonzero"),
            "error message should explain why 0 is invalid, got: {e}"
        );
    }

    #[test]
    fn rtsp_url_recv_timeout_bad_value_rejected() {
        RtspUrl::parse("rtsp://cam.lan/h264?recv_timeout=forever").unwrap_err();
    }
}

#[cfg(test)]
mod phase3_url_tests {
    use super::*;

    #[test]
    fn server_bind_url_wildcard_ok() {
        let u = RtspUrl::parse("rtsp://0.0.0.0:8554").unwrap();
        u.validate_for_server_bind().unwrap();
    }

    #[test]
    fn server_bind_url_loopback_ok() {
        let u = RtspUrl::parse("rtsp://127.0.0.1:0").unwrap();
        u.validate_for_server_bind().unwrap();
    }

    #[test]
    fn server_bind_url_ipv6_loopback_ok() {
        let u = RtspUrl::parse("rtsp://[::1]:8554").unwrap();
        u.validate_for_server_bind().unwrap();
    }

    #[test]
    fn server_bind_url_dns_name_rejected() {
        // If RtspUrl::parse accepts DNS names, validate_for_server_bind
        // should reject them. If RtspUrl::parse itself rejects DNS, this
        // test asserts that earlier path.
        let res =
            RtspUrl::parse("rtsp://example.com:8554").and_then(|u| u.validate_for_server_bind());
        assert!(res.is_err(), "DNS hostname should not validate as bind");
    }

    #[cfg(feature = "rtsp-server")]
    #[test]
    fn multicast_group_ipv4_ok() {
        let g = MulticastGroup::parse("rtp://239.0.0.1:5004").unwrap();
        assert_eq!(g.addr.port(), 5004);
        assert_eq!(g.ttl, 8);
        assert!(g.iface.is_none());
    }

    #[cfg(feature = "rtsp-server")]
    #[test]
    fn multicast_group_ipv4_unicast_rejected() {
        let e = MulticastGroup::parse("rtp://10.0.0.1:5004").unwrap_err();
        assert!(matches!(e, RtpUrlError::BadHost { .. }));
    }

    #[cfg(feature = "rtsp-server")]
    #[test]
    fn multicast_group_ipv6_ok() {
        let g = MulticastGroup::parse("rtp://[ff02::1]:5004").unwrap();
        assert!(g.addr.ip().is_multicast());
    }

    #[cfg(feature = "rtsp-server")]
    #[test]
    fn multicast_group_ttl_and_iface_extracted() {
        let g = MulticastGroup::parse("rtp://239.0.0.1:5004?ttl=4&iface=192.168.1.50").unwrap();
        assert_eq!(g.ttl, 4);
        assert_eq!(g.iface.as_deref(), Some("192.168.1.50"));
    }

    /// IPv6 hosts must be bracket-stripped on parse and re-bracketed on
    /// render so the rendered URI is valid per RFC 3986 §3.2.2.
    #[test]
    fn ipv6_host_render_round_trips_with_brackets() {
        let u = RtspUrl::parse("rtsp://[::1]:554/live").unwrap();
        // Stored bracket-stripped.
        assert_eq!(u.host, "::1", "host must be stored without brackets");
        // Rendered with brackets.
        let rendered = u.render_no_credentials();
        assert_eq!(rendered, "rtsp://[::1]:554/live");
        // Re-parsing the rendered form must succeed and produce the same URL.
        let u2 = RtspUrl::parse(&rendered).unwrap();
        assert_eq!(u2.host, "::1");
        assert_eq!(u2.port, 554);
        assert_eq!(u2.path, "/live");
    }

    /// IPv4 hosts must not gain spurious brackets.
    #[test]
    fn ipv4_host_render_has_no_brackets() {
        let u = RtspUrl::parse("rtsp://192.168.1.10:554/live").unwrap();
        let rendered = u.render_no_credentials();
        assert_eq!(rendered, "rtsp://192.168.1.10:554/live");
        assert!(
            !rendered.contains('['),
            "IPv4 rendered URL must not contain brackets"
        );
    }
}
