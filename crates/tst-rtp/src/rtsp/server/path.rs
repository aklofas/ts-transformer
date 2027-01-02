//! Mount-path normalization: how a request URI, a registered mount and a
//! rule key are reduced to one key, and how a SETUP URI's per-media
//! control segment is told apart from the mount path.

use crate::rtsp::server::publish::session::PublishSession;
use crate::rtsp::server::session::ServerSessionState;

/// Extract the path component from a request URI. Handles both full
/// `rtsp://host:port/path` and path-only `/path` forms.
///
/// Per-media control URLs like `a=control:trackID=0` from the SDP cause
/// `RtspClient::setup_mp2t_auto` to append `/trackID=N` to the SETUP
/// URI. We strip the trailing per-media segment if it's recognized
/// (RFC 7826 §C.1.1 trackID convention) — otherwise the mount lookup
/// misses the registered base path.
///
/// Every trailing `/` is also stripped (except on the bare root `"/"`) so
/// that `rtsp://host/live/` and `rtsp://host/live` both resolve to the
/// same mount registered at `"/live"`. Without this, a client that
/// appends a trailing slash to the DESCRIBE URI would get a 404 for a
/// perfectly valid mount. The mount lookups of DESCRIBE, ANNOUNCE and
/// SETUP go through this function and PLAY uses the mount the reader's
/// SETUP stored, so the normalization is consistent across the whole
/// session. The admission key of an `Idle` session's request goes through
/// it too, and so do a registered mount's path and a rule key (through
/// [`super::validate_mount_path`]).
///
/// The result is a fixed point: it has no trailing `/` and no trailing
/// control segment, so `extract_mount_path(&extract_mount_path(u))` equals
/// `extract_mount_path(u)`. That is what lets [`super::validate_mount_path`]
/// define a canonical mount path as one this function returns unchanged,
/// so a registered mount, a rule key and a request lookup are one key.
pub(crate) fn extract_mount_path(uri: &str) -> String {
    let is_control = |seg: &str| {
        seg.starts_with("trackID=") || seg.starts_with("streamid=") || seg.starts_with("stream=")
    };
    // Normalize once, then strip control segments off the same slice until
    // none is left (`/live/trackID=0/trackID=1` is `/live`). Each step
    // reads only the segment and slashes it removes, so the walk is linear
    // in the URI length and the result is the only allocation.
    let mut path = normalized_path(uri);
    while let Some(shorter) = strip_last_segment(path, is_control) {
        path = shorter;
    }
    path.to_string()
}

/// Shared normalization for [`extract_mount_path`] and the publisher
/// SETUP path's announced-`a=control`-aware mount-path derivation (see
/// [`crate::rtsp::server::publish::handlers::handle_setup_record`]):
/// strip a trailing query string, strip scheme + authority, strip every
/// trailing slash, then strip the last `/`-delimited path segment when
/// `strip_last` says it's a per-media control segment (not part of the
/// registered mount path), then strip every trailing slash again.
fn normalize_mount_path(uri: &str, strip_last: impl FnOnce(&str) -> bool) -> String {
    let path = normalized_path(uri);
    strip_last_segment(path, strip_last)
        .unwrap_or(path)
        .to_string()
}

/// [`normalize_mount_path`] up to the control-segment step: `uri` without
/// scheme, authority, query or trailing slashes. Never allocates.
fn normalized_path(uri: &str) -> &str {
    // "/live/" and "/live//" resolve to the mount registered at "/live".
    trim_trailing_slashes(request_path(uri))
}

/// `uri` without scheme, authority and query string, and nothing else: the
/// path exactly as the peer spelled it; `"/"` for a URI that has none. An
/// on-demand ANNOUNCE validates this form, because the normalised key would
/// silently rename `/new/` to `/new`.
pub(crate) fn request_path(uri: &str) -> &str {
    // The query goes first: it may hold a `/`, which in a URI without a path
    // (`rtsp://h?token=a/b`) would be taken for the path's.
    let uri = uri.split('?').next().unwrap_or(uri);
    let Some(after_scheme) = uri
        .strip_prefix("rtsp://")
        .or_else(|| uri.strip_prefix("rtsps://"))
    else {
        return uri;
    };
    after_scheme.find('/').map_or("/", |i| &after_scheme[i..])
}

