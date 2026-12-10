//! UDP-first SETUP attempt with auto-fallback to TCP-interleaved on 461.
//!
//! Trigger for fallback: server response code 461 Unsupported Transport
//! (RFC 7826 §17.4.6). Any other 4xx/5xx surfaces as
//! `RtspError::Protocol { code, reason }`.
//!
//! `?transport=udp` in the URL skips fallback; `?transport=tcp` skips
//! the UDP attempt entirely.

use std::net::{IpAddr, SocketAddr, UdpSocket};

use crate::error::RtspError;
use crate::url::RtspTransportPref;

/// What kind of transport was negotiated by SETUP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RtspTransportKind {
    /// Plain UDP unicast: RTP on one even port, RTCP on the next odd port.
    Udp,
    /// TCP-interleaved framing per RFC 7826 §14 over the RTSP control
    /// connection itself.
    TcpInterleaved,
}

/// Parsed `Transport:` response header.
#[cfg(any(test, feature = "rtsp-server"))]
#[derive(Debug, Clone)]
pub(crate) struct TransportResponse {
    /// Which transport the server actually accepted.
    pub kind: RtspTransportKind,
    /// For UDP: client's RTP+RTCP port range from `client_port=lo-hi`.
    /// Server-side parses this from the client's SETUP request; client-side
    /// parsers leave this as `None` (the client knew its own ports).
    #[cfg(feature = "rtsp-server")]
    pub client_port: Option<(u16, u16)>,
    /// For TCP-interleaved: channel range from `interleaved=lo-hi`.
    pub interleaved: Option<(u8, u8)>,
    /// `mode=` parameter, lowercased and with surrounding quotes
    /// stripped (ffmpeg sends `mode=record`; RFC 2326 shows
    /// `mode="PLAY"`). `None` when absent — a reader's SETUP omits it.
    #[cfg(feature = "rtsp-server")]
    pub mode: Option<String>,
    /// The profile, the first field, is `RTP/AVP` over UDP or TCP (see
    /// [`avp_lower_transport`]): the only one the server serves.
    #[cfg(feature = "rtsp-server")]
    pub rtp_avp: bool,
    /// The spec carries the `multicast` word.
    #[cfg(feature = "rtsp-server")]
    pub multicast: bool,
}

/// Why the server answers a SETUP request's `Transport` with no spec of
/// its list: the first spec's own refusal (see [`choose_transport`]).
#[cfg(feature = "rtsp-server")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransportRefusal {
    /// The spec does not parse: `400 Bad Request`.
    Malformed,
    /// The server cannot serve the spec, for the reason given: `461
    /// Unsupported Transport`.
    Unserved(&'static str),
}

/// The spec of a SETUP request's `Transport:` header value the server
/// serves: the first of the list (comma separated outside quoted values,
/// in the client's order of preference: RFC 2326 §12.39, RFC 7826 §18.54)
/// that parses with [`parse_transport_response`] and for which `refusal`
/// gives no reason. When no spec qualifies, the first spec's own refusal,
/// so a list of one is answered as that spec alone. A malformed spec is
/// passed over like one the server cannot serve: the reply names the one
/// spec chosen, so the client always learns which was taken.
#[cfg(feature = "rtsp-server")]
pub(crate) fn choose_transport(
    header_value: &str,
    mut refusal: impl FnMut(&TransportResponse) -> Option<&'static str>,
) -> Result<TransportResponse, TransportRefusal> {
    let mut judge = |spec: &str| {
        let spec = parse_transport_response(spec).map_err(|_| TransportRefusal::Malformed)?;
        match refusal(&spec) {
            None => Ok(spec),
            Some(why) => Err(TransportRefusal::Unserved(why)),
        }
    };
    let mut specs = split_outside_quotes(header_value, b',');
    judge(specs.next().unwrap_or_default())
        .or_else(|first| specs.find_map(|spec| judge(spec).ok()).ok_or(first))
}

/// The lower transport of an `RTP/AVP` profile, ASCII case-insensitive:
/// `RTP/AVP` and `RTP/AVP/UDP` are UDP, `RTP/AVP/TCP` is interleaved;
/// `None` for any other profile (`RTP/SAVP`, `RTP/AVPF`, …).
fn avp_lower_transport(profile: &str) -> Option<RtspTransportKind> {
    match profile.trim().to_ascii_lowercase().as_str() {
        "rtp/avp" | "rtp/avp/udp" => Some(RtspTransportKind::Udp),
        "rtp/avp/tcp" => Some(RtspTransportKind::TcpInterleaved),
        _ => None,
    }
}

/// Parse one transport-spec of a `Transport:` header value (server response
/// OR client SETUP request — the syntax is shared per RFC 7826 §18.54). The
/// server reads each spec of a client's SETUP request with it, through
/// [`choose_transport`]; the client reads a reply with
/// [`parse_setup_reply`].
///
/// Recognized keys: `client_port=`, `server_port=` (validated, not kept),
/// `interleaved=`, `mode=`, and the `multicast` word, each only outside
/// quoted values. The kind is inferred from an `RTP/AVP/TCP` profile or an
/// `interleaved=` parameter; whether the profile is one the server serves
/// is kept apart, in `rtp_avp`.
///
/// Parsing is **strict** and parameter names are matched
/// **case-insensitively** (RFC 7826 §18.54: Transport parameter names are
/// case-insensitive). A present-but-malformed port/channel pair —
/// non-numeric, out-of-range, reversed (`hi < lo`), or a single value
/// whose fabricated companion would overflow — is rejected with
/// [`RtspError::UnsupportedTransport`] rather than silently mapped to `0`
/// or wrapped. A *missing* `client_port`/`server_port`/`interleaved` key
/// is left as `None` (the caller decides whether it is required for the
/// chosen transport).
///
/// # Errors
///
/// [`RtspError::UnsupportedTransport`] if any present port/channel pair is
/// malformed.
#[cfg(any(test, feature = "rtsp-server"))]
pub(crate) fn parse_transport_response(header_value: &str) -> Result<TransportResponse, RtspError> {
    // A `;` inside a quoted value separates nothing, as a `,` there does in
    // `choose_transport`: nothing inside quotes is read as a parameter.
    let mut fields = split_outside_quotes(header_value, b';');
    let profile = fields.next().unwrap_or_default();
    let mut kind = if profile.to_ascii_lowercase().contains("rtp/avp/tcp") {
        RtspTransportKind::TcpInterleaved
    } else {
        RtspTransportKind::Udp
    };
    #[cfg(feature = "rtsp-server")]
    let mut client_port = None;
    let mut interleaved = None;
    #[cfg(feature = "rtsp-server")]
    let mut mode = None;
    #[cfg(feature = "rtsp-server")]
    let rtp_avp = avp_lower_transport(profile).is_some();
    #[cfg(feature = "rtsp-server")]
    let mut multicast = false;
    for part in std::iter::once(profile).chain(fields) {
        let part = part.trim();
        // Split the `key=value` once; match the key case-insensitively
        // per RFC 7826 §18.54 while preserving the original value casing.
        let Some((key, value)) = part.split_once('=') else {
            #[cfg(feature = "rtsp-server")]
            {
                multicast |= part.eq_ignore_ascii_case("multicast");
            }
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match key.as_str() {
            // Validated (a malformed pair rejects the SETUP) but not kept:
            // nothing reads the server's ports.
            "server_port" => {
                parse_u16_pair(value)?;
            }
            // Validated on every build; kept only where the server reads it.
            "client_port" => {
                let _pair = parse_u16_pair(value)?;
                #[cfg(feature = "rtsp-server")]
                {
                    client_port = Some(_pair);
                }
            }
            "interleaved" => {
                interleaved = Some(parse_u8_pair(value)?);
                kind = RtspTransportKind::TcpInterleaved;
            }
            // Quotes stripped (RFC 2326 shows `mode="PLAY"`; ffmpeg sends
            // the bare `mode=record`), lowercased so callers can compare
            // against the one case-normalized literal "record".
            #[cfg(feature = "rtsp-server")]
            "mode" => mode = Some(value.trim_matches('"').to_ascii_lowercase()),
            _ => {}
        }
    }
    Ok(TransportResponse {
        kind,
        #[cfg(feature = "rtsp-server")]
        client_port,
        interleaved,
        #[cfg(feature = "rtsp-server")]
        mode,
        #[cfg(feature = "rtsp-server")]
        rtp_avp,
        #[cfg(feature = "rtsp-server")]
        multicast,
    })
}

/// Where a SETUP reply's `source=` says the media comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplySource {
    /// A unicast IP literal, canonical (an IPv4-mapped IPv6 one as IPv4).
    Ip(IpAddr),
    /// A host name, to be resolved.
    Host(String),
}

