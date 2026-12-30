//! Parsing of `tcp://` and `tcps://` URLs.
//!
//! - `tcp://10.0.0.5:9000` — plain TCP caller (IP literal)
//! - `tcp://relay.example.com:9000` — plain TCP caller (hostname)
//! - `tcps://10.0.0.5:9000` — TLS caller (IP literal; certificate must have `iPAddress` SAN)
//! - `tcps://relay.example.com:9000` — TLS caller (hostname; certificate must have `dnsName` SAN)
//! - `tcp://0.0.0.0:port?listen=1` — listener (plain; IP literal required)
//! - `tcps://0.0.0.0:port?listen=1&cert=...&key=...` — listener (TLS; IP literal required)
//!
//! ## Caller URLs — IP literals and hostnames
//!
//! Caller URLs (no `?listen=1`) accept both IPv4/IPv6 literals and DNS
//! hostnames. Resolution happens at connect time, never at parse time.
//! For `tcps://`, TLS presents whatever name you dialed as the
//! SNI and verifies the server certificate against it:
//!
//! - If you dial an IP literal, the certificate must carry a matching
//!   `iPAddress` SubjectAltName (SAN).
//! - If you dial a hostname, the certificate must carry a matching `dnsName`
//!   SAN.
//!
//! A URL carries no address to dial in place of its host, by design: the
//! author of the URL would then choose where the connection goes. The caller
//! gives such addresses to
//! [`TcpTransportBuilder::connect_to`](crate::TcpTransportBuilder::connect_to).
//!
//! ## Listener URLs — IP literals required
//!
//! Listener URLs (`?listen=1`) must use an IP literal because the OS must bind
//! a socket to a specific address. Pass `0.0.0.0` (IPv4) or `::` (IPv6) to
//! listen on all interfaces. A hostname in a listener URL is rejected at parse
//! time with [`UrlError::BadHost`].

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use tst_core::url::UrlError;
use tst_core::url::common::{parse_bool, parse_int, parse_size, parse_url};
use tst_core::url::query::{QueryKey, UnknownKeys, apply_query};

use crate::config::TcpConfig;
use crate::error::TcpError;

/// Parsed TCP URL.
#[derive(Clone)]
pub struct TcpUrl {
    /// Destination host as written in the URL — an IPv4/IPv6 literal or a
    /// DNS hostname. Caller URLs resolve it at connect time and (for
    /// `tcps://`) present it verbatim for SNI/certificate verification.
    /// Listener URLs (`?listen=1`) require an IP literal (socket bind).
    pub host: String,
    /// Port.
    pub port: u16,
    /// True for `tcps://`.
    pub tls: bool,
    /// True if the URL had `?listen=1` (listener intent).
    pub listen: bool,
    /// The socket and TLS settings the URL's query carried, over the
    /// defaults of [`TcpConfig`].
    pub config: TcpConfig,
}

type Applied = Result<(), UrlError>;

fn set_listen(u: &mut TcpUrl, key: &str, value: &str) -> Applied {
    u.listen = parse_bool(key, value)?;
    Ok(())
}

fn set_nodelay(u: &mut TcpUrl, key: &str, value: &str) -> Applied {
    u.config.nodelay = Some(parse_bool(key, value)?);
    Ok(())
}

fn set_keepalive(u: &mut TcpUrl, key: &str, value: &str) -> Applied {
    u.config.keepalive = Some(Duration::from_secs(parse_int(key, value)?));
    Ok(())
}

fn set_rcvbuf(u: &mut TcpUrl, key: &str, value: &str) -> Applied {
    u.config.rcvbuf = Some(parse_size(key, value)?);
    Ok(())
}

fn set_sndbuf(u: &mut TcpUrl, key: &str, value: &str) -> Applied {
    u.config.sndbuf = Some(parse_size(key, value)?);
    Ok(())
}

fn set_pkt_size(u: &mut TcpUrl, key: &str, value: &str) -> Applied {
    let n = parse_size(key, value)?;
    if n == 0 {
        return Err(UrlError::BadQueryValue {
            key: key.into(),
            value: value.into(),
            detail: "must be positive".into(),
        });
    }
    u.config.pkt_size = Some(n);
    Ok(())
}

