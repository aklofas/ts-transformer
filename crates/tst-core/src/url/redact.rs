//! Redaction of secrets from URL text before it reaches a log, a `Debug`
//! impl, a `repr` or an error message.

use alloc::string::String;
use alloc::vec::Vec;

/// Query keys whose values are secrets. Matched exactly, in lower case.
const SECRET_KEYS: [&str; 7] = [
    "passphrase",
    "secret",
    "token",
    "auth_pass",
    "password",
    "streamid",
    "srt_streamid",
];

/// The longest a secret key can be on the wire: every byte percent-encoded.
/// A run of key characters longer than this decodes to more bytes than any
/// secret key holds.
const MAX_ENCODED_KEY_LEN: usize = {
    let mut longest = 0;
    let mut i = 0;
    while i < SECRET_KEYS.len() {
        if SECRET_KEYS[i].len() > longest {
            longest = SECRET_KEYS[i].len();
        }
        i += 1;
    }
    3 * longest
};

pub(crate) const REDACTED: &str = "<redacted>";

/// Return `url` with its secrets replaced by `<redacted>`.
///
/// Two things are scrubbed; everything else (scheme, user name, host, port,
/// path, other query values) is kept verbatim:
///
/// - the password of `user:password@host` userinfo;
/// - the value of a `key=value` pair whose key is exactly one of
///   `passphrase`, `secret`, `token`, `auth_pass`, `password`, `streamid`,
///   `srt_streamid`. The match is case-sensitive: `Token=x` is not scrubbed. Key
///   names are percent-decoded first, so `pass%70hrase=x` is scrubbed too.
///
/// The input need not be a valid URL. A `scheme://` span is scrubbed whole.
/// It runs to the end of the input, or, when it opens right after a quote,
/// to the last matching quote before the next URL opened by the same quote
/// (a quote opens a URL only at the start of the text or after a separator,
/// `,`, `;`, `:`, `=` or an opening bracket), when that quote ends the text
/// or is followed by a separator, `,`, `;`, `.`, `:` or a closing bracket.
/// Otherwise it runs to the end of the input. Text
/// outside any such span is scrubbed one whitespace- (ASCII or U+00A0) or
/// quote-delimited token at a time.
///
/// The scrub is a heuristic that errs toward redacting, so malformed text
/// around a credential may be redacted with it. The accepted over-redactions:
///
/// - any later `@` ends the userinfo, so `srt://h:9000/a@b` loses `9000/a`;
/// - a raw `?` before the last `@` is password text, so `srt://h:1?mail=a@b`
///   loses `1?mail=a`;
/// - a secret value holding an `@` is redacted together with that userinfo,
///   so `srt://u:p@h?passphrase=a@b` loses everything after `u:`;
/// - text after a quoted URL, up to the last matching quote, is treated as
///   part of the URL, so `'srt://h?token=x' or 'y'` loses `x' or 'y`;
/// - when that last quote is followed by other text, the URL runs on to the
///   end, so `'srt://h?token=x' can't` loses everything after `token=`, and
///   a later quoted URL in the same text is redacted as part of it.
///
/// One residual is not covered: a password or secret value that holds the
/// quote character followed by a space or by `,` `;` `.` `:` `)` `]` `}` is
/// not protected. That quote reads as the end of the quoted URL, so the rest
/// of the secret stays visible (`'srt://u:p' w@h` is unchanged). It cannot be
/// told apart from a well-formed quoted URL followed by text.
///
/// ```
/// use tst_core::url::redact_url;
/// assert_eq!(
///     redact_url("rtsp://cam:hunter2@10.0.0.5:554/s?passphrase=abc&x=1"),
///     "rtsp://cam:<redacted>@10.0.0.5:554/s?passphrase=<redacted>&x=1"
/// );
/// ```
#[must_use]
pub fn redact_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    let mut pos = 0;
    while let Some((start, after_scheme)) = next_url(url, pos) {
        redact_tokens(&url[pos..start], &mut out);
        // A quote or a space can sit inside a password or a value, so a
        // quoted URL runs to the last matching quote, not the first.
        let end = match url[..start].chars().next_back() {
            Some(q @ ('"' | '\'')) => closing_quote(url, after_scheme, q),
            _ => url.len(),
        };
        redact_token(&url[start..end], &mut out);
        pos = end;
    }
    redact_tokens(&url[pos..], &mut out);
    out
}