/// The one transport-spec of a SETUP reply, as the client reads it.
#[derive(Debug, Clone)]
pub(crate) struct ReplyTransport {
    /// The profile's lower transport.
    pub kind: RtspTransportKind,
    /// `interleaved=lo-hi`.
    pub interleaved: Option<(u8, u8)>,
    /// The delivery is `multicast`.
    pub multicast: bool,
    /// `source=`, when it names a usable unicast address or a host name.
    pub source: Option<ReplySource>,
    /// `server_port=lo-hi`.
    pub server_port: Option<(u16, u16)>,
    /// `ssrc=` (RFC 2326 §12.39): the SSRC the server says it sends with.
    pub ssrc: Option<u32>,
    /// `destination=`, when it is an IP literal (canonical): where a
    /// multicast delivery sends the media.
    pub destination: Option<IpAddr>,
    /// `port=lo-hi`: a multicast session's RTP and RTCP ports; `None` too
    /// for one that does not parse.
    pub port: Option<(u16, u16)>,
}

/// Parse a SETUP reply's `Transport:` header value on the client (the
/// server's own parser is [`parse_transport_response`]).
///
/// The reply must hold one transport-spec (RFC 7826 §18.54: the server
/// "MUST return the single transport specification … that was actually
/// chosen"): a comma outside a quoted value refuses it, found in one pass
/// that stops there. The kind is the profile's lower transport, the first
/// field, ASCII case-insensitive: `RTP/AVP` and `RTP/AVP/UDP` are UDP,
/// `RTP/AVP/TCP` is interleaved, any other profile is refused (the client
/// asks for plain `RTP/AVP`). Parameter names match case-insensitively and
/// a malformed port or channel pair refuses the reply, as in
/// [`parse_transport_response`], but for a multicast delivery's `port=`,
/// which then names none.
///
/// # Errors
///
/// [`RtspError::UnsupportedTransport`] for a list, another profile or a
/// malformed pair.
pub(crate) fn parse_setup_reply(header_value: &str) -> Result<ReplyTransport, RtspError> {
    let mut fields = split_outside_quotes(header_value, b';').map(str::trim);
    if split_outside_quotes(header_value, b',').nth(1).is_some() {
        return Err(RtspError::UnsupportedTransport);
    }
    let kind = fields
        .next()
        .and_then(avp_lower_transport)
        .ok_or(RtspError::UnsupportedTransport)?;
    let mut reply = ReplyTransport {
        kind,
        interleaved: None,
        multicast: false,
        source: None,
        server_port: None,
        ssrc: None,
        destination: None,
        port: None,
    };
    for field in fields {
        let (key, value) = field.split_once('=').unwrap_or((field, ""));
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "multicast" => reply.multicast = true,
            "server_port" => reply.server_port = Some(parse_u16_pair(value)?),
            // The client's own pair echoed: validated as before, not kept.
            "client_port" => {
                parse_u16_pair(value)?;
            }
            "interleaved" => reply.interleaved = Some(parse_u8_pair(value)?),
            "source" => reply.source = reply_source(value.trim_matches('"')),
            "destination" => {
                reply.destination = address_of(value.trim_matches('"'))
                    .parse::<IpAddr>()
                    .ok()
                    .map(|ip| ip.to_canonical());
            }
            // Only a multicast delivery needs it: a malformed one names none,
            // so a stray one fails no unicast reply.
            "port" => reply.port = parse_u16_pair(value).ok(),
            // Eight hex digits (RFC 2326 §12.39); any other value is ignored.
            "ssrc" if value.len() == 8 && value.bytes().all(|b| b.is_ascii_hexdigit()) => {
                reply.ssrc = u32::from_str_radix(value, 16).ok();
            }
            _ => {}
        }
    }
    Ok(reply)
}

/// `source=`'s value: a unicast IP literal (canonical), else a host name.
/// An IPv6 literal's brackets and a `:port` after the address (which some
/// servers write; a port is never compared) are not part of it. An
/// unspecified, multicast or broadcast literal names no sender.
fn reply_source(value: &str) -> Option<ReplySource> {
    let value = address_of(value);
    let Ok(ip) = value.parse::<IpAddr>() else {
        return (!value.is_empty()).then(|| ReplySource::Host(value.to_string()));
    };
    let ip = ip.to_canonical();
    names_a_sender(ip).then_some(ReplySource::Ip(ip))
}

/// `value` without the brackets of an IPv6 literal (`[::1]`, `[::1]:554`)
/// or the `:port` after an IPv4 literal or a host name (`10.0.0.5:554`);
/// an IPv6 literal without brackets (more than one colon) is kept whole.
fn address_of(value: &str) -> &str {
    let is_port = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    if let Some((inner, after)) = value.strip_prefix('[').and_then(|v| v.split_once(']'))
        && (after.is_empty() || after.strip_prefix(':').is_some_and(is_port))
    {
        return inner;
    }
    match value.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && is_port(port) => host,
        _ => value,
    }
}

