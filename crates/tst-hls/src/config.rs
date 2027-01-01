//! [`HlsConfig`] — segment duration, playlist window, mode, auth, TLS, output dir.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use tst_core::url::common::check_cors_origin;

use crate::limits::HttpLimits;

/// HLS playlist mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HlsMode {
    /// LIVE — rolling-window playlist; older segments evict from disk and
    /// playlist.  ENDLIST written on finish ([`Publisher::finish`]); a
    /// publisher that is dropped instead writes none.
    ///
    /// [`Publisher::finish`]: tst_core::publisher::Publisher::finish
    Live,
    /// EVENT — playlist monotone-grows (no segments evicted) until finish.
    /// ENDLIST written on finish.
    Event,
    /// VOD — same segment set as Event, tagged `#EXT-X-PLAYLIST-TYPE:VOD`
    /// with ENDLIST. A VOD playlist must not change once published (RFC 8216
    /// section 4.3.3.5), so no playlist is served (404) or written until
    /// finish. Use [`HlsMode::Event`] to watch a recording while it is made.
    Vod,
}

/// Configuration for [`HlsPublisher`].
///
/// Use [`HlsConfig::default`] then mutate, or build via
/// [`crate::HlsPublisherBuilder`].
///
/// [`HlsPublisher`]: crate::HlsPublisher
#[derive(Clone)]
#[non_exhaustive]
pub struct HlsConfig {
    /// Where the HTTP server binds.
    ///
    /// Defaults to `127.0.0.1:8080` (loopback only).  Binding all interfaces
    /// (`0.0.0.0`) is an explicit choice — front the server with a reverse
    /// proxy, or use auth+TLS (`basic_auth`/`tls_cert`/`tls_key`), when
    /// exposing it beyond localhost.
    ///
    /// Ignored when the `serve` feature is disabled.
    pub bind: SocketAddr,
    /// Whether the publisher starts the built-in HTTP server (default
    /// `true`).
    ///
    /// `false` writes segments and the playlist only: nothing binds, so
    /// several publishers can share one process without contending for
    /// [`Self::bind`]. [`Self::bind`], [`Self::basic_auth`] and the TLS
    /// fields are then accepted and ignored (no TLS setting is checked or
    /// loaded), and, where the `serve` feature provides them,
    /// [`HlsPublisher::local_addr`](crate::HlsPublisher::local_addr) is
    /// `None` and `finish_serving()` is refused.
    ///
    /// Without the `serve` feature no server starts either way; the field
    /// still decides whether the TLS fields are validated.
    pub serve: bool,
    /// Filesystem directory where segments + playlist are written.
    /// Created if it doesn't exist; emptied of stale `segment_*.ts` /
    /// `playlist.m3u8` on construction.
    ///
    /// The default is a single fixed path under the system temp directory,
    /// intended as a single-publisher convenience. Because construction
    /// proactively deletes stale `segment_*.ts` / `playlist.m3u8` here, two
    /// publishers sharing one directory (default or otherwise) will clobber
    /// each other's output and race on segment creation — give each publisher
    /// its own `output_dir`.
    ///
    /// **Trust requirement (Unix).** The directory must be owned by the
    /// process user, must not be a symbolic link, and must not be writable
    /// by group or others; otherwise construction fails with
    /// [`HlsError::UntrustedOutputDir`](crate::HlsError::UntrustedOutputDir).
    /// A missing directory is created with mode 0700. Files in it are opened
    /// without following symbolic links. The default path under the system
    /// temp directory is therefore refused on a shared `/tmp` when another
    /// account created it first: create it yourself with mode 0700 or point
    /// `output_dir` at a private path. Files are created with mode 0644 at
    /// most (the umask can only narrow it), so another account can read but
    /// never modify segments or the playlist. On other platforms no check is
    /// made.
    ///
    /// Missing parent directories are also created 0700. The check refuses a
    /// directory owned by another user even when running as root; for a
    /// container volume, point `output_dir` at a fresh subdirectory the
    /// publisher creates.
    ///
    /// Only `output_dir` itself is checked, not the directories above it:
    /// the path is resolved by name, symbolic links in its parent
    /// components included, when the publisher is constructed. Every
    /// ancestor must therefore be one no other account can replace or
    /// rename: owned by the process user or root and writable by no one
    /// else, or a sticky-bit directory such as `/tmp`, where only an
    /// entry's owner can rename it. An account that can replace an ancestor
    /// can point construction at another directory the process user owns,
    /// and the stale-file cleanup then removes that directory's
    /// `segment_*.ts` and playlist files.
    ///
    /// Operations are pinned to the validated directory: a later rename of
    /// its pathname does not redirect them.
    pub output_dir: PathBuf,
    /// Target segment duration (default 4 s; at least 500 ms); the playlist
    /// advertises its ceiling as `#EXT-X-TARGETDURATION`. Segments cut on
    /// `cut_segment()` calls; a `MuxPublisher` makes them on the first
    /// keyframe at or after this duration of media time, or on another frame
    /// when the next one, expected after the same gap as the last, would
    /// carry the segment 499 ms past this duration. A raw `push_ts` relay
    /// is cut when this duration of wall clock has passed since the segment
    /// opened; so is a `MuxPublisher` stream without video, or one push early
    /// when the next would make the segment too long to list truly.
    pub segment_duration: Duration,
    /// The wall-clock age at which a segment is cut although its caller, who
    /// cuts a raw relay with `cut_segment` or `cut_segment_with_duration`,
    /// has not cut it. Such a cut adds one to
    /// [`HlsStats::forced_cuts`](crate::HlsStats::forced_cuts) and is checked
    /// when bytes are pushed. `None` defaults to `2 × segment_duration`. Must
    /// be `≥ segment_duration`.
    ///
    /// Not used by a `MuxPublisher`, which cuts in media time and, without
    /// video, on the wall clock at `segment_duration`: a value other than the
    /// default logs one warning at the first video access unit, and none on a
    /// stream without video. Nor is it used before a relay's first explicit
    /// cut, while it is cut on the wall clock at `segment_duration`.
    pub max_segment_duration: Option<Duration>,
    /// Number of segments visible in the LIVE playlist (rolling window;
    /// default 6); more while fewer would hold less than three target
    /// durations. In Live mode it must hold at least 3 target durations
    /// (RFC 8216 §6.2.2), which [`Self::validate`] checks. Event and Vod
    /// playlists list every segment whatever it is; there it only sets, as in
    /// Live mode, how long the built-in HTTP server lets a cache keep a
    /// segment: the target duration times one more than the window.
    pub playlist_window: usize,
    /// Playlist mode.
    pub mode: HlsMode,
    /// Optional HTTP Basic auth (user, password).  None disables auth.
    /// Ignored when [`Self::serve`] is `false` or the `serve` feature is disabled.
    pub basic_auth: Option<(String, String)>,
    /// Optional TLS server cert path (PEM). When [`Self::serve`] is `true`,
    /// it is required if [`Self::tls_key`] is set, and without the `tls`
    /// feature setting it is refused with
    /// [`HlsError::TlsDisabled`](crate::HlsError::TlsDisabled). When
    /// [`Self::serve`] is `false` it is ignored: never checked or loaded.
    pub tls_cert: Option<PathBuf>,
    /// Optional TLS server key path (PEM). When [`Self::serve`] is `true`,
    /// it is required if [`Self::tls_cert`] is set, and without the `tls`
    /// feature setting it is refused with
    /// [`HlsError::TlsDisabled`](crate::HlsError::TlsDisabled). When
    /// [`Self::serve`] is `false` it is ignored: never checked or loaded.
    pub tls_key: Option<PathBuf>,
    /// Whether the bind is required to be HTTPS. Set by
    /// `HlsUrl::parse` from an `hlss://` URL's scheme. When
    /// [`Self::serve`] is `true`, [`Self::validate`] rejects `tls: true`
    /// without both [`Self::tls_cert`] and [`Self::tls_key`] set, instead of
    /// silently falling back to a plaintext bind.
    ///
    /// That check does not depend on the `serve` cargo feature: `validate()`
    /// is compiled without it, so `tls: true` set by hand (where URL
    /// parsing is not compiled) still needs `tls_cert`/`tls_key` while
    /// [`Self::serve`] is `true`. With [`Self::serve`] `false` no server
    /// starts and this field is ignored.
    pub tls: bool,
    /// The bounds the built-in HTTP server holds every client to: the cap on
    /// connections, the head and write deadlines, the head's size. Ignored
    /// when [`Self::serve`] is `false` or the `serve` feature is disabled.
    pub http_limits: HttpLimits,
    /// The web origin whose pages may read the playlist and the segments
    /// from the built-in HTTP server (CORS), or `*` for every origin; `None`
    /// (the default) sends no CORS header. It is needed only when the page
    /// that plays the stream comes from another origin than this server.
    ///
    /// When set, every response the server writes after it has read a request
    /// carries `Access-Control-Allow-Origin` with this value, and a browser's
    /// preflight is answered 204 without credentials, whatever its path.
    /// Every other request still needs [`Self::basic_auth`]'s credentials.
    /// `Access-Control-Allow-Credentials` is never sent, so a page sends the
    /// credentials itself, in an `Authorization` header.
    ///
    /// [`Self::validate`] takes what
    /// [`check_cors_origin`] takes:
    /// `*`, or one origin written as the browser sends it,
    /// `https://ui.example` or `http://10.0.0.5:8080`. Ignored when
    /// [`Self::serve`] is `false` or the `serve` feature is disabled.
    pub cors_origin: Option<String>,
}