/// The text of a URL another party wrote, such as the location a server
/// redirects to, as it may be shown in a `Debug`, a binding's detail string
/// or a log line: without a user name or password, and with the names of
/// its query's keys only. [`redact_url`] hides the values of seven key
/// names; another party's token may go under any name.
///
/// Of the text behind `://`, everything up to the last `@` is cut. Of the
/// query or fragment behind the first `?` or `#` that follows, each value
/// is replaced by `<redacted>` and a part without `=`, which may be a bare
/// token, is replaced whole (an empty part and an empty value stay). A
/// fragment behind the query goes with its last value. What [`redact_url`]
/// hides is hidden too.
///
/// When the last `@` stands behind a `?` or `#`, the text does not say
/// whether it is part of a query value or of a password that holds that
/// character, so nothing of either reading is shown: the text behind the
/// `@` up to the next `&` is hidden whole (the host in the one reading,
/// the rest of a value in the other), and the parts after it keep their
/// key names.
///
/// Like `redact_url` it errs toward hiding: a path that holds an `@` loses
/// what stands before it.
///
/// For `Debug` impls here and for the bindings.
#[doc(hidden)]
#[must_use]
pub fn redact_foreign_url(url: &str) -> String {
    // The structure is read from the text as it came: `redact_url` reads
    // an `@` behind a `?` as the end of a password and takes the `?` away
    // with it, which would leave the rest of the query looking like a host.
    let after_scheme = url.find("://").map_or(0, |i| i + 3);
    let (scheme, rest) = url.split_at(after_scheme);
    let (cut, shown) = match rest.rsplit_once('@') {
        Some((cut, shown)) => (cut, shown),
        None => ("", rest),
    };
    let mut out = String::with_capacity(url.len());
    out.push_str(scheme);
    if cut.contains(['?', '#']) {
        push_key_names(shown, true, &mut out);
    } else if let Some(at) = shown.find(['?', '#']) {
        out.push_str(&shown[..=at]);
        push_key_names(&shown[at + 1..], false, &mut out);
    } else {
        out.push_str(shown);
    }
    redact_url(&out)
}

/// `parts`, the `&`-separated parts of a query, with each value replaced by
/// `<redacted>` and each part without `=` replaced whole; an empty part and
/// an empty value stay. With `first_whole` the first part is replaced whole
/// whatever it holds.
fn push_key_names(parts: &str, first_whole: bool, out: &mut String) {
    for (i, part) in parts.split('&').enumerate() {
        if i > 0 {
            out.push('&');
        }
        match part.split_once('=') {
            _ if part.is_empty() => {}
            Some((key, value)) if !(first_whole && i == 0) => {
                out.push_str(key);
                out.push('=');
                if !value.is_empty() {
                    out.push_str(REDACTED);
                }
            }
            _ => out.push_str(REDACTED),
        }
    }
}

/// Where a span opened by quote `q` ends: the last `q` at or after `from`
/// and before the next URL that is itself opened by `q`, not counting that
/// opening `q`, when that `q` ends the text or is followed by a
/// [`follows_closing_quote`] character; the end of the input otherwise.
/// Stopping there keeps a second quoted URL its own span, while a bare
/// scheme-looking word inside the quoted text (a password holding `y://`)
/// does not end it. A `q` opens that next URL only at the start of the text or after a
/// character [`precedes_opening_quote`] accepts, so a secret holding
/// `'srt://` (`abc'def'srt://x`) does not end the span either.
fn closing_quote(s: &str, from: usize, q: char) -> usize {
    let mut limit = s.len();
    let mut search = from;
    while let Some((start, after_scheme)) = next_url(s, search) {
        if let Some(before) = s[..start].strip_suffix(q)
            && before
                .chars()
                .next_back()
                .is_none_or(precedes_opening_quote)
        {
            limit = before.len();
            break;
        }
        search = after_scheme;
    }
    let Some(n) = s[from..limit].rfind(q) else {
        return s.len();
    };
    let i = from + n;
    // A quote followed by more text (`'srt://u:p'w@h`) sits inside a
    // password or a value; closing there would leave the rest visible. With
    // no quote that closes the span, the URL that set `limit` may be part of
    // the secret too (`abc'def='srt://x'`), so the span runs to the end.
    if i + 1 == limit || s[i + 1..].chars().next().is_none_or(follows_closing_quote) {
        i
    } else {
        s.len()
    }
}

