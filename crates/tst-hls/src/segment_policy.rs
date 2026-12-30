//! The segmenter's decisions: when a segment opens and closes, how long it
//! counts, which segments the playlist lists and how long a removed one stays
//! available. Reads no clock and touches no file: every time comes in as
//! `now`, and [`Segmenter`](crate::segmenter::Segmenter) does the I/O.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::config::{HlsConfig, HlsMode};

/// How far above the target duration an `#EXTINF`, written in milliseconds,
/// still rounds down to it.
const ROUNDING_MARGIN: Duration = Duration::from_millis(499);

/// One completed segment on disk.
#[derive(Debug, Clone)]
pub(crate) struct Segment {
    /// Monotonically-increasing sequence number (starts at 0).
    pub seq: u64,
    /// Filename relative to [`HlsConfig::output_dir`].
    pub filename: String,
    /// Media duration when the caller supplied one, else the monotonic time
    /// since the segment was opened; held to the target.
    pub duration: Duration,
    /// `duration` before it was held to the target: how long the segment
    /// plays.
    pub length: Duration,
    /// The segment starts a new timestamp sequence (`#EXT-X-DISCONTINUITY`).
    pub discontinuity: bool,
}

/// The segment being written.
pub(crate) struct OpenSegment {
    pub(crate) seq: u64,
    pub(crate) filename: String,
    pub(crate) opened_at: Instant,
    discontinuity: bool,
}

/// A segment evicted from the live playlist but retained on disk until its
/// RFC 8216 §6.2.2 availability window elapses (so clients mid-download of
/// an older playlist don't get a 404).
pub(crate) struct GraceEntry {
    pub(crate) filename: String,
    pub(crate) removed_at: Instant,
    /// The time the removed segment plays + the time the longest playlist
    /// that referenced it played.
    availability: Duration,
}

pub(crate) struct SegmentPolicy {
    mode: HlsMode,
    segment_duration: Duration,
    /// How long a segment may stay open when a caller cuts by itself and
    /// signals no video.
    max_segment_duration: Duration,
    /// The caller chose `max_segment_duration` and was not yet told that a
    /// stream with video does not use it.
    warn_unused_maximum: bool,
    playlist_window: usize,
    /// Immutable `#EXT-X-TARGETDURATION` (seconds), chosen once at
    /// construction as the ceiling of the configured segment duration.
    /// RFC 8216 §6.2.1 forbids the value from changing once the playlist is
    /// published, and §4.3.3.1 requires every EXTINF (rounded to the nearest
    /// integer) to be ≤ this value — so we ceil the configured cap, never
    /// floor it and never recompute it from observed history.
    target_duration_secs: u64,
    next_seq: u64,
    pub(crate) history: VecDeque<Segment>,
    pub(crate) grace: VecDeque<GraceEntry>,
    pub(crate) current: Option<OpenSegment>,
    /// True once keyframe-driven cutting is armed: by `keyframe_driven` before
    /// any cut, or by the first explicit cut. For a raw relay it switches
    /// [`Self::tick`] from wall-clock segmenting to standing in for cuts that
    /// do not come.
    has_explicit_cuts: bool,
    /// When the last video access unit arrived; `None` when none was signalled.
    last_video_at: Option<Instant>,
    /// When bytes were last pushed, of whatever stream.
    last_push_at: Option<Instant>,
    /// The push being made comes from the shell's muxer, not from a relay.
    muxed: bool,
    /// Segments cut on the clock in place of a cut that did not come: video
    /// stopped, or a relay's caller did not cut in time. Surfaced via
    /// `HlsStats::forced_cuts`.
    pub(crate) forced_cuts: u64,
    /// Segments given up with media in them.
    given_up: u64,
    /// Segments cut on request whose length was held to the target. Surfaced via
    /// `HlsStats::held_durations`.
    pub(crate) held_durations: u64,
    /// The longest time any live playlist published so far played. RFC 8216
    /// §6.2.2 sizes a removed segment's availability by the longest playlist
    /// that contained it, and its segments may play longer than the slot
    /// count times the target: an `#EXTINF` rounds, and a longer one is
    /// listed as the target.
    longest_published: Duration,
    /// The next segment opened starts a new timestamp sequence.
    pending_discontinuity: bool,
    /// Marked segments evicted so far: what keeps the Discontinuity Sequence
    /// Number of every segment still listed (RFC 8216 §6.2.2).
    discontinuity_sequence: u64,
}

