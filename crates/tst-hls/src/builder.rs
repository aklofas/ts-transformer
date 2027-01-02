//! Builder for [`crate::HlsPublisher`].

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use crate::config::{HlsConfig, HlsMode};
use crate::error::HlsError;
use crate::limits::HttpLimits;
use crate::publisher::HlsPublisher;
#[cfg(feature = "serve")]
use crate::url::HlsUrl;
#[cfg(feature = "serve")]
use tst_core::url::UrlError;

/// Builder for [`HlsPublisher`].
#[must_use]
#[derive(Debug, Clone)]
pub struct HlsPublisherBuilder {
    config: HlsConfig,
}

impl HlsPublisherBuilder {
    /// Start an empty builder using [`HlsConfig::default`].
    pub fn new() -> Self {
        Self {
            config: HlsConfig::default(),
        }
    }

    /// Parse an `hls://` or `hlss://` URL and seed the config from it.
    #[cfg(feature = "serve")]
    pub fn from_url(url: &str) -> Result<Self, UrlError> {
        Ok(Self {
            config: HlsUrl::parse(url)?.config,
        })
    }

    /// HTTP server bind address.
    pub fn bind(&mut self, addr: SocketAddr) -> &mut Self {
        self.config.bind = addr;
        self
    }

    /// Files-only mode: write segments and the playlist, start no HTTP
    /// server. `bind`, `basic_auth`, `cors_origin`, the HTTP limits and TLS
    /// are then ignored (no TLS path is checked or loaded, and a credential
    /// pair or an origin the URL path would refuse is not checked either);
    /// with the `serve`
    /// feature,
    /// [`HlsPublisher::local_addr`] is `None` and
    /// [`HlsPublisher::finish_serving`] is refused after it writes the
    /// terminal playlist. Without the `serve` feature no server ever starts.
    pub fn no_server(&mut self) -> &mut Self {
        self.config.serve = false;
        self
    }

    /// Filesystem directory for `.ts` segments + `playlist.m3u8`. Give each
    /// publisher its own: a [`build`](Self::build) that succeeds deletes
    /// every `segment_*.ts` and the `playlist.m3u8` already in it; one that
    /// fails deletes nothing.
    pub fn output_dir<P: AsRef<Path>>(&mut self, dir: P) -> &mut Self {
        self.config.output_dir = dir.as_ref().to_path_buf();
        self
    }

    /// The target length of a segment; the playlist advertises `ceil` of it
    /// as `#EXT-X-TARGETDURATION`. Through `MuxPublisher`, a keyframe begins
    /// a new segment once the open one has reached it; without one in time
    /// another frame does, before the segment is 499 ms longer than it.
    /// [`Self::build`] refuses less than 500 ms.
    pub fn segment_duration(&mut self, d: Duration) -> &mut Self {
        self.config.segment_duration = d;
        self
    }

    /// The wall-clock age at which a segment of a raw relay whose caller cuts
    /// by itself is cut without it (see [`HlsConfig::max_segment_duration`]).
    /// Not used by a `MuxPublisher`, where a value other than the default logs
    /// one warning at the first video access unit, and none on a stream
    /// without video. Defaults to `2 × segment_duration`; must be
    /// `≥ segment_duration`.
    pub fn max_segment_duration(&mut self, d: Duration) -> &mut Self {
        self.config.max_segment_duration = Some(d);
        self
    }

    /// Rolling window size in LIVE mode.
    pub fn playlist_window(&mut self, n: usize) -> &mut Self {
        self.config.playlist_window = n;
        self
    }

    /// Playlist mode (LIVE / EVENT / VOD).
    pub fn mode(&mut self, mode: HlsMode) -> &mut Self {
        self.config.mode = mode;
        self
    }

    /// Enable HTTP Basic auth. A build without the `serve` feature starts no
    /// server and ignores it.
    pub fn basic_auth<S: Into<String>>(&mut self, user: S, pass: S) -> &mut Self {
        self.config.basic_auth = Some((user.into(), pass.into()));
        self
    }

    /// The bounds the built-in HTTP server holds every client to; see
    /// [`HttpLimits`]. Replaces all of them, those a URL named included.
    /// Start from [`HttpLimits::default`], or from the limits in effect
    /// (`config().http_limits`) to change one and keep the others, and
    /// change a field with its `with_*` setter.
    pub fn http_limits(&mut self, limits: HttpLimits) -> &mut Self {
        self.config.http_limits = limits;
        self
    }

    /// Let pages of another web origin read the playlist and the segments
    /// (CORS): `*`, or one origin such as `https://ui.example`. Off by
    /// default; see [`HlsConfig::cors_origin`]. [`Self::build`] refuses any
    /// other text, unless no built-in server runs (`no_server`, or a build
    /// without the `serve` feature): it is ignored then.
    pub fn cors_origin<S: Into<String>>(&mut self, origin: S) -> &mut Self {
        self.config.cors_origin = Some(origin.into());
        self
    }