/// `Debug` prints the Basic-auth user name and `<redacted>` for the password.
impl std::fmt::Debug for HlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HlsConfig")
            .field("bind", &self.bind)
            .field("serve", &self.serve)
            .field("output_dir", &self.output_dir)
            .field("segment_duration", &self.segment_duration)
            .field("max_segment_duration", &self.max_segment_duration)
            .field("playlist_window", &self.playlist_window)
            .field("mode", &self.mode)
            .field(
                "basic_auth",
                &self
                    .basic_auth
                    .as_ref()
                    .map(|(user, _)| (user, "<redacted>")),
            )
            .field("tls_cert", &self.tls_cert)
            .field("tls_key", &self.tls_key)
            .field("tls", &self.tls)
            .field("http_limits", &self.http_limits)
            .field("cors_origin", &self.cors_origin)
            .finish()
    }
}

impl Default for HlsConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8080".parse().expect("hard-coded default"),
            serve: true,
            output_dir: std::env::temp_dir().join("tstrans-hls"),
            segment_duration: Duration::from_secs(4),
            max_segment_duration: None,
            playlist_window: 6,
            mode: HlsMode::Live,
            basic_auth: None,
            tls_cert: None,
            tls_key: None,
            tls: false,
            http_limits: HttpLimits::default(),
            cors_origin: None,
        }
    }
}

