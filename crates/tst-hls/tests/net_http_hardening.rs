//! HTTP hardening integration tests.
//!
//! Verifies that the serve-from-known-set security model (CWE-22 path-traversal
//! class) is structurally enforced:
//!
//! - Only filenames the segmenter itself created and still tracks (history ∪
//!   grace) resolve to bytes; every other name → 404.
//! - The `route()` dispatcher rejects non-GET methods and multi-component paths.
//! - Basic-auth is checked before any routing (all routes return 401 when
//!   credentials are absent), with one exception: a CORS preflight, when
//!   `cors_origin` is set, gets one fixed answer that names nothing.
//!
//! And the headers every response carries: CORS and the cache lifetimes.

#![cfg(feature = "serve")]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use tst_core::publisher::Publisher;
use tst_hls::{HlsMode, HlsPublisherBuilder};
use tst_test_helpers::timing::scaled;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Perform a raw HTTP/1.1 GET against `addr` and return the full response as a
/// string (headers + body).
fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
    http_raw(
        addr,
        &format!("GET {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n"),
    )
}

/// Send a raw HTTP request string and return the full response.
fn http_raw(addr: std::net::SocketAddr, request: &str) -> String {
    let mut sock = TcpStream::connect(addr).expect("connect");
    sock.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set_read_timeout");
    sock.write_all(request.as_bytes()).expect("write request");
    let mut resp = String::new();
    let _ = sock.read_to_string(&mut resp);
    resp
}

/// Assert the first line of an HTTP response starts with the expected status
/// code, e.g. "HTTP/1.1 404 ".
trait StartsWithStatus {
    fn starts_with_status(&self, code: u16) -> bool;
}

impl StartsWithStatus for str {
    fn starts_with_status(&self, code: u16) -> bool {
        let expected = format!("HTTP/1.1 {code} ");
        self.starts_with(&expected)
    }
}

