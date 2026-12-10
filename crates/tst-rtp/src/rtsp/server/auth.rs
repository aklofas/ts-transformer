//! Server-side challenge generation + Authorization verification.
//!
//! Symmetric with the client-side primitives in
//! `crate::rtsp::auth`: the wire shapes of `WWW-Authenticate` and
//! `Authorization` are direct mirrors. Server emits challenges; client
//! emits responses; server verifies by recomputing the same Digest math.

use std::sync::atomic::{AtomicU32, Ordering};

use secrecy::{ExposeSecret, SecretString};

use crate::rtsp::server::builder::AuthScheme;
#[cfg(test)]
use crate::rtsp::server::builder::ServerAuthConfig;

/// Verification result. `Ok(())` means the request is authorized; any
/// error means the request handler should reply 401 (typically with a
/// fresh challenge).
#[derive(Debug, thiserror::Error)]
pub(crate) enum AuthVerifyError {
    #[error("missing Authorization header")]
    Missing,
    #[error("unsupported auth scheme in Authorization header")]
    SchemeMismatch,
    #[error("base64 decode failed: {0}")]
    BadBasic(String),
    #[error("Basic credentials don't match")]
    WrongCredentials,
    #[error("malformed Digest Authorization header: {detail}")]
    BadDigestSyntax { detail: String },
    #[error("Digest response doesn't match expected")]
    WrongDigestResponse,
    #[error("Digest nonce mismatch (stale)")]
    StaleNonce,
}

/// Generate a fresh 16-byte nonce hex-encoded for use in a `WWW-Authenticate`
/// `nonce=` parameter. Rotated per session.
pub(crate) fn generate_nonce() -> String {
    let mut buf = [0u8; 16];
    if let Err(e) = getrandom::fill(&mut buf) {
        tracing::warn!(error = %e, "getrandom failed during nonce generation");
        // Fallback to a counter-based nonce; not great but won't allow
        // replay attacks within a session because we change it per-session.
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        buf[..4].copy_from_slice(&n.to_be_bytes());
    }
    let mut s = String::with_capacity(32);
    for b in buf {
        use std::fmt::Write;
        let _ = write!(s, "{:02x}", b);
    }
    s
}

/// One accepted (username, password) pair; `ServerAuthConfig` and
/// `MountCredential` both project to it.
pub(crate) struct Credential<'a> {
    pub username: &'a str,
    pub password: &'a SecretString,
}

/// What a verification checks an `Authorization` header against besides the
/// credentials: the scheme, the realm and the form of Digest answer taken.
pub(crate) struct VerifyContext<'a> {
    pub scheme: AuthScheme,
    pub realm: &'a str,
    /// Take a Digest answer that carries no `qop` (RFC 2069, the form
    /// GStreamer sends). Off: such an answer is refused as a downgrade.
    pub accept_digest_without_qop: bool,
}

/// Build the `WWW-Authenticate:` header value for the configured scheme.
///
/// `nonce` is only consumed for the Digest schemes; Basic ignores it.
#[cfg(test)]
pub(crate) fn build_challenge_header(cfg: &ServerAuthConfig, nonce: &str) -> String {
    build_challenge(cfg.scheme, &cfg.realm, nonce)
}

/// Whether `realm` can be sent in a quoted-string: control bytes (CR, LF,
/// NUL, DEL, ...) would split or corrupt the header, and quotes and
/// backslashes are escaped by [`build_challenge`] instead.
pub(crate) fn realm_is_valid(realm: &str) -> bool {
    !realm.bytes().any(|b| b < 0x20 || b == 0x7F)
}

/// Escape `"` and `\` for an RFC 7230 quoted-string.
fn quote_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Build the `WWW-Authenticate:` header value for `scheme` and `realm`.
/// `realm` is escaped as a quoted-string; callers refuse control bytes
/// beforehand (see [`realm_is_valid`]).
pub(crate) fn build_challenge(scheme: AuthScheme, realm: &str, nonce: &str) -> String {
    let realm = quote_escape(realm);
    match scheme {
        AuthScheme::Basic => format!("Basic realm=\"{realm}\""),
        AuthScheme::DigestMd5 => {
            format!("Digest realm=\"{realm}\", nonce=\"{nonce}\", algorithm=MD5, qop=\"auth\"")
        }
        AuthScheme::DigestSha256 => {
            format!("Digest realm=\"{realm}\", nonce=\"{nonce}\", algorithm=SHA-256, qop=\"auth\"")
        }
    }
}

/// Verify the client's `Authorization:` header against the configured
/// credentials. Caller passes `Option<&str>` so the common "no header"
/// case maps directly to [`AuthVerifyError::Missing`].
///
/// For Digest auth, `expected_nonce` is the value the server most
/// recently emitted in `WWW-Authenticate: ... nonce=...` for this
/// session. Mismatches surface as `AuthVerifyError::StaleNonce`, which
/// the request handler answers with a fresh nonce in a new challenge that
/// ends in `stale=true`; that 401 is not counted toward the close of the
/// connection after three 401s.
///
/// `nc_hwm` is the per-session nonce-count high-water mark used to
/// reject nc replays. It advances whenever a structurally valid Digest
/// attempt presents a fresh nc under the current nonce — deliberately
/// including attempts that then fail the password check, so a captured
/// Authorization header can never be replayed (see the note at the
/// update site in `verify_digest`). Reset it to 0 whenever the nonce
/// is rotated.
#[cfg(test)]
pub(crate) fn verify_authorization(
    auth_header: Option<&str>,
    method: &str,
    uri: &str,
    cfg: &ServerAuthConfig,
    expected_nonce: &str,
    nc_hwm: &mut u32,
) -> Result<(), AuthVerifyError> {
    verify_credentials(
        auth_header,
        method,
        uri,
        cfg.scheme,
        &cfg.realm,
        &[Credential {
            username: &cfg.username,
            password: &cfg.password,
        }],
        expected_nonce,
        nc_hwm,
    )
}

/// [`verify_credentials_with`] with the scheme and the realm given apart and
/// a Digest answer without `qop` refused.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_credentials(
    auth_header: Option<&str>,
    method: &str,
    uri: &str,
    scheme: AuthScheme,
    realm: &str,
    credentials: &[Credential<'_>],
    expected_nonce: &str,
    nc_hwm: &mut u32,
) -> Result<(), AuthVerifyError> {
    verify_credentials_with(
        auth_header,
        method,
        uri,
        &VerifyContext {
            scheme,
            realm,
            accept_digest_without_qop: false,
        },
        credentials,
        expected_nonce,
        nc_hwm,
    )
}

/// Verify the client's `Authorization:` header against any credential in
/// `credentials`, chosen by the username in the header, under the scheme,
/// the realm and the answer forms of `ctx`. For Digest the nonce and the
/// syntax checks run before the lookup, so they answer the same for every
/// username; an unknown user otherwise fails exactly like a wrong password,
/// so a probe cannot tell listed and unlisted users apart.
pub(crate) fn verify_credentials_with(
    auth_header: Option<&str>,
    method: &str,
    uri: &str,
    ctx: &VerifyContext<'_>,
    credentials: &[Credential<'_>],
    expected_nonce: &str,
    nc_hwm: &mut u32,
) -> Result<(), AuthVerifyError> {
    let auth = auth_header.ok_or(AuthVerifyError::Missing)?;
    match ctx.scheme {
        AuthScheme::Basic => verify_basic(auth, credentials),
        AuthScheme::DigestMd5 | AuthScheme::DigestSha256 => {
            verify_digest(auth, method, uri, credentials, ctx, expected_nonce, nc_hwm)
        }
    }
}

/// The parameters of an `Authorization` value whose scheme word is `scheme`,
/// matched in any ASCII case (RFC 7235 section 2.1, RFC 2617 section 1.2);
/// `None` for another scheme or a scheme word with nothing after it.
fn strip_scheme<'a>(auth_header: &'a str, scheme: &str) -> Option<&'a str> {
    let (token, params) = auth_header.split_once(' ')?;
    if token.eq_ignore_ascii_case(scheme) {
        Some(params.trim())
    } else {
        None
    }
}