impl SegmentPolicy {
    pub(crate) fn new(config: &HlsConfig) -> Self {
        let segment_duration = config.segment_duration;
        let default_maximum = segment_duration.checked_mul(2).unwrap_or(Duration::MAX);
        let max_segment_duration = config.max_segment_duration.unwrap_or(default_maximum);
        // Integer ceil-of-seconds: the target is a conformance-critical value
        // (RFC 8216 §4.3.3.1/§6.2.1), so compute it exactly without f64 rounding
        // — `subsec_nanos() > 0` rounds a fractional duration up.
        let target_duration_secs =
            (segment_duration.as_secs() + u64::from(segment_duration.subsec_nanos() > 0)).max(1);
        Self {
            mode: config.mode,
            segment_duration,
            max_segment_duration,
            warn_unused_maximum: max_segment_duration != default_maximum,
            playlist_window: config.playlist_window,
            target_duration_secs,
            next_seq: 0,
            history: VecDeque::new(),
            grace: VecDeque::new(),
            current: None,
            has_explicit_cuts: false,
            last_video_at: None,
            last_push_at: None,
            muxed: false,
            forced_cuts: 0,
            given_up: 0,
            held_durations: 0,
            longest_published: Duration::ZERO,
            pending_discontinuity: false,
            discontinuity_sequence: 0,
        }
    }

    pub(crate) fn mode(&self) -> HlsMode {
        self.mode
    }

    /// The configured segment duration (immutable after construction).
    pub(crate) fn segment_duration(&self) -> Duration {
        self.segment_duration
    }

    /// See the field: constant for the life of the publisher.
    pub(crate) fn target_duration_secs(&self) -> u64 {
        self.target_duration_secs
    }

    /// Sequence numbers allocated so far, the open segment's included; also
    /// the number the next segment gets.
    pub(crate) fn allocated(&self) -> u64 {
        self.next_seq
    }

    /// See the `has_explicit_cuts` field.
    pub(crate) fn note_explicit_cut(&mut self) {
        self.has_explicit_cuts = true;
    }

    /// A video access unit arrives at `now`: its shell cuts in media time.
    pub(crate) fn video_au(&mut self, now: Instant) {
        self.has_explicit_cuts = true;
        self.last_video_at = Some(now);
        // Only here is it known that there is video.
        if std::mem::take(&mut self.warn_unused_maximum) {
            tracing::warn!(
                max_segment_ms = self.max_segment_duration.as_millis() as u64,
                "max_segment_duration has no effect on a MuxPublisher; it bounds only a raw relay \
                 whose caller cuts by itself"
            );
        }
    }

    /// See the `muxed` field. A shell that hands its publisher back to a relay
    /// takes its video and its cuts with it: the relay's stream has had
    /// neither.
    pub(crate) fn set_muxed(&mut self, muxed: bool) {
        if self.muxed && !muxed {
            self.last_video_at = None;
            self.has_explicit_cuts = false;
        }
        self.muxed = muxed;
    }

    /// Bytes pushed at `now` are in the open segment.
    pub(crate) fn pushed(&mut self, now: Instant) {
        self.last_push_at = Some(now);
    }

    /// The next segment opened starts a new timestamp sequence.
    pub(crate) fn mark_discontinuity(&mut self) {
        self.pending_discontinuity = true;
    }

    /// `#EXT-X-DISCONTINUITY-SEQUENCE` of a LIVE playlist.
    pub(crate) fn discontinuity_sequence(&self) -> u64 {
        self.discontinuity_sequence
    }