fn tmpdir(label: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "hls-hardening-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// Build a publisher with one committed segment, return (publisher, addr).
/// The caller owns the publisher and should call `.finish()` after the test.
fn publisher_with_one_segment(label: &str) -> (tst_hls::HlsPublisher, std::net::SocketAddr) {
    let dir = tmpdir(label);
    let publisher = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(Duration::from_secs(10))
        .playlist_window(6)
        .mode(HlsMode::Event)
        .build()
        .unwrap();
    let addr = publisher.local_addr().unwrap();

    // Push one segment so /segment_00000.ts exists and is in history.
    use tst_core::publisher::Publisher;
    let mut p = publisher;
    p.push_ts(&[0x47u8; 376]).unwrap();
    p.cut_segment().unwrap();

    (p, addr)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Every traversal path and unknown-name lookup must return 404; the real
/// committed segment must return 200.
#[test]
fn traversal_and_unknown_names_404() {
    let (p, addr) = publisher_with_one_segment("traversal");

    let traversal_paths = [
        "/../Cargo.toml",
        "/..%2F..%2Fetc%2Fpasswd",
        "/segment_../secret.ts",
        "/segment_99999.ts", // well-formed name but not in the known set
        "/playlist.m3u8/../x.ts",
        "//etc/passwd",
        "/segment_00000.ts%00.ts",
    ];

    for path in traversal_paths {
        let resp = http_get(addr, path);
        assert!(
            resp.starts_with_status(404),
            "path {path:?} must 404, got:\n{resp}"
        );
    }

    // The real, committed segment must still serve.
    let resp = http_get(addr, "/segment_00000.ts");
    assert!(
        resp.starts_with_status(200),
        "/segment_00000.ts must 200, got:\n{resp}"
    );

    p.finish().unwrap();
}

/// A POST is answered 404, whatever the path.
#[test]
fn non_get_methods_rejected() {
    let (p, addr) = publisher_with_one_segment("non-get");

    let resp = http_raw(
        addr,
        "POST /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert!(
        resp.starts_with_status(404),
        "POST must return 404, got:\n{resp}"
    );

    p.finish().unwrap();
}

/// HEAD is served as GET without the body (RFC 9110 section 9.1).
#[test]
fn head_is_served_as_get_without_a_body() {
    let (p, addr) = publisher_with_one_segment("head");

    for path in ["/playlist.m3u8", "/segment_00000.ts"] {
        let resp = http_raw(
            addr,
            &format!("HEAD {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n"),
        );
        assert!(resp.starts_with_status(200), "HEAD {path}: {resp}");
        let (head, body) = resp.split_once("\r\n\r\n").expect("a response head");
        assert!(
            head.to_ascii_lowercase().contains("content-length: "),
            "{head}"
        );
        assert!(body.is_empty(), "HEAD {path} sent a body: {body:?}");
    }
    let resp = http_raw(
        addr,
        "HEAD /nothing.ts HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert!(resp.starts_with_status(404), "{resp}");

    p.finish().unwrap();
}

/// Under Basic auth every method and route is refused before it is routed,
/// and a request with the credential reaches the route.
#[test]
fn the_access_matrix_under_auth() {
    let dir = tmpdir("matrix");
    let mut p = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(Duration::from_secs(10))
        .mode(HlsMode::Event)
        .basic_auth("alice", "s3cret")
        .build()
        .unwrap();
    let addr = p.local_addr().unwrap();
    p.push_ts(&[0x47u8; 376]).unwrap();
    p.cut_segment().unwrap();

    let credential = "Authorization: Basic YWxpY2U6czNjcmV0\r\n";
    for (method, path, bare, with) in [
        ("GET", "/playlist.m3u8", 401, 200),
        ("HEAD", "/playlist.m3u8", 401, 200),
        ("HEAD", "/segment_00000.ts", 401, 200),
        ("GET", "/nothing.ts", 401, 404),
        ("HEAD", "/nothing.ts", 401, 404),
        ("POST", "/playlist.m3u8", 401, 404),
    ] {
        for (extra, want) in [("", bare), (credential, with)] {
            let resp = http_raw(
                addr,
                &format!("{method} {path} HTTP/1.1\r\nHost: t\r\n{extra}Connection: close\r\n\r\n"),
            );
            assert!(
                resp.starts_with_status(want),
                "{method} {path} (credential: {}) must be {want}, got:\n{resp}",
                !extra.is_empty()
            );
        }
    }

    p.finish().unwrap();
}

// ---------------------------------------------------------------------------
// CORS
// ---------------------------------------------------------------------------

/// A publisher with one committed segment, built with what `set` adds.
fn publisher_with(
    label: &str,
    set: impl FnOnce(&mut HlsPublisherBuilder),
) -> (tst_hls::HlsPublisher, std::net::SocketAddr) {
    let mut b = HlsPublisherBuilder::new();
    b.bind("127.0.0.1:0".parse().unwrap())
        .output_dir(tmpdir(label))
        .mode(HlsMode::Event);
    set(&mut b);
    let mut p = b.build().unwrap();
    let addr = p.local_addr().unwrap();
    p.push_ts(&[0x47u8; 376]).unwrap();
    p.cut_segment().unwrap();
    (p, addr)
}

const UI: &str = "https://ui.example";
const CREDENTIAL: &str = "Authorization: Basic YWxpY2U6czNjcmV0\r\n";

fn request(method: &str, target: &str, headers: &str) -> String {
    format!("{method} {target} HTTP/1.1\r\nHost: t\r\n{headers}Connection: close\r\n\r\n")
}

/// The request a browser sends before a cross-origin GET with credentials.
fn preflight(target: &str) -> String {
    request(
        "OPTIONS",
        target,
        "Origin: https://ui.example\r\nAccess-Control-Request-Method: GET\r\n\
         Access-Control-Request-Headers: authorization\r\n",
    )
}

/// The value of a response's header, its name in lower case; panics when
/// the header is there twice.
fn header<'a>(resp: &'a str, name: &str) -> Option<&'a str> {
    let head = resp.split("\r\n\r\n").next().unwrap();
    let mut values = head
        .lines()
        .filter_map(|l| l.split_once(": "))
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v);
    let first = values.next();
    assert_eq!(values.next(), None, "{name} twice:\n{resp}");
    first
}

/// The CORS headers of a response: `Access-Control-Allow-Origin` and `Vary`.
/// Credentials are never allowed, whatever the response.
fn cors_of(resp: &str) -> (Option<&str>, Option<&str>) {
    assert_eq!(
        header(resp, "access-control-allow-credentials"),
        None,
        "{resp}"
    );
    (
        header(resp, "access-control-allow-origin"),
        header(resp, "vary"),
    )
}

