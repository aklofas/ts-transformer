//! Thin wrapper around `sdp-types` for our DESCRIBE response parsing.
//!
//! **Stability: Stable** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).

use crate::error::RtspError;
#[cfg(feature = "rtsp-server")]
use std::net::{IpAddr, SocketAddr};

pub(crate) mod pick;
pub(crate) mod write;

/// A parsed SDP document.
#[derive(Debug, Clone)]
pub struct Sdp {
    pub media: Vec<SdpMedia>,
    /// Session-level `c=` connection address as written, if present: a
    /// multicast address keeps its `/ttl` and address count (`239.0.0.1/4`).
    /// [`SdpMedia::effective_connection`] gives the parts apart.
    pub session_connection: Option<String>,
    /// Session name from `s=` line.
    pub session_name: String,
}

/// A single `m=` media line from SDP.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SdpMedia {
    /// E.g., "video", "audio", "application".
    pub media: String,
    /// Port from the `m=` line.
    pub port: u16,
    /// Protocol — "RTP/AVP" for plain UDP, "RTP/AVP/TCP" if SDP advertises TCP-interleaved.
    pub protocol: String,
    /// Payload types from the `m=` line. For MP2T, this contains 33.
    /// Tokens that are not a payload type 0 to 127 are skipped.
    pub payload_types: Vec<u8>,
    /// Media-level connection address as written, a `/ttl` included: the
    /// first `c=` line under this `m=`, or `None` when the media section
    /// has none. The session-level `c=` is not copied here; read
    /// [`Sdp::session_connection`] for it, or [`Self::effective_connection`]
    /// for the connection that applies to this media.
    pub connection: Option<String>,
    /// Per-media attributes (`a=` lines under this m=).
    pub attributes: Vec<(String, Option<String>)>,
    /// The `a=control:` URL for this media — used in SETUP request URI.
    pub control: Option<String>,
    /// The connection that applies to this media, read at parse time.
    pub(crate) effective_connection: Option<SdpConnection>,
}

/// A connection address (`c=`) with the parts RFC 8866 §5.7 puts after
/// it apart: `<address>[/<ttl>][/<number of addresses>]` for `IP4`,
/// `<address>[/<number of addresses>]` for `IP6`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SdpConnection {
    /// The address as written before the first `/`: an IP address (a
    /// multicast group included) or a host name.
    pub address: String,
    /// The TTL of an `IP4` address; `None` for `IP6` (which has none), when
    /// absent, or when the field is not a number 0 to 255.
    pub ttl: Option<u8>,
    /// The number of addresses (layered multicast); `None` when absent or
    /// when the field is not a number.
    pub count: Option<u32>,
}

impl SdpConnection {
    fn from_parsed(c: &sdp_types::Connection) -> Self {
        let mut fields = c.connection_address.split('/');
        let address = fields.next().unwrap_or_default().to_owned();
        let rest: Vec<&str> = fields.collect();
        let (ttl, count) = match (&c.addrtype, rest.as_slice()) {
            (sdp_types::AddrType::Ip4, [ttl]) => (ttl.parse().ok(), None),
            (sdp_types::AddrType::Ip4, [ttl, count]) => (ttl.parse().ok(), count.parse().ok()),
            (sdp_types::AddrType::Ip6, [count]) => (None, count.parse().ok()),
            _ => (None, None),
        };
        Self {
            address,
            ttl,
            count,
        }
    }
}

impl SdpMedia {
    /// The connection that applies to this media: its own `c=`, else the
    /// session's (RFC 8866 §5.7: a media-level `c=` overrides the
    /// session-level one), with the address, the TTL and the address count
    /// apart. `None` when neither is present. Read when the description is
    /// parsed: changing [`Self::connection`] afterwards does not change it.
    pub fn effective_connection(&self) -> Option<&SdpConnection> {
        self.effective_connection.as_ref()
    }
}

impl Sdp {
    /// Parse SDP bytes. Wraps `sdp-types` and surfaces any parse error
    /// as `RtspError::BadSdp`.
    ///
    /// The bytes come from a peer before anything about it is trusted (a
    /// publisher's ANNOUNCE body on the server, a DESCRIBE answer on the
    /// client), and the parser is an external crate. A panic inside it
    /// would let a peer end the server's session task or unwind through the
    /// caller's thread with a few bytes, so the call runs under
    /// [`std::panic::catch_unwind`] and a caught panic becomes `BadSdp` like
    /// any other malformed input. The guard cannot help a build with
    /// `panic = "abort"`: there the panic ends the process, and the real
    /// protection is a parser that does not panic (the `sdp-types` version
    /// this crate requires returns an error for the input that used to
    /// assert).
    pub fn parse(bytes: &[u8]) -> Result<Self, RtspError> {
        Self::parse_with_session_control(bytes).map(|(sdp, _)| sdp)
    }

