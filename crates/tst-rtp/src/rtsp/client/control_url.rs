//! Which URI each request of a session goes to: the base a description's
//! controls resolve against, a media's SETUP URI, and the aggregate URI
//! that PLAY, PAUSE and TEARDOWN name.
//!
//! RFC 2326 C.1.1: "Implementations should look for a base URL in the
//! following order: 1. The RTSP Content-Base field 2. The RTSP
//! Content-Location field 3. The RTSP request URL", and a session-level
//! `a=control` "indicates the URL for aggregate control".
//!
//! Every URI built here is sent on the client's one control connection,
//! whatever host it names: a base or a control from the server is never
//! dialled.

/// What a client keeps of its last DESCRIBE answer and of the SETUPs sent
/// since. Before a DESCRIBE nothing is known, and every request goes to the
/// request URL.
#[derive(Default)]
pub(crate) struct Controls {
    /// The base of the description's controls.
    base: Option<String>,
    /// Where PLAY, PAUSE and TEARDOWN go.
    aggregate: Option<String>,
    /// The URI of each SETUP sent in this session, in order.
    setup_uris: Vec<String>,
}

// Hand-written: these URIs carry the server's query (the request URL's,
// which a `Content-Base` repeats), and a server may write a password into
// its base. A `{:?}` of the client shows key names and no value.
impl std::fmt::Debug for Controls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shown = |uri: &String| crate::url::rtsp_url_for_display(uri);
        f.debug_struct("Controls")
            .field("base", &self.base.as_ref().map(shown))
            .field("aggregate", &self.aggregate.as_ref().map(shown))
            .field(
                "setup_uris",
                &self.setup_uris.iter().map(shown).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl Controls {
    /// Take the base and the aggregate URI from a DESCRIBE answer to
    /// `request_url`: its `Content-Base` and `Content-Location` headers and
    /// its description's session-level control.
    pub(crate) fn described(
        &mut self,
        content_base: Option<&str>,
        content_location: Option<&str>,
        session_control: Option<&str>,
        request_url: &str,
    ) {
        let base = describe_base(content_base, content_location, request_url);
        self.aggregate = Some(aggregate_uri(
            session_control,
            base,
            content_base,
            request_url,
        ));
        self.base = Some(base.to_string());
    }

    /// The SETUP URI of a media whose control is `control`, which is
    /// remembered as one of the session's.
    pub(crate) fn setup_uri(&mut self, control: Option<&str>, request_url: &str) -> String {
        let uri = resolve_control(self.base.as_deref().unwrap_or(request_url), control);
        if !self.setup_uris.contains(&uri) {
            self.setup_uris.push(uri.clone());
        }
        uri
    }

    /// The URI of the session's first SETUP, which is the stream an
    /// `RTP-Info` entry is looked up for.
    pub(crate) fn first_setup_uri(&self) -> Option<&str> {
        self.setup_uris.first().map(String::as_str)
    }

    /// The URI of PLAY, PAUSE and TEARDOWN: the aggregate URI of the last
    /// DESCRIBE, else `request_url`.
    pub(crate) fn aggregate(&self, request_url: String) -> String {
        self.aggregate.clone().unwrap_or(request_url)
    }

    /// Forget the session's SETUPs: it is over. The description stays.
    pub(crate) fn session_ended(&mut self) {
        self.setup_uris.clear();
    }
}

impl crate::rtsp::client::RtspClient {
    /// The URI of PLAY, PAUSE and TEARDOWN.
    pub(crate) fn aggregate_uri(&self) -> String {
        self.controls.aggregate(self.url.render_no_credentials())
    }
}

/// Whether `uri` is an absolute RTSP URI: `rtsp://` or `rtsps://`, the
/// scheme in any case (RFC 7826 §4.2: "The scheme and host parts of all
/// URIs … are case insensitive").
fn is_absolute(uri: &str) -> bool {
    ["rtsp://", "rtsps://"].iter().any(|scheme| {
        uri.get(..scheme.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
    })
}

/// The base a DESCRIBE answer's controls resolve against: its
/// `Content-Base`, else its `Content-Location`, else the request URL
/// (RFC 2326 C.1.1). A header that is not an absolute RTSP URI (empty, a
/// bare path, another scheme) is no base, and the next in the order is
/// taken (RFC 7826 §18.14 reads a `Content-Location` "if that
/// Content-Location URI is an absolute URI"). A base is used as the server
/// wrote it, also when it names another host.
pub(crate) fn describe_base<'a>(
    content_base: Option<&'a str>,
    content_location: Option<&'a str>,
    request_url: &'a str,
) -> &'a str {
    [content_base, content_location]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|uri| is_absolute(uri))
        .unwrap_or(request_url)
}