/// A response without its `Date` line, the one line that may differ between
/// two equal answers.
fn undated(resp: &str) -> String {
    resp.split_inclusive("\r\n")
        .filter(|l| !l.to_ascii_lowercase().starts_with("date: "))
        .collect()
}

#[test]
fn a_preflight_is_answered_before_auth_when_cors_is_configured() {
    let (p, addr) = publisher_with("preflight", |b| {
        b.basic_auth("alice", "s3cret").cors_origin(UI);
    });
    let resp = http_raw(addr, &preflight("/playlist.m3u8"));
    assert!(resp.starts_with_status(204), "{resp}");
    assert_eq!(cors_of(&resp), (Some(UI), Some("Origin")), "{resp}");
    for (name, value) in [
        ("access-control-allow-methods", "GET, OPTIONS"),
        ("access-control-allow-headers", "Authorization, Range"),
        ("access-control-max-age", "600"),
    ] {
        assert_eq!(header(&resp, name), Some(value), "{resp}");
    }
    assert_eq!(header(&resp, "www-authenticate"), None, "{resp}");
    assert!(resp.ends_with("\r\n\r\n"), "no body: {resp}");
    assert_eq!(p.server_stats().unwrap().auth_rejected, 0);

    // The GET it announces still needs the credential.
    let origin = "Origin: https://ui.example\r\n";
    let resp = http_raw(addr, &request("GET", "/playlist.m3u8", origin));
    assert!(resp.starts_with_status(401), "{resp}");
    let with = format!("{origin}{CREDENTIAL}");
    let resp = http_raw(addr, &request("GET", "/playlist.m3u8", &with));
    assert!(resp.starts_with_status(200), "{resp}");
    p.finish().unwrap();
}

/// The answer tells a client without credentials nothing: not whether a name
/// exists, nor what state the publisher is in, nor what it asked for.
#[test]
fn every_preflight_gets_the_same_answer() {
    let dir = tmpdir("preflight-same");
    let mut p = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .mode(HlsMode::Vod)
        .basic_auth("alice", "s3cret")
        .cors_origin(UI)
        .build()
        .unwrap();
    let addr = p.local_addr().unwrap();
    let first = undated(&http_raw(addr, &preflight("/playlist.m3u8")));
    assert!(first.starts_with_status(204), "{first}");

    let asks = |when: &str| {
        for target in [
            "/playlist.m3u8",
            "/segment_00000.ts",
            "/segment_99999.ts",
            "/",
            "//etc/passwd",
            "/..%2F..%2Fetc%2Fpasswd",
            "/playlist.m3u8?x=1",
            "*",
        ] {
            let resp = undated(&http_raw(addr, &preflight(target)));
            assert_eq!(resp, first, "{when}: {target}");
        }
        for headers in [
            "Origin: https://other.example\r\nAccess-Control-Request-Method: GET\r\n",
            "Origin: null\r\nAccess-Control-Request-Method: DELETE\r\n",
            "Origin: https://ui.example\r\nAccess-Control-Request-Method: GET\r\n\
             Access-Control-Request-Headers: x-asked\r\n",
        ] {
            for credential in ["", CREDENTIAL, "Authorization: Basic d3Jvbmc6d3Jvbmc=\r\n"] {
                let headers = format!("{headers}{credential}");
                let resp = undated(&http_raw(
                    addr,
                    &request("OPTIONS", "/playlist.m3u8", &headers),
                ));
                assert_eq!(resp, first, "{when}: {headers}");
            }
        }
    };
    asks("before any segment");
    p.push_ts(&[0x47u8; 376]).unwrap();
    p.cut_segment().unwrap();
    asks("with a segment");
    let handle = p.finish_serving().unwrap();
    asks("finished");
    handle.shutdown();
}