/// Why a Basic credential pair cannot be used, naming the setting and never
/// its value. RFC 7617 §2: the user name holds no colon; an empty one of
/// either would serve a request that sends no credential worth the name.
pub(crate) fn basic_auth_refusal(user: &str, pass: &str) -> Option<&'static str> {
    if user.is_empty() || pass.is_empty() {
        Some("basic_auth user and password must not be empty")
    } else if user.contains(':') {
        Some("basic_auth user must not contain a colon")
    } else {
        None
    }
}

const MIN_SEGMENT_DURATION: Duration = Duration::from_millis(500);

impl HlsConfig {
    /// Validate the config.  Returns an error message describing the first
    /// problem found (or `None` if valid).
    pub fn validate(&self) -> Option<String> {
        // The smallest target duration is 1 s, and a playlist must not change
        // sooner than half the target after its last change (RFC 8216 §6.2.1).
        if self.segment_duration < MIN_SEGMENT_DURATION {
            return Some(format!(
                "segment_duration ({:.3}s) must be at least 500 ms",
                self.segment_duration.as_secs_f64()
            ));
        }
        if let Some(cap) = self.max_segment_duration
            && cap < self.segment_duration
        {
            return Some(format!(
                "max_segment_duration ({:.3}s) must be >= segment_duration ({:.3}s)",
                cap.as_secs_f64(),
                self.segment_duration.as_secs_f64(),
            ));
        }
        if matches!(self.mode, HlsMode::Live) {
            if self.playlist_window == 0 {
                return Some("playlist_window must be > 0 in Live mode".into());
            }
            // RFC 8216 §6.2.2: a live playlist must be able to hold ≥ 3 target
            // durations. target = ceil(segment_duration); reject windows too
            // small to ever reach 3× target with target-sized segments. The
            // comparison is done in integer nanoseconds (u128) so a config
            // exactly on the boundary classifies exactly — floats are used only
            // to format the error message.
            let target_secs = (self.segment_duration.as_secs()
                + u64::from(self.segment_duration.subsec_nanos() > 0))
            .max(1);
            let window_nanos = self.playlist_window as u128 * self.segment_duration.as_nanos();
            let min_nanos = 3u128 * u128::from(target_secs) * 1_000_000_000u128;
            if window_nanos < min_nanos {
                return Some(format!(
                    "playlist_window ({}) too small: {} × {:.3}s = {:.3}s cannot hold \
                     3 × target duration ({}s) (RFC 8216 §6.2.2)",
                    self.playlist_window,
                    self.playlist_window,
                    self.segment_duration.as_secs_f64(),
                    self.playlist_window as f64 * self.segment_duration.as_secs_f64(),
                    3 * target_secs,
                ));
            }
        }
        if !self.serve {
            // No server: the TLS fields and the limits are ignored, so none
            // of them can be inconsistent.
            return None;
        }
        // Without the `serve` feature these three are ignored as well.
        if cfg!(feature = "serve") {
            if let Some((user, pass)) = &self.basic_auth
                && let Some(why) = basic_auth_refusal(user, pass)
            {
                return Some(why.into());
            }
            if let Some(msg) = self.http_limits.validate() {
                return Some(msg);
            }
            if let Some(origin) = &self.cors_origin
                && let Err(why) = check_cors_origin(origin)
            {
                return Some(format!("cors_origin: {why}"));
            }
        }
        match (&self.tls_cert, &self.tls_key) {
            (Some(_), None) => Some("tls_cert set but tls_key missing".into()),
            (None, Some(_)) => Some("tls_key set but tls_cert missing".into()),
            (None, None) if self.tls => Some(
                "hlss:// requires ?cert= and ?key= (or tls_cert/tls_key set \
                 directly) — refusing to silently fall back to plaintext HTTP"
                    .into(),
            ),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "serve")]
    use crate::url::HlsUrl;

