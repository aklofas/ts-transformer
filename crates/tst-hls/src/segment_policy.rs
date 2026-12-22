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
    /// Media duration when the caller supplied one, else elapsed monotonic
    /// time since the segment was opened.
    pub duration: Duration,
}

/// The segment being written.
pub(crate) struct OpenSegment {
    pub(crate) seq: u64,
    pub(crate) filename: String,
    pub(crate) opened_at: Instant,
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
    /// How long a keyframe-driven segment may stay open before the stall
    /// guard cuts it.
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
    /// wall-clock segmenting to keyframe-owned cutting where only the hard cap
    /// force-cuts.
    has_explicit_cuts: bool,
    /// Count of segments cut by the stall guard (no cut arrived in time).
    /// Surfaced via `HlsStats::forced_cuts`.
    pub(crate) forced_cuts: u64,
    /// Largest total duration of any live playlist published so far. RFC 8216
    /// §6.2.2 sizes a removed segment's availability by the longest playlist
    /// that contained it, and rounded EXTINF values may sum past the slot
    /// count times the target.
    longest_published: Duration,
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

    /// Sequence numbers allocated so far, the open segment's included.
    pub(crate) fn allocated(&self) -> u64 {
        self.next_seq
    }

    /// See the `has_explicit_cuts` field.
    pub(crate) fn note_explicit_cut(&mut self) {
        self.has_explicit_cuts = true;
    }

    /// Take the next sequence number; the segment is open once
    /// [`Self::opened`] says its file exists.
    pub(crate) fn allocate(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    /// The file of segment `seq` exists: the segment is open from `now`.
    pub(crate) fn opened(&mut self, seq: u64, filename: String, now: Instant) {
        self.current = Some(OpenSegment {
            seq,
            filename,
            opened_at: now,
        });
    }

    /// Whether the open segment must be cut at `now`; a stall cut is counted
    /// here.
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        let Some(open) = self.current.as_ref() else {
            return false;
        };
        let elapsed = now.duration_since(open.opened_at);
        if self.has_explicit_cuts {
            // Keyframe-driven flow: the `MuxPublisher` shell owns the
            // media-time bound (it cuts, with PSI, before a segment passes
            // `segment_duration`). This wall-clock cap only guards a stalled
            // producer, so an open segment cannot grow without limit when
            // access units stop arriving; such a cut does not start on an IDR.
            let stalled = elapsed >= self.stall_cap;
            if stalled {
                self.forced_cuts += 1;
            }
            stalled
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
    /// never exactly zero.
    pub(crate) fn closed(
        &mut self,
        open: OpenSegment,
        media_duration: Option<Duration>,
        now: Instant,
    ) -> Duration {
        let duration = media_duration
            .filter(|d| !d.is_zero())
            .unwrap_or_else(|| now.duration_since(open.opened_at));
        self.history.push_back(Segment {
            seq: open.seq,
            filename: open.filename,
            duration,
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
        let mut total: Duration = self.history.iter().map(|s| s.duration).sum();
        while self.history.len() > self.playlist_window {
            let front_dur = self.history.front().map(|s| s.duration).unwrap_or_default();
            // Stop if evicting the oldest would drop the playlist below 3×
            // target (this is what makes eviction duration-aware, not count-
            // only).
            if total.saturating_sub(front_dur) < min_duration {
                break;
            }
            if let Some(evict) = self.history.pop_front() {
                total = total.saturating_sub(evict.duration);
                self.grace.push_back(GraceEntry {
                    filename: evict.filename,
                    removed_at: now,
                    availability: evict.duration + longest_playlist,
                });
            }
        }
        // `total` is the playlist about to be published (history after
        // eviction); later evictions must outlive it.
        self.longest_published = self.longest_published.max(total);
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
