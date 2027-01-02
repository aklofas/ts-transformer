//! Parsing of `hls://` URLs for binding the HLS HTTP server.
//!
//! - `hls://0.0.0.0:8080` — plain HTTP, bind on `0.0.0.0:8080`
//! - `hlss://0.0.0.0:8443?cert=server.crt&key=server.key` — HTTPS via rustls
//! - Query params: `output_dir`, `segment_duration`, `playlist_window`,
//!   `mode` (live/event/vod), `auth_user`, `auth_pass`, `cert`, `key`,
//!   `cors_origin` (`*` or one web origin), and the server's limits (see
//!   [`crate::HttpLimits`]): `max_connections`, `request_timeout` and
//!   `write_timeout` (milliseconds), `min_send_rate` (bytes a second),
//!   `max_header_bytes`, `max_headers`, `send_buffer` (bytes)
//!
//! `output_dir` is optional — see [`crate::config::HlsConfig::output_dir`]
//! for the default when omitted.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use tst_core::url::UrlError;
use tst_core::url::common::{check_cors_origin, parse_int, parse_size, parse_url};
use tst_core::url::query::{QueryKey, UnknownKeys, apply_query};

use crate::config::{HlsConfig, HlsMode};
use crate::limits::{MAX_HEADER_BYTES, MAX_HEADERS};

/// Parsed HLS publisher URL: the publisher configuration the URL describes.
#[derive(Debug, Clone)]
pub struct HlsUrl {
    /// [`HlsConfig::default`] with the URL's bind address, its scheme's
    /// `tls` flag and its query keys applied.
    pub config: HlsConfig,
}

type Applied = Result<(), UrlError>;

fn set_output_dir(c: &mut HlsConfig, _key: &str, value: &str) -> Applied {
    c.output_dir = PathBuf::from(value);
    Ok(())
}

fn set_segment_duration(c: &mut HlsConfig, key: &str, value: &str) -> Applied {
    c.segment_duration = Duration::from_secs(parse_int(key, value)?);
    Ok(())
}

fn set_playlist_window(c: &mut HlsConfig, key: &str, value: &str) -> Applied {
    c.playlist_window = parse_int(key, value)?;
    Ok(())
}

fn set_mode(c: &mut HlsConfig, key: &str, value: &str) -> Applied {
    c.mode = match value {
        "live" => HlsMode::Live,
        "event" => HlsMode::Event,
        "vod" => HlsMode::Vod,
        other => {
            return Err(UrlError::BadQueryValue {
                key: key.to_string(),
                value: other.to_string(),
                detail: "expected one of: live, event, vod".into(),
            });
        }
    };
    Ok(())
}

// The two credentials arrive as separate keys; `parse` refuses a URL that
// names only one.
fn set_auth_user(c: &mut HlsConfig, _key: &str, value: &str) -> Applied {
    let pass = c.basic_auth.take().map(|(_, p)| p).unwrap_or_default();
    c.basic_auth = Some((value.to_string(), pass));
    Ok(())
}

fn set_auth_pass(c: &mut HlsConfig, _key: &str, value: &str) -> Applied {
    let user = c.basic_auth.take().map(|(u, _)| u).unwrap_or_default();
    c.basic_auth = Some((user, value.to_string()));
    Ok(())
}

fn set_cert(c: &mut HlsConfig, _key: &str, value: &str) -> Applied {
    c.tls_cert = Some(PathBuf::from(value));
    Ok(())
}

fn set_key(c: &mut HlsConfig, _key: &str, value: &str) -> Applied {
    c.tls_key = Some(PathBuf::from(value));
    Ok(())
}

// A zero parses here and is refused by `HlsConfig::validate`, which also
// sees limits set through the builder.
fn set_max_connections(c: &mut HlsConfig, key: &str, value: &str) -> Applied {
    c.http_limits.max_connections = parse_int(key, value)?;
    Ok(())
}

fn set_request_timeout(c: &mut HlsConfig, key: &str, value: &str) -> Applied {
    c.http_limits.request_timeout = Duration::from_millis(parse_int(key, value)?);
    Ok(())
}

fn set_write_timeout(c: &mut HlsConfig, key: &str, value: &str) -> Applied {
    c.http_limits.write_timeout = Duration::from_millis(parse_int(key, value)?);
    Ok(())
}

// 0 turns the rule off.
fn set_min_send_rate(c: &mut HlsConfig, key: &str, value: &str) -> Applied {
    c.http_limits.min_send_rate = parse_bytes(key, value)?;
    Ok(())
}

