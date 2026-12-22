//! The segmenter's decisions: when a segment opens and closes, how long it
//! counts, which segments the playlist lists and how long a removed one stays
//! available. Reads no clock and touches no file: every time comes in as
//! `now`, and [`Segmenter`](crate::segmenter::Segmenter) does the I/O.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::config::{HlsConfig, HlsMode};

/// One completed segment on disk.
#[derive(Debug, Clone)]
pub(crate) struct Segment {
    /// Monotonically-increasing sequence number (starts at 0).
    pub seq: u64,
    /// Filename relative to [`HlsConfig::output_dir`].
    pub filename: String,
    /// Media duration when the caller supplied one, else the monotonic time
    /// since the segment was opened, at most the segment duration.
    pub duration: Duration,
    /// The segment starts a new timestamp sequence (`#EXT-X-DISCONTINUITY`).
    pub discontinuity: bool,
}

/// The segment being written.
pub(crate) struct OpenSegment {
    pub(crate) seq: u64,
    pub(crate) filename: String,
    pub(crate) opened_at: Instant,
    discontinuity: bool,
    /// Its stall has been counted in `forced_cuts`.
    stalled: bool,
}

/// A segment evicted from the live playlist but retained on disk until its
/// RFC 8216 §6.2.2 availability window elapses (so clients mid-download of
/// an older playlist don't get a 404).
pub(crate) struct GraceEntry {
    pub(crate) filename: String,
    pub(crate) removed_at: Instant,
    /// Removed-segment duration + the longest playlist that referenced it.
    availability: Duration,
}