fn set_connect_timeout(u: &mut TcpUrl, key: &str, value: &str) -> Applied {
    u.config.connect_timeout = Some(Duration::from_secs(parse_int(key, value)?));
    Ok(())
}

fn set_end_timeout(u: &mut TcpUrl, key: &str, value: &str) -> Applied {
    let t = Duration::from_secs(parse_int(key, value)?);
    if !TcpConfig::END_TIMEOUT_RANGE.contains(&t) {
        return Err(UrlError::BadQueryValue {
            key: key.into(),
            value: value.into(),
            detail: "must be 1 to 60 seconds".into(),
        });
    }
    u.config.end_timeout = Some(t);
    Ok(())
}

/// A TLS key on a plaintext URL would run unencrypted; refuse it.
fn require_tls(u: &TcpUrl, key: &str, value: &str) -> Applied {
    if u.tls {
        return Ok(());
    }
    Err(UrlError::BadQueryValue {
        key: key.to_string(),
        value: value.to_string(),
        detail: "TLS material needs a tcps:// URL".to_string(),
    })
}

fn set_cert(u: &mut TcpUrl, key: &str, value: &str) -> Applied {
    require_tls(u, key, value)?;
    u.config.cert = Some(PathBuf::from(value));
    Ok(())
}

fn set_key(u: &mut TcpUrl, key: &str, value: &str) -> Applied {
    require_tls(u, key, value)?;
    u.config.key = Some(PathBuf::from(value));
    Ok(())
}

fn set_ca(u: &mut TcpUrl, key: &str, value: &str) -> Applied {
    require_tls(u, key, value)?;
    u.config.ca = Some(PathBuf::from(value));
    Ok(())
}

/// The query keys a `tcp://` or `tcps://` URL accepts; the parser and the
/// generated key documentation both read this table.
#[doc(hidden)]
pub const URL_KEYS: &[QueryKey<TcpUrl>] = &[
    QueryKey::new(
        "listen",
        &[],
        "Bind and accept instead of connecting",
        "boolean",
        set_listen,
    ),
    QueryKey::new(
        "nodelay",
        &[],
        "Disable Nagle's algorithm",
        "boolean",
        set_nodelay,
    ),
    QueryKey::new(
        "keepalive",
        &[],
        "`SO_KEEPALIVE` idle time",
        "seconds",
        set_keepalive,
    ),
    QueryKey::new(
        "rcvbuf",
        &[],
        "Kernel socket buffer size",
        "bytes; `K` and `M` suffixes are 1024-based; at most 256 MiB",
        set_rcvbuf,
    ),
    QueryKey::new(
        "sndbuf",
        &[],
        "Kernel socket buffer size",
        "bytes; `K` and `M` suffixes are 1024-based; at most 256 MiB",
        set_sndbuf,
    ),
    QueryKey::new(
        "pkt_size",
        &[],
        "Largest payload chunk one send accepts",
        "bytes with the `K`/`M` forms",
        set_pkt_size,
    ),
    QueryKey::new(
        "connect_timeout",
        &[],
        "TCP connect timeout per resolved address; name resolution is not bounded",
        "seconds",
        set_connect_timeout,
    ),
    QueryKey::new(
        "end_timeout",
        &[],
        "The most a sender's `finish()` may take in all; checked and kept, not applied yet",
        "seconds, 1 to 60; default 5",
        set_end_timeout,
    ),
    QueryKey::new(
        "cert",
        &[],
        "Server certificate",
        "PEM file path; `tcps` only, a listener",
        set_cert,
    ),
    QueryKey::new(
        "key",
        &[],
        "Server private key",
        "PEM file path; `tcps` only, a listener",
        set_key,
    ),
    QueryKey::new(
        "ca",
        &[],
        "Custom trust anchors for a caller (the system roots otherwise)",
        "PEM file path; `tcps` only",
        set_ca,
    ),
];

