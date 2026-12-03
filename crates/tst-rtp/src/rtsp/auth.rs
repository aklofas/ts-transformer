//! Basic (RFC 7617) and Digest (RFC 7616 MD5 + SHA-256 + RFC 2617-flavored)
//! authentication for the RTSP client.
//!
//! The client learns a challenge from a `401 Unauthorized` response's
//! `WWW-Authenticate` header and then sends credentials pre-emptively.

use secrecy::{ExposeSecret, SecretString};

use crate::error::RtspError;
use crate::rtsp::message::RtspMethod;

/// An auth challenge parsed from a 401 `WWW-Authenticate` header.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthChallenge {
    Basic { realm: String },
    Digest(DigestChallenge),
}

/// A parsed `Digest` challenge from `WWW-Authenticate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestChallenge {
    pub realm: String,
    pub nonce: String,
    pub opaque: Option<String>,
    pub algorithm: DigestAlgorithm,
    pub qop: Option<Vec<String>>, // ["auth"], ["auth-int"], or both
    pub stale: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DigestAlgorithm {
    /// RFC 2617 default; also RFC 7616 §3.4 with `algorithm=MD5`.
    Md5,
    /// RFC 7616 §3.4 with `algorithm=SHA-256`.
    Sha256,
    /// RFC 7616 §3.4.2 session variant — adds cnonce to A1 hash.
    Md5Sess,
    Sha256Sess,
}

/// Parse one or more challenges from a comma-separated `WWW-Authenticate`
/// header. Per RFC 7235, a single header may contain multiple challenges;
/// servers commonly send only one but cameras occasionally send both
/// Basic and Digest, in which case we prefer Digest.
pub fn parse_challenges(www_authenticate: &str) -> Vec<AuthChallenge> {
    // Naive split-on-comma is wrong because Digest values contain commas
    // inside quoted strings ("realm="Foo, Bar"" is one challenge).
    // We tokenize scheme-by-scheme.
    let mut out = Vec::new();
    let bytes = www_authenticate.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // Skip whitespace + commas
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        // Scheme is the first token up to whitespace
        let scheme_start = i;
        while i < bytes.len() && bytes[i] != b' ' {
            i += 1;
        }
        let scheme = www_authenticate[scheme_start..i].to_ascii_lowercase();
        // Find the end of this challenge — next "<word>," that starts at
        // the top level (not inside a quoted string). For simplicity:
        // collect parameters one at a time.
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        let mut params: Vec<(String, String)> = Vec::new();
        loop {
            if i >= bytes.len() {
                break;
            }
            // Parse key=value
            let key_start = i;
            while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] == b',' {
                // Bare token: end of this challenge or beginning of next scheme
                let token = &www_authenticate[key_start..i];
                let trimmed = token.trim();
                if !trimmed.is_empty() && !trimmed.contains('=') {
                    // Could be the next scheme — re-parse from key_start
                    i = key_start;
                    break;
                }
                if i < bytes.len() {
                    i += 1;
                }
                continue;
            }
            let key_raw = www_authenticate[key_start..i].trim();
            // `Basic realm` / `Digest realm`: an auth-param name is a single
            // token (RFC 7235 §2.1), so whitespace inside the would-be key
            // means the previous challenge ended and a new `<scheme> <params>`
            // starts at `key_start` — hand it back to the outer loop. Without
            // this a joined `Digest …, Basic realm="r"` would swallow the second
            // scheme into the first challenge's parameter list, and
            // `Basic …, Digest …` would reopen the Digest→Basic downgrade.
            if key_raw.contains(char::is_whitespace) {
                i = key_start;
                break;
            }
            let key = key_raw.to_string();
            i += 1; // skip '='
            // Value: either quoted or token until comma
            if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != b'"' {
                    // Skip escaped quotes (RFC 7616 §3.4 quoted-string)
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                    }
                    i += 1;
                }
                let val = unescape_quoted_string(&www_authenticate[val_start..i]);
                if i < bytes.len() {
                    i += 1;
                }
                params.push((key.to_ascii_lowercase(), val));
            } else {
                let val_start = i;
                while i < bytes.len() && bytes[i] != b',' && bytes[i] != b' ' {
                    i += 1;
                }
                let val = www_authenticate[val_start..i].to_string();
                params.push((key.to_ascii_lowercase(), val));
            }
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b',' {
                i += 1;
            }
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
        }
        // Build the challenge from params
        match scheme.as_str() {
            "basic" => {
                let realm = params
                    .iter()
                    .find(|(k, _)| k == "realm")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                out.push(AuthChallenge::Basic { realm });
            }
            "digest" => {
                let realm = params
                    .iter()
                    .find(|(k, _)| k == "realm")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                let nonce = params
                    .iter()
                    .find(|(k, _)| k == "nonce")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                let opaque = params
                    .iter()
                    .find(|(k, _)| k == "opaque")
                    .map(|(_, v)| v.clone());
                // No clause makes the token case-insensitive; servers
                // write it in more than one case.
                let algorithm = match params
                    .iter()
                    .find(|(k, _)| k == "algorithm")
                    .map(|(_, v)| v.to_ascii_lowercase())
                    .as_deref()
                {
                    None | Some("md5") => DigestAlgorithm::Md5,
                    Some("sha-256") => DigestAlgorithm::Sha256,
                    Some("md5-sess") => DigestAlgorithm::Md5Sess,
                    Some("sha-256-sess") => DigestAlgorithm::Sha256Sess,
                    Some(_other) => {
                        // Unknown algorithm — skip this challenge.
                        continue;
                    }
                };
                let qop = params
                    .iter()
                    .find(|(k, _)| k == "qop")
                    .map(|(_, v)| v.split(',').map(|s| s.trim().to_string()).collect());
                let stale = params
                    .iter()
                    .any(|(k, v)| k == "stale" && v.eq_ignore_ascii_case("true"));
                out.push(AuthChallenge::Digest(DigestChallenge {
                    realm,
                    nonce,
                    opaque,
                    algorithm,
                    qop,
                    stale,
                }));
            }
            _ => { /* unknown scheme — skip */ }
        }
    }
    out
}