/// Characters that may follow the quote that closes a quoted URL: a token
/// separator, `,`, `;`, `.`, `:` or a closing bracket. The Java `Redact`
/// uses the identical set.
fn follows_closing_quote(c: char) -> bool {
    is_separator(c) || matches!(c, ',' | ';' | '.' | ':' | ')' | ']' | '}')
}

/// Characters after which a quote may open a quoted URL: a token separator,
/// `,`, `;`, `:`, `=` or an opening bracket. The Java `Redact` uses the
/// identical set.
fn precedes_opening_quote(c: char) -> bool {
    is_separator(c) || matches!(c, ',' | ';' | ':' | '=' | '(' | '[' | '{')
}

/// Byte offsets of the next `scheme://` at or after `from`: where the scheme
/// starts and where the text after `://` starts.
fn next_url(s: &str, from: usize) -> Option<(usize, usize)> {
    let mut search = from;
    while let Some(n) = s[search..].find("://") {
        let sep = search + n;
        let start = s[from..sep]
            .char_indices()
            .rev()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')))
            .map_or(from, |(i, c)| from + i + c.len_utf8());
        if start < sep {
            return Some((start, sep + 3));
        }
        search = sep + 3;
    }
    None
}

/// The value to show in an error for query key `key`: `<redacted>` for a
/// secret key with a non-empty value, `value` otherwise.
pub(crate) fn shown_value<'a>(key: &str, value: &'a str) -> &'a str {
    if !value.is_empty() && SECRET_KEYS.contains(&key) {
        REDACTED
    } else {
        value
    }
}

/// Whether the query of URL text `url` may hold part of a password: an `@`
/// follows the first `?` after `://`. The first `?` is where `parse_url`
/// starts the query (`split_path_query` in `common.rs`); keep the two in
/// step. A password holding a raw `?` after a
/// numeric prefix (`srt://u:12345?tail@h`) parses as a port followed by a
/// query, so its tail reaches the query keys and values; [`redact_url`]
/// reads the same input as userinfo. A query value holding an `@`
/// (`?streamid=user@site`) also matches, so its parse errors are withheld
/// too.
///
/// Every URL parser in the workspace checks this on a failed parse and, when
/// it holds, replaces the key and value text in the error with
/// `<redacted>` ([`UrlError::withhold_text`](super::UrlError::withhold_text)).
#[must_use]
pub fn query_may_hold_userinfo(url: &str) -> bool {
    let rest = url.find("://").map_or(url, |i| &url[i + 3..]);
    match (rest.find('?'), rest.rfind('@')) {
        (Some(q), Some(at)) => at > q,
        _ => false,
    }
}

/// Free text outside any URL: scrubbed one separator-delimited token at a time.
fn redact_tokens(text: &str, out: &mut String) {
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if is_separator(c) || c == '"' || c == '\'' {
            redact_token(&text[start..i], out);
            out.push(c);
            start = i + c.len_utf8();
        }
    }
    redact_token(&text[start..], out);
}

fn redact_token(token: &str, out: &mut String) {
    let rest = token.find("://").map_or(0, |i| i + 3);
    // Both masks come from the original text: a secret value holding an
    // `@` (`?passphrase=a@b`) also reads as userinfo, and masking the
    // userinfo first would hide the key and leave the value's tail visible.
    let mut masks = secret_value_ranges(token, rest);
    if let Some((from, to)) = userinfo_mask(&token[rest..]) {
        masks.push((rest + from, rest + to));
    }
    masks.sort_unstable();
    let mut copied = 0;
    let mut masks = masks.into_iter().peekable();
    while let Some((from, mut to)) = masks.next() {
        while let Some(&(next_from, next_to)) = masks.peek() {
            if next_from > to {
                break;
            }
            to = to.max(next_to);
            masks.next();
        }
        out.push_str(&token[copied..from]);
        out.push_str(REDACTED);
        copied = to;
    }
    out.push_str(&token[copied..]);
}