/// Only an OPTIONS with both of a preflight's headers is one; anything else
/// goes through auth and the routes.
#[test]
fn an_options_that_is_no_preflight_needs_the_credential() {
    let (p, addr) = publisher_with("options", |b| {
        b.basic_auth("alice", "s3cret").cors_origin(UI);
    });
    let origin = "Origin: https://ui.example\r\n";
    let method = "Access-Control-Request-Method: GET\r\n";
    let both = format!("{origin}{method}");
    for (what, name, headers) in [
        ("OPTIONS", "no header", ""),
        ("OPTIONS", "Origin alone", origin),
        ("OPTIONS", "the method alone", method),
        ("POST", "both headers", both.as_str()),
        ("DELETE", "both headers", both.as_str()),
    ] {
        for path in ["/playlist.m3u8", "/nothing.ts"] {
            let resp = http_raw(addr, &request(what, path, headers));
            assert!(resp.starts_with_status(401), "{what} {name}: {resp}");
            let with = format!("{headers}{CREDENTIAL}");
            let resp = http_raw(addr, &request(what, path, &with));
            assert!(resp.starts_with_status(404), "{what} {name}: {resp}");
        }
    }
    for method in ["GET", "HEAD"] {
        let resp = http_raw(addr, &request(method, "/playlist.m3u8", &both));
        assert!(resp.starts_with_status(401), "{method}: {resp}");
    }
    p.finish().unwrap();
}

/// Every kind of request with every setting that decides who may read: the
/// status, and all of the response's headers.
#[test]
fn every_request_gets_the_answer_its_credential_and_cors_origin_allow() {
    const ORIGIN: &str = "Origin: https://ui.example\r\n";
    const ASK: &str = "Access-Control-Request-Method: GET\r\n";
    const BOTH: &str = "Origin: https://ui.example\r\nAccess-Control-Request-Method: GET\r\n";
    const WRONG: &str = "Authorization: Basic d3Jvbmc6d3Jvbmc=\r\n";
    // The status an admitted request gets, on the playlist and on a name the
    // server does not have.
    let requests = [
        ("OPTIONS", "", 404, 404),
        ("OPTIONS", ORIGIN, 404, 404),
        ("OPTIONS", ASK, 404, 404),
        ("OPTIONS", BOTH, 404, 404),
        ("GET", "", 200, 404),
        ("GET", BOTH, 200, 404),
        ("HEAD", "", 200, 404),
        ("HEAD", BOTH, 200, 404),
        ("POST", "", 404, 404),
        ("POST", BOTH, 404, 404),
        ("DELETE", "", 404, 404),
        ("DELETE", BOTH, 404, 404),
    ];
    for cors in [None, Some(UI), Some("*")] {
        for auth in [false, true] {
            let (p, addr) = publisher_with("cells", |b| {
                if auth {
                    b.basic_auth("alice", "s3cret");
                }
                if let Some(origin) = cors {
                    b.cors_origin(origin);
                }
            });
            let playlist = http_raw(addr, &request("GET", "/playlist.m3u8", CREDENTIAL));
            let playlist_len = playlist.split_once("\r\n\r\n").unwrap().1.len();
            for (method, headers, known, unknown) in requests {
                for (path, admitted) in [("/playlist.m3u8", known), ("/nothing.ts", unknown)] {
                    for credential in ["", WRONG, CREDENTIAL] {
                        let status = if cors.is_some() && method == "OPTIONS" && headers == BOTH {
                            204
                        } else if auth && credential != CREDENTIAL {
                            401
                        } else {
                            admitted
                        };
                        let mut want = vec![
                            "cache-control: no-cache".to_string(),
                            "connection: close".to_string(),
                        ];
                        want.extend(cors.map(|o| format!("access-control-allow-origin: {o}")));
                        if cors == Some(UI) {
                            want.push("vary: Origin".into());
                        }
                        match status {
                            200 => want.extend([
                                format!("content-length: {playlist_len}"),
                                "content-type: application/vnd.apple.mpegurl".into(),
                            ]),
                            204 => want.extend([
                                "access-control-allow-headers: Authorization, Range".into(),
                                "access-control-allow-methods: GET, OPTIONS".into(),
                                "access-control-max-age: 600".into(),
                            ]),
                            401 => want.extend([
                                "content-length: 12".into(),
                                "www-authenticate: Basic realm=\"tst-hls\"".into(),
                            ]),
                            _ => want.push("content-length: 9".into()),
                        }
                        want.sort();
                        let resp = http_raw(
                            addr,
                            &request(method, path, &format!("{headers}{credential}")),
                        );
                        let what = format!(
                            "cors_origin {cors:?}, auth {auth}: {method} {path} {headers:?} \
                             {credential:?}: {resp}"
                        );
                        assert!(resp.starts_with_status(status), "want {status}: {what}");
                        let kept = undated(&resp);
                        let head = kept.split("\r\n\r\n").next().unwrap();
                        let mut got: Vec<&str> = head.lines().skip(1).collect();
                        got.sort();
                        assert_eq!(got, want, "{what}");
                    }
                }
            }
            p.finish().unwrap();
        }
    }
}