/// Prints every field, but a host that is neither an address nor made of
/// host-name characters, and the port with it, as `<redacted>`.
///
/// `tcp://` takes no userinfo, so a URL mistyped with one whose password
/// holds `:<digits>/` (`tcps://u:pw:12345/tail@h:9000`) parses with part of
/// the credential as its host and the digits as its port.
impl std::fmt::Debug for TcpUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const REDACTED: &str = "<redacted>";
        let named = self.host.parse::<IpAddr>().is_ok()
            || self
                .host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
        let (host, port): (&str, &dyn std::fmt::Debug) = if named {
            (&self.host, &self.port)
        } else {
            (REDACTED, &REDACTED)
        };
        f.debug_struct("TcpUrl")
            .field("host", &host)
            .field("port", port)
            .field("tls", &self.tls)
            .field("listen", &self.listen)
            .field("config", &self.config)
            .finish()
    }
}

/// The refusal for a listener URL whose host is not an IP literal.
pub(crate) fn listener_host_rejection() -> UrlError {
    UrlError::BadHost("listener host must be a literal IPv4/IPv6 address".to_string())
}

/// Refuse a `tcps://` URL with [`TcpError::TlsDisabled`] in a build without
/// the `tls` feature. Every open that takes a URL calls it before the parse,
/// so such a build gives one answer to every `tcps://` URL, also to one whose
/// query the parser would refuse.
#[doc(hidden)]
pub fn check_tls_built(url: &str) -> Result<(), TcpError> {
    if !cfg!(feature = "tls") && url.starts_with("tcps://") {
        return Err(TcpError::TlsDisabled);
    }
    Ok(())
}

impl TcpUrl {
    pub fn parse(s: &str) -> Result<Self, UrlError> {
        // A password holding a raw `?` puts its tail in the query.
        Self::parse_unredacted(s).map_err(|e| e.withheld_for(s))
    }