/// The password in the userinfo that precedes the last `@`, as a byte range
/// of `rest`. The password may itself contain `/`, `@` or a raw `?`
/// (`u:pa?ss=w@h`), so the split is taken from the right, as a client would
/// not and a leak would. A `?` with no `@` after it starts the query.
fn userinfo_mask(rest: &str) -> Option<(usize, usize)> {
    let query = rest.find('?');
    let limit = match (query, rest.rfind('@')) {
        (Some(q), Some(at)) if at > q => rest.len(),
        (Some(q), _) => q,
        (None, _) => rest.len(),
    };
    let at = rest[..limit].rfind('@')?;
    let colon = rest[..at].find(':')?;
    Some((colon + 1, at))
}

/// Byte ranges of the values of secret `key=value` pairs in `token` at or
/// after `from`. A value runs to the next `&` or the end of the token.
fn secret_value_ranges(token: &str, from: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut skip_to = from;
    let mut prev_word = false;
    for (n, c) in token[from..].char_indices() {
        let i = from + n;
        if i < skip_to {
            continue;
        }
        let key_len = (!prev_word).then(|| secret_key_len(&token[i..])).flatten();
        if let Some(key_len) = key_len {
            let value_start = i + key_len + 1;
            let value_end = token[value_start..]
                .find('&')
                .map_or(token.len(), |n| value_start + n);
            ranges.push((value_start, value_end));
            skip_to = value_end;
            prev_word = false;
        } else {
            prev_word = is_word_char(c);
        }
    }
    ranges
}

/// Length of the key at the start of `s` when it is `<key>=` and the key,
/// percent-decoded, is a secret key (the URL parser decodes key names, so
/// `pass%70hrase=x` sets the passphrase).
fn secret_key_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    // A longer run cannot be a secret key, so the scan stops one byte past
    // the longest encoded one; scanning the whole run at every position
    // costs time quadratic in its length.
    let len = bytes
        .iter()
        .take(MAX_ENCODED_KEY_LEN + 1)
        .take_while(|&&b| is_word_char(char::from(b)) || b == b'%')
        .count();
    if len > MAX_ENCODED_KEY_LEN || bytes.get(len) != Some(&b'=') {
        return None;
    }
    let mut decoded = Vec::with_capacity(len);
    let mut i = 0;
    while i < len {
        let hex = |b: u8| char::from(b).to_digit(16);
        match (
            bytes[i],
            bytes.get(i + 1).and_then(|&b| hex(b)),
            bytes.get(i + 2).and_then(|&b| hex(b)),
        ) {
            (b'%', Some(hi), Some(lo)) if i + 2 < len => {
                decoded.push((hi * 16 + lo) as u8);
                i += 3;
            }
            (b, ..) => {
                decoded.push(b);
                i += 1;
            }
        }
    }
    SECRET_KEYS
        .iter()
        .any(|k| k.as_bytes() == decoded.as_slice())
        .then_some(len)
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Token separators: ASCII whitespace and the no-break space. The Java
/// `Redact` uses the identical set.
fn is_separator(c: char) -> bool {
    c.is_ascii_whitespace() || c == '\u{a0}'
}

#[cfg(test)]
mod tests {
    use super::{redact_foreign_url, redact_url};

    #[test]
    fn a_foreign_url_shows_no_userinfo_and_no_query_value() {
        for (url, shown) in [
            (
                "rtsp://u5er:pa55@other.example:8554/x?channel=s3cret&key=v4lue",
                "rtsp://other.example:8554/x?channel=<redacted>&key=<redacted>",
            ),
            ("rtsp://u5er@other.example/x", "rtsp://other.example/x"),
            ("rtsp://other.example/x?", "rtsp://other.example/x?"),
            (
                "rtsp://other.example/x?t0ken&k=&&a=b#frag",
                "rtsp://other.example/x?<redacted>&k=&&a=<redacted>",
            ),
            // A password with a raw `/` in it.
            (
                "rtsp://u:p/w@other.example/x?k=v",
                "rtsp://other.example/x?k=<redacted>",
            ),
            // No scheme: the same rule from the start of the text.
            ("other.example/x?k=v", "other.example/x?k=<redacted>"),
            ("", ""),
        ] {
            assert_eq!(redact_foreign_url(url), shown, "{url}");
        }
    }