    /// [`Self::parse`], and the session-level `a=control` (the one before
    /// the first `m=`): the aggregate control URI an RTSP client sends its
    /// session-wide requests to.
    pub(crate) fn parse_with_session_control(
        bytes: &[u8],
    ) -> Result<(Self, Option<String>), RtspError> {
        let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sdp_types::Session::parse(bytes)
        }))
        .map_err(|_| {
            tracing::debug!(
                target: "tst_rtp::sdp",
                len = bytes.len(),
                "sdp parser panicked on malformed input"
            );
            RtspError::BadSdp {
                detail: "sdp parser panicked on malformed input".to_owned(),
            }
        })?
        .map_err(|e| RtspError::BadSdp {
            detail: format!("{e:?}"),
        })?;
        let session_connection = parsed
            .connection
            .as_ref()
            .map(|c| c.connection_address.clone());
        let session_effective = parsed.connection.as_ref().map(SdpConnection::from_parsed);
        let session_control = parsed
            .attributes
            .iter()
            .find(|a| a.attribute.eq_ignore_ascii_case("control"))
            .and_then(|a| a.value.clone());
        let session_name = parsed.session_name.clone();
        let media: Vec<SdpMedia> = parsed
            .medias
            .iter()
            .map(|m| {
                let payload_types: Vec<u8> = m
                    .fmt
                    .split_whitespace()
                    .filter_map(|s| s.parse().ok().filter(|pt| *pt <= 127))
                    .collect();
                let connection = m.connections.first().map(|c| c.connection_address.clone());
                let effective_connection = m
                    .connections
                    .first()
                    .map(SdpConnection::from_parsed)
                    .or_else(|| session_effective.clone());
                let attributes: Vec<(String, Option<String>)> = m
                    .attributes
                    .iter()
                    .map(|a| (a.attribute.clone(), a.value.clone()))
                    .collect();
                let control = attributes
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("control"))
                    .and_then(|(_, v)| v.clone());
                SdpMedia {
                    media: m.media.clone(),
                    port: m.port,
                    protocol: m.proto.clone(),
                    payload_types,
                    connection,
                    attributes,
                    control,
                    effective_connection,
                }
            })
            .collect();
        Ok((
            Sdp {
                media,
                session_connection,
                session_name,
            },
            session_control,
        ))
    }

    /// Generate the SDP body for a mount, returned by the RTSP server's
    /// DESCRIBE handler, in RFC 8866 §5 order (`v, o, s, c, t`, then the
    /// session attributes and the media).
    ///
    /// - `origin` is the server's address the client connected to: `o=`
    ///   names it, and so does a unicast mount's `c=`, whose `m=` port is 0
    ///   (the actual port comes from SETUP's `Transport: server_port=...`
    ///   response).
    /// - `multicast` is a multicast mount's group and TTL: `c=` names the
    ///   group, with `/<ttl>` for IPv4 (RFC 8866 §5.7 requires it there and
    ///   forbids it for IPv6), and the `m=` port is the group's port.
    ///
    /// `mount_path` is the registered mount path (e.g., `/live`).
    #[cfg(feature = "rtsp-server")]
    pub(crate) fn build_for_mount(
        mount_path: &str,
        origin: IpAddr,
        multicast: Option<(SocketAddr, u8)>,
    ) -> bytes::Bytes {
        fn family(ip: IpAddr) -> &'static str {
            match ip {
                IpAddr::V4(_) => "IP4",
                IpAddr::V6(_) => "IP6",
            }
        }
        let (c_family, c_address, m_port) = match multicast {
            Some((group, ttl)) if group.is_ipv4() => {
                ("IP4", format!("{}/{ttl}", group.ip()), group.port())
            }
            Some((group, _)) => ("IP6", group.ip().to_string(), group.port()),
            None => (family(origin), origin.to_string(), 0),
        };
        // Strip leading slash from mount path for the session-name (s=) line.
        let session_name = mount_path.trim_start_matches('/');
        // RFC 2250 §2: MP2T uses `m=video` (not `m=application`).
        // RFC 7826 App. D: session-level `a=control:*` lets third-party
        // clients resolve the aggregate control URL correctly.
        let body = format!(
            "v=0\r\n\
             o=- 0 0 IN {o_family} {origin}\r\n\
             s=tst-rtp {session_name}\r\n\
             c=IN {c_family} {c_address}\r\n\
             t=0 0\r\n\
             a=control:*\r\n\
             m=video {m_port} RTP/AVP 33\r\n\
             a=control:trackID=0\r\n",
            o_family = family(origin),
        );
        bytes::Bytes::from(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SDP_SINGLE_MP2T: &[u8] = b"\
v=0\r\n\
o=- 0 0 IN IP4 192.0.2.1\r\n\
s=GimbalCam RTSP\r\n\
t=0 0\r\n\
m=application 0 RTP/AVP 33\r\n\
c=IN IP4 192.0.2.1\r\n\
a=control:trackID=0\r\n";

    const SAMPLE_SDP_MULTI: &[u8] = b"\
v=0\r\n\
o=- 0 0 IN IP4 192.0.2.1\r\n\
s=Camera with audio+video\r\n\
t=0 0\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n\
a=control:trackID=0\r\n\
m=audio 0 RTP/AVP 97\r\n\
a=rtpmap:97 MPEG4-GENERIC/48000/2\r\n\
a=control:trackID=1\r\n";

    /// The 8-byte input on which `sdp-types` 0.1.8 trips an internal
    /// `assert_eq!`: a peer controls these bytes (ANNOUNCE body, DESCRIBE
    /// answer), so it must be an error, never a panic.
    #[test]
    fn malformed_sdp_is_a_bad_sdp_error_not_a_panic() {
        let res = Sdp::parse(b"v=0\n\xff\n\0=");
        assert!(
            matches!(res, Err(RtspError::BadSdp { .. })),
            "expected BadSdp, got {res:?}"
        );
    }

    #[test]
    fn parse_single_mp2t() {
        let sdp = Sdp::parse(SAMPLE_SDP_SINGLE_MP2T).unwrap();
        assert_eq!(sdp.media.len(), 1);
        assert_eq!(sdp.media[0].media, "application");
        assert_eq!(sdp.media[0].payload_types, vec![33]);
        assert_eq!(sdp.media[0].control.as_deref(), Some("trackID=0"));
    }

    #[test]
    fn parse_multi_no_mp2t() {
        let sdp = Sdp::parse(SAMPLE_SDP_MULTI).unwrap();
        assert_eq!(sdp.media.len(), 2);
        assert_eq!(sdp.media[0].payload_types, vec![96]);
        assert_eq!(sdp.media[1].payload_types, vec![97]);
    }

    #[test]
    fn parse_malformed() {
        let bad = b"v="; // no value, missing CRLF
        let e = Sdp::parse(bad).unwrap_err();
        assert!(matches!(e, RtspError::BadSdp { .. }));
    }

    fn conn(address: &str, ttl: Option<u8>, count: Option<u32>) -> SdpConnection {
        SdpConnection {
            address: address.to_owned(),
            ttl,
            count,
        }
    }

    /// RFC 8866 §5.7: a session-level `c=` applies to every media section
    /// without its own; an IP4 multicast address carries
    /// `/<ttl>[/<number of addresses>]`, an IP6 one only
    /// `/<number of addresses>`.
    #[test]
    fn the_effective_connection_is_the_medias_else_the_sessions() {
        let sdp = Sdp::parse(
            b"v=0\r\no=- 0 0 IN IP4 192.0.2.1\r\ns=x\r\nc=IN IP4 239.0.0.1/4\r\nt=0 0\r\n\
              m=video 5004 RTP/AVP 33\r\n\
              m=video 5006 RTP/AVP 33\r\nc=IN IP4 10.0.0.1\r\n\
              m=video 5008 RTP/AVP 33\r\nc=IN IP4 224.2.1.1/127/3\r\n\
              m=video 5010 RTP/AVP 33\r\nc=IN IP6 ff15::1/3\r\n",
        )
        .unwrap();
        let got: Vec<_> = sdp
            .media
            .iter()
            .map(|m| m.effective_connection().cloned())
            .collect();
        assert_eq!(
            got,
            [
                Some(conn("239.0.0.1", Some(4), None)),
                Some(conn("10.0.0.1", None, None)),
                Some(conn("224.2.1.1", Some(127), Some(3))),
                Some(conn("ff15::1", None, Some(3))),
            ]
        );
        // The raw fields keep what was written.
        assert_eq!(sdp.session_connection.as_deref(), Some("239.0.0.1/4"));
        assert_eq!(sdp.media[0].connection, None);
        assert_eq!(sdp.media[2].connection.as_deref(), Some("224.2.1.1/127/3"));

        let none = Sdp::parse(
            b"v=0\r\no=- 0 0 IN IP4 192.0.2.1\r\ns=x\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\n",
        )
        .unwrap();
        assert_eq!(none.media[0].effective_connection(), None);
    }

    /// A slash field that is not a number keeps the address as written
    /// before it and reads as absent.
    #[test]
    fn a_malformed_slash_field_reads_as_absent() {
        let sdp = Sdp::parse(
            b"v=0\r\no=- 0 0 IN IP4 192.0.2.1\r\ns=x\r\nt=0 0\r\n\
              m=video 5004 RTP/AVP 33\r\nc=IN IP4 239.0.0.1/300\r\n\
              m=video 5006 RTP/AVP 33\r\nc=IN IP4 239.0.0.1/abc/2\r\n\
              m=video 5008 RTP/AVP 33\r\nc=IN IP6 ff15::1/1/2\r\n",
        )
        .unwrap();
        let got: Vec<_> = sdp
            .media
            .iter()
            .map(|m| m.effective_connection().cloned())
            .collect();
        assert_eq!(
            got,
            [
                Some(conn("239.0.0.1", None, None)),
                Some(conn("239.0.0.1", None, Some(2))),
                Some(conn("ff15::1", None, None)),
            ]
        );
    }

    /// RFC 3550 §5.1: the payload type is 7 bits.
    #[test]
    fn payload_types_keep_only_seven_bit_values() {
        let sdp = Sdp::parse(
            b"v=0\r\no=- 0 0 IN IP4 192.0.2.1\r\ns=x\r\nt=0 0\r\nm=video 0 RTP/AVP 33 96 127 128 200 abc\r\n",
        )
        .unwrap();
        assert_eq!(sdp.media[0].payload_types, vec![33, 96, 127]);
    }

    /// The session-level `a=control` (before the first `m=`) is the
    /// aggregate control; a media-level one is the media's own.
    #[test]
    fn the_session_control_is_kept_apart() {
        let (sdp, control) = Sdp::parse_with_session_control(
            b"v=0\r\no=- 0 0 IN IP4 192.0.2.1\r\ns=x\r\nt=0 0\r\na=control:rtsp://h/agg\r\n\
              m=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n",
        )
        .unwrap();
        assert_eq!(control.as_deref(), Some("rtsp://h/agg"));
        assert_eq!(sdp.media[0].control.as_deref(), Some("trackID=0"));

        let (_, control) = Sdp::parse_with_session_control(SAMPLE_SDP_SINGLE_MP2T).unwrap();
        assert_eq!(control, None, "a media-level control is not the session's");
    }
}

