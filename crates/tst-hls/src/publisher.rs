//! [`HlsPublisher`] — implements [`tst_core::publisher::Publisher`].

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tst_core::publisher::{Publisher, PublisherStats};

use crate::config::HlsConfig;
use crate::error::HlsError;
use crate::playlist;
use crate::segmenter::{LiveStats, Segmenter};
use crate::stats::HlsStats;

/// HLS publisher.
///
/// # Panics
///
/// A thread that panicked while holding the publisher's lock leaves the
/// publisher in a state nothing can trust, so every later call on it panics
/// too: that failure is terminal, not recoverable. The built-in HTTP server
/// answers 500 instead of panicking.
pub struct HlsPublisher {
    pub(crate) state: Arc<Mutex<State>>,
    live: Arc<LiveStats>,
    #[cfg(feature = "serve")]
    pub(crate) server: Option<crate::http_server::ServerHandle>,
}

pub(crate) struct State {
    pub(crate) segmenter: Segmenter,
    /// Set to `true` once the publisher is finished so the HTTP server renders
    /// a terminal playlist (with `#EXT-X-ENDLIST`).
    pub(crate) finished: bool,
}

impl HlsPublisher {
    pub fn with_config(config: HlsConfig) -> Result<Self, HlsError> {
        if let Some(msg) = config.validate() {
            return Err(HlsError::InvalidConfig(msg));
        }
        #[cfg(feature = "serve")]
        let serve = config.serve;
        #[cfg(feature = "serve")]
        let bind = config.bind;
        #[cfg(feature = "serve")]
        let basic_auth = config.basic_auth.clone();
        #[cfg(feature = "serve")]
        let limits = config.http_limits;
        #[cfg(feature = "serve")]
        let cors_origin = config.cors_origin.clone();

        #[cfg(feature = "tls")]
        let tls_config = match (&config.tls_cert, &config.tls_key) {
            (Some(cert), Some(key)) if config.serve => {
                Some(crate::tls::load_server_config(cert, key)?)
            }
            _ => None,
        };
        #[cfg(not(feature = "tls"))]
        if config.serve && (config.tls_cert.is_some() || config.tls_key.is_some()) {
            return Err(HlsError::TlsDisabled);
        }

        let segmenter = Segmenter::new_at(&config, Instant::now())?;
        #[cfg(feature = "serve")]
        let segment_max_age = crate::http_server::segment_max_age(
            segmenter.target_duration_secs(),
            config.playlist_window,
        );
        let live = segmenter.live_stats();
        let state = Arc::new(Mutex::new(State {
            segmenter,
            finished: false,
        }));

        #[cfg(feature = "serve")]
        let server = if serve {
            Some(crate::http_server::ServerHandle::start(
                state.clone(),
                bind,
                basic_auth,
                limits,
                cors_origin,
                segment_max_age,
                #[cfg(feature = "tls")]
                tls_config,
            )?)
        } else {
            None
        };

        Ok(Self {
            state,
            live,
            #[cfg(feature = "serve")]
            server,
        })
    }

    /// Local socket address the HTTP server bound to.
    /// Returns `None` when the publisher was built without a server
    /// ([`HlsConfig::serve`] false).
    #[cfg(feature = "serve")]
    pub fn local_addr(&self) -> Option<std::net::SocketAddr> {
        self.server.as_ref().map(|s| s.local_addr())
    }

    /// The built-in HTTP server's counters; `None` when the publisher was
    /// built without a server ([`HlsConfig::serve`] false). Never waits on
    /// the publisher's lock.
    #[cfg(feature = "serve")]
    pub fn server_stats(&self) -> Option<crate::stats::HlsServerStats> {
        self.server.as_ref().map(|s| s.stats())
    }