    /// An `@` behind the first `?` may stand in a query value or in a
    /// password that holds a raw `?`: the text cannot tell which. Neither
    /// reading shows a value, a user name or a password: what stands
    /// before the `@` goes, the part behind it up to the next `&` (the
    /// rest of a value, or the host) is hidden whole, and the parts after
    /// that keep their key names only.
    #[test]
    fn a_foreign_url_with_an_at_sign_behind_its_first_question_mark_shows_no_value() {
        for (url, shown) in [
            (
                "rtsp://other.example:8554/live?mail=a@b&channel=s3cret",
                "rtsp://<redacted>&channel=<redacted>",
            ),
            (
                "rtsp://other.example/live?mail=a@b&t0ken&k=&x=s3cret#frag",
                "rtsp://<redacted>&<redacted>&k=&x=<redacted>",
            ),
            ("rtsp://other.example/x?a@s3cret", "rtsp://<redacted>"),
            ("rtsp://other.example/x?k=a@", "rtsp://"),
            // The password reading of the same shape.
            ("rtsp://u:p?x@other.example/x", "rtsp://<redacted>"),
            (
                "rtsp://u:p?x@other.example/x?k=s3cret&a=b",
                "rtsp://<redacted>&a=<redacted>",
            ),
            // A value that is itself a URL with userinfo.
            (
                "rtsp://other.example/x?next=http://u:p@site/cb?t=s3cret&z=1",
                "rtsp://<redacted>&z=<redacted>",
            ),
        ] {
            assert_eq!(redact_foreign_url(url), shown, "{url}");
        }
    }

    /// An `@` in a path cuts what stands before it, a fragment is hidden
    /// like a query, an IPv6 host stays, and a secret key's value is hidden
    /// wherever `redact_url` hides it.
    #[test]
    fn a_foreign_url_with_a_fragment_an_ipv6_host_or_an_at_sign_in_its_path() {
        for (url, shown) in [
            ("rtsp://other.example/a@b/c?k=v", "rtsp://b/c?k=<redacted>"),
            (
                "rtsp://[2001:db8::1]:8554/x?k=v&t0ken",
                "rtsp://[2001:db8::1]:8554/x?k=<redacted>&<redacted>",
            ),
            ("rtsp://u:p@[::1]:554/x", "rtsp://[::1]:554/x"),
            (
                "rtsp://other.example/x#t0ken",
                "rtsp://other.example/x#<redacted>",
            ),
            (
                "rtsp://other.example/x#k=s3cret&a=b",
                "rtsp://other.example/x#k=<redacted>&a=<redacted>",
            ),
            ("rtsp://other.example/x#a@s3cret", "rtsp://<redacted>"),
            (
                "rtsp://other.example/x;token=s3cret",
                "rtsp://other.example/x;token=<redacted>",
            ),
        ] {
            assert_eq!(redact_foreign_url(url), shown, "{url}");
        }
    }

    /// `redact_url` hides seven key names and a password, as documented:
    /// with an `@` behind the first `?` it reads the text up to that `@` as
    /// a password, and a secret key's value behind it is hidden too.
    #[test]
    fn an_at_sign_in_a_query_value_hides_what_stands_before_it_and_a_secret_key_behind_it() {
        assert_eq!(
            redact_url("rtsp://other.example:8554/live?mail=a@b&token=s3cret&channel=9"),
            "rtsp://other.example:<redacted>@b&token=<redacted>&channel=9"
        );
    }

    #[test]
    fn userinfo_password_is_redacted_user_kept() {
        assert_eq!(
            redact_url("rtsp://cam:hunter2@10.0.0.5:554/s"),
            "rtsp://cam:<redacted>@10.0.0.5:554/s"
        );
    }

    #[test]
    fn userinfo_without_password_is_untouched() {
        assert_eq!(redact_url("rtsp://cam@h:554/s"), "rtsp://cam@h:554/s");
        assert_eq!(
            redact_url("srt://h:9000?latency=120"),
            "srt://h:9000?latency=120"
        );
    }