/// `path` (already without trailing slashes) minus its last `/`-delimited
/// segment and the slashes before it, when `strip_last` says that segment
/// is a per-media control segment; `None` otherwise. SDP
/// `a=control:trackID=N` (the canonical form per RFC 7826 §C.1.1), or
/// `a=control:stream=N` (gst-rtsp-server's convention), causes a SETUP
/// URI of `<base>/trackID=N` or `<base>/stream=N`. SETUP matches against
/// the base mount path; the control segment is per-media and not part of
/// the registered mount. A `Some` is always shorter than `path`.
fn strip_last_segment(path: &str, strip_last: impl FnOnce(&str) -> bool) -> Option<&str> {
    let last_slash = path.rfind('/')?;
    if !strip_last(&path[last_slash + 1..]) {
        return None;
    }
    // Keep the leading slash if it's the only one (root mount).
    Some(if last_slash == 0 {
        "/"
    } else {
        trim_trailing_slashes(&path[..last_slash])
    })
}

/// `path` without its trailing slashes; the bare root `"/"` (and any
/// all-slash path) keeps one.
fn trim_trailing_slashes(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && path.starts_with('/') {
        "/"
    } else {
        trimmed
    }
}

/// The raw last `/`-delimited path segment of a request URI (scheme and
/// authority, if present, are irrelevant — `rsplit('/')` finds the same
/// trailing chunk either way), with no prefix check at all. `None` for
/// an empty segment (e.g. a URI ending in `/`). Used on the path of an
/// absolute `a=control` value.
///
/// A client whose URL carries a query joins a media's control behind it
/// (`/mount?key=abc/streamid=0`: FFmpeg, and this library's client): the
/// text behind the query's last `/` is then that segment. A query without
/// a `/` has none, and the path's last segment is returned. A publisher's
/// SETUP asks [`announced_control`] first, which knows what was announced.
pub(crate) fn last_path_segment(uri: &str) -> Option<&str> {
    match control_behind_query(uri) {
        Some(control) => (!control.is_empty()).then_some(control),
        None => last_segment_of_path(uri),
    }
}

/// The last `/`-delimited segment of `uri`'s path, whatever its query
/// holds; `None` for an empty one.
fn last_segment_of_path(uri: &str) -> Option<&str> {
    let path = uri.split('?').next().unwrap_or(uri);
    path.rsplit('/').next().filter(|last| !last.is_empty())
}

/// The track whose announced `a=control` a publisher's SETUP `uri` names
/// (see `PublishSession::track_for_raw_segment`), and that control when it
/// is the path's last segment; `None` in its place when the control is
/// joined behind the query, where the whole path is the mount's.
///
/// The path's last segment is read first: a query may hold a `/` of its own
/// (a token, a path), and the text behind it names no media when the path
/// already does. It counts when the path without it is the publisher's
/// mount; a control may be spelled like the mount's last segment
/// (`/pub/cam?key=abc/cam`), and then the one behind the query is meant.
/// Else the text behind the query's last `/` is tried, when the whole path
/// is the publisher's mount: behind any other path (`/pub/stream=0/?x=/stream=0`)
/// it is the query's own. A control in the path of another mount is left for
/// the caller to refuse.
pub(crate) fn announced_control<'a>(
    uri: &'a str,
    publish: &PublishSession,
) -> Option<(usize, Option<&'a str>)> {
    let in_path = last_segment_of_path(uri)
        .and_then(|last| Some((publish.track_for_raw_segment(last)?, Some(last))));
    if let Some((_, Some(last))) = in_path
        && normalize_mount_path(uri, |seg| seg == last) == publish.mount.path
    {
        return in_path;
    }
    control_behind_query(uri)
        .filter(|control| !control.is_empty() && normalized_path(uri) == publish.mount.path)
        .and_then(|control| Some((publish.track_for_raw_segment(control)?, None)))
        .or(in_path)
}

/// The text behind the last `/` of `uri`'s query, when the query holds one:
/// where a client that keeps its URL's query puts a media's control.
fn control_behind_query(uri: &str) -> Option<&str> {
    let (_, query) = uri.split_once('?')?;
    query.rsplit_once('/').map(|(_, control)| control)
}

/// The trailing per-media control segment of a SETUP URI when it uses one
/// of the three recognized prefixes (`trackID=`, `streamid=`, `stream=`),
/// else `None`. [`extract_mount_path`] strips exactly these segments when
/// it locates the mount, so the two agree on what counts as one.
///
/// The publisher SETUP path tries `PublishSession::track_for_raw_segment`
/// first, which matches the URI's raw last segment against what the SDP
/// announced: a relative `a=control` value by exact text, an absolute
/// `rtsp(s)://` value by its path's last segment. This function is the
/// fallback after that, used by `PublishSession::track_for_control` for
/// the single-track announce whose SETUP names the bare mount URI.
///
/// It reads the path only. An announced control joined behind a query is
/// found before it ([`announced_control`]); any other text behind a `/` in
/// the query is the query's own and must not turn a bare mount URI into
/// one that names a control.
pub(crate) fn control_segment(uri: &str) -> Option<&str> {
    let last = last_segment_of_path(uri)?;
    (last.starts_with("trackID=") || last.starts_with("streamid=") || last.starts_with("stream="))
        .then_some(last)
}