/// A page can tell a refused password or a missing segment from a network
/// failure: every status carries the CORS headers.
#[test]
fn cors_headers_ride_on_every_response() {
    for (origin, vary) in [(UI, Some("Origin")), ("*", None)] {
        let (p, addr) = publisher_with("cors-all", |b| {
            b.basic_auth("alice", "s3cret").cors_origin(origin);
        });
        for (method, path, credential, status) in [
            ("GET", "/playlist.m3u8", CREDENTIAL, 200),
            ("HEAD", "/playlist.m3u8", CREDENTIAL, 200),
            ("GET", "/segment_00000.ts", CREDENTIAL, 200),
            ("GET", "/nothing.ts", CREDENTIAL, 404),
            ("GET", "/a/b", CREDENTIAL, 404),
            ("POST", "/playlist.m3u8", CREDENTIAL, 404),
            ("OPTIONS", "/playlist.m3u8", CREDENTIAL, 404),
            ("GET", "/playlist.m3u8", "", 401),
        ] {
            let resp = http_raw(addr, &request(method, path, credential));
            assert!(resp.starts_with_status(status), "{method} {path}: {resp}");
            assert_eq!(
                cors_of(&resp),
                (Some(origin), vary),
                "{method} {path}: {resp}"
            );
            assert_eq!(header(&resp, "access-control-allow-methods"), None);
        }
        let resp = http_raw(addr, &preflight("/playlist.m3u8"));
        assert_eq!(cors_of(&resp), (Some(origin), vary), "{resp}");
        p.finish().unwrap();
    }

    // A VOD playlist before finish.
    let (p, addr) = publisher_with("cors-vod", |b| {
        b.mode(HlsMode::Vod).cors_origin(UI);
    });
    let resp = http_get(addr, "/playlist.m3u8");
    assert!(resp.starts_with_status(404), "{resp}");
    assert_eq!(cors_of(&resp), (Some(UI), Some("Origin")), "{resp}");
    p.finish().unwrap();
}

/// A request the HTTP parser refuses never reaches the server's own code.
#[test]
fn a_request_the_parser_refuses_gets_no_cors_header() {
    let (p, addr) = publisher_with("cors-parser", |b| {
        b.cors_origin(UI);
    });
    let pad = format!("X-Pad: {}\r\n", "a".repeat(17 * 1024));
    for (req, status) in [
        (request("GET", "/playlist.m3u8", &pad), 431),
        (
            "GET /playlist.m3u8 HTTP/1.1\r\nbad header\r\n\r\n".into(),
            400,
        ),
    ] {
        let resp = http_raw(addr, &req);
        assert!(resp.starts_with_status(status), "{resp}");
        assert_eq!(cors_of(&resp), (None, None), "{resp}");
    }
    p.finish().unwrap();
}

#[test]
fn without_cors_origin_a_preflight_is_an_unrouted_request_and_no_cors_header_is_sent() {
    for (label, auth, bare) in [("no-cors", false, 404), ("no-cors-auth", true, 401)] {
        let (p, addr) = publisher_with(label, |b| {
            if auth {
                b.basic_auth("alice", "s3cret");
            }
        });
        let resp = http_raw(addr, &preflight("/playlist.m3u8"));
        assert!(resp.starts_with_status(bare), "{resp}");
        let mut seen = vec![resp];
        let headers = format!(
            "Origin: https://ui.example\r\nAccess-Control-Request-Method: GET\r\n{CREDENTIAL}"
        );
        for (method, path, status) in [
            ("OPTIONS", "/playlist.m3u8", 404),
            ("GET", "/playlist.m3u8", 200),
            ("GET", "/segment_00000.ts", 200),
        ] {
            let resp = http_raw(addr, &request(method, path, &headers));
            assert!(resp.starts_with_status(status), "{method} {path}: {resp}");
            seen.push(resp);
        }
        for resp in seen {
            assert_eq!(cors_of(&resp), (None, None), "{resp}");
            assert!(
                !resp.to_ascii_lowercase().contains("access-control-"),
                "{resp}"
            );
        }
        p.finish().unwrap();
    }
}