    #[test]
    fn password_containing_slash_and_at_is_redacted() {
        let r = redact_url("rtsp://u:pa/ss@word@h/x");
        assert_eq!(r, "rtsp://u:<redacted>@h/x");
    }

    #[test]
    fn each_secret_key_is_redacted() {
        for k in ["passphrase", "secret", "token", "auth_pass", "password"] {
            let r = redact_url(&format!("srt://h:1?a=b&{k}=s3cr3t&c=d"));
            assert_eq!(r, format!("srt://h:1?a=b&{k}=<redacted>&c=d"));
        }
    }

    #[test]
    fn first_query_key_and_other_values_verbatim() {
        assert_eq!(
            redact_url("rist://h:1?secret=abc&latency=50"),
            "rist://h:1?secret=<redacted>&latency=50"
        );
    }

    #[test]
    fn key_match_is_exact_lowercase() {
        assert_eq!(redact_url("srt://h:1?Token=abc"), "srt://h:1?Token=abc");
        assert_eq!(
            redact_url("srt://h:1?client_secret=abc"),
            "srt://h:1?client_secret=abc"
        );
    }

    #[test]
    fn non_url_text_is_scrubbed() {
        assert_eq!(redact_url("passphrase=abc"), "passphrase=<redacted>");
        assert_eq!(redact_url("u:pw@h"), "u:<redacted>@h");
        assert_eq!(
            redact_url("bad url 'srt://h?passphrase=abc' here"),
            "bad url 'srt://h?passphrase=<redacted>' here"
        );
    }

    #[test]
    fn non_ascii_text_does_not_panic_and_is_kept() {
        assert_eq!(redact_url("srt://h/é?latency=1"), "srt://h/é?latency=1");
        assert_eq!(
            redact_url("rtsp://u:pä\u{df}@h/é"),
            "rtsp://u:<redacted>@h/é"
        );
        assert_eq!(
            redact_url("srt://h/é?token=\u{e9}\u{e9}&x=é"),
            "srt://h/é?token=<redacted>&x=é"
        );
    }

    #[test]
    fn non_breaking_space_splits_tokens() {
        assert_eq!(
            redact_url("a\u{a0}passphrase=abc\u{a0}b"),
            "a\u{a0}passphrase=<redacted>\u{a0}b"
        );
        assert_eq!(redact_url("u:pw@h\u{a0}x"), "u:<redacted>@h\u{a0}x");
    }

    #[test]
    fn stream_id_keys_are_redacted() {
        assert_eq!(
            redact_url("srt://h:1?streamid=#!::r=x&latency=1"),
            "srt://h:1?streamid=<redacted>&latency=1"
        );
        assert_eq!(
            redact_url("srt://h:1?srt_streamid=abc"),
            "srt://h:1?srt_streamid=<redacted>"
        );
    }

    #[test]
    fn raw_question_mark_in_password_is_redacted() {
        assert_eq!(
            redact_url("rtsp://admin:pa?ss@cam/s"),
            "rtsp://admin:<redacted>@cam/s"
        );
        assert_eq!(
            redact_url("rtsp://admin:pa?ss@cam/s?token=t"),
            "rtsp://admin:<redacted>@cam/s?token=<redacted>"
        );
        // Accepted over-redaction: a `?` before the last `@` is userinfo
        // even with an `=` after it, so a query value holding an `@` is
        // scrubbed as a password.
        assert_eq!(redact_url("srt://h:1?mail=a@b"), "srt://h:<redacted>@b");
    }

    #[test]
    fn late_at_over_redacts_and_leading_query_key_is_scrubbed() {
        assert_eq!(redact_url("srt://h:9000/a@b"), "srt://h:<redacted>@b");
        assert_eq!(redact_url("?token=abc"), "?token=<redacted>");
    }

    #[test]
    fn several_urls_in_one_token() {
        assert_eq!(
            redact_url("a,srt://u:p@h,srt://v:q@h2"),
            "a,srt://u:<redacted>@h2"
        );
    }