fn verify_basic(auth_header: &str, credentials: &[Credential<'_>]) -> Result<(), AuthVerifyError> {
    let value = strip_scheme(auth_header, "Basic").ok_or(AuthVerifyError::SchemeMismatch)?;
    use base64::Engine;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(value)
        .map_err(|e| AuthVerifyError::BadBasic(e.to_string()))?;
    let s = std::str::from_utf8(&decoded).map_err(|e| AuthVerifyError::BadBasic(e.to_string()))?;
    let (user, pass) = s
        .split_once(':')
        .ok_or_else(|| AuthVerifyError::BadBasic("missing colon".to_string()))?;
    // The username only selects the credential; a miss is the same error a
    // wrong password gives.
    let Some(cred) = credentials.iter().find(|c| c.username == user) else {
        return Err(AuthVerifyError::WrongCredentials);
    };
    let (expected_user, expected_pass) = (cred.username, cred.password);
    // Constant-time comparison for both user and pass. The two `Choice`
    // values are combined with `&` *before* converting to `bool` so that
    // subtle's optimizer barriers remain in effect across the entire
    // combined check — converting each to `bool` first would allow the
    // compiler to reason about branch-free composition in its own terms,
    // potentially breaking subtle's guarantees.
    //
    // Length-timing residual: subtle's slice `ct_eq` short-circuits when
    // the byte lengths differ, so a timing observer can infer whether the
    // submitted credential *length* matches the configured one. Lengths are
    // not treated as secret here (accepted residual; padding or hashing was
    // deliberately not applied).
    use subtle::ConstantTimeEq;
    let ok = user.as_bytes().ct_eq(expected_user.as_bytes())
        & pass
            .as_bytes()
            .ct_eq(expected_pass.expose_secret().as_bytes());
    if bool::from(ok) {
        Ok(())
    } else {
        Err(AuthVerifyError::WrongCredentials)
    }
}

/// Check a Digest answer. An answer with `qop` and no `cnonce` is verified
/// with an empty `cnonce`: RFC 7616 requires the parameter, and the server
/// is lenient here on purpose: the answer still needs the password, the
/// server's nonce and a fresh nonce count.
fn verify_digest(
    auth_header: &str,
    method: &str,
    uri: &str,
    credentials: &[Credential<'_>],
    ctx: &VerifyContext<'_>,
    expected_nonce: &str,
    nc_hwm: &mut u32,
) -> Result<(), AuthVerifyError> {
    let (scheme, expected_realm) = (ctx.scheme, ctx.realm);
    let value = strip_scheme(auth_header, "Digest").ok_or(AuthVerifyError::SchemeMismatch)?;
    let params = parse_kv_pairs(value);
    let username = params.get("username").map(String::as_str).unwrap_or("");
    let nonce_attr = params.get("nonce").map(String::as_str).unwrap_or("");
    let cnonce = params.get("cnonce").map(String::as_str).unwrap_or("");
    let nc_str = params.get("nc").map(String::as_str).unwrap_or("");
    let qop = params.get("qop").map(String::as_str).unwrap_or("");
    let uri_attr = params.get("uri").map(String::as_str).unwrap_or("");
    let response_attr = params.get("response").map(String::as_str).unwrap_or("");
    let realm_attr = params.get("realm").map(String::as_str).unwrap_or("");

    // The nonce and every syntax check run before the username is looked up,
    // so the answer for a stale nonce or a malformed header is the same for
    // listed and unlisted users and never reveals which usernames exist.
    if nonce_attr != expected_nonce {
        return Err(AuthVerifyError::StaleNonce);
    }

    // Reject when the client's realm doesn't match ours.
    // A mismatched realm means HA1 was computed against a different domain;
    // the response will never verify. Surface as BadDigestSyntax (structural
    // violation of the challenge-response contract).
    if realm_attr != expected_realm {
        return Err(AuthVerifyError::BadDigestSyntax {
            detail: format!(
                "realm mismatch: client sent '{}', server realm is '{}'",
                realm_attr, expected_realm
            ),
        });
    }

    // An answer must use the challenge's algorithm (RFC 7616 section 3.4); one
    // that names another, a `-sess` variant included (never offered), is
    // refused like a wrong realm, whatever its response. An answer without
    // `algorithm` is verified under the challenge's.
    if let Some(named) = params.get("algorithm") {
        let offered = if scheme == AuthScheme::DigestSha256 {
            "SHA-256"
        } else {
            "MD5"
        };
        if !named.eq_ignore_ascii_case(offered) {
            return Err(AuthVerifyError::BadDigestSyntax {
                detail: format!(
                    "algorithm mismatch: client sent '{named}', server offered '{offered}'"
                ),
            });
        }
    }

    // An answer without `qop` is the RFC 2069 form: it carries no nonce
    // count to check, so the count is neither read nor advanced. The server
    // always offers qop=auth, so unless the caller allowed this form it is a
    // downgrade and is refused.
    let without_qop = qop.is_empty();
    if without_qop && !ctx.accept_digest_without_qop {
        return Err(AuthVerifyError::BadDigestSyntax {
            detail: "qop downgrade rejected: server offered qop=auth".to_string(),
        });
    }

    // Reject nc replays and regressions. nc MUST be present when qop is
    // non-empty; if it is absent or unparseable, treat as a syntax error.
    if !without_qop {
        let nc_val =
            u32::from_str_radix(nc_str, 16).map_err(|_| AuthVerifyError::BadDigestSyntax {
                detail: format!("nc '{nc_str}' is not a valid hex counter"),
            })?;
        if nc_val <= *nc_hwm {
            return Err(AuthVerifyError::BadDigestSyntax {
                detail: format!(
                    "nc {nc_val:#010x} replays or regresses hwm {:#010x}",
                    *nc_hwm
                ),
            });
        }
        // Deliberately advanced BEFORE the password check below: a request
        // with a valid nc but a wrong password still consumes that nc, so a
        // captured Authorization header can never be replayed regardless of
        // which check it failed. The cost — an unauthenticated peer can burn
        // nc values — is bounded by the auth_failures counter (connection
        // closes after 3 such 401s without an authenticated 2xx between them)
        // and by the hwm reset on nonce rotation.
        *nc_hwm = nc_val;
    }

    if uri_attr != uri {
        // RFC 7616 §3.4.6 — URI in Authorization MUST match request URI.
        return Err(AuthVerifyError::BadDigestSyntax {
            detail: format!("uri attr '{uri_attr}' != request uri '{uri}'"),
        });
    }
    let Some(cred) = credentials.iter().find(|c| c.username == username) else {
        return Err(AuthVerifyError::WrongDigestResponse);
    };
    let (expected_user, expected_pass) = (cred.username, cred.password);
    let expected_response = compute_digest_response(
        scheme,
        expected_user,
        expected_realm,
        expected_pass,
        method,
        uri,
        nonce_attr,
        nc_str,
        cnonce,
        qop,
    );
    // Constant-time comparison for the Digest response to prevent timing
    // attacks that could reveal partial information about the expected hash.
    use subtle::ConstantTimeEq;
    let response_ok: bool = response_attr
        .as_bytes()
        .ct_eq(expected_response.as_bytes())
        .into();
    if response_ok {
        Ok(())
    } else {
        Err(AuthVerifyError::WrongDigestResponse)
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_digest_response(
    scheme: AuthScheme,
    user: &str,
    realm: &str,
    pass: &SecretString,
    method: &str,
    uri: &str,
    nonce: &str,
    nc: &str,
    cnonce: &str,
    qop: &str,
) -> String {
    use crate::rtsp::digest::{Algo, ha1, response};
    let algo = match scheme {
        AuthScheme::DigestMd5 => Algo::Md5,
        AuthScheme::DigestSha256 => Algo::Sha256,
        AuthScheme::Basic => unreachable!("compute_digest_response not called for Basic"),
    };
    let computed_ha1 = ha1(algo, user, realm, pass);
    response(algo, &computed_ha1, method, uri, nonce, nc, cnonce, qop)
}

/// Reverse of the client-side `escape_quoted_string` (`crate::rtsp::auth`):
/// a `\` inside a quoted-string escapes the character that follows it
/// (RFC 7230 §3.2.6 `quoted-pair`, shared by RFC 7616 §3.4) — drop the
/// backslash and keep that character literally. `parse_kv_pairs`'s scanner
/// already walks past every `\X` pair to find the closing `"`; this makes
/// the STORED value match what the client actually meant, not the raw
/// escaped wire bytes — e.g. a percent-decoded username `a"b`
/// arrives as `\"` inside `username="a\"b"` and must compare equal to the
/// configured `a"b`, not the literal three bytes `a\"b`.
fn unescape_quoted_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(escaped) = chars.next()
        {
            out.push(escaped);
            continue;
        }
        // Trailing lone backslash (malformed input) — keep it as-is
        // rather than silently dropping a byte.
        out.push(c);
    }
    out
}

/// Tokenize a Digest parameter list `key="value", key2=token, ...` into a
/// HashMap. Tolerant of optional whitespace around `=` and `,`. Quoted
/// values may contain commas; backslash-escapes inside quoted strings are
/// handled per RFC 7616 §3.4 — the stored value is UN-escaped (`\"` -> `"`,
/// `\\` -> `\`), not the raw wire bytes.
fn parse_kv_pairs(input: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b',') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        let key = input[key_start..i].trim().to_ascii_lowercase();
        i += 1; // skip '='
        // RFC 7235 `auth-param`: `token BWS "=" BWS ...`; the whitespace
        // before the `=` left the key in the trim above.
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                i += 1;
            }
            out.insert(key, unescape_quoted_string(&input[val_start..i]));
            if i < bytes.len() {
                i += 1;
            }
        } else {
            let val_start = i;
            // A space or a tab ends an unquoted value, as a comma does.
            while i < bytes.len() && !matches!(bytes[i], b',' | b' ' | b'\t') {
                i += 1;
            }
            out.insert(key, input[val_start..i].to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::SecretString;

    fn basic_cfg() -> ServerAuthConfig {
        ServerAuthConfig {
            scheme: AuthScheme::Basic,
            realm: "tst".into(),
            username: "admin".into(),
            password: SecretString::new("secret".into()),
        }
    }

    fn digest_md5_cfg() -> ServerAuthConfig {
        ServerAuthConfig {
            scheme: AuthScheme::DigestMd5,
            realm: "tst-rtp".into(),
            username: "admin".into(),
            password: SecretString::new("secret".into()),
        }
    }

    #[test]
    fn generate_nonce_is_32_hex_chars() {
        let n = generate_nonce();
        assert_eq!(n.len(), 32);
        assert!(n.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn generate_nonce_changes_each_call() {
        let a = generate_nonce();
        let b = generate_nonce();
        assert_ne!(a, b);
    }

    #[test]
    fn challenge_header_basic() {
        let cfg = basic_cfg();
        let ch = build_challenge_header(&cfg, "ignored");
        assert_eq!(ch, "Basic realm=\"tst\"");
    }

    #[test]
    fn challenge_header_digest_md5() {
        let cfg = digest_md5_cfg();
        let ch = build_challenge_header(&cfg, "abc123");
        assert!(ch.contains("Digest"));
        assert!(ch.contains("realm=\"tst-rtp\""));
        assert!(ch.contains("nonce=\"abc123\""));
        assert!(ch.contains("algorithm=MD5"));
        assert!(ch.contains("qop=\"auth\""));
    }

    #[test]
    fn challenge_header_digest_sha256() {
        let cfg = ServerAuthConfig {
            scheme: AuthScheme::DigestSha256,
            ..digest_md5_cfg()
        };
        let ch = build_challenge_header(&cfg, "xyz789");
        assert!(ch.contains("algorithm=SHA-256"));
    }

    #[test]
    fn verify_missing_authorization() {
        let cfg = basic_cfg();
        let e = verify_authorization(None, "DESCRIBE", "rtsp://x", &cfg, "", &mut 0).unwrap_err();
        assert!(matches!(e, AuthVerifyError::Missing));
    }

    #[test]
    fn verify_basic_round_trip() {
        let cfg = basic_cfg();
        use base64::Engine;
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(b"admin:secret")
        );
        verify_authorization(
            Some(&auth),
            "DESCRIBE",
            "rtsp://server/live",
            &cfg,
            "",
            &mut 0,
        )
        .unwrap();
    }

    #[test]
    fn verify_basic_wrong_password() {
        let cfg = basic_cfg();
        use base64::Engine;
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(b"admin:wrong")
        );
        let e = verify_authorization(
            Some(&auth),
            "DESCRIBE",
            "rtsp://server/live",
            &cfg,
            "",
            &mut 0,
        )
        .unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongCredentials));
    }

    #[test]
    fn verify_basic_wrong_username() {
        let cfg = basic_cfg();
        use base64::Engine;
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(b"wrong:secret")
        );
        let e = verify_authorization(
            Some(&auth),
            "DESCRIBE",
            "rtsp://server/live",
            &cfg,
            "",
            &mut 0,
        )
        .unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongCredentials));
    }

    // ── Behavior-pinning tests for constant-time comparison ───────────────
    // These must pass both before and after the ct-comparison refactor.

    /// Both username and password wrong → still `WrongCredentials` (not panic,
    /// not a different variant).
    #[test]
    fn verify_basic_wrong_both_returns_wrong_credentials() {
        let cfg = basic_cfg();
        use base64::Engine;
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(b"nobody:badpass")
        );
        let e = verify_authorization(
            Some(&auth),
            "DESCRIBE",
            "rtsp://server/live",
            &cfg,
            "",
            &mut 0,
        )
        .unwrap_err();
        assert!(
            matches!(e, AuthVerifyError::WrongCredentials),
            "wrong user+pass must give WrongCredentials, got {e:?}"
        );
    }

    /// Credentials whose byte lengths differ from the expected values must
    /// not panic and must produce `WrongCredentials`.
    #[test]
    fn verify_basic_differing_length_no_panic() {
        let cfg = basic_cfg(); // password = "secret" (6 bytes)
        use base64::Engine;
        // Pass a much longer password so the length comparison is exercised.
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD
                .encode(b"admin:this-is-a-much-longer-password-than-expected")
        );
        let e = verify_authorization(
            Some(&auth),
            "DESCRIBE",
            "rtsp://server/live",
            &cfg,
            "",
            &mut 0,
        )
        .unwrap_err();
        assert!(
            matches!(e, AuthVerifyError::WrongCredentials),
            "longer-than-expected password must give WrongCredentials without panic, got {e:?}"
        );
    }

    #[test]
    fn verify_basic_bad_base64() {
        let cfg = basic_cfg();
        let auth = "Basic not-base64!!";
        let e =
            verify_authorization(Some(auth), "DESCRIBE", "rtsp://x", &cfg, "", &mut 0).unwrap_err();
        assert!(matches!(e, AuthVerifyError::BadBasic(_)));
    }

    #[test]
    fn verify_scheme_mismatch() {
        let cfg = basic_cfg();
        let auth = "Bearer some-token-here";
        let e =
            verify_authorization(Some(auth), "DESCRIBE", "rtsp://x", &cfg, "", &mut 0).unwrap_err();
        assert!(matches!(e, AuthVerifyError::SchemeMismatch));
    }

    #[test]
    fn the_scheme_token_is_matched_in_any_case() {
        let cfg = basic_cfg();
        let pair = basic_header("admin:secret");
        for scheme in ["Basic", "basic", "BASIC", "bAsIc"] {
            let auth = pair.replacen("Basic", scheme, 1);
            verify_authorization(Some(&auth), "DESCRIBE", "rtsp://x", &cfg, "", &mut 0)
                .unwrap_or_else(|e| panic!("{auth}: {e:?}"));
        }
        let cfg = digest_md5_cfg();
        let answer = digest_header("admin", "admin", &cfg.password);
        for scheme in ["Digest", "digest", "DIGEST", "dIgEsT"] {
            let auth = answer.replacen("Digest", scheme, 1);
            let mut hwm = 0;
            verify_authorization(
                Some(&auth),
                "DESCRIBE",
                "rtsp://server/live",
                &cfg,
                "abc123",
                &mut hwm,
            )
            .unwrap_or_else(|e| panic!("{auth}: {e:?}"));
            assert_eq!(hwm, 1);
        }
    }

    #[test]
    fn another_scheme_in_any_case_is_still_a_scheme_mismatch() {
        let basic = basic_cfg();
        let digest = digest_md5_cfg();
        let digest_answer = digest_header("admin", "admin", &digest.password);
        let basic_answer = basic_header("admin:secret");
        for (auth, cfg) in [
            (digest_answer.replacen("Digest", "digest", 1), &basic),
            (basic_answer.replacen("Basic", "basic", 1), &digest),
            (basic_answer.replacen("Basic", "Basicx", 1), &basic),
            // The scheme and its parameters are split at a space only.
            (basic_answer.replacen("Basic ", "Basic\t", 1), &basic),
            ("basic".to_owned(), &basic),
            ("DIGEST".to_owned(), &digest),
        ] {
            let e = verify_authorization(
                Some(&auth),
                "DESCRIBE",
                "rtsp://server/live",
                cfg,
                "abc123",
                &mut 0,
            )
            .unwrap_err();
            assert!(
                matches!(e, AuthVerifyError::SchemeMismatch),
                "{auth}: {e:?}"
            );
        }
    }

    #[test]
    fn a_stale_nonce_in_a_lower_case_scheme_is_still_stale_for_any_user() {
        let cfg = digest_md5_cfg();
        for user in ["admin", "nobody"] {
            let auth = format!(
                "digest username=\"{user}\", realm=\"tst-rtp\", nonce=\"stale\", \
                 uri=\"rtsp://x\", response=\"any\", algorithm=MD5, \
                 nc=00000001, cnonce=\"c\", qop=auth"
            );
            let e =
                verify_authorization(Some(&auth), "DESCRIBE", "rtsp://x", &cfg, "fresh", &mut 0)
                    .unwrap_err();
            assert!(matches!(e, AuthVerifyError::StaleNonce), "{user}: {e:?}");
        }
    }

    #[test]
    fn verify_digest_md5_round_trip() {
        let cfg = digest_md5_cfg();
        let nonce = "abc123";
        let nc = "00000001";
        let cnonce = "deadbeef";
        let qop = "auth";
        let method = "DESCRIBE";
        let uri = "rtsp://server/live";
        let response = compute_digest_response(
            AuthScheme::DigestMd5,
            "admin",
            "tst-rtp",
            &cfg.password,
            method,
            uri,
            nonce,
            nc,
            cnonce,
            qop,
        );
        let auth = format!(
            "Digest username=\"admin\", realm=\"tst-rtp\", nonce=\"{nonce}\", \
             uri=\"{uri}\", response=\"{response}\", algorithm=MD5, \
             nc={nc}, cnonce=\"{cnonce}\", qop={qop}"
        );
        verify_authorization(Some(&auth), method, uri, &cfg, nonce, &mut 0).unwrap();
    }

    #[test]
    fn verify_digest_sha256_round_trip() {
        let cfg = ServerAuthConfig {
            scheme: AuthScheme::DigestSha256,
            ..digest_md5_cfg()
        };
        let nonce = "abc123";
        let response = compute_digest_response(
            AuthScheme::DigestSha256,
            "admin",
            "tst-rtp",
            &cfg.password,
            "DESCRIBE",
            "rtsp://server/live",
            nonce,
            "00000001",
            "cnonce123",
            "auth",
        );
        let auth = format!(
            "Digest username=\"admin\", realm=\"tst-rtp\", nonce=\"{nonce}\", \
             uri=\"rtsp://server/live\", response=\"{response}\", algorithm=SHA-256, \
             nc=00000001, cnonce=\"cnonce123\", qop=auth"
        );
        verify_authorization(
            Some(&auth),
            "DESCRIBE",
            "rtsp://server/live",
            &cfg,
            nonce,
            &mut 0,
        )
        .unwrap();
    }

    #[test]
    fn verify_digest_stale_nonce() {
        let cfg = digest_md5_cfg();
        let auth = "Digest username=\"admin\", realm=\"tst-rtp\", nonce=\"stale\", \
                    uri=\"rtsp://x\", response=\"any\", algorithm=MD5";
        let e = verify_authorization(Some(auth), "DESCRIBE", "rtsp://x", &cfg, "fresh", &mut 0)
            .unwrap_err();
        assert!(matches!(e, AuthVerifyError::StaleNonce));
    }

    #[test]
    fn verify_digest_unknown_user_with_stale_nonce_is_stale_nonce() {
        let cfg = digest_md5_cfg();
        let auth = "Digest username=\"impostor\", realm=\"tst-rtp\", nonce=\"stale\", \
                    uri=\"rtsp://x\", response=\"any\", algorithm=MD5";
        let e = verify_authorization(Some(auth), "DESCRIBE", "rtsp://x", &cfg, "fresh", &mut 0)
            .unwrap_err();
        assert!(matches!(e, AuthVerifyError::StaleNonce), "{e:?}");
    }

    #[test]
    fn verify_digest_unknown_and_known_user_answer_alike_for_each_nonce_state() {
        let cfg = digest_md5_cfg();
        let check = |user: &str, nonce: &str| {
            let auth = format!(
                "Digest username=\"{user}\", realm=\"tst-rtp\", nonce=\"{nonce}\", \
                 uri=\"rtsp://x\", response=\"any\", algorithm=MD5, \
                 nc=00000001, cnonce=\"c\", qop=auth"
            );
            verify_authorization(Some(&auth), "DESCRIBE", "rtsp://x", &cfg, "fresh", &mut 0)
                .unwrap_err()
        };
        assert!(matches!(
            check("admin", "stale"),
            AuthVerifyError::StaleNonce
        ));
        assert!(matches!(
            check("nobody", "stale"),
            AuthVerifyError::StaleNonce
        ));
        assert!(matches!(
            check("nobody", "fresh"),
            AuthVerifyError::WrongDigestResponse
        ));
    }

    #[test]
    fn verify_digest_wrong_username() {
        let cfg = digest_md5_cfg();
        let auth = "Digest username=\"impostor\", realm=\"tst-rtp\", nonce=\"abc\", \
                    uri=\"rtsp://x\", response=\"any\", algorithm=MD5, \
                    nc=00000001, cnonce=\"c\", qop=auth";
        let e = verify_authorization(Some(auth), "DESCRIBE", "rtsp://x", &cfg, "abc", &mut 0)
            .unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongDigestResponse));
    }

    #[test]
    fn verify_digest_syntax_errors_do_not_depend_on_the_username() {
        let cfg = digest_md5_cfg();
        let check = |user: &str, extra: &str| {
            let auth = format!(
                "Digest username=\"{user}\", realm=\"tst-rtp\", nonce=\"abc\", \
                 uri=\"rtsp://x\", response=\"any\", algorithm=MD5{extra}"
            );
            verify_authorization(Some(&auth), "DESCRIBE", "rtsp://x", &cfg, "abc", &mut 0)
                .unwrap_err()
        };
        // Malformed nc, qop downgrade: same class for a listed and an unlisted user.
        for extra in [", nc=zz, cnonce=\"c\", qop=auth", ""] {
            let (a, b) = (check("admin", extra), check("nobody", extra));
            assert_eq!(
                std::mem::discriminant(&a),
                std::mem::discriminant(&b),
                "{extra:?}: {a:?} vs {b:?}"
            );
            assert!(
                matches!(b, AuthVerifyError::BadDigestSyntax { .. }),
                "{b:?}"
            );
        }
    }

    #[test]
    fn verify_digest_uri_mismatch() {
        let cfg = digest_md5_cfg();
        let nonce = "abc";
        let response = compute_digest_response(
            AuthScheme::DigestMd5,
            "admin",
            "tst-rtp",
            &cfg.password,
            "DESCRIBE",
            "rtsp://x",
            nonce,
            "00000001",
            "cnonce",
            "auth",
        );
        // Client sent uri="rtsp://y" but request line says "rtsp://x".
        let auth = format!(
            "Digest username=\"admin\", realm=\"tst-rtp\", nonce=\"{nonce}\", \
             uri=\"rtsp://y\", response=\"{response}\", algorithm=MD5, \
             nc=00000001, cnonce=\"cnonce\", qop=auth"
        );
        let e = verify_authorization(Some(&auth), "DESCRIBE", "rtsp://x", &cfg, nonce, &mut 0)
            .unwrap_err();
        assert!(matches!(e, AuthVerifyError::BadDigestSyntax { .. }));
    }

    // ── Digest hardening tests ──────────────────────────────────────────

    /// Client supplies a realm that differs from the server's
    /// configured realm — the response would be computed against the wrong
    /// domain. Expect BadDigestSyntax.
    #[test]
    fn verify_digest_realm_mismatch_rejected() {
        let cfg = digest_md5_cfg(); // realm = "tst-rtp"
        let nonce = "nonce1";
        // Auth header with realm="wrong-realm" (not "tst-rtp").
        let auth = format!(
            "Digest username=\"admin\", realm=\"wrong-realm\", nonce=\"{nonce}\", \
             uri=\"rtsp://x\", response=\"any\", algorithm=MD5, \
             nc=00000001, cnonce=\"cc\", qop=auth"
        );
        let e = verify_authorization(Some(&auth), "DESCRIBE", "rtsp://x", &cfg, nonce, &mut 0)
            .unwrap_err();
        assert!(
            matches!(e, AuthVerifyError::BadDigestSyntax { .. }),
            "expected BadDigestSyntax for realm mismatch, got {e:?}"
        );
    }

    /// nc replay — sending nc=00000001 twice with the same
    /// nonce must be rejected.
    #[test]
    fn verify_digest_nc_replay_rejected() {
        let cfg = digest_md5_cfg();
        let nonce = "nonce1";
        let nc = "00000001";
        let cnonce = "cc";
        let method = "DESCRIBE";
        let uri = "rtsp://server/live";
        let response = compute_digest_response(
            AuthScheme::DigestMd5,
            "admin",
            "tst-rtp",
            &cfg.password,
            method,
            uri,
            nonce,
            nc,
            cnonce,
            "auth",
        );
        let auth = format!(
            "Digest username=\"admin\", realm=\"tst-rtp\", nonce=\"{nonce}\", \
             uri=\"{uri}\", response=\"{response}\", algorithm=MD5, \
             nc={nc}, cnonce=\"{cnonce}\", qop=auth"
        );

        // First request: nc=1, hwm starts at 0 → accepted, hwm becomes 1.
        let mut hwm = 0u32;
        verify_authorization(Some(&auth), method, uri, &cfg, nonce, &mut hwm).unwrap();
        assert_eq!(hwm, 1, "hwm should be updated to 1 after first request");

        // Second request: nc=1 again (replay) → rejected.
        let e = verify_authorization(Some(&auth), method, uri, &cfg, nonce, &mut hwm).unwrap_err();
        assert!(
            matches!(e, AuthVerifyError::BadDigestSyntax { .. }),
            "expected BadDigestSyntax for nc replay, got {e:?}"
        );
        assert_eq!(hwm, 1, "hwm must not advance on rejection");
    }

    /// nc must advance monotonically (regression rejected).
    #[test]
    fn verify_digest_nc_regression_rejected() {
        let cfg = digest_md5_cfg();
        let nonce = "nonce1";
        let method = "DESCRIBE";
        let uri = "rtsp://server/live";

        // Advance the hwm to 5 manually (simulating 5 prior requests).
        let mut hwm = 5u32;

        // Send nc=00000003 (regression below hwm=5) → rejected.
        let nc = "00000003";
        let response = compute_digest_response(
            AuthScheme::DigestMd5,
            "admin",
            "tst-rtp",
            &cfg.password,
            method,
            uri,
            nonce,
            nc,
            "cc",
            "auth",
        );
        let auth = format!(
            "Digest username=\"admin\", realm=\"tst-rtp\", nonce=\"{nonce}\", \
             uri=\"{uri}\", response=\"{response}\", algorithm=MD5, \
             nc={nc}, cnonce=\"cc\", qop=auth"
        );
        let e = verify_authorization(Some(&auth), method, uri, &cfg, nonce, &mut hwm).unwrap_err();
        assert!(
            matches!(e, AuthVerifyError::BadDigestSyntax { .. }),
            "expected BadDigestSyntax for nc regression, got {e:?}"
        );
        assert_eq!(hwm, 5, "hwm must not change on rejected request");
    }

    /// No-qop downgrade is rejected even with correct
    /// credentials — the server always offers qop=auth.
    #[test]
    fn verify_digest_qop_downgrade_rejected() {
        let cfg = digest_md5_cfg();
        let nonce = "nonce1";
        // RFC 2617 no-qop form: response = H(HA1:nonce:HA2), no nc/cnonce/qop.
        let auth = format!(
            "Digest username=\"admin\", realm=\"tst-rtp\", nonce=\"{nonce}\", \
             uri=\"rtsp://x\", response=\"any\", algorithm=MD5"
        );
        let e = verify_authorization(Some(&auth), "DESCRIBE", "rtsp://x", &cfg, nonce, &mut 0)
            .unwrap_err();
        assert!(
            matches!(e, AuthVerifyError::BadDigestSyntax { .. }),
            "expected BadDigestSyntax for qop downgrade, got {e:?}"
        );
    }

    /// An RFC 2069 answer (no `qop`, no `nc`, no `cnonce`), the form
    /// GStreamer sends.
    fn no_qop_header(
        scheme: AuthScheme,
        user: &str,
        password: &SecretString,
        nonce: &str,
        uri: &str,
    ) -> String {
        let (response, alg) = (
            compute_digest_response(
                scheme, user, "tst-rtp", password, "DESCRIBE", uri, nonce, "", "", "",
            ),
            if scheme == AuthScheme::DigestSha256 {
                "SHA-256"
            } else {
                "MD5"
            },
        );
        format!(
            "Digest username=\"{user}\", realm=\"tst-rtp\", nonce=\"{nonce}\", \
             uri=\"{uri}\", response=\"{response}\", algorithm={alg}"
        )
    }

    fn check_with(
        header: &str,
        scheme: AuthScheme,
        accept_without_qop: bool,
        nonce: &str,
        hwm: &mut u32,
    ) -> Result<(), AuthVerifyError> {
        let secret = SecretString::new("secret".into());
        let ctx = VerifyContext {
            scheme,
            realm: "tst-rtp",
            accept_digest_without_qop: accept_without_qop,
        };
        verify_credentials_with(
            Some(header),
            "DESCRIBE",
            "rtsp://server/live",
            &ctx,
            &[Credential {
                username: "admin",
                password: &secret,
            }],
            nonce,
            hwm,
        )
    }

    #[test]
    fn an_answer_without_qop_is_accepted_only_when_allowed() {
        let pw = SecretString::new("secret".into());
        let h = no_qop_header(
            AuthScheme::DigestMd5,
            "admin",
            &pw,
            "n1",
            "rtsp://server/live",
        );
        check_with(&h, AuthScheme::DigestMd5, true, "n1", &mut 0).unwrap();
        let e = check_with(&h, AuthScheme::DigestMd5, false, "n1", &mut 0).unwrap_err();
        assert!(
            matches!(e, AuthVerifyError::BadDigestSyntax { .. }),
            "{e:?}"
        );
        // The nonce count is neither read nor advanced.
        let mut hwm = 7;
        check_with(&h, AuthScheme::DigestMd5, true, "n1", &mut hwm).unwrap();
        assert_eq!(hwm, 7);
    }

    #[test]
    fn an_answer_without_qop_and_a_wrong_password_is_refused() {
        let pw = SecretString::new("not-the-secret".into());
        let h = no_qop_header(
            AuthScheme::DigestMd5,
            "admin",
            &pw,
            "n1",
            "rtsp://server/live",
        );
        let e = check_with(&h, AuthScheme::DigestMd5, true, "n1", &mut 0).unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongDigestResponse), "{e:?}");
    }

    #[test]
    fn an_unknown_user_without_qop_fails_like_a_wrong_password() {
        let pw = SecretString::new("secret".into());
        let h = no_qop_header(
            AuthScheme::DigestMd5,
            "nobody",
            &pw,
            "n1",
            "rtsp://server/live",
        );
        let e = check_with(&h, AuthScheme::DigestMd5, true, "n1", &mut 0).unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongDigestResponse), "{e:?}");
    }

    #[test]
    fn an_answer_with_qop_is_still_nonce_counted_when_the_option_is_on() {
        let cfg = digest_md5_cfg();
        let h = digest_header("admin", "admin", &cfg.password);
        let mut hwm = 0;
        check_with(&h, AuthScheme::DigestMd5, true, "abc123", &mut hwm).unwrap();
        assert_eq!(hwm, 1);
        let e = check_with(&h, AuthScheme::DigestMd5, true, "abc123", &mut hwm).unwrap_err();
        assert!(
            matches!(e, AuthVerifyError::BadDigestSyntax { .. }),
            "{e:?}"
        );
    }

    #[test]
    fn an_answer_with_qop_and_no_cnonce_is_verified_with_an_empty_one() {
        // RFC 7616 requires `cnonce` with `qop`; the server is lenient here on
        // purpose: the answer still needs the password, the server's nonce
        // and a fresh nonce count.
        let pw = SecretString::new("secret".into());
        let (nonce, nc, uri) = ("abc123", "00000001", "rtsp://server/live");
        let header = |cnonce: &str| {
            let response = compute_digest_response(
                AuthScheme::DigestMd5,
                "admin",
                "tst-rtp",
                &pw,
                "DESCRIBE",
                uri,
                nonce,
                nc,
                cnonce,
                "auth",
            );
            format!(
                "Digest username=\"admin\", realm=\"tst-rtp\", nonce=\"{nonce}\", \
                 uri=\"{uri}\", response=\"{response}\", algorithm=MD5, nc={nc}, qop=auth"
            )
        };
        let mut hwm = 0;
        check_with(&header(""), AuthScheme::DigestMd5, false, nonce, &mut hwm).unwrap();
        assert_eq!(hwm, 1);
        // A response computed over a cnonce the header then leaves out fails.
        let mut hwm = 0;
        let e = check_with(
            &header("deadbeef"),
            AuthScheme::DigestMd5,
            false,
            nonce,
            &mut hwm,
        )
        .unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongDigestResponse), "{e:?}");
    }

    #[test]
    fn an_answer_with_qop_but_no_nc_is_refused_when_the_option_is_on() {
        let cfg = digest_md5_cfg();
        let h = digest_header("admin", "admin", &cfg.password).replace("nc=00000001, ", "");
        assert!(!h.contains("nc="));
        let mut hwm = 0;
        let e = check_with(&h, AuthScheme::DigestMd5, true, "abc123", &mut hwm).unwrap_err();
        assert!(
            matches!(e, AuthVerifyError::BadDigestSyntax { .. }),
            "{e:?}"
        );
        assert_eq!(hwm, 0);
    }

    #[test]
    fn a_stray_nc_on_an_answer_without_qop_is_ignored() {
        let pw = SecretString::new("secret".into());
        let h = no_qop_header(
            AuthScheme::DigestMd5,
            "admin",
            &pw,
            "n1",
            "rtsp://server/live",
        );
        let h = format!("{h}, nc=00000001, cnonce=\"x\"");
        let mut hwm = 7;
        check_with(&h, AuthScheme::DigestMd5, true, "n1", &mut hwm).unwrap();
        assert_eq!(hwm, 7);
    }

    #[test]
    fn an_answer_without_qop_for_another_uri_is_refused() {
        let pw = SecretString::new("secret".into());
        let h = no_qop_header(
            AuthScheme::DigestMd5,
            "admin",
            &pw,
            "n1",
            "rtsp://other/live",
        );
        let e = check_with(&h, AuthScheme::DigestMd5, true, "n1", &mut 0).unwrap_err();
        assert!(
            matches!(e, AuthVerifyError::BadDigestSyntax { .. }),
            "{e:?}"
        );
    }

    #[test]
    fn a_foreign_nonce_without_qop_is_stale() {
        let pw = SecretString::new("secret".into());
        let h = no_qop_header(
            AuthScheme::DigestMd5,
            "admin",
            &pw,
            "other",
            "rtsp://server/live",
        );
        let e = check_with(&h, AuthScheme::DigestMd5, true, "n1", &mut 0).unwrap_err();
        assert!(matches!(e, AuthVerifyError::StaleNonce), "{e:?}");
    }

    #[test]
    fn a_sha256_server_takes_a_sha256_answer_without_qop_and_refuses_an_md5_one() {
        let pw = SecretString::new("secret".into());
        let right = no_qop_header(
            AuthScheme::DigestSha256,
            "admin",
            &pw,
            "n1",
            "rtsp://server/live",
        );
        check_with(&right, AuthScheme::DigestSha256, true, "n1", &mut 0).unwrap();
        let md5 = no_qop_header(
            AuthScheme::DigestMd5,
            "admin",
            &pw,
            "n1",
            "rtsp://server/live",
        );
        // What GStreamer 1.24 sends to a SHA-256 challenge: the MD5 form with
        // no `algorithm`, read under the challenge's SHA-256: the hash fails.
        let gstreamer = md5.replace(", algorithm=MD5", "");
        assert!(!gstreamer.contains("algorithm"), "{gstreamer}");
        let e = check_with(&gstreamer, AuthScheme::DigestSha256, true, "n1", &mut 0).unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongDigestResponse), "{e:?}");
        // The same answer naming MD5 is refused for the algorithm it names.
        let e = check_with(&md5, AuthScheme::DigestSha256, true, "n1", &mut 0).unwrap_err();
        assert!(
            matches!(&e, AuthVerifyError::BadDigestSyntax { detail } if detail.contains("algorithm")),
            "{e:?}"
        );
    }

    /// A Digest answer over `admin` / `secret` with `qop=auth`, its response
    /// computed under `hash`, followed by `algorithm` as written (`""` for
    /// none).
    fn answer_under(hash: AuthScheme, user: &str, algorithm: &str) -> String {
        let (nonce, nc, cnonce, uri) = ("abc123", "00000001", "deadbeef", "rtsp://server/live");
        let response = compute_digest_response(
            hash,
            user,
            "tst-rtp",
            &SecretString::new("secret".into()),
            "DESCRIBE",
            uri,
            nonce,
            nc,
            cnonce,
            "auth",
        );
        format!(
            "Digest username=\"{user}\", realm=\"tst-rtp\", nonce=\"{nonce}\", \
             uri=\"{uri}\", response=\"{response}\", nc={nc}, cnonce=\"{cnonce}\", \
             qop=auth{algorithm}"
        )
    }

    fn is_algorithm_mismatch(e: &AuthVerifyError) -> bool {
        matches!(e, AuthVerifyError::BadDigestSyntax { detail } if detail.contains("algorithm"))
    }

    #[test]
    fn an_answer_naming_another_algorithm_is_refused_before_the_user_lookup() {
        use AuthScheme::{DigestMd5 as Md5, DigestSha256 as Sha256};
        for (server, hash, named) in [
            (Sha256, Md5, ", algorithm=MD5"),
            (Md5, Sha256, ", algorithm=SHA-256"),
            // Named wrong, hashed right: the name alone refuses it.
            (Sha256, Sha256, ", algorithm=MD5"),
            (Md5, Md5, ", algorithm=SHA-256"),
            (Md5, Md5, ", algorithm=SHA-512-256"),
            (Md5, Md5, ", algorithm=\"\""),
            (Md5, Md5, ", algorithm="),
        ] {
            for user in ["admin", "nobody"] {
                let header = answer_under(hash, user, named);
                let mut hwm = 0;
                let e = check_with(&header, server, false, "abc123", &mut hwm).unwrap_err();
                assert!(
                    is_algorithm_mismatch(&e),
                    "{server:?} {user} {named}: {e:?}"
                );
                // Refused like a wrong realm: no nonce count is used up.
                assert_eq!(hwm, 0, "{server:?} {user} {named}");
            }
        }
    }

    #[test]
    fn a_session_variant_is_refused_as_a_mismatch() {
        use AuthScheme::{DigestMd5 as Md5, DigestSha256 as Sha256};
        // Hashed as the plain variant and labelled `-sess`, and hashed as the
        // session variant by our own client.
        for (server, named) in [
            (Md5, ", algorithm=MD5-sess"),
            (Sha256, ", algorithm=SHA-256-sess"),
        ] {
            let header = answer_under(server, "admin", named);
            let e = check_with(&header, server, false, "abc123", &mut 0).unwrap_err();
            assert!(is_algorithm_mismatch(&e), "{named}: {e:?}");
        }
        use crate::rtsp::auth::DigestAlgorithm;
        for (algorithm, scheme) in [
            (DigestAlgorithm::Md5Sess, Md5),
            (DigestAlgorithm::Sha256Sess, Sha256),
        ] {
            let (res, hwm) = client_server_roundtrip(algorithm, scheme, "s3cret", "s3cret");
            let e = res.unwrap_err();
            assert!(is_algorithm_mismatch(&e), "{scheme:?}: {e:?}");
            assert_eq!(hwm, 0);
        }
    }

    #[test]
    fn the_algorithm_is_read_in_any_case_quoted_or_not() {
        use AuthScheme::{DigestMd5 as Md5, DigestSha256 as Sha256};
        for (server, named) in [
            (Md5, ", algorithm=MD5"),
            (Md5, ", algorithm=md5"),
            // ffprobe 6.1 quotes it.
            (Md5, ", algorithm=\"MD5\""),
            (Sha256, ", algorithm=SHA-256"),
            (Sha256, ", algorithm=sha-256"),
            (Sha256, ", algorithm=\"Sha-256\""),
            (Sha256, ", algorithm = SHA-256"),
        ] {
            let header = answer_under(server, "admin", named);
            let mut hwm = 0;
            check_with(&header, server, false, "abc123", &mut hwm)
                .unwrap_or_else(|e| panic!("{named}: {e:?}"));
            assert_eq!(hwm, 1, "{named}");
        }
    }

    #[test]
    fn an_answer_without_algorithm_is_read_under_the_challenges() {
        use AuthScheme::{DigestMd5 as Md5, DigestSha256 as Sha256};
        for server in [Md5, Sha256] {
            let right = answer_under(server, "admin", "");
            check_with(&right, server, false, "abc123", &mut 0).unwrap();
        }
        let md5_to_sha256 = answer_under(Md5, "admin", "");
        let e = check_with(&md5_to_sha256, Sha256, false, "abc123", &mut 0).unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongDigestResponse), "{e:?}");
    }

    #[test]
    fn parse_kv_pairs_quoted_with_commas() {
        let m = parse_kv_pairs(r#"a="hello, world", b=token"#);
        assert_eq!(m.get("a").map(String::as_str), Some("hello, world"));
        assert_eq!(m.get("b").map(String::as_str), Some("token"));
    }

    #[test]
    fn parse_kv_pairs_escaped_quotes() {
        // The stored value is UN-escaped per RFC 7616 §3.4's quoted-pair
        // rule: `\"` -> `"` (the scanner still uses the raw `\"` to find
        // the correct closing `"`, but what's stored is what the client
        // MEANT, not the wire bytes). A percent-decoded username
        // can carry a literal `"` this way.
        let m = parse_kv_pairs(r#"a="he said \"hi\"", b=ok"#);
        assert_eq!(m.get("a").map(String::as_str), Some(r#"he said "hi""#));
        assert_eq!(m.get("b").map(String::as_str), Some("ok"));
    }

    /// A username containing `"` must round-trip
    /// through `parse_kv_pairs` back to its real value, not the escaped
    /// wire form — `escape_quoted_string` (`crate::rtsp::auth`, client
    /// side) and this function are inverses.
    #[test]
    fn parse_kv_pairs_unescapes_quoted_username() {
        let m = parse_kv_pairs(r#"username="a\"b", uri="rtsp://cam/x""#);
        assert_eq!(m.get("username").map(String::as_str), Some(r#"a"b"#));
        assert_eq!(m.get("uri").map(String::as_str), Some("rtsp://cam/x"));
    }

    #[test]
    fn parse_kv_pairs_keeps_the_last_of_a_repeated_parameter() {
        let m = parse_kv_pairs(r#"nc=00000001, nc="00000002", realm=a, realm=b"#);
        assert_eq!(m.get("nc").map(String::as_str), Some("00000002"));
        assert_eq!(m.get("realm").map(String::as_str), Some("b"));
    }

    #[test]
    fn parse_kv_pairs_reads_an_unterminated_quote_to_the_end() {
        let m = parse_kv_pairs(r#"a=1, uri="rtsp://cam/x, b=2"#);
        assert_eq!(m.get("a").map(String::as_str), Some("1"));
        assert_eq!(m.get("uri").map(String::as_str), Some("rtsp://cam/x, b=2"));
        assert_eq!(m.get("b"), None);
    }

    #[test]
    fn parse_kv_pairs_reads_an_empty_value_as_empty() {
        let m = parse_kv_pairs(r#"a=, b="", c=3, d="#);
        assert_eq!(m.get("a").map(String::as_str), Some(""));
        assert_eq!(m.get("b").map(String::as_str), Some(""));
        assert_eq!(m.get("c").map(String::as_str), Some("3"));
        assert_eq!(m.get("d").map(String::as_str), Some(""));
    }

    #[test]
    fn parse_kv_pairs_lowercases_the_key_and_keeps_the_value_case() {
        let m = parse_kv_pairs(r#"UserName="Admin", ALGORITHM=Sha-256"#);
        assert_eq!(m.get("username").map(String::as_str), Some("Admin"));
        assert_eq!(m.get("algorithm").map(String::as_str), Some("Sha-256"));
    }

    #[test]
    fn parse_kv_pairs_skips_whitespace_around_the_equals_sign() {
        let m = parse_kv_pairs(
            "username = \"admin\", nc= 00000001, qop =auth, uri=\t\" rtsp://cam/a b \", \
             cnonce \t=\t \"c\", d= ,e=5",
        );
        assert_eq!(m.get("username").map(String::as_str), Some("admin"));
        assert_eq!(m.get("nc").map(String::as_str), Some("00000001"));
        assert_eq!(m.get("qop").map(String::as_str), Some("auth"));
        // A quoted value keeps its own spaces.
        assert_eq!(m.get("uri").map(String::as_str), Some(" rtsp://cam/a b "));
        assert_eq!(m.get("cnonce").map(String::as_str), Some("c"));
        assert_eq!(m.get("d").map(String::as_str), Some(""));
        assert_eq!(m.get("e").map(String::as_str), Some("5"));
    }

    /// A tab ends an unquoted value as a space does; a quoted value keeps
    /// its own.
    #[test]
    fn parse_kv_pairs_ends_an_unquoted_value_at_a_tab() {
        let m = parse_kv_pairs("a=\"x\ty \", b=1\t, c=2\t\t,\td=3");
        assert_eq!(m.get("a").map(String::as_str), Some("x\ty "));
        assert_eq!(m.get("b").map(String::as_str), Some("1"));
        assert_eq!(m.get("c").map(String::as_str), Some("2"));
        assert_eq!(m.get("d").map(String::as_str), Some("3"));
    }

    /// A tab between an unquoted value and the next comma is whitespace,
    /// not part of the value: the answer verifies whichever of the three
    /// unquoted parameters it follows.
    #[test]
    fn a_digest_answer_with_a_tab_after_an_unquoted_value_verifies() {
        let cfg = digest_md5_cfg();
        let header = digest_header("admin", "admin", &cfg.password);
        let mut refused = Vec::new();
        for tabbed in [
            header.replace("algorithm=MD5,", "algorithm=MD5\t,"),
            header.replace("nc=00000001,", "nc=00000001\t,"),
            header
                .replace(", qop=auth", "")
                .replace("algorithm=MD5,", "algorithm=MD5, qop=auth\t,"),
        ] {
            assert!(tabbed.contains("\t,"), "{tabbed}");
            let mut hwm = 0;
            let verdict = check_with(&tabbed, AuthScheme::DigestMd5, false, "abc123", &mut hwm);
            if verdict.is_err() || hwm != 1 {
                refused.push(format!("{tabbed:?}: {verdict:?}"));
            }
        }
        assert!(refused.is_empty(), "{refused:#?}");
    }

    #[test]
    fn a_digest_answer_with_whitespace_around_the_equals_signs_verifies() {
        let cfg = digest_md5_cfg();
        let header = digest_header("admin", "admin", &cfg.password)
            .replace("=", " = ")
            .replace("nc = ", "nc =\t");
        assert!(header.contains("username = \"admin\""), "{header}");
        let mut hwm = 0;
        check_with(&header, AuthScheme::DigestMd5, false, "abc123", &mut hwm).unwrap();
        assert_eq!(hwm, 1);
    }

    // ── Combined client-build → server-verify round-trip ────────────────

    /// Exercise the PUBLIC `build_digest_response` client builder against the
    /// server verifier. Previously each side was tested only against shared RFC
    /// vectors; this helper drives the full path.
    fn client_server_roundtrip(
        algorithm: crate::rtsp::auth::DigestAlgorithm,
        scheme: AuthScheme,
        client_password: &str,
        server_password: &str,
    ) -> (Result<(), AuthVerifyError>, u32) {
        use crate::rtsp::auth::{DigestChallenge, DigestContext, build_digest_response};
        let nonce = "0123456789abcdef0123456789abcdef";
        let challenge = DigestChallenge {
            realm: "tstrans-test".to_string(),
            nonce: nonce.to_string(),
            opaque: None,
            algorithm,
            qop: Some(vec!["auth".to_string()]),
            stale: false,
        };
        let password = SecretString::new(client_password.to_string().into());
        let ctx = DigestContext {
            username: "operator",
            password: &password,
            method: "DESCRIBE",
            uri: "rtsp://127.0.0.1/stream",
            nc: 1,
            cnonce: "abcdef01",
            challenge: &challenge,
            body: b"",
        };
        let header = build_digest_response(&ctx);
        let cfg = ServerAuthConfig {
            scheme,
            realm: "tstrans-test".to_string(),
            username: "operator".to_string(),
            password: SecretString::new(server_password.to_string().into()),
        };
        let mut nc_hwm = 0u32;
        let res = verify_authorization(
            Some(&header),
            "DESCRIBE",
            "rtsp://127.0.0.1/stream",
            &cfg,
            nonce,
            &mut nc_hwm,
        );
        (res, nc_hwm)
    }

    #[test]
    fn client_built_md5_digest_verifies_server_side() {
        use crate::rtsp::auth::DigestAlgorithm;
        let (res, nc_hwm) = client_server_roundtrip(
            DigestAlgorithm::Md5,
            AuthScheme::DigestMd5,
            "s3cret",
            "s3cret",
        );
        res.expect("server must accept the client-built MD5 digest");
        assert_eq!(
            nc_hwm, 1,
            "nc high-water mark must advance to the client's nc"
        );
    }

    #[test]
    fn client_built_sha256_digest_verifies_server_side() {
        use crate::rtsp::auth::DigestAlgorithm;
        let (res, nc_hwm) = client_server_roundtrip(
            DigestAlgorithm::Sha256,
            AuthScheme::DigestSha256,
            "s3cret",
            "s3cret",
        );
        res.expect("server must accept the client-built SHA-256 digest");
        assert_eq!(
            nc_hwm, 1,
            "nc high-water mark must advance to the client's nc"
        );
    }

    #[test]
    fn client_built_digest_wrong_password_rejected() {
        use crate::rtsp::auth::DigestAlgorithm;
        let (res, _) = client_server_roundtrip(
            DigestAlgorithm::Md5,
            AuthScheme::DigestMd5,
            "wrong",
            "s3cret",
        );
        assert!(
            matches!(res, Err(AuthVerifyError::WrongDigestResponse)),
            "mismatched password must be rejected, got {res:?}"
        );
    }

    // ── Credential-set verification ─────────────────────────────────────

    fn pw(s: &str) -> SecretString {
        SecretString::new(s.to_string().into())
    }

    fn basic_header(userpass: &str) -> String {
        use base64::Engine;
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(userpass.as_bytes())
        )
    }

    fn basic_check(header: &str, set: &[(&str, SecretString)]) -> Result<(), AuthVerifyError> {
        let creds: Vec<Credential<'_>> = set
            .iter()
            .map(|(u, p)| Credential {
                username: u,
                password: p,
            })
            .collect();
        verify_credentials(
            Some(header),
            "DESCRIBE",
            "rtsp://x",
            AuthScheme::Basic,
            "tst",
            &creds,
            "",
            &mut 0,
        )
    }

    #[test]
    fn basic_picks_the_credential_by_username() {
        let set = [("admin", pw("secret")), ("amber", pw("pw"))];
        basic_check(&basic_header("amber:pw"), &set).unwrap();
        let e = basic_check(&basic_header("amber:secret"), &set).unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongCredentials), "{e:?}");
    }

    #[test]
    fn basic_password_may_contain_colons() {
        let set = [("amber", pw("pa:ss"))];
        basic_check(&basic_header("amber:pa:ss"), &set).unwrap();
    }

    #[test]
    fn basic_unknown_user_is_wrong_credentials_not_a_panic() {
        let set = [("admin", pw("secret"))];
        let e = basic_check(&basic_header("nobody:x"), &set).unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongCredentials), "{e:?}");
        let e = basic_check(&basic_header("nobody:x"), &[]).unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongCredentials), "{e:?}");
    }

    fn digest_header(user_attr: &str, user: &str, pass: &SecretString) -> String {
        let (nonce, nc, cnonce, uri) = ("abc123", "00000001", "deadbeef", "rtsp://server/live");
        let response = compute_digest_response(
            AuthScheme::DigestMd5,
            user,
            "tst-rtp",
            pass,
            "DESCRIBE",
            uri,
            nonce,
            nc,
            cnonce,
            "auth",
        );
        format!(
            "Digest username=\"{user_attr}\", realm=\"tst-rtp\", nonce=\"{nonce}\", \
             uri=\"{uri}\", response=\"{response}\", algorithm=MD5, \
             nc={nc}, cnonce=\"{cnonce}\", qop=auth"
        )
    }

    fn digest_check(header: &str, set: &[(&str, SecretString)]) -> Result<(), AuthVerifyError> {
        let creds: Vec<Credential<'_>> = set
            .iter()
            .map(|(u, p)| Credential {
                username: u,
                password: p,
            })
            .collect();
        verify_credentials(
            Some(header),
            "DESCRIBE",
            "rtsp://server/live",
            AuthScheme::DigestMd5,
            "tst-rtp",
            &creds,
            "abc123",
            &mut 0,
        )
    }

    #[test]
    fn digest_md5_picks_the_credential_by_username() {
        let amber = pw("pw");
        let header = digest_header("amber", "amber", &amber);
        digest_check(&header, &[("admin", pw("secret")), ("amber", pw("pw"))]).unwrap();
        let e = digest_check(&header, &[("admin", pw("secret"))]).unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongDigestResponse), "{e:?}");
    }

    #[test]
    fn digest_unknown_or_escaped_username_is_a_clean_401() {
        let set = [("admin", pw("secret"))];
        let e = digest_check(&digest_header("nobody", "nobody", &pw("x")), &set).unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongDigestResponse), "{e:?}");
        let e = digest_check(&digest_header("a\\\"b", "a\"b", &pw("x")), &set).unwrap_err();
        assert!(matches!(e, AuthVerifyError::WrongDigestResponse), "{e:?}");
    }

    #[test]
    fn verify_authorization_wrapper_matches_the_old_behavior() {
        let cfg = digest_md5_cfg();
        let header = digest_header("admin", "admin", &cfg.password);
        verify_authorization(
            Some(&header),
            "DESCRIBE",
            "rtsp://server/live",
            &cfg,
            "abc123",
            &mut 0,
        )
        .unwrap();
    }

    #[test]
    fn build_challenge_matches_build_challenge_header() {
        for scheme in [
            AuthScheme::Basic,
            AuthScheme::DigestMd5,
            AuthScheme::DigestSha256,
        ] {
            let cfg = ServerAuthConfig {
                scheme,
                realm: "r".into(),
                ..basic_cfg()
            };
            assert_eq!(
                build_challenge(scheme, "r", "n"),
                build_challenge_header(&cfg, "n")
            );
        }
    }

    #[test]
    fn build_challenge_escapes_quotes_and_backslashes_in_the_realm() {
        assert_eq!(
            build_challenge(AuthScheme::Basic, "ts \"quoted\" a\\b", "n"),
            r#"Basic realm="ts \"quoted\" a\\b""#
        );
        assert!(
            build_challenge(AuthScheme::DigestMd5, "x\"y", "n")
                .starts_with(r#"Digest realm="x\"y","#)
        );
    }

    #[test]
    fn realm_is_valid_refuses_control_bytes() {
        assert!(realm_is_valid("ts \"q\" \u{e9}"));
        for bad in ["a\r\nX: y", "a\nb", "a\0b", "a\x7fb", "a\tb"] {
            assert!(!realm_is_valid(bad), "{bad:?}");
        }
    }
}