/// For a session that has already announced a publisher on this
/// connection, try resolving `uri`'s mount path by matching its control
/// (see [`announced_control`]) against this session's announced `a=control`
/// values (see `PublishSession::track_for_raw_segment`: exact text for a
/// relative value, the path's last segment for an absolute `rtsp(s)://`
/// value) and, on a match, taking the URI's path minus that segment.
/// Handles any control-naming convention (gst-rtsp-server's
/// `rtspclientsink` announces bare `a=control:stream=0`; other tools may
/// use yet other text, or a full URL naming their own view of the host)
/// that [`extract_mount_path`]'s fixed `trackID=`/`streamid=`/`stream=`
/// prefix list doesn't recognize. `None` when this session isn't a
/// publisher yet, or when nothing it announced matches the URI's
/// trailing segment — the caller falls back to [`extract_mount_path`]
/// in both cases.
pub(crate) fn publisher_mount_path(uri: &str, session: &ServerSessionState) -> Option<String> {
    let (_, in_path) = announced_control(uri, session.publisher()?)?;
    Some(match in_path {
        Some(last) => normalize_mount_path(uri, |seg| seg == last),
        // A control joined behind the query is no segment of the path, so
        // nothing is taken off the path for it.
        None => normalized_path(uri).to_string(),
    })
}