/// Build the `Authorization:` header value for Basic auth (RFC 7617).
pub fn build_basic_response(username: &str, password: &SecretString) -> String {
    use base64::Engine;
    let creds = format!("{}:{}", username, password.expose_secret());
    let encoded = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
    format!("Basic {}", encoded)
}

/// Parameters needed to compute a Digest response.
pub struct DigestContext<'a> {
    pub username: &'a str,
    pub password: &'a SecretString,
    pub method: &'a str, // "OPTIONS", "DESCRIBE", etc.
    pub uri: &'a str,    // The Request-URI we're sending
    pub nc: u32,         // Nonce-count, starts at 1
    pub cnonce: &'a str, // Client nonce, random per request
    pub challenge: &'a DigestChallenge,
    /// The request's body, hashed by a `qop=auth-int` answer.
    pub body: &'a [u8],
}

/// Backslash-escape a value for placement inside a `key="value"`
/// quoted-string (RFC 7616 §3.4, `quoted-string` production shared with
/// RFC 7230 §3.2.6): `\` becomes `\\` and `"` becomes `\"`. Both bytes must
/// be escaped so a caller-controlled value (a percent-decoded username
/// or a caller-supplied request-URI) can never close the quoted
/// string early or reinterpret the byte that follows it.
fn escape_quoted_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Build the `Authorization:` header value for Digest auth per
/// RFC 7616 §3.4. Answers `qop=auth` when the challenge offers it (with nc
/// and cnonce), otherwise `qop=auth-int` when it offers that (the response
/// then also covers `ctx.body`), otherwise the older RFC 2617 no-qop
/// variant.
pub fn build_digest_response(ctx: &DigestContext<'_>) -> String {
    use super::digest::{self, Algo};

    let algo = match ctx.challenge.algorithm {
        DigestAlgorithm::Md5 | DigestAlgorithm::Md5Sess => Algo::Md5,
        DigestAlgorithm::Sha256 | DigestAlgorithm::Sha256Sess => Algo::Sha256,
    };

    // A1 per RFC 7616 §3.4.2; sess variants further hash with nonce+cnonce.
    let sess = matches!(
        ctx.challenge.algorithm,
        DigestAlgorithm::Md5Sess | DigestAlgorithm::Sha256Sess
    );
    let ha1_str = if sess {
        let base = digest::ha1(algo, ctx.username, &ctx.challenge.realm, ctx.password);
        digest::hash(
            algo,
            &format!("{}:{}:{}", base, ctx.challenge.nonce, ctx.cnonce),
        )
    } else {
        digest::ha1(algo, ctx.username, &ctx.challenge.realm, ctx.password)
    };

    let offered = |qop: &str| {
        ctx.challenge
            .qop
            .as_ref()
            .is_some_and(|q| q.iter().any(|s| s == qop))
    };
    let qop_chosen = ["auth", "auth-int"].into_iter().find(|qop| offered(qop));

    let nc_str = match qop_chosen {
        Some(_) => format!("{:08x}", ctx.nc),
        None => String::new(),
    };

    let resp = if qop_chosen == Some("auth-int") {
        digest::response_auth_int(
            algo,
            &ha1_str,
            ctx.method,
            ctx.uri,
            ctx.body,
            &ctx.challenge.nonce,
            &nc_str,
            ctx.cnonce,
        )
    } else {
        digest::response(
            algo,
            &ha1_str,
            ctx.method,
            ctx.uri,
            &ctx.challenge.nonce,
            &nc_str,
            ctx.cnonce,
            qop_chosen.unwrap_or(""),
        )
    };

    // Build the Authorization header value.
    let algorithm_str = match ctx.challenge.algorithm {
        DigestAlgorithm::Md5 => "MD5",
        DigestAlgorithm::Sha256 => "SHA-256",
        DigestAlgorithm::Md5Sess => "MD5-sess",
        DigestAlgorithm::Sha256Sess => "SHA-256-sess",
    };
    // `username` (percent-decoded from the URL) and `uri` (the
    // caller-supplied request-URI) are backslash-escaped per RFC 7616
    // §3.4 quoted-string syntax before going in a `key="value"` slot —
    // an un-escaped `"` would close the quoted string early and desync
    // every auth-param after it; an un-escaped `\` would escape the
    // FOLLOWING character instead of standing for itself. `realm`,
    // `nonce` and `opaque` were unescaped when the challenge was parsed, so
    // they are escaped again to echo the peer's original bytes.
    let mut out = format!(
        r#"Digest username="{}", realm="{}", nonce="{}", uri="{}", response="{}", algorithm={}"#,
        escape_quoted_string(ctx.username),
        escape_quoted_string(&ctx.challenge.realm),
        escape_quoted_string(&ctx.challenge.nonce),
        escape_quoted_string(ctx.uri),
        resp,
        algorithm_str,
    );
    if let Some(qop) = qop_chosen {
        out.push_str(&format!(
            r#", qop={}, nc={:08x}, cnonce="{}""#,
            qop, ctx.nc, ctx.cnonce
        ));
    } else if sess {
        // The `-sess` A1 hashed the cnonce: without it in the request no
        // server can check the answer.
        out.push_str(&format!(r#", cnonce="{}""#, ctx.cnonce));
    }
    if let Some(opaque) = &ctx.challenge.opaque {
        out.push_str(&format!(r#", opaque="{}""#, escape_quoted_string(opaque)));
    }
    out
}

/// Undo the quoted-pair escapes of an RFC 7230 quoted-string body.
fn unescape_quoted_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Which `WWW-Authenticate` schemes an [`RtspClient`](crate::RtspClient) may
/// answer. Set with
/// [`RtspClientBuilder::auth_schemes`](crate::RtspClientBuilder::auth_schemes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthSchemes {
    /// Answer Digest when the server offers it, otherwise Basic. A server
    /// (or an on-path party on a plaintext `rtsp://` link) that offers only
    /// Basic receives the password in the clear.
    #[default]
    Automatic,
    /// Answer Digest only. A challenge that offers no Digest fails with
    /// [`RtspError::AuthUnsupported`] and the password is never sent in
    /// Basic form.
    DigestOnly,
}

/// Whether [`build_authorization`] answers `www_auth` with Digest, and so
/// needs a cnonce: it does whenever the challenge offers Digest at all.
pub(crate) fn answers_with_digest(www_auth: &str) -> bool {
    parse_challenges(www_auth)
        .iter()
        .any(|c| matches!(c, AuthChallenge::Digest(_)))
}

/// The nonce of the Digest challenge in `www_auth` that
/// [`build_authorization`] answers, and whether the challenge says
/// `stale=true`: the answer it refuses was right, under a nonce the server
/// no longer takes (RFC 7616 §3.3). `None` when no Digest is offered.
pub(crate) fn digest_nonce(www_auth: &str) -> Option<(String, bool)> {
    parse_challenges(www_auth)
        .into_iter()
        .find_map(|c| match c {
            AuthChallenge::Digest(d) => Some((d.nonce, d.stale)),
            AuthChallenge::Basic { .. } => None,
        })
}

/// Build an `Authorization:` header value for `method` at `uri` from a raw
/// `WWW-Authenticate` challenge string and credentials. Prefers Digest over
/// Basic when both are offered; `schemes` may forbid Basic.
///
/// `uri` MUST be the exact request-URI of the target method — gortsplib /
/// MediaMTX hash the Digest HA2 against the request URI, so SETUP must pass
/// its control URI (`…/trackID=0`), not the base URL.
///
/// `nc` is the nonce-count for the `qop=auth` and `qop=auth-int` forms
/// (RFC 7616 §3.4); it is ignored by the RFC 2617 no-qop variant. Callers
/// reusing one cached nonce across requests MUST pass a strictly increasing
/// `nc` so a server does not reject later requests as replays.
///
/// `body` is the request's body, which a `qop=auth-int` answer hashes
/// (empty for a request without one).
///
/// `cnonce` is 16 bytes from the caller's random source, fresh for each
/// Digest answer ([`answers_with_digest`] tells whether `www_auth` gets
/// one); a Basic answer reads none. Nothing here draws random bytes.
///
/// # Errors
///
/// - [`RtspError::AuthUnsupported`] if no recognized scheme is present, or
///   only Basic is offered and `schemes` is [`AuthSchemes::DigestOnly`].
/// - [`RtspError::Io`] for a Digest answer without a `cnonce`: the
///   caller's random source failed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_authorization(
    method: RtspMethod,
    uri: &str,
    www_auth: &str,
    username: &str,
    password: &SecretString,
    nc: u32,
    schemes: AuthSchemes,
    cnonce: Option<&[u8; 16]>,
    body: &[u8],
) -> Result<String, RtspError> {
    let challenges = parse_challenges(www_auth);
    // Prefer Digest over Basic when both are offered.
    let digest = challenges
        .iter()
        .find(|c| matches!(c, AuthChallenge::Digest(_)));
    let basic = challenges
        .iter()
        .find(|c| matches!(c, AuthChallenge::Basic { .. }));
    let challenge = match (digest, basic, schemes) {
        (Some(d), _, _) => d,
        (None, Some(b), AuthSchemes::Automatic) => b,
        (None, Some(_), AuthSchemes::DigestOnly) => {
            return Err(RtspError::AuthUnsupported {
                scheme: "Basic (refused by the DigestOnly policy)".into(),
            });
        }
        (None, None, _) => {
            return Err(RtspError::AuthUnsupported {
                scheme: "(no recognized scheme in WWW-Authenticate)".into(),
            });
        }
    };

    Ok(match challenge {
        AuthChallenge::Basic { .. } => build_basic_response(username, password),
        AuthChallenge::Digest(d) => {
            // Read by an answer with a qop and by a `-sess` one; ignored by
            // the RFC 2617 no-qop variant gortsplib/MediaMTX send.
            let cnonce_bytes = cnonce.ok_or(RtspError::Io(std::io::ErrorKind::Other))?;
            let mut cnonce = String::with_capacity(32);
            for b in cnonce_bytes {
                use std::fmt::Write as _;
                let _ = write!(cnonce, "{b:02x}");
            }
            let ctx = DigestContext {
                username,
                password,
                method: method.wire_token(),
                uri,
                nc,
                cnonce: &cnonce,
                challenge: d,
                body,
            };
            build_digest_response(&ctx)
        }
    })
}

#[cfg(test)]
mod scheme_policy_tests {
    use super::*;

    const CNONCE: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];

    fn authz_with(
        www: &str,
        schemes: AuthSchemes,
        cnonce: Option<&[u8; 16]>,
    ) -> Result<String, RtspError> {
        build_authorization(
            RtspMethod::Describe,
            "rtsp://cam/x",
            www,
            "u",
            &SecretString::new("p".into()),
            1,
            schemes,
            cnonce,
            b"",
        )
    }

    fn authz(www: &str, schemes: AuthSchemes) -> Result<String, RtspError> {
        authz_with(www, schemes, Some(&CNONCE))
    }

    #[test]
    fn a_digest_answer_carries_the_supplied_cnonce_in_hex() {
        let www = r#"Digest realm="r", nonce="n", qop="auth""#;
        let h = authz(www, AuthSchemes::Automatic).unwrap();
        assert!(
            h.contains(r#"cnonce="00112233445566778899aabbccddeeff""#),
            "got {h:?}"
        );
        // The same bytes give the same header: nothing else is random.
        assert_eq!(h, authz(www, AuthSchemes::Automatic).unwrap());
        let ctx_challenge = match parse_challenges(www).remove(0) {
            AuthChallenge::Digest(d) => d,
            other => panic!("not a digest challenge: {other:?}"),
        };
        let pw = SecretString::new("p".into());
        let by_hand = build_digest_response(&DigestContext {
            username: "u",
            password: &pw,
            method: "DESCRIBE",
            uri: "rtsp://cam/x",
            nc: 1,
            cnonce: "00112233445566778899aabbccddeeff",
            challenge: &ctx_challenge,
            body: b"",
        });
        assert_eq!(h, by_hand);
    }

    #[test]
    fn a_digest_answer_without_a_cnonce_is_the_random_source_failure() {
        for www in [
            r#"Digest realm="r", nonce="n", qop="auth""#,
            r#"Digest realm="r", nonce="n""#,
            BOTH,
        ] {
            let err = authz_with(www, AuthSchemes::Automatic, None).unwrap_err();
            assert!(
                matches!(err, RtspError::Io(std::io::ErrorKind::Other)),
                "{www}: got {err:?}"
            );
        }
    }

    #[test]
    fn a_basic_answer_needs_no_cnonce() {
        let h = authz_with(BASIC, AuthSchemes::Automatic, None).unwrap();
        assert!(h.starts_with("Basic "), "got {h:?}");
    }

    #[test]
    fn a_challenge_is_answered_with_digest_whenever_it_offers_digest() {
        assert!(answers_with_digest(r#"Digest realm="r", nonce="n""#));
        assert!(answers_with_digest(BOTH));
        assert!(answers_with_digest(
            r#"Digest realm="r", nonce="n", Basic realm="r""#
        ));
        assert!(!answers_with_digest(BASIC));
        assert!(!answers_with_digest(r#"Bearer realm="r""#));
        assert!(!answers_with_digest(""));
    }

    const BASIC: &str = r#"Basic realm="r""#;
    const BOTH: &str = r#"Basic realm="r", Digest realm="r", nonce="n""#;

    #[test]
    fn digest_only_refuses_a_basic_only_challenge() {
        let err = authz(BASIC, AuthSchemes::DigestOnly).unwrap_err();
        assert!(
            matches!(&err, RtspError::AuthUnsupported { scheme } if scheme.contains("DigestOnly")),
            "got {err:?}"
        );
    }

    #[test]
    fn automatic_answers_a_basic_only_challenge_with_basic() {
        let h = authz(BASIC, AuthSchemes::Automatic).unwrap();
        assert!(h.starts_with("Basic "), "got {h:?}");
    }

    #[test]
    fn digest_only_answers_digest_when_both_are_offered() {
        let h = authz(BOTH, AuthSchemes::DigestOnly).unwrap();
        assert!(h.starts_with("Digest "), "got {h:?}");
    }
}

#[cfg(test)]
mod basic_tests {
    use super::*;

    #[test]
    fn parse_basic_challenge() {
        let h = r#"Basic realm="My Camera""#;
        let challenges = parse_challenges(h);
        assert_eq!(challenges.len(), 1);
        assert_eq!(
            challenges[0],
            AuthChallenge::Basic {
                realm: "My Camera".to_string()
            }
        );
    }

    #[test]
    fn build_basic_response_matches_rfc7617_example() {
        // RFC 7617 §2 example: Aladdin:open sesame → "QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        let pw = SecretString::new("open sesame".into());
        let header = build_basic_response("Aladdin", &pw);
        assert_eq!(header, "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
    }

    #[test]
    fn parse_unescapes_quoted_pairs() {
        let h = r#"Digest realm="ts \"q\" a\\b", nonce="n""#;
        match &parse_challenges(h)[0] {
            AuthChallenge::Digest(d) => assert_eq!(d.realm, r#"ts "q" a\b"#),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parse_basic_without_realm() {
        let h = "Basic";
        let challenges = parse_challenges(h);
        assert_eq!(challenges.len(), 1);
        assert_eq!(
            challenges[0],
            AuthChallenge::Basic {
                realm: String::new()
            }
        );
    }

    /// A joined multi-challenge header (what the response parser
    /// produces from two `WWW-Authenticate` lines) must split into BOTH
    /// challenges in either order. An auth-param name is a single token
    /// (RFC 7235 §2.1), so whitespace inside a would-be key marks the start
    /// of the next `<scheme> <params>`.
    #[test]
    fn parse_challenges_splits_basic_then_digest() {
        let h = r#"Basic realm="r", Digest realm="r", nonce="n""#;
        let challenges = parse_challenges(h);
        assert_eq!(challenges.len(), 2, "got {challenges:?}");
        assert_eq!(
            challenges[0],
            AuthChallenge::Basic {
                realm: "r".to_string()
            }
        );
        match &challenges[1] {
            AuthChallenge::Digest(d) => {
                assert_eq!(d.realm, "r");
                assert_eq!(d.nonce, "n");
            }
            other => panic!("expected Digest, got {other:?}"),
        }
    }

    #[test]
    fn parse_challenges_splits_digest_then_basic() {
        let h = r#"Digest realm="r", nonce="n", Basic realm="r""#;
        let challenges = parse_challenges(h);
        assert_eq!(challenges.len(), 2, "got {challenges:?}");
        assert!(matches!(challenges[0], AuthChallenge::Digest(_)));
        assert_eq!(
            challenges[1],
            AuthChallenge::Basic {
                realm: "r".to_string()
            }
        );
    }
}

#[cfg(test)]
mod digest_tests {
    use super::*;

    #[test]
    fn parse_md5_digest_challenge() {
        let h = r#"Digest realm="testrealm@host.com", qop="auth,auth-int", nonce="dcd98b7102dd2f0e8b11d0f600bfb0c093", opaque="5ccc069c403ebaf9f0171e9517f40e41""#;
        let challenges = parse_challenges(h);
        assert_eq!(challenges.len(), 1);
        match &challenges[0] {
            AuthChallenge::Digest(d) => {
                assert_eq!(d.realm, "testrealm@host.com");
                assert_eq!(d.nonce, "dcd98b7102dd2f0e8b11d0f600bfb0c093");
                assert_eq!(
                    d.opaque.as_deref(),
                    Some("5ccc069c403ebaf9f0171e9517f40e41")
                );
                assert_eq!(d.algorithm, DigestAlgorithm::Md5);
                assert_eq!(
                    d.qop.as_deref(),
                    Some(["auth".to_string(), "auth-int".to_string()].as_ref())
                );
            }
            _ => panic!("not a digest challenge"),
        }
    }

    #[test]
    fn build_md5_digest_response_rfc7616_example() {
        // RFC 7616 §3.9.1 example (MD5):
        //   user = "Mufasa", password = "Circle of Life"
        //   realm = "http-auth@example.org", nonce = "7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v"
        //   uri = "/dir/index.html", method = "GET", qop = "auth"
        //   nc = 1, cnonce = "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ"
        //   expected response = "8ca523f5e9506fed4657c9700eebdbec"
        let challenge = DigestChallenge {
            realm: "http-auth@example.org".to_string(),
            nonce: "7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v".to_string(),
            opaque: None,
            algorithm: DigestAlgorithm::Md5,
            qop: Some(vec!["auth".to_string()]),
            stale: false,
        };
        let pw = SecretString::new("Circle of Life".into());
        let ctx = DigestContext {
            username: "Mufasa",
            password: &pw,
            method: "GET",
            uri: "/dir/index.html",
            nc: 1,
            cnonce: "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ",
            challenge: &challenge,
            body: b"",
        };
        let header = build_digest_response(&ctx);
        assert!(
            header.contains(r#"response="8ca523f5e9506fed4657c9700eebdbec""#),
            "got: {}",
            header
        );
    }

    #[test]
    fn build_sha256_digest_response_rfc7616_example() {
        // RFC 7616 §3.9.1 example (SHA-256): expected response =
        // "753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1"
        let challenge = DigestChallenge {
            realm: "http-auth@example.org".to_string(),
            nonce: "7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v".to_string(),
            opaque: None,
            algorithm: DigestAlgorithm::Sha256,
            qop: Some(vec!["auth".to_string()]),
            stale: false,
        };
        let pw = SecretString::new("Circle of Life".into());
        let ctx = DigestContext {
            username: "Mufasa",
            password: &pw,
            method: "GET",
            uri: "/dir/index.html",
            nc: 1,
            cnonce: "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ",
            challenge: &challenge,
            body: b"",
        };
        let header = build_digest_response(&ctx);
        assert!(
            header.contains(
                r#"response="753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1""#
            ),
            "got: {}",
            header
        );
    }

    #[test]
    fn build_rfc2617_no_qop_response() {
        // Older cameras send Digest without qop. Verify we handle that.
        let challenge = DigestChallenge {
            realm: "OldCam".to_string(),
            nonce: "abc123".to_string(),
            opaque: None,
            algorithm: DigestAlgorithm::Md5,
            qop: None,
            stale: false,
        };
        let pw = SecretString::new("admin".into());
        let ctx = DigestContext {
            username: "admin",
            password: &pw,
            method: "OPTIONS",
            uri: "rtsp://cam/h264",
            nc: 1,
            cnonce: "deadbeef",
            challenge: &challenge,
            body: b"",
        };
        let header = build_digest_response(&ctx);
        // RFC 2617 unqualified: response = H(HA1:nonce:HA2)
        // Header must NOT contain qop= or nc= or cnonce=
        assert!(!header.contains("qop="));
        assert!(!header.contains("nc="));
        assert!(!header.contains("cnonce="));
        assert!(header.starts_with(r#"Digest username="admin""#));
    }

    /// A username containing `"` must not close the quoted string early.
    /// Userinfo is percent-decoded (`crates/tst-core`'s
    /// `percent_decode` + `RtspUrl::parse`), so `%22` in a URL reaches
    /// here as a literal `"` — without the escaping the header would desync
    /// every auth-param after `username=`.
    #[test]
    fn build_digest_response_escapes_quoted_string_in_username() {
        let challenge = DigestChallenge {
            realm: "cam".to_string(),
            nonce: "n".to_string(),
            opaque: None,
            algorithm: DigestAlgorithm::Md5,
            qop: None,
            stale: false,
        };
        let pw = SecretString::new("pw".into());
        let ctx = DigestContext {
            username: r#"a"b"#,
            password: &pw,
            method: "OPTIONS",
            uri: "rtsp://cam/h264",
            nc: 1,
            cnonce: "deadbeef",
            challenge: &challenge,
            body: b"",
        };
        let header = build_digest_response(&ctx);
        assert!(header.contains(r#"username="a\"b""#), "got: {header}");
    }

    const CNONCE: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];
    const CNONCE_HEX: &str = "00112233445566778899aabbccddeeff";
    const SDP: &[u8] =
        b"v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\n";

    /// The answer `user` / `pw` gives `www` for `method` at `rtsp://cam/x`
    /// with `body`, under nonce count 1 and [`CNONCE`].
    fn answer(method: RtspMethod, www: &str, body: &[u8]) -> String {
        build_authorization(
            method,
            "rtsp://cam/x",
            www,
            "user",
            &SecretString::new("pw".into()),
            1,
            AuthSchemes::Automatic,
            Some(&CNONCE),
            body,
        )
        .unwrap()
    }

    fn has(header: &str, param: &str) -> bool {
        header.split(", ").any(|p| p == param)
    }

    /// No clause makes the algorithm token case-insensitive, but servers
    /// write it in more than one case; an algorithm that is not understood
    /// still makes the challenge one to ignore (RFC 7616 section 3.3).
    #[test]
    fn digest_algorithm_names_match_case_insensitively() {
        for (spelling, algorithm) in [
            ("Md5", DigestAlgorithm::Md5),
            ("md5", DigestAlgorithm::Md5),
            ("MD5", DigestAlgorithm::Md5),
            ("sha-256", DigestAlgorithm::Sha256),
            ("SHA-256", DigestAlgorithm::Sha256),
            ("Sha-256-Sess", DigestAlgorithm::Sha256Sess),
            ("md5-SESS", DigestAlgorithm::Md5Sess),
        ] {
            let www = format!(r#"Digest realm="r", nonce="n", algorithm={spelling}"#);
            match parse_challenges(&www).as_slice() {
                [AuthChallenge::Digest(d)] => assert_eq!(d.algorithm, algorithm, "{spelling}"),
                other => panic!("{spelling}: {other:?}"),
            }
        }
        assert!(
            parse_challenges(r#"Digest realm="r", nonce="n", algorithm=SHA-512-256"#).is_empty()
        );
    }

    /// RFC 7616 section 3.4.3: with `qop=auth-int`, A2 is
    /// `method ":" uri ":" H(entity-body)`. The expected responses were
    /// computed with Python's `hashlib`.
    #[test]
    fn an_auth_int_answer_hashes_the_body() {
        let www = r#"Digest realm="r", nonce="n", qop="auth-int""#;
        for (body, response) in [
            (SDP, "93f83198af559685867667cf2c98f689"),
            (&b""[..], "5b6cb42699d8786eb5009fe4be3c3aad"),
        ] {
            let h = answer(RtspMethod::Announce, www, body);
            assert!(has(&h, "qop=auth-int"), "{h}");
            assert!(has(&h, "nc=00000001"), "{h}");
            assert!(has(&h, &format!(r#"cnonce="{CNONCE_HEX}""#)), "{h}");
            assert!(has(&h, &format!(r#"response="{response}""#)), "{h}");
        }
        let www = r#"Digest realm="r", nonce="n", qop="auth-int", algorithm=SHA-256"#;
        let h = answer(RtspMethod::Announce, www, SDP);
        assert!(
            has(
                &h,
                r#"response="7c9fd2d6541e72bbad3418b0013c6417c91fdd1f0ed55784dc822036b8c379ee""#
            ),
            "{h}"
        );
    }

    #[test]
    fn auth_is_preferred_over_auth_int() {
        for qop in ["auth,auth-int", "auth-int, auth"] {
            let www = format!(r#"Digest realm="r", nonce="n", qop="{qop}""#);
            let h = answer(RtspMethod::Announce, &www, SDP);
            assert!(has(&h, "qop=auth"), "{qop}: {h}");
            // H(HA1:n:00000001:cnonce:auth:H(ANNOUNCE:rtsp://cam/x)): the
            // body is not hashed.
            assert!(
                has(&h, r#"response="1295117aa4f5de6ebc6496601121045c""#),
                "{qop}: {h}"
            );
        }
    }

    /// RFC 7616 section 3.4.2: a `-sess` A1 hashes the cnonce "from the
    /// request", so a server can only check the answer when the request
    /// carries it, with or without a `qop`.
    #[test]
    fn sess_without_qop_sends_the_cnonce_it_hashed() {
        let www = r#"Digest realm="r", nonce="n", algorithm=MD5-sess"#;
        let h = answer(RtspMethod::Describe, www, b"");
        assert!(has(&h, &format!(r#"cnonce="{CNONCE_HEX}""#)), "{h}");
        assert!(!h.contains("qop="), "{h}");
        assert!(!h.contains("nc="), "{h}");
        // H(H(H(user:r:pw):n:cnonce):n:H(DESCRIBE:rtsp://cam/x)).
        assert!(
            has(&h, r#"response="7d8854d9a5f74ac44e11e6d4d753f640""#),
            "{h}"
        );
        // Without `-sess` nothing hashes a cnonce, and none is sent.
        let plain = answer(RtspMethod::Describe, r#"Digest realm="r", nonce="n""#, b"");
        assert!(!plain.contains("cnonce="), "{plain}");
    }
}