/// The URI a control names under `base`. An absolute RTSP URI is used as it
/// is; `*` and no control are the base itself (RFC 2326 C.1.1: an asterisk
/// "inherits the entire base URL"); any other control is appended to the
/// base with exactly one `/` between them. No byte of the base is taken
/// away, so a query it carries reaches the server whole, and the control
/// lands behind it (the form FFmpeg sends and the one mediamtx names in its
/// own `Content-Base`).
///
/// A control that starts with `/` is appended like any other, without its
/// leading slashes (`rtsp://cam/live` and `/abs/v` give
/// `rtsp://cam/live/abs/v`, as gortsplib does); RFC 1808, which RFC 2326
/// defers to, would replace the base's path with it.
pub(crate) fn resolve_control(base: &str, control: Option<&str>) -> String {
    let control = match control {
        None | Some("*") => return base.to_string(),
        Some(control) if is_absolute(control) => return control.to_string(),
        Some(control) => control.trim_start_matches('/'),
    };
    if control.is_empty() {
        base.to_string()
    } else if base.ends_with('/') {
        format!("{base}{control}")
    } else {
        format!("{base}/{control}")
    }
}

/// Where PLAY, PAUSE and TEARDOWN go: the description's session-level
/// control when it names something (resolved like a media's control), else
/// the `Content-Base` the server sent, else the request URL. FFmpeg and
/// GStreamer send their aggregate requests to the `Content-Base` too.
pub(crate) fn aggregate_uri(
    session_control: Option<&str>,
    base: &str,
    content_base: Option<&str>,
    request_url: &str,
) -> String {
    match session_control {
        Some(control) if control != "*" && !control.is_empty() => {
            resolve_control(base, Some(control))
        }
        _ => describe_base(content_base, None, request_url).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "rtsp://cam:554/alias";

    #[test]
    fn the_base_is_content_base_then_content_location_then_the_request_url() {
        let (cb, cl) = ("rtsp://cam/base/", "rtsp://cam/location/");
        for (content_base, content_location, base) in [
            (Some(cb), Some(cl), cb),
            (None, Some(cl), cl),
            (None, None, URL),
            // What is no absolute RTSP URI is no base.
            (Some(""), Some(cl), cl),
            (Some("/base/"), None, URL),
            (Some("http://cam/base/"), Some("location/"), URL),
            (Some("RTSPS://cam/base/"), Some(cl), "RTSPS://cam/base/"),
            // A server behind a port forward names its own address.
            (
                Some("rtsp://10.0.0.5:8554/x/"),
                None,
                "rtsp://10.0.0.5:8554/x/",
            ),
        ] {
            assert_eq!(
                describe_base(content_base, content_location, URL),
                base,
                "{content_base:?} {content_location:?}"
            );
        }
    }

    #[test]
    fn control_resolution_table() {
        for (base, control, uri) in [
            (
                "rtsp://cam/live/",
                Some("trackID=0"),
                "rtsp://cam/live/trackID=0",
            ),
            (
                "rtsp://cam/live",
                Some("trackID=0"),
                "rtsp://cam/live/trackID=0",
            ),
            // The control lands behind the base's query, as FFmpeg sends it
            // and as mediamtx's own Content-Base has it.
            (
                "rtsp://cam/live?channel=1&subtype=0",
                Some("trackID=0"),
                "rtsp://cam/live?channel=1&subtype=0/trackID=0",
            ),
            (
                "rtsp://cam/live?channel=1&subtype=0/",
                Some("trackID=0"),
                "rtsp://cam/live?channel=1&subtype=0/trackID=0",
            ),
            // No byte of the base is taken away: a query may end in `/`.
            (
                "rtsp://cam/live?token=AbC//",
                Some("trackID=0"),
                "rtsp://cam/live?token=AbC//trackID=0",
            ),
            ("rtsp://cam/live/", Some("*"), "rtsp://cam/live/"),
            ("rtsp://cam/live", None, "rtsp://cam/live"),
            ("rtsp://cam/live", Some(""), "rtsp://cam/live"),
            // An absolute control is used as it is, in any case of its
            // scheme, also when it names another host.
            (
                "rtsp://cam/live/",
                Some("RTSP://10.0.0.5/live/t0"),
                "RTSP://10.0.0.5/live/t0",
            ),
            (
                "rtsp://cam/live/",
                Some("rtsp://10.0.0.5/live/t0"),
                "rtsp://10.0.0.5/live/t0",
            ),
            ("rtsp://cam/live/", Some("rtsps://cam/t0"), "rtsps://cam/t0"),
            // A control that starts with `/` is appended under the base;
            // RFC 1808 would give `rtsp://cam/abs/v`.
            ("rtsp://cam/live", Some("/abs/v"), "rtsp://cam/live/abs/v"),
            ("rtsp://cam/live/", Some("/abs/v"), "rtsp://cam/live/abs/v"),
        ] {
            assert_eq!(resolve_control(base, control), uri, "{base} {control:?}");
        }
    }

    #[test]
    fn aggregate_uri_rules() {
        let cb = "rtsp://cam/other/";
        for (session_control, content_base, uri) in [
            (Some("rtsp://cam/agg"), Some(cb), "rtsp://cam/agg"),
            (Some("rtsp://cam/agg"), None, "rtsp://cam/agg"),
            (Some("agg"), Some(cb), "rtsp://cam/other/agg"),
            (Some("agg"), None, "rtsp://cam:554/alias/agg"),
            (Some("*"), Some(cb), cb),
            (Some("*"), None, URL),
            (None, Some(cb), cb),
            (None, None, URL),
            // A Content-Base that is no base is none for the aggregate.
            (Some("*"), Some("/other/"), URL),
        ] {
            let base = describe_base(content_base, None, URL);
            assert_eq!(
                aggregate_uri(session_control, base, content_base, URL),
                uri,
                "{session_control:?} {content_base:?}"
            );
        }
        // A Content-Location is a base for the controls, and no aggregate.
        let base = describe_base(None, Some("rtsp://cam/location/"), URL);
        assert_eq!(aggregate_uri(Some("*"), base, None, URL), URL);
        assert_eq!(
            aggregate_uri(Some("agg"), base, None, URL),
            "rtsp://cam/location/agg"
        );
    }

    /// The URIs a client keeps carry the server's query (the request URL's,
    /// and the one a `Content-Base` repeats): a `{:?}` of them shows the
    /// names of its keys and no value, and no password a server wrote
    /// into its base.
    #[test]
    fn debug_of_the_control_uris_shows_no_value_of_a_query() {
        let url = "rtsp://cam:554/live?token=T0KEN-A&channel=CHAN-C";
        let mut controls = Controls::default();
        controls.described(
            Some("rtsp://u:pw0rd@cam:554/live?token=T0KEN-A&channel=CHAN-C/"),
            None,
            Some("rtsp://cam:554/agg?authToken=T0KEN-B"),
            url,
        );
        controls.setup_uri(Some("trackID=0"), url);
        let text = format!("{controls:?}");
        for shown in ["token=", "channel=", "authToken=", "rtsp://cam:554/agg"] {
            assert!(text.contains(shown), "{shown} is not in {text}");
        }
        for hidden in ["T0KEN-A", "T0KEN-B", "CHAN-C", "pw0rd"] {
            assert!(!text.contains(hidden), "{hidden} is in {text}");
        }
        assert_eq!(
            controls.aggregate(url.to_string()),
            "rtsp://cam:554/agg?authToken=T0KEN-B"
        );
    }

    #[test]
    fn a_client_without_a_description_uses_the_request_url() {
        let mut controls = Controls::default();
        assert_eq!(
            controls.setup_uri(Some("trackID=0"), URL),
            "rtsp://cam:554/alias/trackID=0"
        );
        assert_eq!(controls.aggregate(URL.to_string()), URL);
        assert_eq!(
            controls.first_setup_uri(),
            Some("rtsp://cam:554/alias/trackID=0")
        );

        controls.session_ended();
        controls.described(Some("rtsp://cam/other/"), None, Some("*"), URL);
        let uri = controls.setup_uri(Some("trackID=0"), URL);
        assert_eq!(uri, "rtsp://cam/other/trackID=0");
        controls.setup_uri(Some("trackID=0"), URL);
        controls.setup_uri(Some("trackID=1"), URL);
        assert_eq!(controls.first_setup_uri(), Some(uri.as_str()));
        assert_eq!(controls.aggregate(URL.to_string()), "rtsp://cam/other/");
        controls.session_ended();
        assert_eq!(controls.first_setup_uri(), None);
        assert_eq!(controls.aggregate(URL.to_string()), "rtsp://cam/other/");
    }
}