/// The normalized path of an absolute `rtsp://` / `rtsps://` `a=control`
/// value (scheme matched case-insensitively, authority and query
/// dropped, a trailing `/` stripped), or `None` for a relative value. A
/// publisher writes its own view of the server's address into an
/// absolute control URL, so only the path is meaningful to the server.
pub(crate) fn absolute_control_path(control: &str) -> Option<String> {
    let rest = ["rtsp://", "rtsps://"].iter().find_map(|scheme| {
        let head = control.get(..scheme.len())?;
        head.eq_ignore_ascii_case(scheme)
            .then(|| &control[scheme.len()..])
    })?;
    let path = rest.find('/').map(|i| &rest[i..]).unwrap_or("/");
    Some(normalize_mount_path(path, |_| false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_path_keeps_trailing_slashes_and_control_segments() {
        assert_eq!(request_path("rtsp://h/new/?x=1"), "/new/");
        assert_eq!(request_path("rtsp://h:554/new/trackID=0"), "/new/trackID=0");
        assert_eq!(request_path("rtsps://h"), "/");
        assert_eq!(request_path("/a//b"), "/a//b");
    }

    /// RFC 3986 section 3: the query begins at the first `?`, so a `/`
    /// behind it is not the start of a path.
    #[test]
    fn a_slash_in_the_query_of_a_uri_without_a_path_begins_no_path() {
        for uri in [
            "rtsp://h?x=1",
            "rtsp://h?x=a/b",
            "rtsps://h:322?x=/a/b",
            "rtsp://h?x=abc/trackID=0",
            "rtsp://h/?x=a/b",
        ] {
            assert_eq!(request_path(uri), "/", "{uri}");
            assert_eq!(extract_mount_path(uri), "/", "{uri}");
        }
        assert_eq!(request_path("/live?x=rtsp://h/other"), "/live");
    }

    #[test]
    fn a_control_joined_behind_a_query_is_the_last_segment() {
        for (uri, last) in [
            ("rtsp://h/pub?key=abc/streamid=0", Some("streamid=0")),
            ("rtsp://h/pub?key=abc/trackID=1", Some("trackID=1")),
            ("rtsp://h/pub?a=1&b=x/y/stream=2", Some("stream=2")),
            ("/pub?key=abc/video", Some("video")),
            // No `/` in the query: the path's last segment, as without one.
            ("rtsp://h/pub?key=abc", Some("pub")),
            ("rtsp://h/pub/streamid=1?key=abc", Some("streamid=1")),
            // A query that ends in `/` joins nothing.
            ("rtsp://h/pub?key=abc/", None),
        ] {
            assert_eq!(last_path_segment(uri), last, "{uri}");
        }
        // The fallback's prefix check reads the path only.
        assert_eq!(control_segment("rtsp://h/pub?key=abc/streamid=0"), None);
        assert_eq!(control_segment("rtsp://h/pub?key=abc/video"), None);
        assert_eq!(
            control_segment("rtsp://h/pub/streamid=1?ref=a/b"),
            Some("streamid=1")
        );
        // The mount path never reads the query.
        assert_eq!(
            extract_mount_path("rtsp://h/pub?key=abc/streamid=0"),
            "/pub"
        );
        assert_eq!(
            extract_mount_path("rtsp://h/pub?x=/other/trackID=0"),
            "/pub"
        );
    }

    #[test]
    fn extract_mount_path_strips_scheme_and_authority() {
        assert_eq!(extract_mount_path("rtsp://host:8554/live"), "/live");
        assert_eq!(extract_mount_path("rtsps://host/live"), "/live");
        assert_eq!(extract_mount_path("/live"), "/live");
        assert_eq!(extract_mount_path("rtsp://host:8554/live?x=1"), "/live");
        // No path → root.
        assert_eq!(extract_mount_path("rtsp://host:8554"), "/");
        // Trailing slash is normalized away (except root).
        assert_eq!(extract_mount_path("rtsp://host:8554/live/"), "/live");
        assert_eq!(extract_mount_path("/live/"), "/live");
        // Root path ("/") keeps its slash.
        assert_eq!(extract_mount_path("rtsp://host:8554/"), "/");
        assert_eq!(extract_mount_path("/"), "/");
    }

    #[test]
    fn extract_mount_path_strips_trackid_segment() {
        // RtspClient::setup_mp2t_auto appends /trackID=0 from the SDP
        // a=control: attribute, so the SETUP URI is /live/trackID=0 but
        // only /live is registered as a mount. The fix strips the per-media
        // control segment.
        assert_eq!(
            extract_mount_path("rtsp://host:8554/live/trackID=0"),
            "/live"
        );
        assert_eq!(
            extract_mount_path("rtsp://host:8554/live/trackID=1"),
            "/live"
        );
        // Also strip the alternate streamid= form (older cameras).
        assert_eq!(
            extract_mount_path("rtsp://host:8554/live/streamid=0"),
            "/live"
        );
        // Non-track suffixes are kept (multi-segment mount paths).
        assert_eq!(
            extract_mount_path("rtsp://host:8554/live/audio"),
            "/live/audio"
        );
        // Root mount with trackID — keep root slash.
        assert_eq!(extract_mount_path("rtsp://host:8554/trackID=0"), "/");
    }

    #[test]
    fn normalizer_is_idempotent_on_every_corpus_entry() {
        for uri in [
            "/live//",
            "/live/trackID=0/",
            "/x//trackID=0",
            "/live/trackID=0/trackID=1",
            "rtsp://h/live///",
            "/trackID=0/",
            "/",
            "/a/b/",
            "rtsp://h:8554/a/stream=1/",
        ] {
            let once = extract_mount_path(uri);
            assert_eq!(extract_mount_path(&once), once, "uri {uri:?}");
        }
        assert_eq!(extract_mount_path("/live/trackID=0/"), "/live");
        assert_eq!(extract_mount_path("/live//trackID=0"), "/live");
        assert_eq!(extract_mount_path("/live//"), "/live");
        assert_eq!(extract_mount_path("/trackID=0/"), "/");
    }

    /// The normalizer as it was written before the single-pass walk: one
    /// full normalization per control segment until a fixed point.
    fn extract_mount_path_by_repeated_passes(uri: &str) -> String {
        let is_control = |seg: &str| {
            seg.starts_with("trackID=")
                || seg.starts_with("streamid=")
                || seg.starts_with("stream=")
        };
        let mut path = normalize_mount_path(uri, is_control);
        loop {
            let next = normalize_mount_path(&path, is_control);
            if next == path {
                return path;
            }
            path = next;
        }
    }

    #[test]
    fn single_pass_normalizer_matches_the_repeated_pass_definition() {
        let heads = ["", "/", "rtsp://h:8554", "rtsps://h", "rtsp://h/", "x"];
        let segs = [
            "/live",
            "/",
            "//",
            "/trackID=0",
            "/streamid=1",
            "/stream=2",
            "/audio",
            "/trackID",
        ];
        let tails = ["", "?q=1", "/?q=/trackID=0", "/"];
        for head in heads {
            for a in segs {
                for b in segs {
                    for c in segs {
                        for tail in tails {
                            let uri = format!("{head}{a}{b}{c}{tail}");
                            assert_eq!(
                                extract_mount_path(&uri),
                                extract_mount_path_by_repeated_passes(&uri),
                                "uri {uri:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn many_trailing_control_segments_normalize_to_the_mount() {
        // A request URI within the 64 KiB header cap can carry thousands
        // of control segments; all of them go, and the walk is linear.
        let uri = format!("rtsp://h:8554/live{}", "/stream=0".repeat(7_000));
        assert!(uri.len() < crate::rtsp::message::MAX_RTSP_MESSAGE_BYTES);
        assert_eq!(extract_mount_path(&uri), "/live");
        let uri = format!("/a//{}/", "trackID=1//streamid=2/".repeat(2_000));
        assert_eq!(extract_mount_path(&uri), "/a");
    }
}
