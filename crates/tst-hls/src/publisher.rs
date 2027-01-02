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
    /// The `MuxPublisher` shell asks before it pushes (`cut_if_due`).
    asked_before_push: bool,
    /// The clock cuts a muxed stream no earlier than this, as of the last
    /// push. `None`: not known, or no segment is open.
    no_cut_before: Option<Instant>,
    /// The time a test scripts, read in place of the clock.
    #[cfg(test)]
    scripted_now: Option<Arc<Mutex<Instant>>>,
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
        // Last, when nothing can refuse the build any more. The server may
        // answer already, but it names and serves only what this publisher
        // has written.
        state
            .lock()
            .expect("HlsPublisher poisoned")
            .segmenter
            .purge_stale();

        Ok(Self {
            state,
            live,
            #[cfg(feature = "serve")]
            server,
            asked_before_push: false,
            no_cut_before: None,
            #[cfg(test)]
            scripted_now: None,
        })
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = &self.scripted_now {
            return *now.lock().unwrap();
        }
        Instant::now()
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
            held_durations: s.segmenter.held_durations(),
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

impl HlsPublisher {
    fn push(&mut self, ts_bytes: &[u8], muxed: bool) -> Result<(), HlsError> {
        if !ts_bytes.len().is_multiple_of(188) {
            return Err(HlsError::UnalignedPushTs {
                len: ts_bytes.len(),
            });
        }
        let mut s = self.state.lock().expect("HlsPublisher poisoned");
        let now = self.now();
        s.segmenter.set_muxed(muxed);
        // A shell that asks before it muxes has had its answer: a cut here
        // would begin a segment without PAT and PMT.
        self.asked_before_push &= muxed;
        if !self.asked_before_push {
            s.segmenter.tick_at(now)?;
        }
        // The time a cut spent on the disk is not the next segment's.
        let now = if s.segmenter.has_open_segment() {
            now
        } else {
            self.now()
        };
        self.no_cut_before = None;
        s.segmenter.push_ts_at(ts_bytes, now)?;
        self.no_cut_before = s.segmenter.no_cut_before();
        self.live.add_bytes(ts_bytes.len() as u64);
        Ok(())
    }
}

impl Publisher for HlsPublisher {
    type Error = HlsError;

    fn push_ts(&mut self, ts_bytes: &[u8]) -> Result<(), HlsError> {
        self.push(ts_bytes, false)
    }

    /// Bytes of the shell's own muxer: without video, a segment is cut one
    /// push early when the next would find it too long to list truly.
    fn push_muxed_ts(&mut self, ts_bytes: &[u8]) -> Result<(), HlsError> {
        self.push(ts_bytes, true)
    }

    /// Takes the publisher's lock only when a cut may be due.
    fn cut_if_due(&mut self) -> Result<bool, HlsError> {
        self.asked_before_push = true;
        let now = self.now();
        if self.no_cut_before.is_some_and(|at| now < at) {
            return Ok(false);
        }
        let mut s = self.state.lock().expect("HlsPublisher poisoned");
        s.segmenter.set_muxed(true);
        s.segmenter.tick_at(now)
    }

    fn cut_segment(&mut self) -> Result<(), HlsError> {
        let mut s = self.state.lock().expect("HlsPublisher poisoned");
        s.segmenter.note_explicit_cut();
        s.segmenter.cut_at(Some(Duration::ZERO), self.now())
    }

    fn cut_segment_with_duration(&mut self, media_duration: Duration) -> Result<(), HlsError> {
        let mut s = self.state.lock().expect("HlsPublisher poisoned");
        s.segmenter.note_explicit_cut();
        s.segmenter.cut_at(Some(media_duration), self.now())
    }

    fn cut_segment_discontinuous(&mut self, media_duration: Duration) -> Result<(), HlsError> {
        let mut s = self.state.lock().expect("HlsPublisher poisoned");
        s.segmenter.note_explicit_cut();
        // Before the cut: when that fails, the next segment is still marked.
        s.segmenter.mark_discontinuity();
        s.segmenter.cut_at(Some(media_duration), self.now())
    }

    /// The configured segment duration: `#EXT-X-TARGETDURATION` is its
    /// ceiling, so no segment may run past it.
    fn segment_duration(&self) -> Option<Duration> {
        let s = self.state.lock().expect("HlsPublisher poisoned");
        Some(s.segmenter.segment_duration())
    }