/// Whether `ip` can be the address a unicast datagram comes from: not
/// unspecified, multicast or the IPv4 broadcast address.
pub(crate) fn names_a_sender(ip: IpAddr) -> bool {
    let broadcast = matches!(ip, IpAddr::V4(v4) if v4.is_broadcast());
    !ip.is_unspecified() && !ip.is_multicast() && !broadcast
}

/// The parts of `value` between `sep` bytes that lie outside double
/// quotes (a backslash inside quotes escapes the next byte, RFC 7826
/// `quoted-pair`). Lazy: a caller that stops early scans no further.
fn split_outside_quotes(value: &str, sep: u8) -> impl Iterator<Item = &str> {
    let bytes = value.as_bytes();
    let mut start = 0;
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        let mut quoted = false;
        let mut escaped = false;
        for (i, &b) in bytes.iter().enumerate().skip(start) {
            if escaped {
                escaped = false;
            } else if quoted && b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                quoted = !quoted;
            } else if b == sep && !quoted {
                let part = &value[start..i];
                start = i + 1;
                return Some(part);
            }
        }
        done = true;
        Some(&value[start..])
    })
}

/// Parse a strict `lo-hi` `u16` port range. Rejects non-numeric,
/// out-of-range, reversed (`hi < lo`), and single-value forms whose
/// fabricated companion (`lo+1`) would overflow.
///
/// The caller-facing error stays the bare [`RtspError::UnsupportedTransport`]
/// (wire behavior is a plain rejection); the specific failed check is
/// reported via a `debug!`-level log line so a rejected SETUP can be
/// diagnosed without a packet capture.
fn parse_u16_pair(value: &str) -> Result<(u16, u16), RtspError> {
    parse_u16_pair_detail(value).map_err(|reason| {
        // Debug-capture (`?value`): the range comes off the wire, so
        // control characters must be escaped, not passed through to logs.
        tracing::debug!(
            target: "tst_rtp::rtsp::transport_negotiation",
            ?value,
            reason,
            "rejecting Transport port range"
        );
        RtspError::UnsupportedTransport
    })
}

/// [`parse_u16_pair`] with the failed check named in the error.
fn parse_u16_pair_detail(value: &str) -> Result<(u16, u16), &'static str> {
    let mut it = value.split('-');
    let lo: u16 = it
        .next()
        .and_then(|s| s.trim().parse().ok())
        .ok_or("port is not an integer in 0-65535")?;
    let hi: u16 = match it.next() {
        Some(s) => s
            .trim()
            .parse()
            .map_err(|_| "port is not an integer in 0-65535")?,
        // No explicit hi: derive the RTCP companion, rejecting overflow.
        None => lo
            .checked_add(1)
            .ok_or("single-port form has no valid companion (port+1 overflows 65535)")?,
    };
    if it.next().is_some() {
        return Err("more than two ports in range");
    }
    if hi < lo {
        return Err("pair must be ascending (lo-hi)");
    }
    Ok((lo, hi))
}

/// Parse a strict `lo-hi` `u8` interleaved-channel range. Same rejection
/// rules (and logging) as [`parse_u16_pair`], scoped to `u8`.
fn parse_u8_pair(value: &str) -> Result<(u8, u8), RtspError> {
    parse_u8_pair_detail(value).map_err(|reason| {
        tracing::debug!(
            target: "tst_rtp::rtsp::transport_negotiation",
            ?value,
            reason,
            "rejecting Transport channel range"
        );
        RtspError::UnsupportedTransport
    })
}

/// [`parse_u8_pair`] with the failed check named in the error.
fn parse_u8_pair_detail(value: &str) -> Result<(u8, u8), &'static str> {
    let mut it = value.split('-');
    let lo: u8 = it
        .next()
        .and_then(|s| s.trim().parse().ok())
        .ok_or("channel is not an integer in 0-255")?;
    let hi: u8 = match it.next() {
        Some(s) => s
            .trim()
            .parse()
            .map_err(|_| "channel is not an integer in 0-255")?,
        None => lo
            .checked_add(1)
            .ok_or("single-channel form has no valid companion (channel+1 overflows 255)")?,
    };
    if it.next().is_some() {
        return Err("more than two channels in range");
    }
    if hi < lo {
        return Err("pair must be ascending (lo-hi)");
    }
    Ok((lo, hi))
}

/// The RTP port attempt `attempt` asks for: port 0 (a fresh kernel pick)
/// every time when `start` is 0, else `start + 2 * attempt`, or `None` once
/// that would overflow `u16`.
#[cfg(any(test, feature = "rtsp-server"))]
fn candidate_port(start: u16, attempt: u16) -> Option<u16> {
    if start == 0 {
        return Some(0);
    }
    attempt
        .checked_mul(2)
        .and_then(|off| start.checked_add(off))
}

/// Bind a UDP RTP+RTCP port pair on `bind_ip`; the RTCP socket sits on
/// RTP+1 (RFC 3550 §11).
///
/// Returns `(rtp_socket, rtcp_socket, rtp_port)`. With `start == 0` the
/// kernel picks the RTP port and up to 16 fresh picks are tried until the
/// neighbouring odd port is free (the server's allocation). With a
/// non-zero `start` up to 8 candidate even-port pairs `start`, `start + 2`,
/// … are tried and the first pair where both ports bind cleanly is returned.
/// The client binds its pairs with [`bind_rtp_rtcp_pair`].
///
/// # Errors
///
/// [`RtspError::UnsupportedTransport`] if `start` is so close to
/// `u16::MAX` that no candidate pair fits without overflowing (the
/// companion RTCP port is always RTP+1).
/// [`RtspError::Io`] with `AddrInUse` if every candidate pair fails to bind,
/// or the kernel-picked ports never left room for the companion.
#[cfg(any(test, feature = "rtsp-server"))]
pub(crate) fn bind_udp_pair(
    bind_ip: IpAddr,
    start: u16,
) -> Result<(UdpSocket, UdpSocket, u16), RtspError> {
    let kernel_picks = start == 0;
    let attempts: u16 = if kernel_picks { 16 } else { 8 };
    let mut bound_overflow = false;
    for attempt in 0..attempts {
        // Companion port+1 is checked below, and the candidate here, so a
        // `start` near 65535 returns a typed error instead of wrapping.
        let Some(want) = candidate_port(start, attempt) else {
            bound_overflow = true;
            break;
        };
        let Ok(rtp) = UdpSocket::bind(SocketAddr::new(bind_ip, want)) else {
            continue;
        };
        let Ok(port) = rtp.local_addr().map(|a| a.port()) else {
            continue;
        };
        let Some(rtcp_port) = port.checked_add(1) else {
            // A kernel pick can land on 65535; the next pick will not.
            // A fixed start has no further candidate that fits.
            if kernel_picks {
                continue;
            }
            bound_overflow = true;
            break;
        };
        if let Ok(rtcp) = UdpSocket::bind(SocketAddr::new(bind_ip, rtcp_port)) {
            return Ok((rtp, rtcp, port));
        }
    }
    if bound_overflow {
        return Err(RtspError::UnsupportedTransport);
    }
    Err(RtspError::Io(std::io::ErrorKind::AddrInUse))
}