    #[test]
    fn debug_never_prints_the_basic_auth_password() {
        let cfg = HlsConfig {
            basic_auth: Some(("viewer".into(), "hunter2".into())),
            ..HlsConfig::default()
        };
        let shown = format!("{cfg:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(
            shown.contains("viewer") && shown.contains("<redacted>"),
            "{shown}"
        );
        assert!(shown.contains("127.0.0.1:8080"), "{shown}");
    }

    #[cfg(feature = "serve")]
    #[test]
    fn validate_refuses_an_empty_or_colon_credential() {
        for (user, pass) in [("", "hunter2"), ("viewer", ""), ("vie:wer", "hunter2")] {
            let cfg = HlsConfig {
                basic_auth: Some((user.into(), pass.into())),
                ..HlsConfig::default()
            };
            let msg = cfg.validate().expect("refused");
            assert!(!msg.contains("hunter2") && !msg.contains("viewer"), "{msg}");
        }
        let ok = HlsConfig {
            basic_auth: Some(("viewer".into(), "a:b".into())),
            ..HlsConfig::default()
        };
        assert_eq!(ok.validate(), None);
    }

    #[cfg(feature = "serve")]
    #[test]
    fn validate_refuses_a_cors_origin_that_is_no_origin_only_when_serving() {
        for (origin, ok) in [
            ("*", true),
            ("https://ui.example", true),
            ("http://10.0.0.5:8080", true),
            ("", false),
            ("ui.example", false),
            ("https://ui.example/path", false),
            ("https://ui example", false),
            ("https://UI.example", false),
            ("https://ui.example:443", false),
            ("http://ui.example:80", false),
            ("https://ui.example\r\nX-Evil: 1", false),
        ] {
            let mut cfg = HlsConfig {
                cors_origin: Some(origin.into()),
                ..HlsConfig::default()
            };
            let refused = cfg.validate();
            assert_eq!(refused.is_none(), ok, "{origin:?}: {refused:?}");
            if let Some(msg) = refused {
                assert!(
                    msg.contains("cors_origin") && !msg.contains("Evil"),
                    "{msg}"
                );
            }
            cfg.serve = false;
            assert_eq!(cfg.validate(), None, "{origin:?} without a server");
        }
    }

    /// Without the `serve` feature there is no server, and its settings
    /// are ignored while `serve` keeps its default of `true`. The TLS
    /// fields are checked all the same.
    #[cfg(not(feature = "serve"))]
    #[test]
    fn without_the_serve_feature_the_servers_settings_are_not_checked() {
        for cfg in [
            HlsConfig {
                basic_auth: Some(("viewer".into(), String::new())),
                ..HlsConfig::default()
            },
            HlsConfig {
                http_limits: HttpLimits::default().with_max_connections(0),
                ..HlsConfig::default()
            },
            HlsConfig {
                cors_origin: Some("ui.example".into()),
                ..HlsConfig::default()
            },
        ] {
            assert!(cfg.serve);
            assert_eq!(cfg.validate(), None, "{cfg:?}");
        }
        let tls = HlsConfig {
            tls: true,
            ..HlsConfig::default()
        };
        assert!(tls.validate().is_some());
    }