// ---------------------------------------------------------------------------
// Cache headers
// ---------------------------------------------------------------------------

/// The seconds from a response's `Date` to its `Expires`; `None` without an
/// `Expires`.
fn expires_in(resp: &str) -> Option<u64> {
    let at = |v: &str| httpdate::parse_http_date(v).expect("an HTTP date");
    let expires = at(header(resp, "expires")?);
    let date = at(header(resp, "date").expect("a Date"));
    Some(
        expires
            .duration_since(date)
            .expect("not yet past")
            .as_secs(),
    )
}

/// A segment's name comes back when a publisher starts again in the same
/// directory, so in every mode a cache may keep it only for the target
/// duration times one more than the window.
#[test]
fn a_segment_may_be_cached_for_the_window_and_one_target_in_every_mode() {
    for mode in [HlsMode::Live, HlsMode::Event, HlsMode::Vod] {
        // Target = the rounded-up segment duration: 4 x (6 + 1), 2 x (4 + 1).
        for (duration_ms, window, max_age) in [(4_000, 6, 28), (1_500, 4, 10)] {
            let (p, addr) = publisher_with("cache-segment", |b| {
                b.mode(mode)
                    .segment_duration(Duration::from_millis(duration_ms))
                    .playlist_window(window);
            });
            let check = |when: &str| {
                for method in ["GET", "HEAD"] {
                    let resp = http_raw(addr, &request(method, "/segment_00000.ts", ""));
                    assert!(resp.starts_with_status(200), "{resp}");
                    assert_eq!(
                        header(&resp, "cache-control"),
                        Some(format!("max-age={max_age}").as_str()),
                        "{mode:?} {when}: {resp}"
                    );
                    // `Date` may be a second old.
                    let left = expires_in(&resp).expect("an Expires");
                    assert!(
                        (max_age..=max_age + 2).contains(&left),
                        "{mode:?} {when}: expires in {left} s"
                    );
                }
            };
            check("while it runs");
            let handle = p.finish_serving().unwrap();
            check("finished");
            handle.shutdown();
        }
    }
}

/// A lifetime too large for a cache is held to the 2^31 seconds a cache reads
/// it as (RFC 9111 section 1.2.2).
#[test]
fn a_huge_window_gives_a_lifetime_that_still_has_a_date() {
    let (p, addr) = publisher_with("cache-huge", |b| {
        b.playlist_window(usize::MAX);
    });
    let resp = http_get(addr, "/segment_00000.ts");
    assert_eq!(
        header(&resp, "cache-control"),
        Some("max-age=2147483648"),
        "{resp}"
    );
    assert!(expires_in(&resp).is_some_and(|s| s >= 1 << 31), "{resp}");
    p.finish().unwrap();
}

/// Everything but a segment changes from one request to the next.
#[test]
fn every_response_but_a_segment_is_no_cache() {
    let (p, addr) = publisher_with("cache-rest", |b| {
        b.mode(HlsMode::Vod)
            .basic_auth("alice", "s3cret")
            .cors_origin("*");
    });
    let check = |req: String, status: u16| {
        let resp = http_raw(addr, &req);
        assert!(resp.starts_with_status(status), "{req}{resp}");
        assert_eq!(
            header(&resp, "cache-control"),
            Some("no-cache"),
            "{req}{resp}"
        );
        assert_eq!(expires_in(&resp), None, "{req}{resp}");
    };
    // An unfinished VOD playlist, an unknown name, no route, no credential.
    check(request("GET", "/playlist.m3u8", CREDENTIAL), 404);
    check(request("GET", "/nothing.ts", CREDENTIAL), 404);
    check(request("POST", "/playlist.m3u8", CREDENTIAL), 404);
    check(request("GET", "/segment_00000.ts", ""), 401);
    check(preflight("/segment_00000.ts"), 204);
    let handle = p.finish_serving().unwrap();
    check(request("GET", "/playlist.m3u8", CREDENTIAL), 200);
    check(request("HEAD", "/playlist.m3u8", CREDENTIAL), 200);
    handle.shutdown();
}