    /// A reader of [`Self::server_stats`] that outlives the publisher and
    /// never waits for it; `None` when the publisher was built without a
    /// server, as for [`Self::server_stats`]. Take it before the publisher
    /// moves into a `MuxPublisher`: it then reads the counters while the
    /// shell pushes, and after [`Self::finish_serving`] it reads the same
    /// counters as the returned handle.
    #[cfg(feature = "serve")]
    #[must_use]
    pub fn server_stats_handle(&self) -> Option<crate::stats::HlsServerStatsHandle> {
        self.server.as_ref().map(|s| s.stats_handle())
    }

    /// Snapshot of richer per-impl stats.
    pub fn hls_stats(&self) -> HlsStats {
        let s = self.state.lock().expect("HlsPublisher poisoned");
        HlsStats {
            segments_written: s.segmenter.segments_written(),
            bytes_pushed_total: self.live.bytes_pushed(),
            open_segment_bytes: s.segmenter.open_segment_bytes(),
            forced_cuts: s.segmenter.forced_cuts(),
        }
    }

    /// Manually render the current playlist (for tests / introspection).
    ///
    /// This renders what the server would serve. For an unfinished VOD
    /// publisher the server serves nothing (a VOD playlist must not change
    /// once published, RFC 8216 section 4.3.3.5); the text returned here is
    /// introspection only.
    pub fn render_playlist(&self, is_final: bool) -> String {
        let s = self.state.lock().expect("HlsPublisher poisoned");
        playlist::render(&s.segmenter, is_final)
    }
}

impl Publisher for HlsPublisher {
    type Error = HlsError;

    fn push_ts(&mut self, ts_bytes: &[u8]) -> Result<(), HlsError> {
        if !ts_bytes.len().is_multiple_of(188) {
            return Err(HlsError::UnalignedPushTs {
                len: ts_bytes.len(),
            });
        }
        let mut s = self.state.lock().expect("HlsPublisher poisoned");
        let now = Instant::now();
        s.segmenter.tick_at(now)?;
        // The time a cut spent on the disk is not the next segment's.
        let now = if s.segmenter.has_open_segment() {
            now
        } else {
            Instant::now()
        };
        s.segmenter.push_ts_at(ts_bytes, now)?;
        self.live.add_bytes(ts_bytes.len() as u64);
        Ok(())
    }

    fn cut_segment(&mut self) -> Result<(), HlsError> {
        let mut s = self.state.lock().expect("HlsPublisher poisoned");
        s.segmenter.note_explicit_cut();
        s.segmenter.cut_at(None, Instant::now())
    }

    fn cut_segment_with_duration(&mut self, media_duration: Duration) -> Result<(), HlsError> {
        let mut s = self.state.lock().expect("HlsPublisher poisoned");
        s.segmenter.note_explicit_cut();
        s.segmenter.cut_at(Some(media_duration), Instant::now())
    }

    fn cut_segment_discontinuous(&mut self, media_duration: Duration) -> Result<(), HlsError> {
        let mut s = self.state.lock().expect("HlsPublisher poisoned");
        s.segmenter.note_explicit_cut();
        // Before the cut: when that fails, the next segment is still marked.
        s.segmenter.mark_discontinuity();
        s.segmenter.cut_at(Some(media_duration), Instant::now())
    }

    /// The configured segment duration: `#EXT-X-TARGETDURATION` is its
    /// ceiling, so no segment may run past it.
    fn segment_duration(&self) -> Option<Duration> {
        let s = self.state.lock().expect("HlsPublisher poisoned");
        Some(s.segmenter.segment_duration())
    }

    /// From now on the wall-clock cut at `segment_duration` stops: the
    /// shell's explicit cuts drive segmentation, and nothing is cut on the
    /// wall clock (`max_segment_duration` only counts a stall). Nothing is
    /// closed, written or counted by this call.
    fn keyframe_driven(&mut self) {
        let mut s = self.state.lock().expect("HlsPublisher poisoned");
        s.segmenter.note_explicit_cut();
    }