    /// The configuration in effect: what [`from_url`](Self::from_url) seeded,
    /// with every setter called since. Read a field to change one setting
    /// and keep the rest:
    ///
    /// ```
    /// # #[cfg(feature = "serve")]
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use tst_hls::HlsPublisherBuilder;
    ///
    /// let mut b = HlsPublisherBuilder::from_url("hls://127.0.0.1:0?request_timeout=1500")?;
    /// b.http_limits(b.config().http_limits.with_max_connections(8));
    /// assert_eq!(b.config().http_limits.max_connections, 8);
    /// assert_eq!(b.config().http_limits.request_timeout.as_millis(), 1500);
    /// # Ok(())
    /// # }
    /// # #[cfg(not(feature = "serve"))]
    /// # fn main() {}
    /// ```
    pub fn config(&self) -> &HlsConfig {
        &self.config
    }

    /// Enable HTTPS by supplying cert + key paths (PEM).  Requires the `tls`
    /// cargo feature; without it [`HlsPublisherBuilder::build`] returns
    /// [`HlsError::TlsDisabled`], unless [`no_server`](Self::no_server) was
    /// called: a files-only publisher ignores the paths.
    pub fn enable_tls<P: AsRef<Path>>(&mut self, cert: P, key: P) -> &mut Self {
        self.config.tls_cert = Some(cert.as_ref().to_path_buf());
        self.config.tls_key = Some(key.as_ref().to_path_buf());
        self
    }

    /// Construct the publisher (binds the HTTP server immediately, unless
    /// [`no_server`](Self::no_server) was called or the `serve` feature is
    /// disabled).
    pub fn build(&self) -> Result<HlsPublisher, HlsError> {
        #[cfg(not(feature = "tls"))]
        if self.config.serve && (self.config.tls_cert.is_some() || self.config.tls_key.is_some()) {
            return Err(HlsError::TlsDisabled);
        }
        HlsPublisher::with_config(self.config.clone())
    }
}

impl Default for HlsPublisherBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "serve")]
    use tst_core::publisher::Publisher;

    #[test]
    fn fluent_chain_compiles() {
        let dir = std::env::temp_dir().join(format!("hls-builder-chain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _b = HlsPublisherBuilder::new()
            .bind("127.0.0.1:0".parse().unwrap())
            .output_dir(&dir)
            .segment_duration(Duration::from_secs(2))
            .playlist_window(3)
            .mode(HlsMode::Event)
            .basic_auth("u", "p");
    }

    #[cfg(feature = "serve")]
    #[test]
    fn from_url_seeds_config() {
        let b = HlsPublisherBuilder::from_url("hls://127.0.0.1:9100?mode=vod&playlist_window=10")
            .unwrap();
        assert_eq!(b.config.mode, HlsMode::Vod);
        assert_eq!(b.config.playlist_window, 10);
    }

    #[test]
    fn http_limits_sets_the_config_and_a_zero_is_refused_at_build() {
        let mut b = HlsPublisherBuilder::new();
        let limits = HttpLimits::default()
            .with_max_connections(3)
            .with_request_timeout(Duration::from_millis(700));
        b.http_limits(limits);
        assert_eq!(b.config.http_limits.max_connections, 3);
        assert_eq!(
            b.config.http_limits.request_timeout,
            Duration::from_millis(700)
        );
        assert_eq!(
            b.config.http_limits.write_timeout,
            HttpLimits::default().write_timeout
        );
        // A build without the server ignores its limits.
        #[cfg(feature = "serve")]
        {
            b.http_limits(HttpLimits::default().with_max_headers(0));
            match b.build() {
                Err(HlsError::InvalidConfig(msg)) => assert!(msg.contains("max_headers"), "{msg}"),
                Err(e) => panic!("refused with {e}"),
                Ok(_) => panic!("a zero max_headers was accepted"),
            }
        }
    }

    /// One limit changed from the limits in effect keeps every other limit
    /// the URL named.
    #[cfg(feature = "serve")]
    #[test]
    fn one_limit_changed_from_the_config_keeps_the_others_a_url_named() {
        let mut b = HlsPublisherBuilder::from_url(
            "hls://127.0.0.1:0?request_timeout=1500&max_connections=4",
        )
        .unwrap();
        assert_eq!(b.config().http_limits.max_connections, 4);
        b.http_limits(b.config().http_limits.with_max_connections(8));
        assert_eq!(b.config().http_limits.max_connections, 8);
        assert_eq!(
            b.config().http_limits.request_timeout,
            Duration::from_millis(1500)
        );
        assert_eq!(
            b.config().http_limits.write_timeout,
            HttpLimits::default().write_timeout
        );
    }

    #[cfg(feature = "serve")]
    #[test]
    fn builder_build_smoke() {
        let dir = std::env::temp_dir().join(format!(
            "hls-builder-smoke-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let p = HlsPublisherBuilder::new()
            .bind("127.0.0.1:0".parse().unwrap())
            .output_dir(&dir)
            .build()
            .unwrap();
        let addr = p.local_addr().unwrap();
        assert_eq!(addr.ip().to_string(), "127.0.0.1");
        p.finish().unwrap();
    }
}