// ---------------------------------------------------------------------------
// Finished state + finish_serving
// ---------------------------------------------------------------------------

/// VOD publisher with 2 segments: after `finish_serving()` the served playlist
/// must carry `#EXT-X-PLAYLIST-TYPE:VOD` and `#EXT-X-ENDLIST`, segments must
/// be reachable, and the server must stop after `shutdown()`.
#[test]
fn vod_served_after_finish_until_handle_drop() {
    let dir = tmpdir("vod-finish");
    let mut p = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(std::time::Duration::from_secs(10))
        .mode(HlsMode::Vod)
        .build()
        .unwrap();

    // Push two segments.
    p.push_ts(&[0x47u8; 376]).unwrap();
    p.cut_segment().unwrap();
    p.push_ts(&[0x47u8; 376]).unwrap();
    p.cut_segment().unwrap();

    let handle = p.finish_serving().unwrap();
    let addr = handle.local_addr();

    // Playlist must be terminal.
    let pl = http_get(addr, "/playlist.m3u8");
    assert!(pl.contains("200 OK"), "playlist must return 200:\n{pl}");
    assert!(
        pl.contains("#EXT-X-PLAYLIST-TYPE:VOD"),
        "must carry VOD type:\n{pl}"
    );
    assert!(
        pl.contains("#EXT-X-ENDLIST"),
        "served playlist must be terminal:\n{pl}"
    );

    // Both segments must be reachable.
    let seg0 = http_get(addr, "/segment_00000.ts");
    assert!(
        seg0.starts_with_status(200),
        "/segment_00000.ts must 200 after finish_serving:\n{seg0}"
    );
    let seg1 = http_get(addr, "/segment_00001.ts");
    assert!(
        seg1.starts_with_status(200),
        "/segment_00001.ts must 200 after finish_serving:\n{seg1}"
    );

    // Shutdown — server must stop accepting.
    handle.shutdown();
    // Give the runtime a moment to drain.
    std::thread::sleep(std::time::Duration::from_millis(100));
    let still_up = std::net::TcpStream::connect(addr).is_ok();
    assert!(!still_up, "server must stop serving after shutdown");
}

/// EVENT publisher: after `finish_serving()` the playlist carries `#EXT-X-ENDLIST`.
#[test]
fn event_served_after_finish_has_endlist() {
    let dir = tmpdir("event-finish");
    let mut p = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(std::time::Duration::from_secs(10))
        .mode(HlsMode::Event)
        .build()
        .unwrap();

    p.push_ts(&[0x47u8; 376]).unwrap();
    p.cut_segment().unwrap();

    let handle = p.finish_serving().unwrap();
    let addr = handle.local_addr();

    let pl = http_get(addr, "/playlist.m3u8");
    assert!(
        pl.contains("#EXT-X-ENDLIST"),
        "EVENT served playlist must be terminal:\n{pl}"
    );

    handle.shutdown();
}

/// LIVE publisher: after `finish_serving()` the served playlist and the one on
/// disk carry `#EXT-X-ENDLIST` and still no `#EXT-X-PLAYLIST-TYPE`.
#[test]
fn live_served_after_finish_has_endlist_and_no_playlist_type() {
    let dir = tmpdir("live-finish");
    let mut p = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(std::time::Duration::from_secs(10))
        .mode(HlsMode::Live)
        .build()
        .unwrap();

    p.push_ts(&[0x47u8; 376]).unwrap();
    p.cut_segment().unwrap();
    let pl = http_get(p.local_addr().unwrap(), "/playlist.m3u8");
    assert!(!pl.contains("#EXT-X-ENDLIST"), "not finished yet:\n{pl}");

    let handle = p.finish_serving().unwrap();
    let pl = http_get(handle.local_addr(), "/playlist.m3u8");
    assert!(pl.contains("#EXT-X-ENDLIST"), "{pl}");
    assert!(!pl.contains("#EXT-X-PLAYLIST-TYPE"), "{pl}");
    let on_disk = std::fs::read_to_string(dir.join("playlist.m3u8")).unwrap();
    assert!(pl.ends_with(&on_disk), "served:\n{pl}\non disk:\n{on_disk}");

    handle.shutdown();
}