    #[test]
    fn percent_encoded_keys_are_redacted() {
        assert_eq!(
            redact_url("srt://h:1?pass%70hrase=abc&x=1"),
            "srt://h:1?pass%70hrase=<redacted>&x=1"
        );
        assert_eq!(redact_url("?%74oken=abc"), "?%74oken=<redacted>");
        assert_eq!(redact_url("srt://h:1?pass%7=abc"), "srt://h:1?pass%7=abc");
    }

    #[test]
    fn quotes_and_spaces_inside_secrets_are_redacted() {
        assert_eq!(
            redact_url("rtsp://cam:hun'ter2@10.0.0.5:554/s"),
            "rtsp://cam:<redacted>@10.0.0.5:554/s"
        );
        assert_eq!(
            redact_url("rtsp://cam:hun ter2@10.0.0.5:554/s"),
            "rtsp://cam:<redacted>@10.0.0.5:554/s"
        );
        assert_eq!(
            redact_url("srt://h:1?passphrase=prefix'hunter2&x=1"),
            "srt://h:1?passphrase=<redacted>&x=1"
        );
        assert_eq!(
            redact_url("srt://h:1?passphrase=pre fix&x=1"),
            "srt://h:1?passphrase=<redacted>&x=1"
        );
        assert_eq!(
            redact_url("bad \"srt://h?token=a b\" here"),
            "bad \"srt://h?token=<redacted>\" here"
        );
    }

    #[test]
    fn a_quote_inside_a_quoted_url_does_not_close_it() {
        assert_eq!(
            redact_url("'rtsp://cam:hun'ter2@h/'"),
            "'rtsp://cam:<redacted>@h/'"
        );
        assert_eq!(
            redact_url("\"srt://h:1?passphrase=a\"b\""),
            "\"srt://h:1?passphrase=<redacted>\""
        );
        // Accepted over-redaction: a later quoted word joins the span.
        assert_eq!(
            redact_url("(see 'srt://h?token=abc', 'x')"),
            "(see 'srt://h?token=<redacted>')"
        );
    }

    /// The vectors `org.tstrans.Redact` is tested against too.
    #[test]
    fn shared_vectors_match() {
        let table = include_str!("../../tests/fixtures/redact/vectors.tsv");
        let mut rows = 0;
        for (n, line) in table.lines().enumerate() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (input, expected) = line.split_once('\t').expect("input<TAB>expected");
            assert_eq!(redact_url(input), expected, "vectors.tsv line {}", n + 1);
            rows += 1;
        }
        assert!(rows > 0, "vectors.tsv holds no rows");
    }

    /// A long run of `%`, or of `a%` pairs, made the key scan reread the rest
    /// of the run at every position: quadratic in the run's length.
    #[test]
    fn long_percent_runs_redact_in_linear_time() {
        use alloc::string::String;
        use std::sync::mpsc;
        use std::time::Duration;

        let mut percents = String::from("srt://127.0.0.1:9000/");
        percents.push_str(&"%".repeat(200_000));
        let mut pairs = String::from("srt://127.0.0.1:9000?");
        pairs.push_str(&"a%".repeat(100_000));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for input in [percents, pairs] {
                let unchanged = redact_url(&input) == input;
                let _ = tx.send(unchanged);
            }
        });
        for shape in ["a 200 000-byte `%` run", "a 200 000-byte `a%` run"] {
            // Linear: well under a second unoptimised. Quadratic: minutes.
            let unchanged = rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("redact_url spent over 5 s on {shape}"));
            assert!(
                unchanged,
                "{shape} holds no secret and must pass through unchanged"
            );
        }
    }

    #[test]
    fn a_multibyte_char_before_a_scheme_does_not_panic() {
        assert_eq!(
            redact_url("\u{201c}srt://u:p@h\u{201d}"),
            "\u{201c}srt://u:<redacted>@h\u{201d}"
        );
        assert_eq!(
            redact_url("\u{e9}srt://u:p@h"),
            "\u{e9}srt://u:<redacted>@h"
        );
        assert_eq!(
            redact_url("\u{a0}srt://u:p@h"),
            "\u{a0}srt://u:<redacted>@h"
        );
    }

    #[test]
    fn plain_text_is_unchanged() {
        assert_eq!(redact_url("hello world"), "hello world");
        assert_eq!(redact_url(""), "");
        assert_eq!(redact_url("user@host"), "user@host");
    }
}