/// How [`bind_rtp_rtcp_pair`] picks the RTP port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PortChoice {
    /// A port the operating system picks; with `even`, a pick is kept only
    /// when it is even (RFC 3550 §11: "RTP SHOULD use an even destination
    /// port number").
    KernelPick { even: bool },
    /// An even port `p` with `lo <= p` and `p + 1 <= hi`, tried from a
    /// random one, wrapping.
    Range { lo: u16, hi: u16 },
}

/// The binds [`bind_rtp_rtcp_pair`] tries before it gives up.
const PAIR_ATTEMPTS: u32 = 32;

/// The even RTP ports of `lo..=hi` whose RTCP port `p + 1` is in it too:
/// `(first, count)`, or `None` when there is none or `lo` is 0 (port 0 is
/// the operating system's pick, not a port).
pub(crate) fn even_rtp_ports(lo: u16, hi: u16) -> Option<(u16, u16)> {
    if lo == 0 || lo > hi {
        return None;
    }
    let first = lo.checked_add(lo % 2)?;
    let last = hi.checked_sub(1)?;
    let last = last - last % 2;
    (first <= last).then(|| (first, (last - first) / 2 + 1))
}

/// Bind an RTP socket and its RTCP socket on the next port (RFC 3550 §11)
/// on `bind_ip`, the RTP port chosen by `choice`, in at most 32 tries.
/// Returns `(rtp_socket, rtcp_socket, rtp_port)`.
///
/// # Errors
///
/// [`RtspError::Io`] with `InvalidInput` for a [`PortChoice::Range`] that
/// holds no pair, with `AddrInUse` when no try bound both ports.
pub(crate) fn bind_rtp_rtcp_pair(
    bind_ip: IpAddr,
    choice: PortChoice,
) -> Result<(UdpSocket, UdpSocket, u16), RtspError> {
    let (range, attempts) = match choice {
        PortChoice::KernelPick { .. } => (None, PAIR_ATTEMPTS),
        PortChoice::Range { lo, hi } => {
            let (first, count) =
                even_rtp_ports(lo, hi).ok_or(RtspError::Io(std::io::ErrorKind::InvalidInput))?;
            let start = crate::transport::random_u32() % u32::from(count);
            (
                Some((first, count, start)),
                PAIR_ATTEMPTS.min(u32::from(count)),
            )
        }
    };
    for attempt in 0..attempts {
        let want = match range {
            // `count` even ports from `first`: the offset stays below
            // `2 * count`, so `first + offset` is at most `hi - 1`.
            Some((first, count, start)) => {
                first + 2 * ((start + attempt) % u32::from(count)) as u16
            }
            None => 0,
        };
        let Ok(rtp) = UdpSocket::bind(SocketAddr::new(bind_ip, want)) else {
            continue;
        };
        let Ok(port) = rtp.local_addr().map(|a| a.port()) else {
            continue;
        };
        if choice == (PortChoice::KernelPick { even: true }) && !port.is_multiple_of(2) {
            continue;
        }
        let Some(rtcp_port) = port.checked_add(1) else {
            continue;
        };
        if let Ok(rtcp) = UdpSocket::bind(SocketAddr::new(bind_ip, rtcp_port)) {
            return Ok((rtp, rtcp, port));
        }
    }
    Err(RtspError::Io(std::io::ErrorKind::AddrInUse))
}