/// A VOD playlist never changes (RFC 8216 section 4.3.3.5), so before finish
/// it is neither served nor written; finish produces the complete playlist.
#[test]
fn vod_playlist_is_404_until_finish() {
    let dir = tmpdir("vod-404");
    let mut p = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(Duration::from_secs(10))
        .mode(HlsMode::Vod)
        .build()
        .unwrap();
    let addr = p.local_addr().unwrap();
    for _ in 0..2 {
        p.push_ts(&[0x47u8; 376]).unwrap();
        p.cut_segment().unwrap();
    }

    let pl = http_get(addr, "/playlist.m3u8");
    assert!(pl.contains("404"), "unfinished VOD must 404:\n{pl}");
    assert!(
        !dir.join("playlist.m3u8").exists(),
        "no playlist file before finish"
    );

    let handle = p.finish_serving().unwrap();
    let pl = http_get(handle.local_addr(), "/playlist.m3u8");
    assert!(pl.contains("200 OK"), "finished VOD must 200:\n{pl}");
    assert!(pl.contains("#EXT-X-PLAYLIST-TYPE:VOD"), "{pl}");
    assert!(pl.contains("#EXT-X-ENDLIST"), "{pl}");
    assert!(
        dir.join("playlist.m3u8").exists(),
        "file present after finish"
    );
    handle.shutdown();
}

/// A VOD publisher finished without any segment still publishes a complete
/// (empty) playlist, and only at finish.
#[test]
fn vod_with_no_segments_publishes_only_at_finish() {
    let dir = tmpdir("vod-empty");
    let p = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(Duration::from_secs(10))
        .mode(HlsMode::Vod)
        .build()
        .unwrap();
    let addr = p.local_addr().unwrap();

    let pl = http_get(addr, "/playlist.m3u8");
    assert!(pl.contains("404"), "unfinished VOD must 404:\n{pl}");
    assert!(!dir.join("playlist.m3u8").exists());

    let handle = p.finish_serving().unwrap();
    let pl = http_get(handle.local_addr(), "/playlist.m3u8");
    assert!(pl.contains("200 OK"), "{pl}");
    assert!(pl.contains("#EXT-X-ENDLIST"), "{pl}");
    assert!(!pl.contains("#EXTINF"), "no segment lines:\n{pl}");
    assert!(dir.join("playlist.m3u8").exists());
    handle.shutdown();
}

/// With basic_auth configured, unauthenticated GETs to both /playlist.m3u8
/// and /segment_00000.ts each return 401.
#[test]
fn basic_auth_required_for_all_routes() {
    let dir = tmpdir("auth-all-routes");
    let mut p = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(Duration::from_secs(10))
        .playlist_window(6)
        .mode(HlsMode::Event)
        .basic_auth("alice", "s3cret")
        .build()
        .unwrap();
    let addr = p.local_addr().unwrap();

    p.push_ts(&[0x47u8; 376]).unwrap();
    p.cut_segment().unwrap();

    for path in ["/playlist.m3u8", "/segment_00000.ts"] {
        let resp = http_get(addr, path);
        assert!(
            resp.starts_with_status(401),
            "unauthenticated GET of {path:?} must return 401, got:\n{resp}"
        );
    }

    p.finish().unwrap();
}

/// `shutdown()` returns within its 2 s bound while a client holds a
/// half-sent request open.
#[test]
fn shutdown_returns_promptly_with_a_slow_client_connected() {
    let dir = tmpdir("slow-client");
    let mut p = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(Duration::from_secs(10))
        .mode(HlsMode::Vod)
        .build()
        .unwrap();
    p.push_ts(&[0x47u8; 376]).unwrap();
    p.cut_segment().unwrap();
    let handle = p.finish_serving().unwrap();

    let mut slow = TcpStream::connect(handle.local_addr()).unwrap();
    slow.write_all(b"GET /playlist.m3u8 HTTP/1.1\r\nHost: x\r\n")
        .unwrap(); // no blank line
    std::thread::sleep(Duration::from_millis(100));

    let t0 = std::time::Instant::now();
    handle.shutdown();
    assert!(
        t0.elapsed() < scaled(Duration::from_secs(2)),
        "shutdown took {:?}",
        t0.elapsed()
    );
}