    fn finish(mut self) -> Result<(), HlsError> {
        self.finalize_and_write()?;
        #[cfg(feature = "serve")]
        if let Some(server) = self.server.take() {
            server.shutdown();
        }
        Ok(())
    }

    /// Read from counters the push and cut paths update, so it never waits
    /// for a call that holds the publisher's lock.
    fn stats(&self) -> PublisherStats {
        let mut out = PublisherStats::default();
        out.segments_written = self.live.segments_written();
        out.bytes_written = self.live.bytes_pushed();
        out.current_segment_age = self.live.current_segment_age(Instant::now());
        out.last_segment_duration = self.live.last_segment_duration();
        out
    }
}

impl HlsPublisher {
    /// Shared terminal-state work for [`Publisher::finish`] and
    /// [`Self::finish_serving`]: cuts any open segment (which, like every
    /// cut, rewrites the non-terminal playlist, except in VOD mode, where
    /// no playlist is written before this final one), marks the segmenter
    /// finished, and writes the terminal playlist (with `#EXT-X-ENDLIST`) to
    /// disk. Callers still own taking/shutting down the HTTP server.
    fn finalize_and_write(&mut self) -> Result<(), HlsError> {
        let mut s = self.state.lock().expect("HlsPublisher poisoned");
        s.segmenter.finalize_at(Instant::now())?;
        s.finished = true;
        s.segmenter.write_playlist(true)
    }

    /// Like [`Publisher::finish`], but keeps the built-in HTTP server serving
    /// the completed (terminal) playlist and segments until the returned
    /// [`HlsServerHandle`] is dropped or [`HlsServerHandle::shutdown`] is
    /// called.
    ///
    /// This is how a VOD or EVENT stream becomes observable after the stream
    /// ends: the server stays up so clients can request the full playlist and
    /// all segment files.
    ///
    /// Returns [`HlsError::InvalidConfig`] (after writing the terminal
    /// playlist) if it was built without a server.
    #[cfg(feature = "serve")]
    pub fn finish_serving(mut self) -> Result<HlsServerHandle, HlsError> {
        self.finalize_and_write()?;
        let server = self.server.take().ok_or_else(|| {
            HlsError::InvalidConfig("no server: built with no_server(); use finish()".into())
        })?;
        Ok(HlsServerHandle {
            server,
            _state: self.state,
        })
    }
}

/// Keeps the finished playlist and segments served until dropped or
/// [`shutdown`](HlsServerHandle::shutdown) is called.
///
/// Obtained by calling [`HlsPublisher::finish_serving`].
#[cfg(feature = "serve")]
pub struct HlsServerHandle {
    server: crate::http_server::ServerHandle,
    // Keeps the Arc<Mutex<State>> alive so the HTTP server's shared state
    // is not freed while the handle is live.
    _state: Arc<Mutex<State>>,
}

#[cfg(feature = "serve")]
impl HlsServerHandle {
    /// The local socket address the HTTP server is bound to.
    pub fn local_addr(&self) -> std::net::SocketAddr {
        self.server.local_addr()
    }

    /// The HTTP server's counters, from its start under the publisher on.
    pub fn server_stats(&self) -> crate::stats::HlsServerStats {
        self.server.stats()
    }

    /// A reader of [`Self::server_stats`] that outlives this handle: the
    /// same counters [`HlsPublisher::server_stats_handle`] reads.
    #[must_use]
    pub fn server_stats_handle(&self) -> crate::stats::HlsServerStatsHandle {
        self.server.stats_handle()
    }