// A value over its most is refused here too, so the URL itself is the
// error; `HttpLimits::validate` refuses it from the builder.
fn set_max_header_bytes(c: &mut HlsConfig, key: &str, value: &str) -> Applied {
    let n = parse_bytes(key, value)?;
    c.http_limits.max_header_bytes = at_most(key, value, n, MAX_HEADER_BYTES)?;
    Ok(())
}

fn set_max_headers(c: &mut HlsConfig, key: &str, value: &str) -> Applied {
    let n = parse_int(key, value)?;
    c.http_limits.max_headers = at_most(key, value, n, MAX_HEADERS)?;
    Ok(())
}

// A byte size in a URL is at most the field's most.
fn set_send_buffer(c: &mut HlsConfig, key: &str, value: &str) -> Applied {
    c.http_limits.send_buffer = parse_bytes(key, value)?;
    Ok(())
}

fn set_cors_origin(c: &mut HlsConfig, key: &str, value: &str) -> Applied {
    check_cors_origin(value).map_err(|why| UrlError::BadQueryValue {
        key: key.to_string(),
        value: value.to_string(),
        detail: why.into(),
    })?;
    c.cors_origin = Some(value.to_string());
    Ok(())
}

/// A byte size (`64K`, `1M`, …) as the `u64` of an `HttpLimits` field.
fn parse_bytes(key: &str, value: &str) -> Result<u64, UrlError> {
    parse_size(key, value).map(|n| n as u64)
}

fn at_most(key: &str, value: &str, n: u64, most: u64) -> Result<u64, UrlError> {
    if n > most {
        return Err(UrlError::BadQueryValue {
            key: key.to_string(),
            value: value.to_string(),
            detail: format!("at most {most}"),
        });
    }
    Ok(n)
}

/// The query keys an `hls://` or `hlss://` URL accepts; the parser and the
/// generated key documentation both read this table.
#[doc(hidden)]
pub const URL_KEYS: &[QueryKey<HlsConfig>] = &[
    QueryKey::new(
        "output_dir",
        &[],
        "Where segments and playlists are written",
        "directory path",
        set_output_dir,
    ),
    QueryKey::new(
        "segment_duration",
        &[],
        "Target segment length",
        "seconds",
        set_segment_duration,
    ),
    QueryKey::new(
        "playlist_window",
        &[],
        "Segments kept in a live playlist",
        "count",
        set_playlist_window,
    ),
    QueryKey::new(
        "mode",
        &[],
        "Playlist mode",
        "`live`, `event`, `vod`",
        set_mode,
    ),
    QueryKey::new(
        "auth_user",
        &[],
        "HTTP Basic user name",
        "text",
        set_auth_user,
    ),
    QueryKey::new(
        "auth_pass",
        &[],
        "HTTP Basic password",
        "text",
        set_auth_pass,
    ),
    QueryKey::new(
        "cert",
        &[],
        "Server certificate",
        "PEM file path; an `hlss` publisher",
        set_cert,
    ),
    QueryKey::new(
        "key",
        &[],
        "Server private key",
        "PEM file path; an `hlss` publisher",
        set_key,
    ),
    QueryKey::new(
        "max_connections",
        &[],
        "Connections served at once; at the cap a newcomer takes the place of an idle one or, failing that, of a stalled one of another client source (an IPv4 address or an IPv6 /64), or is closed at once",
        "count",
        set_max_connections,
    ),
    QueryKey::new(
        "request_timeout",
        &[],
        "Deadline for the TLS handshake, then for each request head; also the keep-alive idle bound",
        "milliseconds",
        set_request_timeout,
    ),
    QueryKey::new(
        "write_timeout",
        &[],
        "A write that makes no progress this long resets the connection",
        "milliseconds",
        set_write_timeout,
    ),
    QueryKey::new(
        "min_send_rate",
        &[],
        "A client that takes less over each write_timeout while a response is sent is reset; 0 turns it off",
        "bytes a second with the `K`/`M` forms",
        set_min_send_rate,
    ),
    QueryKey::new(
        "max_header_bytes",
        &[],
        "Largest request head; a larger one is answered 431",
        "bytes with the `K`/`M` forms, at most 64K",
        set_max_header_bytes,
    ),
    QueryKey::new(
        "max_headers",
        &[],
        "Most header lines in one request; more are answered 431",
        "count, at most 1024",
        set_max_headers,
    ),
    QueryKey::new(
        "send_buffer",
        &[],
        "Each connection's send buffer in the kernel; 0 leaves it to the kernel, 1 to 4 095 count as 4 096",
        "bytes with the `K`/`M` forms",
        set_send_buffer,
    ),
    QueryKey::new(
        "cors_origin",
        &[],
        "`Access-Control-Allow-Origin` value; unset sends no CORS header",
        "origin or `*`",
        set_cors_origin,
    ),
];