    /// The next segment's file exists: the segment is open from `now` and has
    /// used up its number. A playlist numbers its segments by position (RFC
    /// 8216 §6.2.2), so a number no listed segment has would shift the rest.
    pub(crate) fn opened(&mut self, filename: String, now: Instant) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.current = Some(OpenSegment {
            seq,
            filename,
            opened_at: now,
            discontinuity: std::mem::take(&mut self.pending_discontinuity),
        });
    }

    /// The open segment's file is gone: its number goes to the next segment,
    /// which keeps the mark and gets one if the file held media (`media_lost`).
    pub(crate) fn abandoned(&mut self, media_lost: bool) {
        if let Some(open) = self.current.take() {
            self.next_seq = open.seq;
            self.pending_discontinuity |= open.discontinuity || media_lost;
            self.given_up += u64::from(media_lost);
        }
    }

    /// How often the segment that a caller's last cut began has ended without
    /// the caller: cut in place of a missing cut, or given up.
    pub(crate) fn ended_unasked(&self) -> u64 {
        self.forced_cuts + self.given_up
    }

    /// Whether the open segment must be cut at `now`; a cut in place of one
    /// that did not come is counted here.
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        let Some(open) = self.current.as_ref() else {
            return false;
        };
        let elapsed = now.duration_since(open.opened_at);
        // The next push, as far off as the last, would find the segment too
        // long to list truly: the shell's own prediction for video.
        let interval = self
            .last_push_at
            .map_or(Duration::ZERO, |last| now.duration_since(last));
        let next = elapsed.saturating_add(interval);
        let clock_cut = elapsed >= self.segment_duration || self.held(next) != next;
        let (due, forced) = match self.last_video_at {
            // The `MuxPublisher` shell owns the cuts while video arrives (with
            // PSI, before a segment passes `segment_duration` of media time).
            // Without video for a whole target duration none will come, and
            // metadata or audio alone is cut like a stream without video.
            Some(at) => {
                let missing = now.duration_since(at);
                let due = missing >= Duration::from_secs(self.target_duration_secs) && clock_cut;
                (due, due)
            }
            // A muxed stream that has had no video: the clock cuts, whether
            // or not the caller cuts as well.
            None if self.muxed => (clock_cut, false),
            // A raw relay whose caller cuts by itself.
            None if self.has_explicit_cuts => {
                let due = elapsed >= self.max_segment_duration;
                (due, due)
            }
            // A raw relay that leaves the cuts to the clock. No keyframe is
            // known, and its timing is left alone: no cut comes early.
            None => (elapsed >= self.segment_duration, false),
        };
        self.forced_cuts += u64::from(forced);
        due
    }

    /// A time before which [`Self::tick`] cuts no muxed stream unless a push
    /// comes first; `None` when no segment is open. Never later than the
    /// first cut `tick` would make, so asking it from then on misses none.
    pub(crate) fn no_cut_before(&self) -> Option<Instant> {
        let opened = self.current.as_ref()?.opened_at;
        // `tick` predicts `(now - opened) + (now - last push)`, which passes
        // the longest length listed truly half-way between these two.
        let target = Duration::from_secs(self.target_duration_secs);
        let last = self.last_push_at?.saturating_duration_since(opened);
        let overruns = (target.saturating_add(ROUNDING_MARGIN).saturating_add(last)) / 2;
        let by_clock = opened.checked_add(overruns.min(self.segment_duration))?;
        match self.last_video_at {
            Some(at) => Some(by_clock.max(at.checked_add(target)?)),
            None => Some(by_clock),
        }
    }

    /// Take the open segment out to close it; `None` when none is open. It is
    /// listed once [`Self::closed`] gets it back.
    pub(crate) fn begin_close(&mut self) -> Option<OpenSegment> {
        self.current.take()
    }

    /// `open`'s file is complete at `now`: list the segment, and in LIVE mode
    /// move what no longer fits the playlist to the grace queue. Returns the
    /// segment's duration: `media_duration`, or the elapsed time when there is
    /// none or it is zero (a degenerate single-AU segment), at least 1 ms so
    /// `#EXTINF` never reads zero. Either is held to the target. `None` is a
    /// cut nobody asked for: the clock's, or the stream's end; the others count
    /// in `held_durations`.
    pub(crate) fn closed(
        &mut self,
        open: OpenSegment,
        media_duration: Option<Duration>,
        now: Instant,
    ) -> Duration {
        let length = media_duration.filter(|d| !d.is_zero()).unwrap_or_else(|| {
            let elapsed = now.duration_since(open.opened_at);
            elapsed.max(Duration::from_millis(1))
        });
        let duration = self.held(length);
        if media_duration.is_some() && duration != length {
            self.note_held_duration(length);
        }
        self.history.push_back(Segment {
            seq: open.seq,
            filename: open.filename,
            duration,
            length,
            discontinuity: open.discontinuity,
        });
        if matches!(self.mode, HlsMode::Live) {
            self.evict(now);
        }
        duration
    }

    /// `duration`, or the target when it would round above it, which RFC 8216
    /// §4.3.3.1 forbids an `#EXTINF`.
    fn held(&self, duration: Duration) -> Duration {
        let target = Duration::from_secs(self.target_duration_secs);
        if duration > target.saturating_add(ROUNDING_MARGIN) {
            target
        } else {
            duration
        }
    }

    fn note_held_duration(&mut self, length: Duration) {
        self.held_durations += 1;
        let segment_ms = length.as_millis() as u64;
        let target_secs = self.target_duration_secs;
        if self.held_durations == 1 {
            tracing::warn!(
                segment_ms,
                target_secs,
                "segment cut later than the target duration; the playlist lists the target \
                 (further such cuts log at debug)"
            );
        } else {
            tracing::debug!(
                segment_ms,
                target_secs,
                "segment duration held to the target"
            );
        }
    }

    fn evict(&mut self, now: Instant) {
        let target = Duration::from_secs(self.target_duration_secs);
        // RFC 8216 §6.2.2: never let the live playlist fall below 3× target.
        // `playlist_window`/`segment_duration` are caller-controlled (settable
        // via URL), so use clamped/checked arithmetic: an absurd value must
        // neither truncate the retention window (early grace deletion → 404)
        // nor overflow `Duration` (debug panic).
        let min_duration = target.checked_mul(3).unwrap_or(Duration::MAX);
        // The longest playlist that referenced an evicted segment: the time
        // it played, floored at the full window at target duration.
        let window_u32 = u32::try_from(self.playlist_window).unwrap_or(u32::MAX);
        let window_floor = target.checked_mul(window_u32).unwrap_or(Duration::MAX);

        let longest_playlist = self.longest_published.max(window_floor);
        while self.history.len() > self.playlist_window {
            // Stop if evicting the oldest would drop the playlist below 3×
            // target (this is what makes eviction duration-aware, not count-
            // only).
            if self.listed_from(1) < min_duration {
                break;
            }
            if let Some(evict) = self.history.pop_front() {
                self.discontinuity_sequence += u64::from(evict.discontinuity);
                self.grace.push_back(GraceEntry {
                    filename: evict.filename,
                    removed_at: now,
                    availability: evict.length.saturating_add(longest_playlist),
                });
            }
        }
        // The playlist about to be published; later evictions must outlive it.
        let plays = self
            .history
            .iter()
            .map(|s| s.length)
            .fold(Duration::ZERO, Duration::saturating_add);
        self.longest_published = self.longest_published.max(plays);
    }

    /// The listed duration of the listed segments but the oldest `skip`.
    /// Summed anew each time: a total held at `Duration::MAX` cannot be
    /// subtracted from.
    fn listed_from(&self, skip: usize) -> Duration {
        self.history
            .iter()
            .skip(skip)
            .fold(Duration::ZERO, |sum, s| sum.saturating_add(s.duration))
    }

    /// Take the oldest removed segment whose RFC 8216 §6.2.2 availability
    /// window (the time it plays + the time the longest playlist that
    /// referenced it played) has elapsed at `now`, and return the name of the
    /// file to delete.
    pub(crate) fn next_expired(&mut self, now: Instant) -> Option<String> {
        let front = self.grace.front()?;
        if now.duration_since(front.removed_at) < front.availability {
            return None;
        }
        self.grace.pop_front().map(|entry| entry.filename)
    }

    /// Whether `name` is a segment still available: listed, or removed and in
    /// its availability window.
    #[cfg(feature = "serve")]
    pub(crate) fn is_available(&self, name: &str) -> bool {
        self.history.iter().any(|s| s.filename == name)
            || self.grace.iter().any(|g| g.filename == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(mode: HlsMode, segment_ms: u64, window: usize) -> SegmentPolicy {
        SegmentPolicy::new(&HlsConfig {
            mode,
            segment_duration: Duration::from_millis(segment_ms),
            playlist_window: window,
            ..HlsConfig::default()
        })
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn open(p: &mut SegmentPolicy, now: Instant) -> u64 {
        let seq = p.allocated();
        p.opened(format!("{seq}"), now);
        seq
    }

    fn close(p: &mut SegmentPolicy, media: Option<Duration>, now: Instant) -> Duration {
        let open = p.begin_close().expect("a segment is open");
        p.closed(open, media, now)
    }

    fn listed(p: &SegmentPolicy) -> Vec<u64> {
        p.history.iter().map(|s| s.seq).collect()
    }

    #[test]
    fn a_relayed_segment_is_cut_at_the_segment_duration() {
        let t0 = Instant::now();
        let mut p = policy(HlsMode::Event, 2000, 6);
        assert!(!p.tick(t0 + ms(9000)), "nothing is open");
        open(&mut p, t0 + ms(100));
        for (at, cut) in [(100, false), (2099, false), (2100, true), (9000, true)] {
            assert_eq!(p.tick(t0 + ms(at)), cut, "at {at} ms");
        }
        assert_eq!(p.forced_cuts, 0);
    }

    /// The caller cuts and signals no video: only the maximum segment
    /// duration bounds the segment on the clock.
    #[test]
    fn a_callers_own_cuts_are_backed_by_the_maximum_segment_duration() {
        let t0 = Instant::now();
        for (cap, cut_at) in [(None, 4000), (Some(ms(2500)), 2500)] {
            let mut p = SegmentPolicy::new(&HlsConfig {
                segment_duration: ms(2000),
                max_segment_duration: cap,
                ..HlsConfig::default()
            });
            p.note_explicit_cut();
            open(&mut p, t0);
            assert!(!p.tick(t0 + ms(2000)), "{cap:?}: the segment duration");
            assert!(!p.tick(t0 + ms(cut_at - 1)), "{cap:?}: before the cap");
            assert_eq!(p.forced_cuts, 0);
            assert!(p.tick(t0 + ms(cut_at)), "{cap:?}: at the cap");
            assert_eq!(p.forced_cuts, 1);
        }
    }

    /// Video from 0 to `video_until`, a unit every 50 ms, and a metadata push
    /// every `metadata_every` until 12 s, under a 2 s target: when each cut on
    /// the clock came, and the duration its segment is listed with.
    fn clock_cuts(video_until: u64, metadata_every: u64) -> Vec<(u64, u64)> {
        let t0 = Instant::now();
        let mut p = policy(HlsMode::Event, 2000, 6);
        p.video_au(t0);
        open(&mut p, t0);
        let mut cuts = Vec::new();
        for at in (50..=12_000).step_by(50) {
            let now = t0 + ms(at);
            let video = at <= video_until;
            if video {
                p.video_au(now);
            }
            if (video || at % metadata_every == 0) && p.tick(now) {
                let listed = close(&mut p, None, now);
                cuts.push((at, u64::try_from(listed.as_millis()).unwrap()));
                open(&mut p, now);
            }
        }
        assert_eq!(p.forced_cuts, cuts.len() as u64);
        cuts
    }

    #[test]
    fn without_video_for_a_target_duration_the_clock_cuts() {
        for (video_until, metadata_every, want) in [
            // Metadata at 10 Hz: the first cut one target after the last video.
            (900, 100, &[(2900, 2000), (4900, 2000), (6900, 2000)][..]),
            // The same with little video: the true length still rounds to 2.
            (300, 100, &[(2300, 2300), (4300, 2000), (6300, 2000)]),
            // 1 Hz: the first push at or after that moment.
            (900, 1000, &[(3000, 2000), (5000, 2000), (7000, 2000)]),
            // One push every 3 s: each segment is 3 s long and held to 2 s.
            (900, 3000, &[(3000, 2000), (6000, 2000), (9000, 2000)]),
        ] {
            let cuts = clock_cuts(video_until, metadata_every);
            assert_eq!(
                cuts[..3],
                *want,
                "video until {video_until} ms, metadata every {metadata_every} ms"
            );
        }
    }

    /// `no_cut_before` never lies after the first cut `tick` makes, and at most
    /// a millisecond before it: metadata alone and after video, at intervals
    /// below and above the target.
    #[test]
    fn no_cut_is_due_before_the_time_stated() {
        for segment_ms in [500, 1500, 2000, 2400] {
            for (since_open, since_video) in [
                (0, None),
                (300, None),
                (1900, None),
                (300, Some(250)),
                (2900, Some(1700)),
            ] {
                let t0 = Instant::now();
                let mut p = policy(HlsMode::Event, segment_ms, 6);
                p.set_muxed(true);
                assert_eq!(p.no_cut_before(), None, "no segment is open");
                open(&mut p, t0);
                if let Some(at) = since_video {
                    p.video_au(t0 + ms(at));
                }
                p.pushed(t0 + ms(since_open));
                let stated = p.no_cut_before().unwrap();
                let first = (since_open..20_000)
                    .find(|at| p.tick(t0 + ms(*at)))
                    .unwrap();
                let first = t0 + ms(first);
                let what = format!("{segment_ms} ms, pushed {since_open}, video {since_video:?}");
                assert!(stated <= first, "{what}");
                let due_at_once = first == t0 + ms(since_open);
                assert!(
                    due_at_once || first - stated <= ms(1),
                    "{what}: {:?}",
                    first - stated
                );
            }
        }
    }

    /// The clock waits for a whole target without video, which is longer than
    /// the segment duration when that is not in whole seconds.
    #[test]
    fn the_clock_waits_for_the_target_not_for_the_segment_duration() {
        let t0 = Instant::now();
        let mut p = policy(HlsMode::Event, 1500, 6);
        open(&mut p, t0);
        p.video_au(t0 + ms(900));
        for at in (1000..2900).step_by(100) {
            assert!(!p.tick(t0 + ms(at)), "at {at} ms");
            p.pushed(t0 + ms(at));
        }
        assert!(p.tick(t0 + ms(2900)), "2 s after the last access unit");
    }

    /// While video arrives the shell owns every cut, however old the segment.
    #[test]
    fn a_long_gop_is_not_cut_on_the_clock() {
        assert_eq!(clock_cuts(12_000, 100), []);
    }

    #[test]
    fn returning_video_stops_the_clock_cuts() {
        let t0 = Instant::now();
        let mut p = policy(HlsMode::Event, 2000, 6);
        p.video_au(t0);
        open(&mut p, t0);
        assert!(!p.tick(t0 + ms(1999)));
        assert!(p.tick(t0 + ms(2000)), "a target duration without video");
        close(&mut p, None, t0 + ms(2000));
        open(&mut p, t0 + ms(2000));
        p.video_au(t0 + ms(3000));
        assert!(!p.tick(t0 + ms(4999)), "older than the segment duration");
        assert!(p.tick(t0 + ms(5000)), "video is missing again");
    }

    /// RFC 8216 §4.3.3.1: `#EXTINF` rounds to at most the target.
    #[test]
    fn a_duration_read_off_the_clock_is_held_to_the_target() {
        let t0 = Instant::now();
        for (open_for, listed) in [
            (0, 1),
            (1999, 1999),
            (2001, 2001),
            (2499, 2499),
            (2500, 2000),
            (9000, 2000),
        ] {
            let mut p = policy(HlsMode::Event, 2000, 6);
            for media in [None, Some(Duration::ZERO)] {
                open(&mut p, t0);
                let got = close(&mut p, media, t0 + ms(open_for));
                assert_eq!(got, ms(listed), "{media:?}, open for {open_for} ms");
            }
        }
    }

    #[test]
    fn a_segments_duration_is_the_media_time_or_else_the_time_it_was_open() {
        let t0 = Instant::now();
        let mut p = policy(HlsMode::Event, 2000, 6);
        for (media, listed) in [
            (Some(ms(1500)), ms(1500)),
            (Some(Duration::ZERO), ms(700)),
            (None, ms(700)),
        ] {
            open(&mut p, t0);
            assert_eq!(close(&mut p, media, t0 + ms(700)), listed, "{media:?}");
            assert_eq!(p.history.back().unwrap().duration, listed, "{media:?}");
        }
    }

    #[test]
    fn a_sequence_number_is_used_up_only_when_its_segment_opens() {
        let t0 = Instant::now();
        let mut p = policy(HlsMode::Event, 2000, 6);
        assert_eq!(p.allocated(), 0);
        assert!(!p.tick(t0 + ms(9000)), "an unopened segment has no age");
        assert!(p.begin_close().is_none());
        assert_eq!(open(&mut p, t0), 0);
        assert_eq!(p.allocated(), 1);
        close(&mut p, None, t0 + ms(1));
        assert_eq!(listed(&p), [0]);
    }

    #[test]
    fn live_evicts_past_the_window_while_three_targets_stay_listed() {
        let t0 = Instant::now();
        // (each segment's length, what is listed after six): three targets are 6 s.
        for (length, want) in [(2000, vec![3, 4, 5]), (1500, vec![2, 3, 4, 5])] {
            let mut p = policy(HlsMode::Live, 2000, 3);
            for _ in 0..6 {
                open(&mut p, t0);
                close(&mut p, Some(ms(length)), t0);
            }
            assert_eq!(listed(&p), want, "{length} ms segments");
            assert_eq!(p.grace.len(), 6 - want.len());
        }
    }

    /// Two absurd durations, under a target as absurd, add up past
    /// `Duration::MAX`; the window still slides past them.
    #[test]
    fn huge_segment_durations_neither_panic_nor_stop_the_eviction() {
        let t0 = Instant::now();
        let mut p = SegmentPolicy::new(&HlsConfig {
            segment_duration: Duration::from_secs(u64::MAX),
            playlist_window: 3,
            ..HlsConfig::default()
        });
        for _ in 0..6 {
            open(&mut p, t0);
            close(&mut p, Some(Duration::MAX), t0);
        }
        assert_eq!(listed(&p), [3, 4, 5]);
    }

    /// The first held duration warns, the next ones log below that.
    #[tracing_test::traced_test]
    #[test]
    fn a_callers_duration_above_the_target_is_held_and_warned_of_once() {
        let t0 = Instant::now();
        let mut p = policy(HlsMode::Event, 2000, 6);
        for (given, listed, held) in [(2499, 2499, 0), (2500, 2000, 1), (60_000, 2000, 2)] {
            open(&mut p, t0);
            assert_eq!(close(&mut p, Some(ms(given)), t0), ms(listed));
            assert_eq!(p.held_durations, held, "{given} ms");
        }
        logs_assert(
            |lines: &[&str]| match lines.iter().filter(|l| l.contains(" WARN ")).count() {
                1 => Ok(()),
                n => Err(format!("{n} warnings: {lines:?}")),
            },
        );
    }

    /// Video signalled twice; only the first warns, and only when the value
    /// would have changed something without video.
    #[tracing_test::traced_test]
    #[test]
    fn a_maximum_that_video_leaves_unused_is_warned_of_once() {
        let t0 = Instant::now();
        let mut warned = 0;
        for (max, warns) in [(None, 0), (Some(4000), 0), (Some(5000), 1), (Some(2000), 1)] {
            let mut p = SegmentPolicy::new(&HlsConfig {
                segment_duration: ms(2000),
                max_segment_duration: max.map(ms),
                ..HlsConfig::default()
            });
            let count = |lines: &[&str]| {
                lines
                    .iter()
                    .filter(|l| l.contains(" WARN ") && l.contains("max_segment_duration"))
                    .count()
            };
            let expect = |n: usize, what: &str| {
                logs_assert(|lines: &[&str]| match count(lines) {
                    got if got == n => Ok(()),
                    got => Err(format!("{max:?}, {what}: {got} warnings, not {n}")),
                });
            };
            p.note_explicit_cut();
            expect(warned, "before video");
            p.video_au(t0);
            p.video_au(t0 + ms(40));
            warned += warns;
            expect(warned, "with video");
        }
    }

    #[test]
    fn event_and_vod_never_evict() {
        let t0 = Instant::now();
        for mode in [HlsMode::Event, HlsMode::Vod] {
            let mut p = policy(mode, 2000, 3);
            for _ in 0..20 {
                open(&mut p, t0);
                close(&mut p, Some(ms(2000)), t0);
            }
            assert_eq!(p.history.len(), 20, "{mode:?}");
            assert_eq!(p.next_expired(t0 + ms(3_600_000)), None, "{mode:?}");
        }
    }

    #[test]
    fn a_removed_segment_expires_after_its_length_and_the_longest_playlist() {
        let t0 = Instant::now();
        let mut p = policy(HlsMode::Live, 2000, 3);
        for i in 0..5 {
            open(&mut p, t0);
            // Segments 0 and 1 are removed at 3 000 ms and 4 000 ms.
            close(&mut p, Some(ms(2200)), t0 + ms(1000 * i));
        }
        assert_eq!(listed(&p), [2, 3, 4]);
        // 2.2 s + a playlist of three 2.2 s segments, over the 6 s estimate.
        let kept = 8800;
        assert_eq!(p.next_expired(t0 + ms(3000 + kept - 1)), None);
        let now = t0 + ms(3000 + kept);
        assert_eq!(p.next_expired(now).as_deref(), Some("0"));
        assert_eq!(p.next_expired(now), None, "segment 1 has 1 s left");
        assert_eq!(
            p.next_expired(now + ms(1000)).as_deref(),
            Some("1"),
            "then it goes too"
        );
    }

    /// The playlist lists a segment that plays longer than the target as the
    /// target. A removed one stays for the time it plays and the time the
    /// longest playlist played, not for the times listed.
    #[test]
    fn a_removed_segment_listed_shorter_than_it_plays_stays_for_the_time_it_plays() {
        let t0 = Instant::now();
        // The clock's cut, and a caller's with the media time.
        for media in [None, Some(ms(5000))] {
            let mut p = policy(HlsMode::Live, 4000, 6);
            for i in 0..7 {
                open(&mut p, t0 + ms(5000 * i));
                let listed = close(&mut p, media, t0 + ms(5000 * (i + 1)));
                assert_eq!(listed, ms(4000), "{media:?}");
            }
            assert_eq!(listed(&p), [1, 2, 3, 4, 5, 6], "{media:?}");
            // Removed at 35 s: its 5 s and a playlist of six such segments.
            let gone = t0 + ms(35_000 + 5000 + 30_000);
            assert_eq!(p.next_expired(gone - ms(1)), None, "{media:?}");
            assert_eq!(p.next_expired(gone).as_deref(), Some("0"), "{media:?}");
        }
    }

    #[test]
    fn the_target_is_the_rounded_up_segment_duration_and_never_moves() {
        let t0 = Instant::now();
        for (segment_ms, target) in [(200, 1), (2000, 2), (2001, 3), (4600, 5)] {
            let mut p = policy(HlsMode::Event, segment_ms, 6);
            assert_eq!(p.target_duration_secs(), target, "{segment_ms} ms");
            open(&mut p, t0);
            close(&mut p, Some(ms(60_000)), t0);
            assert_eq!(p.target_duration_secs(), target, "after a long segment");
        }
    }
}