/// Build the outgoing `Transport:` header value per the URL's
/// `transport_preference`: a UDP request names `rtp_port` and the next one,
/// a TCP-interleaved request the channel pair of the media's `route`,
/// `2·route` and `2·route + 1`.
///
/// `PreferUdp` and `ForceUdp` both emit a UDP request; the difference is
/// the fallback policy in [`super::setup`].
///
/// # Errors
///
/// [`RtspError::UnsupportedTransport`] for a UDP request when `rtp_port`
/// is `u16::MAX` (the RTCP companion port `rtp_port + 1` would overflow
/// `u16`).
pub(crate) fn build_transport_request(
    pref: RtspTransportPref,
    rtp_port: u16,
    route: u8,
) -> Result<String, RtspError> {
    match pref {
        RtspTransportPref::PreferUdp | RtspTransportPref::ForceUdp => {
            let rtcp_port = rtp_port
                .checked_add(1)
                .ok_or(RtspError::UnsupportedTransport)?;
            Ok(format!(
                "RTP/AVP;unicast;client_port={rtp_port}-{rtcp_port}"
            ))
        }
        RtspTransportPref::ForceTcp => {
            let rtp = u16::from(route) * 2;
            Ok(format!("RTP/AVP/TCP;unicast;interleaved={rtp}-{}", rtp + 1))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    #[test]
    fn parse_udp_transport_response() {
        let h = "RTP/AVP;unicast;client_port=5004-5005;server_port=6970-6971;ssrc=0DEADBEEF";
        let t = parse_transport_response(h).unwrap();
        assert_eq!(t.kind, RtspTransportKind::Udp);
        #[cfg(feature = "rtsp-server")]
        assert_eq!(t.client_port, Some((5004, 5005)));
    }

    #[test]
    fn parse_interleaved_transport_response() {
        let h = "RTP/AVP/TCP;unicast;interleaved=0-1";
        let t = parse_transport_response(h).unwrap();
        assert_eq!(t.kind, RtspTransportKind::TcpInterleaved);
        assert_eq!(t.interleaved, Some((0, 1)));
    }

    #[cfg(feature = "rtsp-server")]
    #[test]
    fn mode_record_is_parsed_case_insensitively() {
        let t =
            parse_transport_response("RTP/AVP/TCP;unicast;interleaved=0-1;MODE=RECORD").unwrap();
        assert_eq!(t.mode.as_deref(), Some("record"));
        // RFC 2326 §12.39 example form: quoted value.
        let t2 = parse_transport_response("RTP/AVP;unicast;client_port=1-2;mode=\"PLAY\"").unwrap();
        assert_eq!(t2.mode.as_deref(), Some("play"));
        // Absent — a reader's SETUP omits it.
        let t3 = parse_transport_response("RTP/AVP/TCP;unicast;interleaved=0-1").unwrap();
        assert_eq!(t3.mode, None);
    }

    #[test]
    fn build_udp_request_includes_port_pair() {
        let h = build_transport_request(RtspTransportPref::PreferUdp, 8000, 2).unwrap();
        assert!(h.contains("client_port=8000-8001"));
    }

    /// Each media its own pair, `2n` and `2n + 1` (RFC 2326 §10.12).
    #[test]
    fn build_tcp_request_names_the_routes_channel_pair() {
        for (route, pair) in [
            (0, "interleaved=0-1"),
            (1, "interleaved=2-3"),
            (3, "interleaved=6-7"),
        ] {
            let h = build_transport_request(RtspTransportPref::ForceTcp, 0, route).unwrap();
            assert!(h.ends_with(pair), "{route}: {h}");
        }
    }

    // --- Adversarial Transport endpoint parsing / port-overflow tests ---

    #[test]
    fn build_udp_request_rejects_max_port_companion_overflow() {
        // rtp_port == 65535 → companion 65536 overflows u16. Must Err,
        // not wrap to 0 or panic.
        let r = build_transport_request(RtspTransportPref::ForceUdp, 65535, 0);
        assert!(r.is_err(), "65535 companion overflow must be an error");
    }

    /// A kernel-picked pair asks the kernel afresh on every attempt; it
    /// never walks fixed low ports. (Walking `0 + 2k` would bind ports 2, 4,
    /// ... instead of retrying.)
    #[test]
    fn a_kernel_picked_pair_retries_with_port_zero() {
        for attempt in 0..16 {
            assert_eq!(candidate_port(0, attempt), Some(0), "attempt {attempt}");
        }
        let (rtp, rtcp, port) = bind_udp_pair(IpAddr::V4(Ipv4Addr::LOCALHOST), 0).unwrap();
        assert!(
            port >= 1024,
            "a fresh kernel pick, not a fixed low port: {port}"
        );
        assert_eq!(rtp.local_addr().unwrap().port(), port);
        assert_eq!(rtcp.local_addr().unwrap().port(), port + 1);
    }

    /// A fixed start walks `start + 2k`, skipping a pair whose RTP port is
    /// taken.
    #[test]
    fn a_fixed_start_walks_even_candidates() {
        assert_eq!(candidate_port(5004, 0), Some(5004));
        assert_eq!(candidate_port(5004, 3), Some(5010));
        assert_eq!(candidate_port(65534, 1), None);
        let any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let (a, b, first) = bind_udp_pair(any, 40_000).unwrap();
        // 40 000 is now taken (or was already): the next call moves on by 2k.
        let (_c, _d, second) = bind_udp_pair(any, first).unwrap();
        assert!(
            second >= first + 2 && (second - first) % 2 == 0,
            "{first} -> {second}"
        );
        drop((a, b));
    }

    /// A fixed start whose companion port is taken moves on to the next
    /// candidate: hold P+1, ask from P, get a pair at P+2k (k >= 1).
    #[test]
    fn a_fixed_start_retries_past_a_taken_companion_port() {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (held_rtp, held_rtcp, p) = bind_udp_pair(ip, 0).unwrap();
        // Free P but keep P+1 held, so the pair at P cannot complete.
        drop(held_rtp);
        let (rtp, rtcp, port) = bind_udp_pair(ip, p).unwrap();
        assert!(port >= p + 2 && (port - p) % 2 == 0, "start {p} -> {port}");
        assert_eq!(rtp.local_addr().unwrap().port(), port);
        assert_eq!(rtcp.local_addr().unwrap().port(), port + 1);
        drop(held_rtcp);
    }

    /// The even RTP ports of a range whose RTCP port is in it too.
    #[test]
    fn the_even_rtp_ports_of_a_range() {
        assert_eq!(even_rtp_ports(5004, 5019), Some((5004, 8)));
        assert_eq!(even_rtp_ports(5005, 5007), Some((5006, 1)));
        assert_eq!(even_rtp_ports(65534, 65535), Some((65534, 1)));
        for (lo, hi) in [(5005, 5006), (5004, 5004), (0, 10), (10, 5), (65535, 65535)] {
            assert_eq!(even_rtp_ports(lo, hi), None, "{lo}-{hi}");
        }
    }

    /// A kernel-picked pair the client asks for is even, RTCP on the next.
    #[test]
    fn kernel_picked_even_pairs_are_even() {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let held: Vec<_> = (0..16)
            .map(|_| bind_rtp_rtcp_pair(ip, PortChoice::KernelPick { even: true }).unwrap())
            .collect();
        for (rtp, rtcp, port) in &held {
            assert_eq!(port % 2, 0);
            assert_eq!(rtp.local_addr().unwrap().port(), *port);
            assert_eq!(rtcp.local_addr().unwrap().port(), port + 1);
        }
    }

    #[test]
    fn bind_udp_pair_rejects_start_at_max_port() {
        // start == 65535 → the very first companion (port+1) overflows.
        // Must Err cleanly instead of wrapping/panicking.
        let r = bind_udp_pair(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 65535);
        assert!(
            r.is_err(),
            "bind_udp_pair(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 65535) must Err, not wrap"
        );
    }

    #[test]
    fn bind_udp_pair_at_65534_does_not_wrap() {
        // start == 65534: attempt 0 gives port 65534 / companion 65535
        // (both valid u16, may bind); attempt 1 would be 65536 which must
        // NOT wrap to 0 — the loop breaks cleanly. So this returns either
        // Ok (bound 65534) or Err (AddrInUse / overflow), NEVER a panic or
        // a wrapped port-0 binding.
        let r = bind_udp_pair(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 65534);
        if let Ok((_, _, port)) = r {
            assert_eq!(port, 65534, "must bind 65534, never a wrapped 0");
        }
    }

    #[test]
    fn parse_rejects_reversed_server_port_pair() {
        // hi < lo is a malformed range.
        let r = parse_transport_response("RTP/AVP;unicast;server_port=6971-6970");
        assert!(r.is_err(), "reversed server_port must be rejected");
    }

    #[test]
    fn parse_rejects_reversed_client_port_pair() {
        let r = parse_transport_response("RTP/AVP;unicast;client_port=5005-5004");
        assert!(r.is_err(), "reversed client_port must be rejected");
    }

    #[test]
    fn parse_rejects_invalid_port_value() {
        // Non-numeric port must not silently map to 0.
        let r = parse_transport_response("RTP/AVP;unicast;client_port=abc-def");
        assert!(r.is_err(), "non-numeric ports must be rejected");
    }

    #[test]
    fn parse_rejects_out_of_range_port() {
        // 70000 > u16::MAX must Err, not truncate/saturate.
        let r = parse_transport_response("RTP/AVP;unicast;client_port=70000-70001");
        assert!(r.is_err(), "out-of-range port must be rejected");
    }

    #[test]
    fn parse_rejects_missing_hi_port() {
        // A single-value range with no hi must not fabricate lo+1 (which
        // can also overflow at 65535).
        let r = parse_transport_response("RTP/AVP;unicast;client_port=65535");
        assert!(r.is_err(), "missing hi port must be rejected");
    }

    // --- failure-reason classification (server SETUP 400 diagnostics) ---
    // The wire behavior above must stay a bare rejection; these pin the
    // human-readable reason each failure mode reports so log lines can
    // name which Transport-header check failed.

    #[test]
    fn u16_pair_detail_accepts_valid_pair_and_single() {
        assert_eq!(parse_u16_pair_detail("5004-5005"), Ok((5004, 5005)));
        // Single-value form fabricates the RTCP companion.
        assert_eq!(parse_u16_pair_detail("5004"), Ok((5004, 5005)));
    }

    #[test]
    fn u16_pair_detail_names_reversed_pair() {
        let reason = parse_u16_pair_detail("5005-5004").unwrap_err();
        assert!(
            reason.contains("ascending"),
            "reversed pair must name the ascending-order check, got: {reason}"
        );
    }

    #[test]
    fn u16_pair_detail_names_non_integer_port() {
        let reason = parse_u16_pair_detail("abc-def").unwrap_err();
        assert!(
            reason.contains("not an integer"),
            "non-numeric port must name the integer check, got: {reason}"
        );
        // Out-of-range values fail the same u16 parse and share the reason.
        let reason = parse_u16_pair_detail("70000-70001").unwrap_err();
        assert!(
            reason.contains("not an integer"),
            "out-of-range port must name the integer check, got: {reason}"
        );
    }

    #[test]
    fn u16_pair_detail_names_companion_overflow() {
        let reason = parse_u16_pair_detail("65535").unwrap_err();
        assert!(
            reason.contains("companion"),
            "single 65535 must name the companion-port overflow, got: {reason}"
        );
    }

    #[test]
    fn u16_pair_detail_names_extra_tokens() {
        let reason = parse_u16_pair_detail("1-2-3").unwrap_err();
        assert!(
            reason.contains("more than two"),
            "triple range must name the token-count check, got: {reason}"
        );
    }

    #[test]
    fn u8_pair_detail_reasons_mirror_u16() {
        assert_eq!(parse_u8_pair_detail("0-1"), Ok((0, 1)));
        assert!(
            parse_u8_pair_detail("1-0")
                .unwrap_err()
                .contains("ascending"),
            "reversed channel pair must name the ascending-order check"
        );
        assert!(
            parse_u8_pair_detail("300-301")
                .unwrap_err()
                .contains("not an integer"),
            "out-of-range channel must name the integer check"
        );
        assert!(
            parse_u8_pair_detail("255")
                .unwrap_err()
                .contains("companion"),
            "single channel 255 must name the companion-channel overflow"
        );
    }

    #[test]
    fn parse_matches_keys_case_insensitively() {
        // RFC 7826: Transport header parameter names are case-insensitive.
        let t =
            parse_transport_response("RTP/AVP;UNICAST;Client_Port=5004-5005;SERVER_PORT=6970-6971")
                .unwrap();
        assert_eq!(t.kind, RtspTransportKind::Udp);
        #[cfg(feature = "rtsp-server")]
        assert_eq!(t.client_port, Some((5004, 5005)));
    }

    #[test]
    fn parse_interleaved_case_insensitive_keys() {
        let t = parse_transport_response("RTP/AVP/TCP;unicast;INTERLEAVED=0-1").unwrap();
        assert_eq!(t.kind, RtspTransportKind::TcpInterleaved);
        assert_eq!(t.interleaved, Some((0, 1)));
    }

    #[test]
    fn parse_rejects_reversed_interleaved_pair() {
        let r = parse_transport_response("RTP/AVP/TCP;unicast;interleaved=5-4");
        assert!(r.is_err(), "reversed interleaved channels must be rejected");
    }

    #[test]
    fn parse_rejects_interleaved_companion_overflow() {
        // Single channel 255 → fabricated companion 256 overflows u8.
        let r = parse_transport_response("RTP/AVP/TCP;unicast;interleaved=255");
        assert!(r.is_err(), "interleaved=255 companion overflow rejected");
    }

    #[test]
    fn parse_accepts_well_formed_lowercase_unchanged() {
        // Regression: don't break the happy path.
        let t = parse_transport_response("RTP/AVP;unicast;client_port=5004-5005").unwrap();
        assert_eq!(t.kind, RtspTransportKind::Udp);
        #[cfg(feature = "rtsp-server")]
        assert_eq!(t.client_port, Some((5004, 5005)));
    }

    // --- the server's reading of a SETUP request ---

    /// The profile is the spec's first field, ASCII case-insensitive; only
    /// `RTP/AVP` over UDP or TCP is served. The `multicast` word is kept.
    #[cfg(feature = "rtsp-server")]
    #[test]
    fn the_request_profile_and_delivery_are_read() {
        for (h, rtp_avp, multicast) in [
            ("RTP/AVP;unicast;client_port=1-2", true, false),
            ("rtp/avp/udp;client_port=1-2", true, false),
            ("RTP/AVP/TCP;interleaved=0-1", true, false),
            ("RTP/AVP;MULTICAST;client_port=1-2", true, true),
            ("RTP/SAVP;unicast;client_port=1-2", false, false),
            ("RTP/SAVPF;unicast;client_port=1-2", false, false),
            ("RTP/AVPF;unicast;client_port=1-2", false, false),
            ("RAW/RAW/UDP;multicast", false, true),
            ("unicast;RTP/AVP;client_port=1-2", false, false),
            ("", false, false),
        ] {
            let t = parse_transport_response(h).unwrap();
            assert_eq!((t.rtp_avp, t.multicast), (rtp_avp, multicast), "{h:?}");
        }
    }

    /// RFC 2326 §12.39 and RFC 7826 §18.54: a request lists its specs
    /// comma separated, in order of preference. The first one `refusal`
    /// passes is chosen; when none passes, the first spec's own refusal is
    /// the answer, as it is for a list of one.
    #[cfg(feature = "rtsp-server")]
    #[test]
    fn the_first_spec_the_server_can_serve_is_chosen() {
        let tcp_only = |t: &TransportResponse| {
            (t.kind != RtspTransportKind::TcpInterleaved).then_some("not interleaved")
        };
        let chosen = |h: &str| choose_transport(h, tcp_only).map(|t| t.interleaved);
        let udp = "RTP/AVP;unicast;client_port=5004-5005";
        let tcp = "RTP/AVP/TCP;unicast;interleaved=2-3";
        assert_eq!(chosen(&format!("{udp},{tcp}")), Ok(Some((2, 3))));
        assert_eq!(chosen(&format!("{tcp},{udp}")), Ok(Some((2, 3))));
        assert_eq!(chosen(&format!("{udp} , {tcp}")), Ok(Some((2, 3))));
        assert_eq!(
            chosen(&format!("{tcp},RTP/AVP/TCP;interleaved=4-5")),
            Ok(Some((2, 3)))
        );
        assert_eq!(chosen(tcp), Ok(Some((2, 3))));
        // None can be served: the first spec's refusal.
        assert_eq!(
            chosen(udp),
            Err(TransportRefusal::Unserved("not interleaved"))
        );
        assert_eq!(
            chosen(&format!("{udp},RTP/AVP;client_port=9-8")),
            Err(TransportRefusal::Unserved("not interleaved"))
        );
        assert_eq!(
            chosen(&format!("RTP/AVP;client_port=9-8,{udp}")),
            Err(TransportRefusal::Malformed)
        );
        assert_eq!(
            chosen("RTP/AVP/TCP;interleaved=x"),
            Err(TransportRefusal::Malformed)
        );
        // A malformed spec is skipped when a later one can be served.
        assert_eq!(
            chosen(&format!("RTP/AVP/TCP;interleaved=3-2,{tcp}")),
            Ok(Some((2, 3)))
        );
    }

    /// A comma inside a quoted value separates nothing: the spec is read
    /// whole, as one.
    #[cfg(feature = "rtsp-server")]
    #[test]
    fn a_quoted_comma_separates_no_specs() {
        let any = |_: &TransportResponse| None::<&'static str>;
        let t = choose_transport(r#"RTP/AVP;unicast;source="a,b";client_port=6-7"#, any).unwrap();
        assert_eq!(t.client_port, Some((6, 7)));
        let t = choose_transport(r#"RTP/AVP/TCP;mode="PLAY,RECORD";interleaved=0-1"#, any).unwrap();
        assert_eq!(t.mode.as_deref(), Some("play,record"));
    }

    /// A `;` inside a quoted value separates no parameters, as a `,` there
    /// separates no specs: nothing inside quotes is read as a parameter or
    /// decides the transport.
    #[cfg(feature = "rtsp-server")]
    #[test]
    fn a_quoted_semicolon_separates_no_parameters() {
        let any = |_: &TransportResponse| None::<&'static str>;
        let t = choose_transport(
            r#"RTP/AVP/TCP;unicast;x-note="a;multicast;b";interleaved=0-1"#,
            any,
        )
        .unwrap();
        assert!(!t.multicast);
        assert_eq!(
            (t.kind, t.interleaved),
            (RtspTransportKind::TcpInterleaved, Some((0, 1)))
        );
        let t = choose_transport(
            r#"RTP/AVP;unicast;client_port=6-7;x-note="a;client_port=8-9""#,
            any,
        )
        .unwrap();
        assert_eq!(t.client_port, Some((6, 7)));
        let t = choose_transport(
            r#"RTP/AVP;unicast;x-note="a;interleaved=2-3";client_port=6-7"#,
            any,
        )
        .unwrap();
        assert_eq!(
            (t.kind, t.interleaved, t.client_port),
            (RtspTransportKind::Udp, None, Some((6, 7)))
        );
        let t = choose_transport(
            r#"RTP/AVP/TCP;unicast;interleaved=0-1;x-note="a;mode=record""#,
            any,
        )
        .unwrap();
        assert_eq!(t.mode, None);
        // A malformed pair inside quotes is no pair.
        let t = choose_transport(
            r#"RTP/AVP;unicast;client_port=6-7;x-note="a;client_port=x""#,
            any,
        )
        .unwrap();
        assert_eq!(t.client_port, Some((6, 7)));
        // Outside quotes, `interleaved=` still means TCP-interleaved
        // whatever the profile's lower transport says.
        let t = choose_transport("RTP/AVP;unicast;interleaved=0-1", any).unwrap();
        assert_eq!(
            (t.kind, t.interleaved),
            (RtspTransportKind::TcpInterleaved, Some((0, 1)))
        );
    }

    /// A long hostile list is read in one pass: every spec once.
    #[cfg(feature = "rtsp-server")]
    #[test]
    fn a_long_request_list_is_read_in_one_pass() {
        let h = "RTP/SAVP;a=b,".repeat(64 * 1024 / 13);
        let mut judged = 0;
        let start = std::time::Instant::now();
        let r = choose_transport(&h, |_| {
            judged += 1;
            Some("no")
        });
        assert_eq!(r.map(|_| ()), Err(TransportRefusal::Unserved("no")));
        assert_eq!(judged, 64 * 1024 / 13 + 1);
        assert!(
            start.elapsed() < tst_test_helpers::timing::scaled(std::time::Duration::from_secs(1)),
            "took {:?}",
            start.elapsed()
        );
    }

    // --- the client's reading of a SETUP reply ---

    /// The client asks for `RTP/AVP`: a reply in another profile (a secure
    /// or feedback profile, or no RTP at all) cannot be played as plain
    /// RTP.
    #[test]
    fn a_reply_with_another_profile_is_refused() {
        for profile in ["RTP/SAVP", "RTP/AVPF", "RTP/SAVPF", "RAW/RAW/UDP"] {
            let h = format!("{profile};unicast;client_port=5004-5005;server_port=6970-6971");
            let r = parse_setup_reply(&h);
            assert!(
                matches!(r, Err(RtspError::UnsupportedTransport)),
                "{h}: {r:?}"
            );
        }
    }

    /// The kind is the profile's lower transport (RFC 7826 §18.54), read
    /// from the first field, never a substring of the whole value.
    #[test]
    fn the_profile_decides_the_kind_not_a_substring() {
        let t = parse_setup_reply("RTP/AVP;unicast;client_port=5004-5005;x=rtp/avp/tcp").unwrap();
        assert_eq!(t.kind, RtspTransportKind::Udp);
        let t = parse_setup_reply("rtp/avp/tcp;unicast;interleaved=2-3").unwrap();
        assert_eq!(t.kind, RtspTransportKind::TcpInterleaved);
        assert_eq!(t.interleaved, Some((2, 3)));
        let t = parse_setup_reply("RTP/AVP/UDP;unicast;client_port=5004-5005").unwrap();
        assert_eq!(t.kind, RtspTransportKind::Udp);
    }

    /// RFC 7826 §18.54: the server "MUST return the single transport
    /// specification … that was actually chosen". A comma inside a quoted
    /// value separates nothing.
    #[test]
    fn a_listed_reply_is_refused() {
        for h in [
            "RTP/AVP;unicast;client_port=5004-5005;server_port=6970-6971,RTP/AVP/TCP;unicast;interleaved=0-1",
            "RTP/AVP/TCP;unicast;interleaved=0-1,RTP/AVP;unicast;client_port=5004-5005;server_port=6970-6971",
            "RTP/AVP;unicast,RTP/AVP/TCP;unicast;interleaved=0-1",
        ] {
            let r = parse_setup_reply(h);
            assert!(
                matches!(r, Err(RtspError::UnsupportedTransport)),
                "{h}: {r:?}"
            );
        }
        let t = parse_setup_reply(r#"RTP/AVP;unicast;mode="PLAY,RECORD";client_port=1-2"#).unwrap();
        assert_eq!(t.kind, RtspTransportKind::Udp);
    }

    #[test]
    fn a_multicast_reply_is_flagged() {
        let t = parse_setup_reply("RTP/AVP;multicast;destination=239.255.0.9;port=5004-5005;ttl=4")
            .unwrap();
        assert!(t.multicast);
        let t = parse_setup_reply("RTP/AVP;unicast;client_port=5004-5005").unwrap();
        assert!(!t.multicast);
    }

    /// A multicast reply names its group in `destination=` (RFC 2326
    /// §12.39; quoted, IPv4-mapped or bracketed as `source=` may be) and
    /// the group's ports in `port=`; a destination that is no IP literal
    /// names nothing, and so does a `port=` that does not parse: a unicast
    /// reply with a stray one is still read.
    #[test]
    fn a_multicast_reply_names_its_group_and_ports() {
        for (header, destination, port) in [
            (
                "RTP/AVP;multicast;destination=239.255.0.9;port=5004-5005;ttl=4",
                Some("239.255.0.9"),
                Some((5004, 5005)),
            ),
            (
                "RTP/AVP;multicast;Destination=\"[ff15::9]\";PORT=6000",
                Some("ff15::9"),
                Some((6000, 6001)),
            ),
            (
                "RTP/AVP;multicast;destination=::ffff:239.1.1.1",
                Some("239.1.1.1"),
                None,
            ),
            (
                "RTP/AVP;multicast;destination=group.example;port=7000-7001",
                None,
                Some((7000, 7001)),
            ),
            ("RTP/AVP;unicast;client_port=5004-5005", None, None),
        ] {
            let t = parse_setup_reply(header).unwrap();
            assert_eq!(
                t.destination,
                destination.map(|d| d.parse::<IpAddr>().unwrap()),
                "{header}"
            );
            assert_eq!(t.port, port, "{header}");
        }
        for header in [
            "RTP/AVP;multicast;destination=239.1.1.1;port=x",
            "RTP/AVP;unicast;client_port=5004-5005;port=7000-6000",
        ] {
            assert_eq!(parse_setup_reply(header).unwrap().port, None, "{header}");
        }
    }

    /// `source=` is kept when it can name the media's sender: a unicast IP
    /// literal (quoted or not, IPv4-mapped read as IPv4, an IPv6 one in
    /// brackets, either with a `:port` after it) or a host name (with or
    /// without a `:port`). An unspecified, multicast or broadcast literal
    /// names no sender.
    #[test]
    fn the_reply_source_is_kept_when_usable() {
        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
        for s in [
            "10.0.0.5",
            "\"10.0.0.5\"",
            "::ffff:10.0.0.5",
            "10.0.0.5:554",
            "\"10.0.0.5:554\"",
            "[::ffff:10.0.0.5]",
            "[::ffff:10.0.0.5]:554",
        ] {
            let h = format!("RTP/AVP;unicast;client_port=5004-5005;source={s}");
            let t = parse_setup_reply(&h).unwrap();
            assert_eq!(t.source, Some(ReplySource::Ip(ip)), "{h}");
        }
        for s in ["::1", "[::1]", "[::1]:554"] {
            let h = format!("RTP/AVP;unicast;source={s}");
            assert_eq!(
                parse_setup_reply(&h).unwrap().source,
                Some(ReplySource::Ip(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST))),
                "{h}"
            );
        }
        for s in [
            "0.0.0.0",
            "::",
            "239.1.1.1",
            "ff15::1",
            "255.255.255.255",
            "0.0.0.0:554",
            "[::]:554",
            "[ff15::1]",
        ] {
            let h = format!("RTP/AVP;unicast;client_port=5004-5005;source={s}");
            assert_eq!(parse_setup_reply(&h).unwrap().source, None, "{h}");
        }
        for s in ["cam.lan", "cam.lan:554"] {
            let h = format!("RTP/AVP;unicast;client_port=5004-5005;SOURCE={s}");
            let t = parse_setup_reply(&h).unwrap();
            assert_eq!(
                t.source,
                Some(ReplySource::Host("cam.lan".to_string())),
                "{h}"
            );
        }
        // Anything else after the brackets is not an address: kept whole,
        // as a host name (which then does not resolve).
        let t = parse_setup_reply("RTP/AVP;unicast;source=[::1]x").unwrap();
        assert_eq!(t.source, Some(ReplySource::Host("[::1]x".to_string())));
        let t = parse_setup_reply("RTP/AVP;unicast;client_port=5004-5005").unwrap();
        assert_eq!(t.source, None);
    }

    #[test]
    fn the_reply_ssrc_is_kept_when_it_is_eight_hex_digits() {
        for (s, want) in [
            ("67C44FF3", Some(0x67C4_4FF3)),
            ("0deadbef", Some(0x0DEA_DBEF)),
            ("0DEADBEEF", None),
            ("1234", None),
            ("xyz12345", None),
            ("+1234567", None),
            ("1234/567", None),
        ] {
            let h = format!("RTP/AVP;unicast;client_port=5004-5005;SSRC={s}");
            assert_eq!(parse_setup_reply(&h).unwrap().ssrc, want, "{h}");
        }
        let t = parse_setup_reply("RTP/AVP;unicast;client_port=5004-5005").unwrap();
        assert_eq!(t.ssrc, None);
    }

    #[test]
    fn the_server_port_is_kept() {
        let t = parse_setup_reply("RTP/AVP;unicast;client_port=5004-5005;Server_Port=6970-6971")
            .unwrap();
        assert_eq!(t.server_port, Some((6970, 6971)));
        let r = parse_setup_reply("RTP/AVP;unicast;server_port=6971-6970");
        assert!(matches!(r, Err(RtspError::UnsupportedTransport)), "{r:?}");
    }

    /// A hostile reply of one 64 KiB header value is refused in one pass
    /// that stops at its first comma.
    #[test]
    fn a_long_listed_reply_is_refused_in_one_pass() {
        let h = "RTP/AVP;a=b,".repeat(64 * 1024 / 12);
        let start = std::time::Instant::now();
        let r = parse_setup_reply(&h);
        assert!(matches!(r, Err(RtspError::UnsupportedTransport)), "{r:?}");
        assert!(
            start.elapsed() < tst_test_helpers::timing::scaled(std::time::Duration::from_secs(1)),
            "took {:?}",
            start.elapsed()
        );
    }
}