impl HlsUrl {
    /// Parse an `hls://` or `hlss://` URL. The host must be a literal IP
    /// address; unknown query keys are ignored.
    pub fn parse(s: &str) -> Result<Self, UrlError> {
        // A password holding a raw `?` puts its tail in the query.
        Self::parse_unredacted(s).map_err(|e| e.withheld_for(s))
    }

    fn parse_unredacted(s: &str) -> Result<Self, UrlError> {
        let parsed =
            parse_url(s).map_err(|e| UrlError::Rejected(format!("URL parse failed: {e}")))?;
        let tls = match parsed.scheme {
            "hls" => false,
            "hlss" => true,
            other => {
                return Err(UrlError::BadScheme {
                    expected: "'hls' or 'hlss'",
                    got: other.to_string(),
                });
            }
        };
        if parsed.username.is_some() || parsed.password.is_some() {
            return Err(UrlError::Rejected(
                "a bind URL takes no userinfo; set credentials with the `auth_user` and `auth_pass` query keys"
                    .into(),
            ));
        }
        let port = parsed.port.ok_or(UrlError::MissingPort)?;

        let host_str = parsed.host;
        let addr: IpAddr = host_str.parse().map_err(|_| {
            UrlError::BadHost("host is not a literal IPv4/IPv6 address".to_string())
        })?;

        let mut config = HlsConfig {
            bind: SocketAddr::new(addr, port),
            tls,
            ..HlsConfig::default()
        };
        apply_query(URL_KEYS, &mut config, &parsed.query, UnknownKeys::Ignore)?;

        let named = |key: &str| parsed.query.iter().any(|(k, _)| k == key);
        match (named("auth_user"), named("auth_pass")) {
            (true, false) => {
                return Err(UrlError::Rejected(
                    "`auth_user` needs `auth_pass`: name both or neither".into(),
                ));
            }
            (false, true) => {
                return Err(UrlError::Rejected(
                    "`auth_pass` needs `auth_user`: name both or neither".into(),
                ));
            }
            _ => {}
        }
        if let Some((user, pass)) = &config.basic_auth
            && let Some(why) = crate::config::basic_auth_refusal(user, pass)
        {
            return Err(UrlError::Rejected(why.into()));
        }
        Ok(Self { config })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A raw `?` in a numeric-prefix password puts its tail in the query;
    /// no parse error may echo it. The host is an IP literal so the parse
    /// gets as far as the query.
    #[test]
    fn errors_withhold_a_query_that_may_hold_a_password_tail() {
        let e = HlsUrl::parse("hls://127.0.0.1:12345?segment_duration=secret-tail@host:9000")
            .unwrap_err();
        for text in [e.to_string(), format!("{e:?}")] {
            assert!(!text.contains("secret-tail"), "{text}");
        }
    }

    #[test]
    fn a_malformed_host_is_never_echoed() {
        let err = HlsUrl::parse("hls://u:hunter2:8080/ss@10.0.0.5:8888/p").unwrap_err();
        assert!(!err.to_string().contains("hunter2"), "{err}");
    }

    #[test]
    fn userinfo_is_refused_without_echoing_it() {
        for url in ["hls://u:p@127.0.0.1:8080", "hlss://sekret@127.0.0.1:8080"] {
            let msg = HlsUrl::parse(url).unwrap_err().to_string();
            assert!(
                msg.contains("auth_user") && msg.contains("auth_pass"),
                "{msg}"
            );
            assert!(!msg.contains("sekret"), "{msg}");
        }
        let msg = HlsUrl::parse("hls://alice:hunter2@127.0.0.1:8080")
            .unwrap_err()
            .to_string();
        assert!(!msg.contains("alice") && !msg.contains("hunter2"), "{msg}");
        assert!(HlsUrl::parse("hls://127.0.0.1:8080?auth_user=a&auth_pass=b").is_ok());
    }

    #[test]
    fn plain_hls() {
        let u = HlsUrl::parse("hls://0.0.0.0:8080").unwrap();
        assert!(!u.config.tls);
        assert_eq!(u.config.bind.port(), 8080);
    }

    #[test]
    fn https_with_cert_key() {
        let u = HlsUrl::parse("hlss://0.0.0.0:8443?cert=server.crt&key=server.key").unwrap();
        assert!(u.config.tls);
        assert_eq!(
            u.config.tls_cert.as_deref(),
            Some(std::path::Path::new("server.crt"))
        );
    }

    #[test]
    fn mode_is_parsed() {
        let u = HlsUrl::parse("hls://0.0.0.0:8080?mode=event").unwrap();
        assert_eq!(u.config.mode, HlsMode::Event);
    }

    #[test]
    fn rejects_bad_mode() {
        assert!(matches!(
            HlsUrl::parse("hls://0.0.0.0:8080?mode=garbage"),
            Err(UrlError::BadQueryValue { .. })
        ));
    }

    /// A URL with a slash missing after its scheme and a `://` further on:
    /// the text before that `://` is no scheme and can hold a secret, so the
    /// refusal names it in neither rendering. A wrong scheme is still named.
    #[test]
    fn a_malformed_scheme_text_is_withheld_from_the_refusal() {
        let e = HlsUrl::parse("hls:/127.0.0.1:8080?auth_user=u&auth_pass=PRIVATE&typo=OTHER&cors_origin=https://ui.example").unwrap_err();
        assert!(matches!(e, UrlError::BadScheme { .. }), "{e:?}");
        for text in [e.to_string(), format!("{e:?}")] {
            assert!(!text.contains("PRIVATE"), "{text}");
            assert!(text.contains("<redacted>"), "{text}");
        }
        let e = HlsUrl::parse("hls2://host:8080").unwrap_err();
        assert!(e.to_string().contains("got 'hls2'"), "{e}");
    }

    #[test]
    fn rejects_bad_scheme() {
        assert!(matches!(
            HlsUrl::parse("hls2://host:8080"),
            Err(UrlError::BadScheme { .. })
        ));
    }

    #[test]
    fn each_http_limit_key_sets_its_field_in_its_unit() {
        let l = HlsUrl::parse(
            "hls://127.0.0.1:8080?max_connections=7&request_timeout=1500\
             &write_timeout=2500&max_header_bytes=4096&max_headers=12&send_buffer=64K\
             &min_send_rate=8K",
        )
        .unwrap()
        .config
        .http_limits;
        assert_eq!(l.max_connections, 7);
        assert_eq!(l.request_timeout, Duration::from_millis(1500));
        assert_eq!(l.write_timeout, Duration::from_millis(2500));
        assert_eq!(l.max_header_bytes, 4096);
        assert_eq!(l.max_headers, 12);
        assert_eq!(l.send_buffer, 64 * 1024);
        assert_eq!(l.min_send_rate, 8 * 1024);
        let l = HlsUrl::parse("hls://127.0.0.1:8080?max_header_bytes=16K")
            .unwrap()
            .config
            .http_limits;
        assert_eq!(l.max_header_bytes, 16 * 1024);
    }

    #[test]
    fn the_http_limits_default_when_no_key_names_them() {
        let l = HlsUrl::parse("hls://127.0.0.1:8080")
            .unwrap()
            .config
            .http_limits;
        assert_eq!(l, crate::HttpLimits::default());
        assert_eq!(l.max_connections, 256);
        assert_eq!(l.request_timeout, Duration::from_secs(10));
        assert_eq!(l.write_timeout, Duration::from_secs(30));
        assert_eq!(l.max_header_bytes, 16 * 1024);
        assert_eq!(l.max_headers, 64);
        assert_eq!(l.send_buffer, 256 * 1024);
        assert_eq!(l.min_send_rate, 32 * 1024);
    }

    #[test]
    fn an_http_limit_value_that_does_not_parse_is_refused() {
        for q in [
            "max_connections=many",
            "request_timeout=-1",
            "write_timeout=1.5",
            "max_header_bytes=16Q",
            "max_headers=",
            "send_buffer=big",
            "min_send_rate=fast",
        ] {
            assert!(
                matches!(
                    HlsUrl::parse(&format!("hls://127.0.0.1:8080?{q}")),
                    Err(UrlError::BadQueryValue { .. })
                ),
                "{q}"
            );
        }
    }

    #[test]
    fn a_head_bound_over_its_most_is_refused() {
        for (q, ok) in [
            ("max_header_bytes=64K", true),
            ("max_header_bytes=65537", false),
            ("max_header_bytes=1M", false),
            ("max_headers=1024", true),
            ("max_headers=1025", false),
            ("max_headers=18446744073709551615", false),
        ] {
            let parsed = HlsUrl::parse(&format!("hls://127.0.0.1:8080?{q}"));
            if ok {
                assert!(parsed.is_ok(), "{q}");
            } else {
                assert!(
                    matches!(parsed, Err(UrlError::BadQueryValue { ref detail, .. }) if detail.starts_with("at most")),
                    "{q}"
                );
            }
        }
    }

    #[test]
    fn a_zero_http_limit_is_refused_by_validate_when_serving() {
        for key in [
            "max_connections",
            "request_timeout",
            "write_timeout",
            "max_header_bytes",
            "max_headers",
        ] {
            let mut c = HlsUrl::parse(&format!("hls://127.0.0.1:8080?{key}=0"))
                .unwrap()
                .config;
            let msg = c.validate().unwrap_or_else(|| panic!("{key}=0 passed"));
            assert!(msg.contains(key), "{key}: {msg}");
            c.serve = false;
            assert_eq!(c.validate(), None, "{key}=0 without a server");
        }
    }

    #[test]
    fn a_send_buffer_of_zero_is_valid_and_one_over_256_mib_refused() {
        let c = HlsUrl::parse("hls://127.0.0.1:8080?send_buffer=0")
            .unwrap()
            .config;
        assert_eq!(c.http_limits.send_buffer, 0);
        assert_eq!(c.validate(), None);
        let most = HlsUrl::parse("hls://127.0.0.1:8080?send_buffer=256M")
            .unwrap()
            .config;
        assert_eq!(most.validate(), None);
        assert!(matches!(
            HlsUrl::parse("hls://127.0.0.1:8080?send_buffer=268435457"),
            Err(UrlError::BadQueryValue { .. })
        ));
    }

    #[test]
    fn a_min_send_rate_of_zero_turns_the_rule_off_and_is_valid() {
        let c = HlsUrl::parse("hls://127.0.0.1:8080?min_send_rate=0")
            .unwrap()
            .config;
        assert_eq!(c.http_limits.min_send_rate, 0);
        assert_eq!(c.validate(), None);
    }

    #[test]
    fn cors_origin_is_any_or_one_origin_and_unset_by_default() {
        let origin = |q: &str| {
            HlsUrl::parse(&format!("hls://127.0.0.1:8080{q}")).map(|u| u.config.cors_origin)
        };
        assert_eq!(origin(""), Ok(None));
        for good in ["*", "https://ui.example", "https%3A%2F%2Fui.example"] {
            let want = if good == "*" {
                "*"
            } else {
                "https://ui.example"
            };
            assert_eq!(
                origin(&format!("?cors_origin={good}")),
                Ok(Some(want.into())),
                "{good}"
            );
        }
        for bad in [
            "",
            "ui.example",
            "null",
            "https://ui.example/",
            "https://a.example,https://b.example",
            "https://UI.example",
            "https://ui.example:443",
            "http://ui.example:80",
            "https://ui.example%0d%0aX-Evil:%201",
        ] {
            assert!(
                matches!(
                    origin(&format!("?cors_origin={bad}")),
                    Err(UrlError::BadQueryValue { ref key, .. }) if key == "cors_origin"
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_lone_auth_user_is_refused() {
        let msg = HlsUrl::parse("hls://0.0.0.0:8080?auth_user=viewer")
            .unwrap_err()
            .to_string();
        assert!(msg.contains("auth_pass"), "{msg}");
        assert!(!msg.contains("viewer"), "{msg}");
    }

    #[test]
    fn a_lone_auth_pass_is_refused() {
        let msg = HlsUrl::parse("hls://0.0.0.0:8080?auth_pass=hunter2")
            .unwrap_err()
            .to_string();
        assert!(msg.contains("auth_user"), "{msg}");
        assert!(!msg.contains("hunter2"), "{msg}");
    }

    #[test]
    fn a_pair_of_credentials_configures_auth() {
        let u = HlsUrl::parse("hls://0.0.0.0:8080?auth_user=alice&auth_pass=pw").unwrap();
        assert_eq!(u.config.basic_auth, Some(("alice".into(), "pw".into())));
    }

    #[test]
    fn an_empty_or_colon_credential_is_refused() {
        for url in [
            "hls://0.0.0.0:8080?auth_user=&auth_pass=hunter2",
            "hls://0.0.0.0:8080?auth_user=viewer&auth_pass=",
            "hls://0.0.0.0:8080?auth_user=vie%3Awer&auth_pass=hunter2",
        ] {
            let msg = HlsUrl::parse(url).unwrap_err().to_string();
            assert!(!msg.contains("hunter2") && !msg.contains("viewer"), "{msg}");
        }
        // A colon in the password is allowed (RFC 7617 splits at the first one).
        assert!(HlsUrl::parse("hls://0.0.0.0:8080?auth_user=viewer&auth_pass=a%3Ab").is_ok());
    }
}