    /// Stop serving: cancel, then wait up to 2 s for the `tst-hls` thread to
    /// finish. A plain drop cancels and detaches instead; the listener closes a
    /// moment later.
    pub fn shutdown(self) {
        self.server.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HlsMode;
    use std::path::PathBuf;
    use std::time::Duration;

    fn tmpdir(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "hls-pub-test-{}-{}-{}",
            label,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn no_server_ignores_tls_paths() {
        let dir = tmpdir("no-server-tls");
        let cfg = HlsConfig {
            output_dir: dir,
            serve: false,
            tls_cert: Some("/nonexistent.crt".into()),
            tls_key: Some("/nonexistent.key".into()),
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        #[cfg(feature = "serve")]
        assert!(p.local_addr().is_none());
        p.push_ts(&[0x47u8; 376]).unwrap();
        p.finish().unwrap();
    }

    #[test]
    fn push_segments_then_finish_writes_playlist() {
        let dir = tmpdir("ok");
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            bind: "127.0.0.1:0".parse().unwrap(),
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        p.push_ts(&[0x47u8; 376]).unwrap();
        p.cut_segment().unwrap();
        p.push_ts(&[0x47u8; 376]).unwrap();
        p.cut_segment().unwrap();

        let stats = p.stats();
        assert_eq!(stats.segments_written, 2);
        assert_eq!(stats.bytes_written, 752);

        p.finish().unwrap();
        let pl = std::fs::read_to_string(dir.join("playlist.m3u8")).unwrap();
        assert!(pl.contains("#EXTM3U"));
        assert!(pl.contains("segment_00000.ts"));
    }

    /// The `keyframe_driven` signal the mux publisher shell sends on its
    /// first video access unit closes nothing: nothing is written or
    /// counted, and the first segment is then cut by no wall clock, neither
    /// at `segment_duration` nor at the stall guard, which only counts.
    #[test]
    fn keyframe_driven_only_arms_keyframe_driven_segmenting() {
        let dir = tmpdir("intent");
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            bind: "127.0.0.1:0".parse().unwrap(),
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        p.keyframe_driven();
        let (stats, hls) = (p.stats(), p.hls_stats());
        assert_eq!(stats.segments_written, 0);
        assert_eq!(stats.bytes_written, 0);
        assert_eq!(hls.forced_cuts, 0);
        assert!(!dir.join("playlist.m3u8").exists(), "no playlist written");
        assert!(!dir.join("segment_00000.ts").exists(), "no segment opened");

        p.push_ts(&[0x47u8; 376]).unwrap();
        let d = p.segment_duration().unwrap();
        {
            let mut s = p.state.lock().unwrap();
            let now = std::time::Instant::now();
            s.segmenter
                .tick_at(now + d + Duration::from_millis(1))
                .unwrap();
            assert_eq!(s.segmenter.segments_written(), 1, "segment 0 still open");
            assert_eq!(s.segmenter.open_segment_bytes(), 376);
            s.segmenter
                .tick_at(now + 2 * d + Duration::from_millis(1))
                .unwrap();
            assert_eq!(s.segmenter.forced_cuts(), 1, "the stall is counted");
            assert_eq!(s.segmenter.open_segment_bytes(), 376, "still open");
        }
        p.finish().unwrap();
    }

    /// A stream that pushes KLV before its first video access unit: the
    /// shell's `keyframe_driven` signal arrives after segment 0 is already
    /// open, the wall clock then passes `segment_duration`, and segment 0 is
    /// still not cut on the wall clock. It closes on the shell's cut with
    /// its media duration, holding the KLV prelude and the first GOP.
    #[test]
    fn klv_before_the_first_video_au_keeps_segment_0_on_media_time() {
        let dir = tmpdir("klv-first");
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            bind: "127.0.0.1:0".parse().unwrap(),
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        let d = p.segment_duration().unwrap();
        // KLV (with the PSI the muxer emits alongside it) opens segment 0.
        p.push_ts(&[0x47u8; 376]).unwrap();
        let now = std::time::Instant::now();
        // The first video AU: the shell signals, then pushes the keyframe
        // after the wall clock has passed `segment_duration`.
        p.keyframe_driven();
        {
            let mut s = p.state.lock().unwrap();
            s.segmenter
                .tick_at(now + d + Duration::from_millis(1))
                .unwrap();
            assert_eq!(
                s.segmenter.open_segment_bytes(),
                376,
                "segment 0 is not cut on the wall clock"
            );
        }
        p.push_ts(&[0x47u8; 376]).unwrap();
        // The keyframe `d` of media time after the first video AU.
        p.cut_segment_with_duration(d).unwrap();
        let s = p.state.lock().unwrap();
        let segs = s.segmenter.visible_segments();
        assert_eq!(segs.len(), 1, "one segment: {segs:?}");
        assert_eq!(segs[0].duration, d, "segment 0 carries its media duration");
        assert_eq!(s.segmenter.forced_cuts(), 0);
        drop(s);
        p.finish().unwrap();
    }

    /// An audio-only mux publisher stream never calls the video hook, so
    /// no intent signal reaches the segmenter: its segments are cut on the
    /// wall clock at `segment_duration`, not by the stall guard, and are not
    /// counted as forced.
    #[test]
    fn a_stream_without_video_keeps_the_wall_clock_cut() {
        use tst_core::codec::AudioCodec;
        use tst_core::mpegts::common::Pts90khz;
        use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder};
        let dir = tmpdir("no-video");
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            bind: "127.0.0.1:0".parse().unwrap(),
            ..HlsConfig::default()
        };
        let mux_cfg = {
            let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
            prog.add_audio(0x101, AudioCodec::Aac);
            let mut b = MuxerConfig::builder();
            b.add_program(prog.build());
            b.build().unwrap()
        };
        let shell = tst_pipeline::MuxPublisher::with_config(
            HlsPublisher::with_config(cfg).unwrap(),
            mux_cfg,
        )
        .unwrap();
        for i in 0..10 {
            shell
                .push_audio(&[0xA5; 200], Pts90khz::new(i * 1920))
                .unwrap();
        }
        let p = shell.finish().unwrap();
        let d = p.segment_duration().unwrap();
        {
            let mut s = p.state.lock().unwrap();
            assert!(s.segmenter.open_segment_bytes() > 0, "segment 0 is open");
            let now = std::time::Instant::now();
            s.segmenter
                .tick_at(now + d + Duration::from_millis(1))
                .unwrap();
            assert_eq!(
                s.segmenter.open_segment_bytes(),
                0,
                "cut at segment_duration"
            );
            assert_eq!(
                s.segmenter.forced_cuts(),
                0,
                "a wall-clock cut is not forced"
            );
        }
        assert_eq!(p.hls_stats().forced_cuts, 0);
        Publisher::finish(p).unwrap();
    }

    #[test]
    fn cut_writes_a_live_playlist_before_finish() {
        let dir = tmpdir("live-pl");
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            mode: HlsMode::Event,
            bind: "127.0.0.1:0".parse().unwrap(),
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        p.push_ts(&[0x47u8; 376]).unwrap();
        p.cut_segment().unwrap();
        // An external static server (nginx, a CDN origin) can serve the
        // stream while it runs: the playlist is on disk after the first cut.
        let pl = std::fs::read_to_string(dir.join("playlist.m3u8")).unwrap();
        assert!(pl.contains("segment_00000.ts"));
        assert!(!pl.contains("#EXT-X-ENDLIST"), "not terminal before finish");
        assert_eq!(pl, p.render_playlist(false));

        p.finish().unwrap();
        let pl = std::fs::read_to_string(dir.join("playlist.m3u8")).unwrap();
        assert!(
            pl.contains("#EXT-X-ENDLIST"),
            "finish writes the terminal playlist"
        );
    }

    /// Two absurd media durations add up past `Duration::MAX`; the window
    /// still slides past them.
    #[test]
    fn huge_segment_durations_neither_panic_nor_stop_the_eviction() {
        let cfg = HlsConfig {
            output_dir: tmpdir("huge"),
            serve: false,
            segment_duration: Duration::from_secs(1),
            playlist_window: 3,
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        let second = Duration::from_secs(1);
        for d in [Duration::MAX, Duration::MAX, second, second, second, second] {
            p.push_ts(&[0x47u8; 188]).unwrap();
            p.cut_segment_with_duration(d).unwrap();
        }
        let pl = p.render_playlist(false);
        assert!(pl.contains("#EXT-X-MEDIA-SEQUENCE:3\n"), "{pl}");
        p.finish().unwrap();
    }

    /// The cut fails while it rewrites the playlist; the timeline restarted
    /// all the same.
    #[test]
    fn a_failed_discontinuous_cut_still_marks_the_next_segment() {
        let dir = tmpdir("failed-mark");
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            serve: false,
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        p.push_ts(&[0x47u8; 188]).unwrap();
        let in_the_way = dir.join("playlist.m3u8.tmp");
        std::fs::create_dir(&in_the_way).unwrap();
        p.cut_segment_discontinuous(Duration::from_secs(2))
            .unwrap_err();
        std::fs::remove_dir(&in_the_way).unwrap();
        p.push_ts(&[0x47u8; 188]).unwrap();
        p.cut_segment_with_duration(Duration::from_secs(1)).unwrap();
        let pl = p.render_playlist(false);
        assert!(
            pl.ends_with(
                "#EXTINF:2.000,\nsegment_00000.ts\n\
                 #EXT-X-DISCONTINUITY\n#EXTINF:1.000,\nsegment_00001.ts\n"
            ),
            "{pl}"
        );
        p.finish().unwrap();
    }

    #[test]
    fn unaligned_push_rejected() {
        let dir = tmpdir("unalign");
        let cfg = HlsConfig {
            output_dir: dir,
            bind: "127.0.0.1:0".parse().unwrap(),
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        assert!(matches!(
            p.push_ts(&[0u8; 187]),
            Err(HlsError::UnalignedPushTs { len: 187 })
        ));
    }

    #[cfg(feature = "serve")]
    #[test]
    fn http_serves_playlist_and_segment() {
        let dir = tmpdir("http");
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            bind: "127.0.0.1:0".parse().unwrap(),
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        p.push_ts(&[0x47u8; 376]).unwrap();
        p.cut_segment().unwrap();
        let addr = p.local_addr().unwrap();

        // Blocking HTTP GET using std::net.
        use std::io::{Read, Write};
        let mut sock = std::net::TcpStream::connect(addr).unwrap();
        sock.write_all(b"GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        sock.read_to_string(&mut resp).unwrap();
        assert!(resp.contains("200 OK"));
        assert!(resp.contains("#EXTM3U"));
        assert!(resp.contains("segment_00000.ts"));

        let mut sock = std::net::TcpStream::connect(addr).unwrap();
        sock.write_all(b"GET /segment_00000.ts HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut resp = Vec::new();
        sock.read_to_end(&mut resp).unwrap();
        let s = String::from_utf8_lossy(&resp);
        assert!(s.contains("200 OK"));
        assert!(s.contains("video/mp2t"));

        p.finish().unwrap();
    }

    #[test]
    fn cut_with_duration_sets_media_extinf() {
        let dir = tmpdir("mediadur");
        let cfg = HlsConfig {
            output_dir: dir,
            bind: "127.0.0.1:0".parse().unwrap(),
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        p.push_ts(&[0x47u8; 188]).unwrap();
        p.cut_segment_with_duration(Duration::from_millis(3200))
            .unwrap();
        p.push_ts(&[0x47u8; 188]).unwrap();
        p.cut_segment_with_duration(Duration::from_millis(4100))
            .unwrap();
        let pl = p.render_playlist(false);
        assert!(pl.contains("#EXTINF:3.200,"), "playlist:\n{pl}");
        assert!(pl.contains("#EXTINF:4.100,"), "playlist:\n{pl}");
        p.finish().unwrap();
    }

    #[cfg(feature = "serve")]
    #[test]
    fn basic_auth_rejects_unauthorized() {
        let dir = tmpdir("auth");
        let cfg = HlsConfig {
            output_dir: dir,
            bind: "127.0.0.1:0".parse().unwrap(),
            basic_auth: Some(("alice".into(), "s3cret".into())),
            ..HlsConfig::default()
        };
        let p = HlsPublisher::with_config(cfg).unwrap();
        let addr = p.local_addr().unwrap();

        use std::io::{Read, Write};
        let mut sock = std::net::TcpStream::connect(addr).unwrap();
        sock.write_all(b"GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        sock.read_to_string(&mut resp).unwrap();
        assert!(resp.contains("401 Unauthorized"));
    }

    /// `stats()` is read from counters the push and cut paths keep: it does
    /// not wait for a caller holding the publisher's lock, and it matches
    /// what was pushed.
    #[test]
    fn stats_are_read_without_the_publishers_lock() {
        let cfg = HlsConfig {
            output_dir: tmpdir("stats"),
            serve: false,
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        let before = p.stats();
        assert_eq!(before.segments_written, 0);
        assert!(before.current_segment_age.is_none());
        assert!(before.last_segment_duration.is_none());

        p.push_ts(&[0x47u8; 376]).unwrap();
        p.cut_segment_with_duration(Duration::from_millis(3200))
            .unwrap();
        p.push_ts(&[0x47u8; 188]).unwrap();

        let held = p.state.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| tx.send(p.stats()).unwrap());
            let stats = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("stats() waited for the publisher's lock");
            assert_eq!(stats.segments_written, 2);
            assert_eq!(stats.bytes_written, 564);
            assert_eq!(
                stats.last_segment_duration,
                Some(Duration::from_millis(3200))
            );
            assert!(stats.current_segment_age.is_some());
            drop(held);
        });
        p.cut_segment().unwrap();
        assert!(p.stats().current_segment_age.is_none());
    }

    /// One request on its own connection, read to its end; the status line.
    #[cfg(feature = "serve")]
    fn get_playlist(addr: std::net::SocketAddr) -> String {
        use std::io::{Read, Write};
        let mut sock = std::net::TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        sock.write_all(b"GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        let _ = sock.read_to_string(&mut resp);
        resp.lines().next().unwrap_or_default().to_string()
    }

    #[cfg(feature = "serve")]
    fn serving(label: &str) -> HlsPublisher {
        let cfg = HlsConfig {
            output_dir: tmpdir(label),
            bind: "127.0.0.1:0".parse().unwrap(),
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        HlsPublisher::with_config(cfg).unwrap()
    }

    /// The handle reads the server's counters while another thread holds
    /// the publisher's lock, as a push or a cut does.
    #[cfg(feature = "serve")]
    #[test]
    fn the_server_stats_handle_answers_while_the_publishers_lock_is_held() {
        let p = serving("stats-handle-held");
        let handle = p
            .server_stats_handle()
            .expect("a serving publisher has a handle");
        assert_eq!(get_playlist(p.local_addr().unwrap()), "HTTP/1.1 200 OK");

        let held = p.state.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = {
            let handle = handle.clone();
            std::thread::spawn(move || tx.send(handle.stats()).unwrap())
        };
        let stats = rx.recv_timeout(Duration::from_secs(5));
        drop(held);
        reader.join().unwrap();
        let stats = stats.expect("the handle waited for the publisher's lock");
        assert_eq!(stats.connections_accepted, 1);
        assert_eq!(p.server_stats().unwrap().connections_accepted, 1);
    }

    /// Through a `MuxPublisher`: a cut held inside the publisher (the shell's
    /// own lock held with it) does not hold up the handle, which counts a
    /// request made while the stream is live.
    #[cfg(feature = "serve")]
    #[test]
    fn the_server_stats_handle_answers_while_a_mux_publisher_cut_is_held() {
        use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
        let p = serving("stats-handle-mux");
        let addr = p.local_addr().unwrap();
        let handle = p.server_stats_handle().unwrap();
        let state = p.state.clone();
        let mut program = MuxerProgramConfigBuilder::new(1, 0x100);
        program.add_video(0x101, VideoCodec::H264);
        let mut cfg = MuxerConfig::builder();
        cfg.add_program(program.build());
        let mp = std::sync::Arc::new(
            tst_pipeline::MuxPublisher::with_config(p, cfg.build().unwrap()).unwrap(),
        );
        assert_eq!(get_playlist(addr), "HTTP/1.1 200 OK");

        let held = state.lock().unwrap();
        let cutter = {
            let mp = std::sync::Arc::clone(&mp);
            std::thread::spawn(move || mp.cut_segment().map_err(|e| e.to_string()))
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || tx.send(handle.stats()).unwrap());
        let stats = rx.recv_timeout(Duration::from_secs(5));
        let cut_was_held = !cutter.is_finished();
        drop(held);
        reader.join().unwrap();
        assert_eq!(cutter.join().unwrap(), Ok(()));
        let stats = stats.expect("the handle waited for the held cut");
        assert!(
            cut_was_held,
            "the cut was not held when the handle answered"
        );
        assert_eq!(stats.connections_accepted, 1);
        drop(mp);
    }

    /// The handle taken from the publisher keeps the counts from before
    /// `finish_serving`, counts on with the server after it, and still
    /// answers once the server has shut down.
    #[cfg(feature = "serve")]
    #[test]
    fn the_server_stats_handle_reads_the_same_counters_after_finish_serving() {
        let p = serving("stats-handle-finish");
        let addr = p.local_addr().unwrap();
        let handle = p.server_stats_handle().unwrap();
        assert_eq!(get_playlist(addr), "HTTP/1.1 200 OK");
        let served = p.finish_serving().unwrap();
        assert_eq!(handle.stats().connections_accepted, 1);
        assert_eq!(get_playlist(addr), "HTTP/1.1 200 OK");
        assert_eq!(handle.stats().connections_accepted, 2);
        assert_eq!(served.server_stats().connections_accepted, 2);
        assert_eq!(served.server_stats_handle().stats().connections_accepted, 2);
        served.shutdown();
        assert_eq!(handle.stats().connections_accepted, 2);
    }

    #[cfg(feature = "serve")]
    #[test]
    fn a_publisher_without_a_server_has_no_server_stats_handle() {
        let cfg = HlsConfig {
            output_dir: tmpdir("stats-handle-none"),
            serve: false,
            ..HlsConfig::default()
        };
        let p = HlsPublisher::with_config(cfg).unwrap();
        assert!(p.server_stats_handle().is_none());
        assert!(p.server_stats().is_none());
    }

    /// One keep-alive connection: each request on it is answered 500 while the
    /// publisher's lock is poisoned, for the playlist and a segment alike.
    #[cfg(feature = "serve")]
    #[test]
    fn a_poisoned_publisher_answers_500() {
        use std::io::{Read, Write};
        let cfg = HlsConfig {
            output_dir: tmpdir("poisoned"),
            bind: "127.0.0.1:0".parse().unwrap(),
            ..HlsConfig::default()
        };
        let p = HlsPublisher::with_config(cfg).unwrap();
        let state = p.state.clone();
        let _ = std::thread::spawn(move || {
            let _held = state.lock().unwrap();
            panic!("poison the publisher's lock");
        })
        .join();
        assert!(p.state.is_poisoned());

        let mut sock = std::net::TcpStream::connect(p.local_addr().unwrap()).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        for path in ["/playlist.m3u8", "/seg-0.ts", "/playlist.m3u8"] {
            let req = format!("GET {path} HTTP/1.1\r\nHost: t\r\n\r\n");
            sock.write_all(req.as_bytes()).unwrap();
            let mut buf = [0u8; 512];
            let n = sock.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]);
            assert!(head.starts_with("HTTP/1.1 500 "), "{path}: {head:?}");
        }
    }
}