    fn parse_unredacted(s: &str) -> Result<Self, UrlError> {
        let parsed =
            parse_url(s).map_err(|e| UrlError::Rejected(format!("URL parse failed: {e}")))?;
        let tls = match parsed.scheme {
            "tcp" => false,
            "tcps" => true,
            other => {
                return Err(UrlError::BadScheme {
                    expected: "'tcp' or 'tcps'",
                    got: other.to_string(),
                });
            }
        };
        let port = parsed.port.ok_or(UrlError::MissingPort)?;

        // tst-core's parse_url already strips IPv6 brackets from parsed.host
        // (e.g. `[::1]` → `::1`), so no bracket-stripping is needed here.
        let mut url = Self {
            host: parsed.host.to_string(),
            port,
            tls,
            listen: false,
            config: TcpConfig::default(),
        };

        // Unknown params are ignored on `tcp://` and refused on `tcps://`, where
        // a misspelt TLS key would otherwise fall back to the native roots.
        // The query is applied before the host check because `listen` decides
        // whether the host must be an IP literal.
        let unknown = if tls {
            UnknownKeys::Reject
        } else {
            UnknownKeys::Ignore
        };
        apply_query(URL_KEYS, &mut url, &parsed.query, unknown)?;

        // Listeners bind a socket — the host must be an IP literal. Callers
        // accept hostnames: resolution happens at connect time and TLS uses
        // the name for SNI/verification.
        if url.listen && url.host.parse::<IpAddr>().is_err() {
            return Err(listener_host_rejection());
        }

        Ok(url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A raw `?` in a numeric-prefix password puts its tail in the query;
    /// no parse error may echo it.
    #[test]
    fn errors_withhold_a_query_that_may_hold_a_password_tail() {
        let e = TcpUrl::parse("tcp://u:12345?rcvbuf=secret-tail@host:9000").unwrap_err();
        for text in [e.to_string(), format!("{e:?}")] {
            assert!(!text.contains("secret-tail"), "{text}");
        }
    }

    #[test]
    fn plain_caller() {
        let u = TcpUrl::parse("tcp://192.168.1.5:7001").unwrap();
        assert!(!u.tls);
        assert!(!u.listen);
        assert_eq!(u.port, 7001);
        assert_eq!(u.host, "192.168.1.5");
    }

    #[test]
    fn tls_caller() {
        let u = TcpUrl::parse("tcps://192.168.1.5:7001").unwrap();
        assert!(u.tls);
        assert!(!u.listen);
        assert_eq!(u.host, "192.168.1.5");
    }

    #[test]
    fn plain_listener() {
        let u = TcpUrl::parse("tcp://0.0.0.0:7001?listen=1").unwrap();
        assert!(!u.tls);
        assert!(u.listen);
        assert_eq!(u.host, "0.0.0.0");
    }

    #[test]
    fn tls_listener_with_cert_key() {
        let u =
            TcpUrl::parse("tcps://0.0.0.0:7001?listen=1&cert=server.crt&key=server.key").unwrap();
        assert!(u.tls);
        assert!(u.listen);
        assert_eq!(
            u.config.cert.as_deref(),
            Some(std::path::Path::new("server.crt"))
        );
        assert_eq!(
            u.config.key.as_deref(),
            Some(std::path::Path::new("server.key"))
        );
    }

    #[test]
    fn byte_size_suffix_overflow_is_rejected_not_panic() {
        // The "M" multiply must not panic in debug or wrap in release.
        let err = TcpUrl::parse("tcp://1.2.3.4:7001?rcvbuf=999999999999999999999M")
            .expect_err("overflowing rcvbuf must be rejected");
        assert!(matches!(err, UrlError::BadQueryValue { .. }));
    }

    #[test]
    fn byte_size_enormous_but_valid_is_rejected_by_bound() {
        // 999999M ≈ 1 TiB: valid digits + recognized suffix, but absurd.
        let err = TcpUrl::parse("tcp://1.2.3.4:7001?sndbuf=999999M")
            .expect_err("absurd sndbuf must exceed the byte-size ceiling");
        match err {
            UrlError::BadQueryValue { detail, .. } => {
                assert!(detail.contains("exceeds maximum"), "detail: {detail}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn byte_size_at_ceiling_is_accepted() {
        let u = TcpUrl::parse("tcp://1.2.3.4:7001?rcvbuf=256M").unwrap();
        assert_eq!(u.config.rcvbuf, Some(256 * 1024 * 1024));
    }

    #[test]
    fn cited_adversarial_input_returns_err() {
        // The exact adversarial fixture: `999999999999G`. Rejected (never
        // panic/wrap).
        assert!(TcpUrl::parse("tcp://1.2.3.4:7001?rcvbuf=999999999999G").is_err());
    }

    /// A URL with a slash missing after its scheme and a `://` further on:
    /// the text before that `://` is no scheme and can hold a secret, so the
    /// refusal names it in neither rendering. A wrong scheme is still named.
    #[test]
    fn a_malformed_scheme_text_is_withheld_from_the_refusal() {
        let e =
            TcpUrl::parse("tcp:/127.0.0.1:9000?ca=PRIVATE&next=https://ui.example").unwrap_err();
        assert!(matches!(e, UrlError::BadScheme { .. }), "{e:?}");
        for text in [e.to_string(), format!("{e:?}")] {
            assert!(!text.contains("PRIVATE"), "{text}");
            assert!(text.contains("<redacted>"), "{text}");
        }
        let e = TcpUrl::parse("udp://host:7001").unwrap_err();
        assert!(e.to_string().contains("got 'udp'"), "{e}");
    }

    /// `tcp://` takes no userinfo. A URL mistyped with one whose password
    /// holds `:<digits>/` parses with part of the credential as its host and
    /// the digits as its port: `Debug` of the parsed URL, and of a builder
    /// that holds it, prints neither. A host that is a name or an address
    /// is printed as before.
    #[test]
    fn debug_withholds_a_host_that_is_no_host_name_and_its_port() {
        let url = "tcps://u:PRIVATE:12345/tail@h:9000";
        let u = TcpUrl::parse(url).unwrap();
        assert_eq!((u.host.as_str(), u.port), ("u:PRIVATE", 12345));
        let builder = crate::TcpTransportBuilder::from_url(url).unwrap();
        for shown in [format!("{u:?}"), format!("{builder:?}")] {
            assert!(!shown.contains("PRIVATE"), "{shown}");
            assert!(!shown.contains("12345"), "{shown}");
            assert!(
                shown.contains(r#"host: "<redacted>", port: "<redacted>""#),
                "{shown}"
            );
        }
        for (url, shown) in [
            (
                "tcp://192.168.1.5:7001",
                r#"host: "192.168.1.5", port: 7001"#,
            ),
            (
                "tcps://relay.example.com:9000",
                r#"host: "relay.example.com", port: 9000"#,
            ),
            ("tcp://my_host-2:9000", r#"host: "my_host-2", port: 9000"#),
            ("tcp://[::1]:7001?listen=1", r#"host: "::1", port: 7001"#),
        ] {
            let u = format!("{:?}", TcpUrl::parse(url).unwrap());
            assert!(u.starts_with(&format!("TcpUrl {{ {shown}, tls: ")), "{u}");
        }
    }

    #[test]
    fn rejects_bad_scheme() {
        assert!(matches!(
            TcpUrl::parse("udp://host:7001"),
            Err(UrlError::BadScheme { .. })
        ));
    }

    #[test]
    fn rejects_missing_port() {
        assert!(matches!(
            TcpUrl::parse("tcp://1.2.3.4"),
            Err(UrlError::MissingPort)
        ));
    }

    #[test]
    fn knobs_parse() {
        let u = TcpUrl::parse(
            "tcp://1.2.3.4:7001?nodelay=1&keepalive=30&rcvbuf=8M&sndbuf=2M&connect_timeout=10",
        )
        .unwrap();
        assert_eq!(u.config.nodelay, Some(true));
        assert_eq!(u.config.keepalive, Some(Duration::from_secs(30)));
        assert_eq!(u.config.rcvbuf, Some(8 * 1024 * 1024));
        assert_eq!(u.config.sndbuf, Some(2 * 1024 * 1024));
        assert_eq!(u.config.connect_timeout, Some(Duration::from_secs(10)));
    }

    #[test]
    fn hostname_caller_accepted() {
        let u = TcpUrl::parse("tcp://relay.example.com:7001").unwrap();
        assert_eq!(u.host, "relay.example.com");
        assert!(!u.tls);
        let u = TcpUrl::parse("tcps://relay.example.com:7001").unwrap();
        assert!(u.tls);
    }

    #[test]
    fn hostname_listener_rejected() {
        let err = TcpUrl::parse("tcp://relay.example.com:7001?listen=1").unwrap_err();
        assert!(
            matches!(err, UrlError::BadHost(ref h) if h == "listener host must be a literal IPv4/IPv6 address")
        );
    }

    #[test]
    fn ipv6_literal_host_is_bracket_stripped() {
        let u = TcpUrl::parse("tcps://[::1]:7001").unwrap();
        assert_eq!(u.host, "::1");
    }

    #[test]
    fn pkt_size_zero_is_refused() {
        let err = TcpUrl::parse("tcp://1.2.3.4:7001?pkt_size=0").unwrap_err();
        assert!(
            matches!(err, UrlError::BadQueryValue { ref key, ref detail, .. }
                if key == "pkt_size" && detail.contains("must be positive")),
            "{err:?}"
        );
    }

    #[test]
    fn end_timeout_is_whole_seconds_from_1_to_60() {
        for (value, want) in [("1", 1), ("20", 20), ("60", 60)] {
            let u = TcpUrl::parse(&format!("tcps://1.2.3.4:7001?end_timeout={value}")).unwrap();
            assert_eq!(u.config.end_timeout, Some(Duration::from_secs(want)));
        }
        for value in ["0", "61", "-1", "1.5", "x", ""] {
            let err = TcpUrl::parse(&format!("tcp://1.2.3.4:7001?end_timeout={value}"));
            assert!(
                matches!(err, Err(UrlError::BadQueryValue { ref key, .. }) if key == "end_timeout"),
                "{value}: {err:?}"
            );
        }
    }

    #[test]
    fn pkt_size_is_a_byte_size() {
        let u = TcpUrl::parse("tcp://1.2.3.4:7001?pkt_size=8K").unwrap();
        assert_eq!(u.config.pkt_size, Some(8192));
        let err = TcpUrl::parse("tcp://1.2.3.4:7001?pkt_size=big").unwrap_err();
        assert!(matches!(err, UrlError::BadQueryValue { ref key, .. } if key == "pkt_size"));
    }

    #[test]
    fn nodelay_defaults_on_and_the_url_overrides_it() {
        assert_eq!(
            TcpUrl::parse("tcp://1.2.3.4:7001").unwrap().config.nodelay,
            Some(true)
        );
        assert_eq!(
            TcpUrl::parse("tcp://1.2.3.4:7001?nodelay=0")
                .unwrap()
                .config
                .nodelay,
            Some(false)
        );
    }

    #[test]
    fn tls_paths_land_in_the_config() {
        let u = TcpUrl::parse("tcps://1.2.3.4:7001?ca=/tmp/ca.pem").unwrap();
        assert_eq!(
            u.config.ca.as_deref(),
            Some(std::path::Path::new("/tmp/ca.pem"))
        );
    }

    #[test]
    fn plain_tcp_refuses_tls_material() {
        for q in ["cert=/a&key=/b", "key=/b", "ca=/x"] {
            let err = TcpUrl::parse(&format!("tcp://127.0.0.1:9000?{q}")).unwrap_err();
            let msg = err.to_string();
            assert!(
                matches!(err, UrlError::BadQueryValue { .. }) && msg.contains("tcps://"),
                "{q}: {msg}"
            );
        }
        let err = TcpUrl::parse("tcp://127.0.0.1:9000?cert=/a&key=/b").unwrap_err();
        assert!(err.to_string().contains("'cert'"), "{err}");
    }

    /// Without `tls` every open refuses `tcps://` for that reason first,
    /// whatever else is wrong with the URL.
    #[cfg(not(feature = "tls"))]
    #[test]
    fn a_build_without_tls_says_so_before_it_reads_the_url() {
        use tst_pipeline::binding::kind::BindingErrorKind;
        for rest in [
            "127.0.0.1:1",
            "127.0.0.1:1?cafile=/x",
            "127.0.0.1:1?rcvbuf=big",
            "127.0.0.1:1?end_timeout=0",
            "127.0.0.1:1?end_timeout=20",
            "127.0.0.1:1?listen=1",
            "relay.example.com:1?listen=1",
            "127.0.0.1",
            "",
        ] {
            let url = format!("tcps://{rest}");
            let refusals = [
                crate::TcpTransport::connect(&url).map(drop),
                crate::TcpListener::from_url(&url).map(drop),
            ];
            for r in refusals {
                assert!(matches!(r, Err(TcpError::TlsDisabled)), "{url}: {r:?}");
            }
            let opens = [
                crate::opener::open_sender(&url).map(drop),
                crate::opener::open_recv(&url).map(drop),
            ];
            for r in opens {
                let kind = r.map_err(|e| e.kind);
                assert_eq!(kind, Err(BindingErrorKind::TcpTlsDisabled), "{url}");
            }
        }
        // A plain URL is still judged by what it says.
        let r = crate::TcpTransport::connect("tcp://127.0.0.1:1?rcvbuf=big").map(drop);
        assert!(matches!(r, Err(TcpError::Url(_))), "{r:?}");
    }

    #[test]
    fn tcps_rejects_unknown_keys() {
        let err = TcpUrl::parse("tcps://127.0.0.1:9000?cafile=/x").unwrap_err();
        assert_eq!(
            err,
            UrlError::UnknownQueryKey {
                key: "cafile".into()
            }
        );
    }

    #[test]
    fn plain_tcp_still_ignores_unknown_keys() {
        assert!(TcpUrl::parse("tcp://127.0.0.1:9000?bogus=1").is_ok());
    }

    #[test]
    fn tcps_accepts_ca() {
        assert!(TcpUrl::parse("tcps://127.0.0.1:9000?ca=/x").is_ok());
    }
}