pub(crate) struct SegmentPolicy {
    mode: HlsMode,
    segment_duration: Duration,
    /// How long a keyframe-driven segment may stay open before it counts as
    /// stalled.
    stall_cap: Duration,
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
    /// any cut, or by the first explicit cut. Switches [`Self::tick`] from
    /// wall-clock segmenting to keyframe-owned cutting, where it cuts nothing.
    has_explicit_cuts: bool,
    /// Segments that outlived `stall_cap` with no cut: the producer stalled.
    /// Surfaced via `HlsStats::forced_cuts`.
    pub(crate) forced_cuts: u64,
    /// Largest total duration of any live playlist published so far. RFC 8216
    /// §6.2.2 sizes a removed segment's availability by the longest playlist
    /// that contained it, and rounded EXTINF values may sum past the slot
    /// count times the target.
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
        // Integer ceil-of-seconds: the target is a conformance-critical value
        // (RFC 8216 §4.3.3.1/§6.2.1), so compute it exactly without f64 rounding
        // — `subsec_nanos() > 0` rounds a fractional duration up.
        let target_duration_secs =
            (segment_duration.as_secs() + u64::from(segment_duration.subsec_nanos() > 0)).max(1);
        Self {
            mode: config.mode,
            segment_duration,
            stall_cap: config
                .max_segment_duration
                .unwrap_or_else(|| segment_duration.checked_mul(2).unwrap_or(Duration::MAX)),
            playlist_window: config.playlist_window,
            target_duration_secs,
            next_seq: 0,
            history: VecDeque::new(),
            grace: VecDeque::new(),
            current: None,
            has_explicit_cuts: false,
            forced_cuts: 0,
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
            stalled: false,
        });
    }

    /// The open segment's file is gone: its number goes to the next segment,
    /// which keeps the mark and gets one if the file held media (`media_lost`).
    pub(crate) fn abandoned(&mut self, media_lost: bool) {
        if let Some(open) = self.current.take() {
            self.next_seq = open.seq;
            self.pending_discontinuity |= open.discontinuity || media_lost;
        }
    }

    /// Whether the open segment must be cut at `now`; a stall is counted
    /// here.
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        let Some(open) = self.current.as_mut() else {
            return false;
        };
        let elapsed = now.duration_since(open.opened_at);
        if self.has_explicit_cuts {
            // Keyframe-driven flow: the `MuxPublisher` shell owns every cut
            // (it cuts, with PSI, before a segment passes `segment_duration`
            // of media time). A cut on the wall clock would list a stalled
            // producer's pause as media, past the target duration, so a
            // stall is only counted, once per segment.
            if elapsed >= self.stall_cap && !open.stalled {
                open.stalled = true;
                self.forced_cuts += 1;
            }
            false
        } else {
            // Raw push_ts flow (pre-muxed TS relay): no keyframe signal exists,
            // wall-clock segmenting is all we have — unchanged v0.2.0 behavior.
            //
            // NOTE: a `MuxPublisher` signals `keyframe_driven` on its first
            // video access unit, before that unit's bytes are pushed, so its
            // stream leaves this branch there: segment 0, including any
            // metadata or audio pushed ahead of the first video access unit,
            // is cut by the shell's media-time bound like every other
            // segment. A raw relay and a stream without video take this
            // branch until their first explicit cut, if any. Such a cut is
            // deliberately NOT
            // counted in `forced_cuts` (pinned by
            // raw_mode_tick_cuts_at_segment_duration_and_forced_cuts_stays_zero).
            elapsed >= self.segment_duration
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
    /// none or it is zero (a degenerate single-AU segment), so `#EXTINF` is
    /// never exactly zero. The elapsed time is held to the segment duration: a
    /// pause is not media, and `#EXTINF` must round to at most the target (RFC
    /// 8216 §4.3.3.1).
    pub(crate) fn closed(
        &mut self,
        open: OpenSegment,
        media_duration: Option<Duration>,
        now: Instant,
    ) -> Duration {
        let duration = media_duration.filter(|d| !d.is_zero()).unwrap_or_else(|| {
            now.duration_since(open.opened_at)
                .min(self.segment_duration)
        });
        self.history.push_back(Segment {
            seq: open.seq,
            filename: open.filename,
            duration,
            discontinuity: open.discontinuity,
        });
        if matches!(self.mode, HlsMode::Live) {
            self.evict(now);
        }
        duration
    }

    fn evict(&mut self, now: Instant) {
        let target = Duration::from_secs(self.target_duration_secs);
        // RFC 8216 §6.2.2: never let the live playlist fall below 3× target.
        // `playlist_window`/`segment_duration` are caller-controlled (settable
        // via URL), so use clamped/checked arithmetic: an absurd value must
        // neither truncate the retention window (early grace deletion → 404)
        // nor overflow `Duration` (debug panic).
        let min_duration = target.checked_mul(3).unwrap_or(Duration::MAX);
        // The longest playlist that referenced an evicted segment: measured,
        // floored at the full window at target duration.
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
                    availability: evict.duration.saturating_add(longest_playlist),
                });
            }
        }
        // The playlist about to be published; later evictions must outlive it.
        self.longest_published = self.longest_published.max(self.listed_from(0));
    }

    /// The duration of the listed segments but the oldest `skip`. Summed anew
    /// each time: a total held at `Duration::MAX` cannot be subtracted from.
    fn listed_from(&self, skip: usize) -> Duration {
        self.history
            .iter()
            .skip(skip)
            .fold(Duration::ZERO, |sum, s| sum.saturating_add(s.duration))
    }

    /// Take the oldest removed segment whose RFC 8216 §6.2.2 availability
    /// window (its duration + the longest playlist that referenced it) has
    /// elapsed at `now`, and return the name of the file to delete.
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

    #[test]
    fn a_stalled_keyframe_driven_segment_is_counted_once_and_never_cut() {
        let t0 = Instant::now();
        let with_cap = |cap| {
            SegmentPolicy::new(&HlsConfig {
                segment_duration: ms(2000),
                max_segment_duration: cap,
                ..HlsConfig::default()
            })
        };
        for (cap, stalled_at) in [(None, 4000), (Some(ms(2500)), 2500)] {
            let mut p = with_cap(cap);
            p.note_explicit_cut();
            open(&mut p, t0);
            for (at, stalls) in [(2000, 0), (stalled_at - 1, 0), (stalled_at, 1), (60_000, 1)] {
                assert!(!p.tick(t0 + ms(at)), "{cap:?}: cut at {at} ms");
                assert_eq!(p.forced_cuts, stalls, "{cap:?}: at {at} ms");
            }
            close(&mut p, Some(ms(2000)), t0 + ms(60_000));
            open(&mut p, t0 + ms(60_000));
            assert!(!p.tick(t0 + ms(60_000 + stalled_at)));
            assert_eq!(p.forced_cuts, 2, "{cap:?}: the next segment's own stall");
        }
    }

    /// RFC 8216 §4.3.3.1: `#EXTINF` rounds to at most the target.
    #[test]
    fn a_duration_read_off_the_clock_is_held_to_the_segment_duration() {
        let t0 = Instant::now();
        for (open_for, listed) in [(1999, 1999), (2000, 2000), (2001, 2000), (9000, 2000)] {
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