#[cfg(all(test, feature = "rtsp-server"))]
mod phase3_build_for_mount_tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn group(s: &str, ttl: u8) -> Option<(SocketAddr, u8)> {
        Some((s.parse().unwrap(), ttl))
    }

    /// RFC 8866 §5: `v, o, s, (i, u, e, p,) c, (b,) t`, then the
    /// attributes and the media; §5.7: an IPv4 multicast `c=` carries the
    /// TTL after a slash; §5.2: `o=` names the machine the session comes
    /// from (the server's address the client connected to, never the
    /// group).
    #[test]
    fn the_ipv4_multicast_sdp_is_byte_exact() {
        let body = Sdp::build_for_mount("/mc", ip("192.0.2.1"), group("239.0.0.1:5004", 4));
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            "v=0\r\no=- 0 0 IN IP4 192.0.2.1\r\ns=tst-rtp mc\r\nc=IN IP4 239.0.0.1/4\r\nt=0 0\r\n\
             a=control:*\r\nm=video 5004 RTP/AVP 33\r\na=control:trackID=0\r\n"
        );
    }

    /// The unicast body: `o=` and `c=` both name the connection's address,
    /// the `m=` port is 0 (the port comes from SETUP's reply).
    #[test]
    fn the_unicast_sdp_is_byte_exact() {
        let body = Sdp::build_for_mount("/live", ip("192.0.2.1"), None);
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            "v=0\r\no=- 0 0 IN IP4 192.0.2.1\r\ns=tst-rtp live\r\nc=IN IP4 192.0.2.1\r\nt=0 0\r\n\
             a=control:*\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n"
        );
    }

    /// RFC 8866 §5.7: the TTL "MUST NOT be present for \"IP6\" multicast".
    #[test]
    fn an_ipv6_multicast_sdp_carries_no_ttl() {
        let body = Sdp::build_for_mount("/v6", ip("2001:db8::1"), group("[ff15::1]:5004", 4));
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            "v=0\r\no=- 0 0 IN IP6 2001:db8::1\r\ns=tst-rtp v6\r\nc=IN IP6 ff15::1\r\nt=0 0\r\n\
             a=control:*\r\nm=video 5004 RTP/AVP 33\r\na=control:trackID=0\r\n"
        );
    }

    #[test]
    fn unicast_sdp_round_trips_through_parse() {
        let body = Sdp::build_for_mount("/live", ip("192.0.2.1"), None);
        let parsed = Sdp::parse(&body).unwrap();
        assert_eq!(parsed.media.len(), 1);
        assert_eq!(parsed.media[0].payload_types, vec![33]);
        // Unicast: m= port is 0 (placeholder per RFC 4566 §5.7).
        assert_eq!(parsed.media[0].port, 0);
        assert_eq!(parsed.media[0].control.as_deref(), Some("trackID=0"));
    }

    #[test]
    fn multicast_sdp_advertises_group() {
        let body = Sdp::build_for_mount("/mc", ip("192.0.2.1"), group("239.0.0.1:5004", 8));
        let parsed = Sdp::parse(&body).unwrap();
        assert_eq!(parsed.media.len(), 1);
        // Multicast: m= port carries the group port.
        assert_eq!(parsed.media[0].port, 5004);
        // Session-level c= is the multicast group with its TTL, as written.
        assert_eq!(parsed.session_connection.as_deref(), Some("239.0.0.1/8"));
    }

    #[test]
    fn sdp_session_name_strips_leading_slash() {
        let body = Sdp::build_for_mount("/live", ip("127.0.0.1"), None);
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("s=tst-rtp live\r\n"));
        assert!(!text.contains("s=tst-rtp /live\r\n"));
    }

    #[test]
    fn sdp_session_name_handles_no_leading_slash() {
        let body = Sdp::build_for_mount("live", ip("127.0.0.1"), None);
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("s=tst-rtp live\r\n"));
    }

    #[test]
    fn sdp_ipv6_unicast() {
        let body = Sdp::build_for_mount("/live", ip("::1"), None);
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("IN IP6"));
        assert!(text.contains("::1"));
    }

    #[test]
    fn sdp_multicast_ipv6() {
        let body = Sdp::build_for_mount("/v6", ip("::1"), group("[ff02::1]:5004", 8));
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("IN IP6"));
        assert!(text.contains("ff02::1"));
        assert!(text.contains("m=video 5004 RTP/AVP 33"));
    }

    #[test]
    fn sdp_terminates_lines_with_crlf() {
        let body = Sdp::build_for_mount("/live", ip("127.0.0.1"), None);
        let text = std::str::from_utf8(&body).unwrap();
        // Each declarative line ends with CRLF per RFC 4566 §5.
        let crlf_count = text.matches("\r\n").count();
        // v= o= s= c= t= a=control:* m= a=control:trackID=0 → 8 CRLFs.
        assert_eq!(crlf_count, 8);
    }

    // --- Conventional SDP shape tests ---

    /// RFC 2250 §2 mandates `m=video` for MP2T streams; `m=application`
    /// is non-standard and breaks many third-party RTSP players.
    #[test]
    fn build_for_mount_emits_m_video() {
        let body = Sdp::build_for_mount("/live", ip("127.0.0.1"), None);
        let text = std::str::from_utf8(&body).unwrap();
        assert!(
            text.contains("m=video 0 RTP/AVP 33\r\n"),
            "expected m=video 0 RTP/AVP 33, got:\n{text}"
        );
    }

    /// RFC 7826 App. D requires a session-level `a=control:*` so third-party
    /// clients (VLC, ffplay) can resolve the aggregate control URL correctly.
    #[test]
    fn build_for_mount_has_session_level_control() {
        let body = Sdp::build_for_mount("/live", ip("127.0.0.1"), None);
        let text = std::str::from_utf8(&body).unwrap();
        // Must appear BEFORE the first m= line (i.e. at session level).
        let control_star_pos = text.find("a=control:*\r\n").expect("a=control:* missing");
        let media_line_pos = text.find("m=video").expect("m=video missing");
        assert!(
            control_star_pos < media_line_pos,
            "a=control:* must be at session level (before m=)"
        );
    }
}