    #[test]
    fn default_bind_is_loopback() {
        let cfg = HlsConfig::default();
        assert!(
            cfg.bind.ip().is_loopback(),
            "default bind must be loopback, got {}",
            cfg.bind
        );
    }

    #[test]
    fn default_is_valid() {
        let cfg = HlsConfig::default();
        assert_eq!(cfg.validate(), None);
    }

    #[test]
    fn a_segment_duration_below_500_ms_is_invalid() {
        for (duration, refused) in [
            (Duration::ZERO, true),
            (Duration::from_millis(499), true),
            (Duration::from_nanos(499_999_999), true),
            (Duration::from_millis(500), false),
        ] {
            let cfg = HlsConfig {
                segment_duration: duration,
                ..HlsConfig::default()
            };
            assert_eq!(
                cfg.validate()
                    .is_some_and(|e| e.contains("at least 500 ms")),
                refused,
                "{duration:?}: {:?}",
                cfg.validate()
            );
        }
    }

    #[test]
    fn live_zero_window_invalid() {
        let cfg = HlsConfig {
            playlist_window: 0,
            ..HlsConfig::default()
        };
        assert!(cfg.validate().is_some());
    }

    #[test]
    fn live_window_too_small_for_3x_target_invalid() {
        // target = ceil(4) = 4 → need ≥ 12 s; 2 × 4 = 8 s is too small.
        let cfg = HlsConfig {
            segment_duration: Duration::from_secs(4),
            playlist_window: 2,
            mode: HlsMode::Live,
            ..HlsConfig::default()
        };
        assert!(cfg.validate().is_some());
    }

    #[test]
    fn default_live_config_satisfies_3x_target() {
        // default: window 6 × 4 s = 24 s ≥ 3 × 4 = 12 s.
        assert_eq!(HlsConfig::default().validate(), None);
    }

    #[test]
    fn max_segment_duration_below_segment_duration_invalid() {
        // A hard cap below the segment duration is nonsensical: every
        // segment would count as stalled before reaching its keyframe.
        let cfg = HlsConfig {
            segment_duration: Duration::from_secs(4),
            max_segment_duration: Some(Duration::from_secs(3)),
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        assert!(cfg.validate().is_some());
    }

    #[test]
    fn max_segment_duration_at_or_above_segment_duration_valid() {
        let cfg = HlsConfig {
            segment_duration: Duration::from_secs(4),
            max_segment_duration: Some(Duration::from_secs(4)),
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        assert_eq!(cfg.validate(), None);
    }

    #[test]
    fn event_mode_small_window_is_valid() {
        // The 3×-target rule is Live-only.
        let cfg = HlsConfig {
            segment_duration: Duration::from_secs(4),
            playlist_window: 1,
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        assert_eq!(cfg.validate(), None);
    }

    #[cfg(feature = "serve")]
    #[test]
    fn url_overlay() {
        let cfg =
            HlsUrl::parse("hls://127.0.0.1:9000?segment_duration=6&playlist_window=10&mode=vod")
                .unwrap()
                .config;
        assert_eq!(cfg.segment_duration, Duration::from_secs(6));
        assert_eq!(cfg.playlist_window, 10);
        assert_eq!(cfg.mode, HlsMode::Vod);
    }

    #[cfg(feature = "serve")]
    #[test]
    fn hlss_without_cert_and_key_fails_validation() {
        // hlss:// with neither ?cert= nor ?key= must be rejected, not
        // silently downgraded to a plaintext bind.
        let cfg = HlsUrl::parse("hlss://0.0.0.0:8443").unwrap().config;
        assert!(cfg.tls);
        assert!(cfg.validate().is_some());
    }

    #[cfg(feature = "serve")]
    #[test]
    fn hlss_with_cert_and_key_passes_validation() {
        let cfg = HlsUrl::parse("hlss://0.0.0.0:8443?cert=server.crt&key=server.key")
            .unwrap()
            .config;
        assert_eq!(cfg.validate(), None);
    }

    #[cfg(feature = "serve")]
    #[test]
    fn plain_hls_without_cert_and_key_still_passes_validation() {
        let cfg = HlsUrl::parse("hls://0.0.0.0:8080").unwrap().config;
        assert!(!cfg.tls);
        assert_eq!(cfg.validate(), None);
    }

    #[cfg(feature = "serve")]
    #[test]
    fn hlss_without_cert_and_key_passes_validation_when_not_serving() {
        let mut cfg = HlsUrl::parse("hlss://127.0.0.1:8443").unwrap().config;
        cfg.serve = false;
        assert_eq!(cfg.validate(), None);
    }
}