    /// A video access unit arrives: the shell's explicit cuts drive
    /// segmentation, and the wall-clock cut at `segment_duration` rests until
    /// a target duration has passed without another. Nothing is closed,
    /// written or counted by this call.
    fn keyframe_driven(&mut self) {
        let mut s = self.state.lock().expect("HlsPublisher poisoned");
        s.segmenter.video_au(self.now());
    }

    /// [`HlsStats::forced_cuts`] plus the segments given up because a failed
    /// write could not be undone.
    fn forced_cuts(&self) -> u64 {
        let s = self.state.lock().expect("HlsPublisher poisoned");
        s.segmenter.ended_unasked()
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
        out.current_segment_age = self.live.current_segment_age(self.now());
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
        s.segmenter.finalize_at(self.now())?;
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

    /// A files-only publisher and the clock it reads, for a test to move.
    fn scripted(label: &str, segment: Duration) -> (HlsPublisher, Arc<Mutex<Instant>>) {
        scripted_in(tmpdir(label), segment)
    }

    fn scripted_in(output_dir: PathBuf, segment: Duration) -> (HlsPublisher, Arc<Mutex<Instant>>) {
        let cfg = HlsConfig {
            output_dir,
            serve: false,
            mode: HlsMode::Event,
            segment_duration: segment,
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        let clock = Arc::new(Mutex::new(Instant::now()));
        p.scripted_now = Some(Arc::clone(&clock));
        (p, clock)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// H.264 video and private-data KLV into `p`.
    fn mux_shell(p: HlsPublisher) -> tst_pipeline::MuxPublisher<HlsPublisher> {
        use tst_core::mpegts::mux::{
            KlvStreamType, MuxerConfig, MuxerProgramConfigBuilder, VideoCodec,
        };
        let mut program = MuxerProgramConfigBuilder::new(1, 0x1000);
        program.add_video(0x100, VideoCodec::H264);
        program.add_klv(0x101, KlvStreamType::PrivateData, true);
        let mut config = MuxerConfig::builder();
        config.add_program(program.build());
        tst_pipeline::MuxPublisher::with_config(p, config.build().unwrap()).unwrap()
    }

    const KLV: [u8; 18] = [
        0x06, 0x0E, 0x2B, 0x34, 0x02, 0x0B, 0x01, 0x01, 0x0E, 0x01, 0x03, 0x01, 0x01, 0x00, 0x00,
        0x00, 0x01, 0x00,
    ];

    /// The listed lengths, in milliseconds.
    fn listed(state: &Arc<Mutex<State>>) -> Vec<u64> {
        let s = state.lock().unwrap();
        let segments = s.segmenter.visible_segments().iter();
        segments.map(|s| s.duration.as_millis() as u64).collect()
    }

    /// Metadata alone through the shell, with and without a cut of the
    /// caller's at 1 s: every segment is listed with the time it was open, and
    /// none counts as forced.
    #[test]
    fn a_callers_cut_leaves_a_muxed_stream_without_video_on_the_clock() {
        use tst_core::mpegts::common::Pts90khz;
        for every in [100, 700, 1500] {
            for caller_cuts in [false, true] {
                let (p, clock) = scripted("caller-cut", ms(2000));
                let state = Arc::clone(&p.state);
                let shell = mux_shell(p);
                let t0 = *clock.lock().unwrap();
                let (mut opened, mut open_for) = (None, Vec::new());
                for at in (0..=20_000).step_by(every) {
                    let at = at as u64;
                    if caller_cuts && open_for.is_empty() && at > 1000 {
                        *clock.lock().unwrap() = t0 + ms(1000);
                        shell.cut_segment().unwrap();
                        open_for.push(1000 - opened.take().unwrap());
                    }
                    *clock.lock().unwrap() = t0 + ms(at);
                    let before = listed(&state).len();
                    shell
                        .push_klv(&KLV, Pts90khz::from_millis(at as i64), 0)
                        .unwrap();
                    if listed(&state).len() > before {
                        open_for.push(at - opened.take().unwrap());
                    }
                    opened.get_or_insert(at);
                }
                let what = format!("every {every} ms, caller cuts: {caller_cuts}");
                assert!(open_for.len() > 7, "{what}: {open_for:?}");
                assert_eq!(listed(&state), open_for, "{what}");
                let publisher = shell.finish().unwrap();
                assert_eq!(publisher.hls_stats().forced_cuts, 0, "{what}");
            }
        }
    }

    /// Every 100 ms for `total_ms`, one picture (a keyframe every 2 s), which
    /// the muxer refuses while its time is in `refused`, and one KLV unit,
    /// under a 2 s target. Returns what is listed: each segment's length, the
    /// time it was open on the clock, and which ones are marked discontinuous.
    fn with_pictures_refused(
        label: &str,
        total_ms: u64,
        refused: std::ops::Range<u64>,
    ) -> (Vec<u64>, Vec<u64>, Vec<usize>) {
        use tst_core::mpegts::common::Pts90khz;
        let (p, clock) = scripted(label, ms(2000));
        let state = Arc::clone(&p.state);
        let shell = mux_shell(p);
        let t0 = *clock.lock().unwrap();
        let (mut opened, mut open_for) = (None, Vec::new());
        for at in (0..=total_ms).step_by(100) {
            *clock.lock().unwrap() = t0 + ms(at);
            let pts = Pts90khz::from_millis(at as i64);
            let mut closed = |opens: bool| {
                if listed(&state).len() > open_for.len() {
                    open_for.push(at - opened.take().unwrap());
                }
                if opens {
                    opened.get_or_insert(at);
                }
            };
            let accepted = !refused.contains(&at);
            let nal: &[u8] = if accepted {
                &[0, 0, 0, 1, 0x65, 0x88, 0x84, 0]
            } else {
                &[0xAB; 64]
            };
            let pushed = shell.push_video(nal, pts, at % 2000 == 0);
            assert_eq!(pushed.is_ok(), accepted, "{pushed:?}");
            closed(accepted);
            shell.push_klv(&KLV, pts, 0).unwrap();
            closed(true);
        }
        let lengths = listed(&state);
        let marked = {
            let s = state.lock().unwrap();
            let segments = s.segmenter.visible_segments().iter().enumerate();
            segments
                .filter(|(_, s)| s.discontinuity)
                .map(|(i, _)| i)
                .collect()
        };
        shell.finish().unwrap();
        (lengths, open_for, marked)
    }

    /// Pictures that the muxer refuses do not rest the publisher's clock: a
    /// stream of metadata beside them is cut like one without video.
    #[test]
    fn metadata_beside_refused_pictures_alone_is_cut_by_the_clock() {
        let (lengths, open_for, marked) = with_pictures_refused("all-refused", 60_000, 0..60_001);
        assert_eq!(lengths, [2000; 30]);
        assert_eq!(open_for, lengths);
        assert!(marked.is_empty(), "{marked:?}");
    }

    /// Pictures refused from 3 s to 15 s: the segments go on. The clock cuts
    /// at the target, and the next refused picture answers that cut with one
    /// of its own, 100 ms on; the video that returns stands behind a mark.
    #[test]
    fn a_run_of_refused_pictures_does_not_stop_the_segments() {
        let (lengths, open_for, marked) =
            with_pictures_refused("run-refused", 20_000, 3000..15_000);
        assert_eq!(
            lengths,
            [
                2000, 1700, 2000, 100, 2000, 100, 2000, 100, 2000, 100, 2000, 100, 2400, 2400
            ]
        );
        // The last segment begun without video is open from 14.2 s.
        let mut open = lengths.clone();
        open[12] = 3200;
        assert_eq!(open_for, open);
        assert_eq!(marked, [4, 6, 8, 10, 12]);
    }

    /// The same when no picture is accepted again.
    #[test]
    fn refused_pictures_to_the_end_do_not_stop_the_segments() {
        let (lengths, open_for, _) = with_pictures_refused("rest-refused", 60_000, 3000..60_001);
        assert_eq!(open_for, lengths);
        assert!(lengths.iter().all(|&l| l <= 2000), "{lengths:?}");
        let covered: u64 = lengths.iter().sum();
        assert!(covered >= 58_000, "{covered} ms listed of 60 000");
    }

    /// 30 frames a second, a keyframe every 2 s; the segment is given up at
    /// frame 55. What follows begins a segment of its own: it is not listed
    /// with the media time of the lost one.
    #[test]
    fn a_given_up_segment_does_not_lengthen_the_next_one() {
        use tst_core::mpegts::common::Pts90khz;
        for caller_cuts in [false, true] {
            let (p, clock) = scripted("given-up", ms(2000));
            let state = Arc::clone(&p.state);
            let shell = mux_shell(p);
            let t0 = *clock.lock().unwrap();
            for frame in 0..=120u32 {
                *clock.lock().unwrap() = t0 + Duration::from_secs(1) * frame / 30;
                if frame == 55 {
                    state.lock().unwrap().segmenter.refuse_writes();
                }
                if caller_cuts && frame == 58 {
                    shell.cut_segment().unwrap();
                }
                let pushed = shell.push_video(
                    &[0, 0, 0, 1, 0x65, 0x88, 0x84, 0],
                    Pts90khz::new(i64::from(frame) * 3000),
                    frame % 60 == 0,
                );
                assert_eq!(pushed.is_err(), frame == 55, "frame {frame}");
            }
            // The failed push's bytes, kept by the shell, are a segment alone.
            let want = if caller_cuts {
                // Frames 56 and 57: the span to the last one; then to 120.
                vec![1, 33, 2066]
            } else {
                vec![1, 2133]
            };
            assert_eq!(listed(&state), want, "caller cuts: {caller_cuts}");
            let publisher = shell.finish().unwrap();
            assert_eq!(publisher.hls_stats().forced_cuts, 0, "no cut is counted");
        }
    }

    /// A cut that keeps the disk busy for 700 ms: the next segment is open
    /// from the end of the cut, not from its start.
    #[test]
    fn the_time_a_cut_takes_is_not_the_next_segments() {
        let (mut p, clock) = scripted("slow-cut", ms(2000));
        let t0 = *clock.lock().unwrap();
        let slow = Arc::clone(&clock);
        p.state.lock().unwrap().segmenter.during_cut =
            Some(Box::new(move || *slow.lock().unwrap() += ms(700)));
        for (at, want) in [
            (0, &[][..]),
            (2000, &[2000]),
            (4699, &[2000]),
            (4700, &[2000, 2000]),
        ] {
            *clock.lock().unwrap() = t0 + ms(at);
            p.push_ts(&[0x47; 188]).unwrap();
            assert_eq!(listed(&p.state), want, "at {at} ms");
        }
    }

    /// A shell hands its publisher back and the caller relays into it: the
    /// relay's segments are cut and listed as on a fresh publisher, whatever
    /// went through the shell.
    #[test]
    fn a_relay_on_a_publisher_from_a_shell_is_cut_like_any_relay() {
        use tst_core::mpegts::common::Pts90khz;
        for shell_with in [None, Some("metadata"), Some("video")] {
            let (mut p, clock) = scripted("relay-after", ms(2000));
            if let Some(what) = shell_with {
                let shell = mux_shell(p);
                if what == "video" {
                    shell
                        .push_video(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0], Pts90khz::new(0), true)
                        .unwrap();
                } else {
                    shell.push_klv(&KLV, Pts90khz::new(0), 0).unwrap();
                }
                p = shell.finish().unwrap();
            }
            let before = listed(&p.state).len();
            let t0 = *clock.lock().unwrap();
            for i in 0..=8 {
                *clock.lock().unwrap() = t0 + ms(1500) * i;
                p.push_ts(&[0x47; 188]).unwrap();
            }
            // Open for 3 s each, held to the target.
            assert_eq!(listed(&p.state)[before..], [2000; 4], "{shell_with:?}");
            assert_eq!(p.hls_stats().forced_cuts, 0, "{shell_with:?}");
        }
    }

    /// A cut without a duration lists the time the segment was open; when that
    /// is held to the target, it counts like a stated duration that is. What
    /// the clock or the stream's end closes does not count.
    #[test]
    fn a_cut_past_the_target_is_counted_as_held() {
        use tst_core::mpegts::common::Pts90khz;
        for (open_for, want) in [(2499, 0), (2500, 1)] {
            let (mut p, clock) = scripted("held-cut", ms(2000));
            p.push_ts(&[0x47; 188]).unwrap();
            *clock.lock().unwrap() += ms(open_for);
            p.cut_segment().unwrap();
            assert_eq!(p.hls_stats().held_durations, want, "relay, {open_for} ms");

            let (p, clock) = scripted("held-shell-cut", ms(2000));
            let shell = mux_shell(p);
            shell.push_klv(&KLV, Pts90khz::new(0), 0).unwrap();
            *clock.lock().unwrap() += ms(open_for);
            shell.cut_segment().unwrap();
            let p = shell.finish().unwrap();
            assert_eq!(p.hls_stats().held_durations, want, "shell, {open_for} ms");
        }
        let (mut p, clock) = scripted("held-clock", ms(2000));
        for _ in 0..2 {
            p.push_ts(&[0x47; 188]).unwrap();
            *clock.lock().unwrap() += ms(3000);
        }
        p.finalize_and_write().unwrap();
        assert_eq!(listed(&p.state), [2000, 2000]);
        assert_eq!(p.hls_stats().held_durations, 0);
    }

    /// The segments a scripted stream leaves behind: video at 20 Hz up to
    /// `video_until` and again from 15 s, a keyframe every `key_every`, KLV
    /// every `klv_every` from 0 to 20 s (all in milliseconds; 0: no KLV).
    fn segments_of(
        video_until: u32,
        key_every: u32,
        klv_every: u32,
        caller_cuts: bool,
    ) -> Vec<Vec<u8>> {
        use tst_core::mpegts::common::Pts90khz;
        let dir = tmpdir("segments-of");
        let (p, clock) = scripted_in(dir.clone(), ms(2000));
        let shell = mux_shell(p);
        let t0 = *clock.lock().unwrap();
        for at in (0..=20_000u32).step_by(10) {
            *clock.lock().unwrap() = t0 + ms(at.into());
            let pts = Pts90khz::from_millis(at.into());
            if at % 50 == 0 && (at < video_until || (video_until > 0 && at >= 15_000)) {
                let au = [0, 0, 0, 1, 0x65, 0x88, 0x84, 0];
                shell.push_video(&au, pts, at % key_every == 0).unwrap();
            }
            if caller_cuts && at == 7000 {
                shell.cut_segment().unwrap();
            }
            if klv_every > 0 && at % klv_every == 0 {
                shell.push_klv(&KLV, pts, 0).unwrap();
            }
        }
        let p = shell.finish().unwrap();
        let segments = p.stats().segments_written;
        p.finish().unwrap();
        let file = |seq| std::fs::read(dir.join(format!("segment_{seq:05}.ts"))).unwrap();
        (0..segments).map(file).collect()
    }

    /// RFC 8216 §3.2: a segment holds a PAT and a PMT, and they come first. The
    /// muxer repeats them every 100 ms, so most of the KLV pushes at 30 ms
    /// bring none of their own accord. The rule holds at every cut of a mux
    /// publisher: the clock's with and without video before it, the caller's,
    /// and the ones video makes, on a keyframe or not.
    #[test]
    fn every_segment_of_a_mux_publisher_begins_with_pat_and_pmt() {
        const NEVER: u32 = 0;
        for (what, video_until, key_every, klv_every, caller_cuts, at_least) in [
            ("no video", 0, 1000, 30, false, 9),
            ("no video, sparse", 0, 1000, 1500, false, 9),
            ("no video, longer than the target", 0, 1000, 3000, false, 7),
            ("no video, the caller cuts once", 0, 1000, 30, true, 9),
            ("video stops", 5000, 1000, 30, false, 8),
            ("video stops, the caller cuts once", 5000, 1000, 30, true, 8),
            ("video returns without a keyframe", 5000, 7000, 30, false, 8),
            (
                "video alone, returns without a keyframe",
                5000,
                7000,
                NEVER,
                false,
                5,
            ),
            ("video goes on", 15_000, 1000, 30, false, 10),
            (
                "video goes on, no keyframe in time",
                15_000,
                7000,
                30,
                false,
                8,
            ),
        ] {
            let segments = segments_of(video_until, key_every, klv_every, caller_cuts);
            assert!(segments.len() >= at_least, "{what}: {}", segments.len());
            for (seq, bytes) in segments.iter().enumerate() {
                let pid = |p: &[u8]| u16::from_be_bytes([p[1] & 0x1F, p[2]]);
                let pids: Vec<u16> = bytes.chunks(188).take(2).map(pid).collect();
                assert_eq!(pids, [0, 0x1000], "{what}: segment {seq}");
            }
        }
    }

    /// A cut whose playlist cannot be written fails after it closed the
    /// segment: the one that follows begins with PAT and PMT all the same,
    /// whichever cut it was and whether or not the refused unit comes again.
    #[test]
    fn the_segment_after_a_failed_playlist_write_begins_with_pat_and_pmt() {
        use tst_core::mpegts::common::Pts90khz;
        const AU: [u8; 8] = [0, 0, 0, 1, 0x65, 0x88, 0x84, 0];
        for what in ["the clock's cut", "the caller's cut", "a keyframe's cut"] {
            let dir = tmpdir("tables-after-failed-write");
            let (p, clock) = scripted_in(dir.clone(), ms(2000));
            let shell = mux_shell(p);
            let t0 = *clock.lock().unwrap();
            let klv = |at: u64| {
                *clock.lock().unwrap() = t0 + ms(at);
                shell.push_klv(&KLV, Pts90khz::from_millis(at as i64), 0)
            };
            let video = |at, key| shell.push_video(&AU, Pts90khz::from_millis(at), key);
            let in_the_way = dir.join("playlist.m3u8.tmp");
            let mut failed = 0;
            // The muxer's own tables come every 105 ms, not with the unit after
            // any of the three cuts.
            for at in (0..3010).step_by(35) {
                if at == 1015 {
                    std::fs::create_dir(&in_the_way).unwrap();
                }
                let caller = match what {
                    "the caller's cut" if at == 1085 => shell.cut_segment(),
                    "a keyframe's cut" => video(at as i64, at % 2030 == 0),
                    _ => Ok(()),
                };
                if caller.and_then(|()| klv(at)).is_err() {
                    failed += 1;
                    std::fs::remove_dir(&in_the_way).unwrap();
                }
            }
            assert_eq!(failed, 1, "{what}");
            shell.finish().unwrap().finish().unwrap();
            for seq in 0..2 {
                let ts = std::fs::read(dir.join(format!("segment_{seq:05}.ts"))).unwrap();
                let pid = |p: &[u8]| u16::from_be_bytes([p[1] & 0x1F, p[2]]);
                let pids: Vec<u16> = ts.chunks(188).take(2).map(pid).collect();
                assert_eq!(pids, [0, 0x1000], "{what}: segment {seq}");
            }
        }
    }

    /// While video drives the cuts, asking the clock before each KLV unit
    /// adds no table: the bytes of 20 s of video, alone and with KLV.
    #[test]
    fn a_stream_with_video_carries_no_extra_tables() {
        for (klv_every, want) in [(0, 150_964), (30, 276_360)] {
            let bytes: usize = segments_of(15_000, 1000, klv_every, false)
                .iter()
                .map(Vec::len)
                .sum();
            assert_eq!(bytes, want, "KLV every {klv_every} ms");
        }
    }

    /// Once asked, the clock cuts in the answer and not inside the push that
    /// follows, whose bytes carry no tables; a relay's push cuts again. A
    /// segment a relay left open is judged as the muxed stream's.
    #[test]
    fn a_publisher_that_was_asked_does_not_cut_inside_a_push() {
        let (mut p, clock) = scripted("asked", ms(2000));
        let t0 = *clock.lock().unwrap();
        let set = |at| *clock.lock().unwrap() = t0 + ms(at);
        assert!(!p.cut_if_due().unwrap(), "no segment is open");
        for at in [0, 1900] {
            set(at);
            p.push_muxed_ts(&[0x47; 188]).unwrap();
        }
        set(1999);
        assert!(!p.cut_if_due().unwrap());
        set(2000);
        p.push_muxed_ts(&[0x47; 188]).unwrap();
        assert!(listed(&p.state).is_empty(), "cut inside the push");
        p.push_ts(&[0x47; 188]).unwrap();
        assert_eq!(listed(&p.state), [2000], "a relay is cut by its push");
        // Open since 2000; the next push, 1250 ms on, would overrun.
        set(2700);
        p.push_ts(&[0x47; 188]).unwrap();
        set(3950);
        assert!(p.cut_if_due().unwrap());
    }

    /// The question before every unit does not wait for a reader of the
    /// playlist unless a cut may be due.
    #[test]
    fn asking_for_a_cut_that_is_not_due_takes_no_lock() {
        let (mut p, clock) = scripted("ask", ms(2000));
        p.push_muxed_ts(&[0x47; 188]).unwrap();
        *clock.lock().unwrap() += ms(1000);
        let state = Arc::clone(&p.state);
        let held = state.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let asking = std::thread::spawn(move || {
            tx.send(p.cut_if_due().unwrap()).unwrap();
            p
        });
        let answer = rx.recv_timeout(Duration::from_secs(20));
        drop(held);
        assert_eq!(answer, Ok(false), "it waited for the lock");
        let mut p = asking.join().unwrap();
        *clock.lock().unwrap() += ms(1000);
        assert!(p.cut_if_due().unwrap());
        assert_eq!(listed(&p.state), [2000]);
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

    /// The `keyframe_driven` signal the mux publisher shell sends on each
    /// video access unit closes nothing: nothing is written or counted. The
    /// clock cuts once a target duration has passed without another.
    #[test]
    fn keyframe_driven_only_arms_keyframe_driven_segmenting() {
        let dir = tmpdir("intent");
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            bind: "127.0.0.1:0".parse().unwrap(),
            ..HlsConfig::default()
        };
        let mut p = HlsPublisher::with_config(cfg).unwrap();
        let signalled = std::time::Instant::now();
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
            s.segmenter.tick_at(signalled + d).unwrap();
            assert_eq!(s.segmenter.open_segment_bytes(), 376, "still open");
            assert_eq!(s.segmenter.forced_cuts(), 0);
            let now = std::time::Instant::now();
            s.segmenter.tick_at(now + d).unwrap();
            assert_eq!(s.segmenter.open_segment_bytes(), 0, "cut");
            assert_eq!(s.segmenter.forced_cuts(), 1);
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
            // Segment 0 is older than `d`, the last signal is not.
            s.segmenter.tick_at(now + d).unwrap();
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

    /// The names and bytes of the files in `dir`, in order of name.
    fn files_in(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let name = e.file_name().into_string().unwrap();
                (name, std::fs::read(e.path()).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    /// The address is taken by a publisher that writes to the same directory:
    /// the refused build leaves that publisher's files alone, and its server
    /// still has them to give.
    #[cfg(feature = "serve")]
    #[test]
    fn a_build_whose_bind_is_refused_deletes_nothing() {
        use std::io::{Read, Write};

        let dir = tmpdir("bind-refused");
        let config = |bind| HlsConfig {
            output_dir: dir.clone(),
            bind,
            ..HlsConfig::default()
        };
        let mut first = HlsPublisher::with_config(config("127.0.0.1:0".parse().unwrap())).unwrap();
        first.push_ts(&[0x47u8; 376]).unwrap();
        first.cut_segment().unwrap();
        let addr = first.local_addr().unwrap();
        let before = files_in(&dir);
        let names: Vec<&str> = before.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["playlist.m3u8", "segment_00000.ts"]);

        let refused = HlsPublisher::with_config(config(addr)).err();
        assert!(
            matches!(refused, Some(HlsError::BindFailed(_))),
            "{refused:?}"
        );
        assert_eq!(files_in(&dir), before);

        let mut sock = std::net::TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        sock.write_all(b"GET /segment_00000.ts HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut resp = Vec::new();
        sock.read_to_end(&mut resp).unwrap();
        assert!(resp.starts_with(b"HTTP/1.1 200 OK"), "the first server");
        first.finish().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What an earlier publisher left goes when a build succeeds, with a
    /// server and without one; a file that is not a publisher's stays.
    #[test]
    fn a_build_that_succeeds_empties_the_output_directory() {
        for serve in [false, cfg!(feature = "serve")] {
            let dir = tmpdir(if serve { "stale-served" } else { "stale" });
            std::fs::create_dir_all(&dir).unwrap();
            for name in [
                "segment_00000.ts",
                "segment_00007.ts",
                "playlist.m3u8",
                "playlist.m3u8.tmp",
                "notes.txt",
            ] {
                std::fs::write(dir.join(name), b"stale").unwrap();
            }
            let p = HlsPublisher::with_config(HlsConfig {
                output_dir: dir.clone(),
                bind: "127.0.0.1:0".parse().unwrap(),
                serve,
                ..HlsConfig::default()
            })
            .unwrap();
            assert_eq!(
                files_in(&dir),
                [("notes.txt".to_string(), b"stale".to_vec())],
                "serve: {serve}"
            );
            drop(p);
            let _ = std::fs::remove_dir_all(&dir);
        }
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
