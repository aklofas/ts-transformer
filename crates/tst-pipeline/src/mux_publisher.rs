//! [`MuxPublisher`] — pipeline shell that owns a muxer and pushes its
//! output to a [`Publisher`].
//!
//! **Stability: Provisional** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tst_core::error::MuxError;
use tst_core::mpegts::common::Pts90khz;
use tst_core::mpegts::mux::{MuxStreamKind, Muxer, MuxerConfig};
use tst_core::publisher::{Publisher, PublisherStats};
use tst_core::transport::{BrokenCause, Transport, TransportError};

use crate::binding::kind::{coarsen, kind_of_mux};
use crate::mux_sender::{MuxSender, MuxSenderError, MuxSenderErrorSource, PartsError};
use crate::shell_error::ShellErrorKind;

tst_core::binding_record! {
    /// Cumulative stats of a mux-publisher shell.
    #[derive(Debug, Clone, Copy, Default)]
    #[non_exhaustive]
    pub struct MuxPublisherStats {
        /// Total TS bytes drained from the muxer and handed to the publisher.
        pub bytes_pushed: u64,
        /// Chunks of muxed bytes handed to the publisher. A chunk is at most
        /// 16 KiB, so one large access unit counts several.
        pub drain_calls: u64,
        /// Total explicit segment cuts, plus the automatic cuts made before a
        /// video access unit (on a keyframe, forced to hold the target, on a
        /// forward gap, or on an encoder reset).
        pub cut_calls: u64,
    }
}

/// The [`MuxPublisherStats`] counters of one shell: atomics, so they are read
/// while a push holds the sender. Only the [`Segmented`] transport writes
/// them, inside the sender's lock.
#[derive(Debug, Default)]
struct Counters {
    bytes_pushed: AtomicU64,
    drain_calls: AtomicU64,
    cut_calls: AtomicU64,
}

impl Counters {
    fn snapshot(&self) -> MuxPublisherStats {
        MuxPublisherStats {
            bytes_pushed: self.bytes_pushed.load(Ordering::Relaxed),
            drain_calls: self.drain_calls.load(Ordering::Relaxed),
            cut_calls: self.cut_calls.load(Ordering::Relaxed),
        }
    }
}

/// Add `n` to a counter that has one writer at a time.
fn count(counter: &AtomicU64, n: u64) {
    let now = counter.load(Ordering::Relaxed).saturating_add(n);
    counter.store(now, Ordering::Relaxed);
}

/// A reader of a [`MuxPublisher`]'s [`MuxPublisherStats`] that does not
/// borrow the shell: it never waits for a push in progress, and it keeps
/// answering the last values after [`MuxPublisher::finish`],
/// [`MuxPublisher::abort`] or a drop. Obtain it with
/// [`MuxPublisher::stats_handle`].
///
/// What a record guarantees: no counter ever decreases from one read to
/// the next. A record read while a push or cut is running on another thread
/// may show one counter ahead of another, because each counter is read on
/// its own. A record read after the pushing call has returned holds all of
/// that call and is exact, and so are the values read after the shell's end.
#[derive(Clone, Debug)]
pub struct MuxPublisherStatsHandle(Arc<Counters>);

impl MuxPublisherStatsHandle {
    /// The counters now; the same values [`MuxPublisher::stats`] reports.
    pub fn stats(&self) -> MuxPublisherStats {
        self.0.snapshot()
    }
}

/// A [`Publisher`] seen as a [`Transport`]: the transport half of
/// [`MuxPublisher`], usable on its own as `MuxSender<Segmented<P>>`.
///
/// Muxed bytes go to [`Publisher::push_muxed_ts`]. Before each video access unit,
/// [`Transport::on_video_au`] decides whether that AU begins a new segment.
/// With `min` = [`Publisher::segment_duration`] and `span` = the PTS span from
/// the open segment's first AU to this one:
///
/// 1. **`min` is `None`**: every keyframe cuts, and so does an encoder
///    reset (rule 4).
/// 2. **A keyframe with `span >= min`** cuts: segments hold whole GOPs and
///    close on the first keyframe at or after the target.
/// 3. **Any AU** cuts when the segment would otherwise reach `min + 499 ms`
///    by the next AU, predicted from the gap to the previous AU. With a
///    steady frame cadence every `#EXTINF` then stays below the point where
///    it would round above `ceil(min)`, the advertised target (RFC 8216
///    §4.3.3.1), whatever the GOP. The new segment starts on this AU, a
///    non-keyframe when no keyframe came between `min` and `min + 499 ms`.
///    That happens with a GOP shorter than `min` too: 3 s under a 4 s target
///    has keyframes at 3 s and 6 s only.
/// 4. **An encoder reset** (an AU more than 1 s before the segment's start,
///    or a step back behind the AU pushed last, described below) and, when
///    `min` is `Some`, **an AU whose span already reaches `min + 499 ms`**
///    (a gap longer than rule 3 predicted) both close the segment and mark
///    the next one discontinuous
///    ([`Publisher::cut_segment_discontinuous`]). Raw 33-bit PTS are
///    compared modulo the PTS period, so a wrap is a small forward step,
///    not a reset. A reset closes with the span up to the previous AU. A
///    gap closes at the previous AU plus its frame interval, held below
///    `min + 499 ms`; with no known interval (the segment's only AU opened
///    the stream or followed a reset) it closes at that cap, the longest
///    duration that still rounds to the target. A steady cadence slower
///    than `min + 499 ms` therefore closes every segment at the cap and
///    marks each discontinuous: the target is shorter than the frame
///    interval. The new segment starts on this AU.
///
///    A step back behind the AU pushed last is a reset when it is one of
///    more than 1 s and ends no later than the highest AU pushed before
///    the timeline's highest one. A picture reordered behind a later one
///    (an I, the P after it, then the B pictures between the two) lies
///    after that AU and is no reset, however far apart the pictures are; a
///    timeline that begins again lies at or before it. This catches a
///    source that repeats a timeline shorter than the segment (longer than
///    1 s), which never falls behind the segment's start. A restart that
///    lands between that AU and the highest one, or that follows a
///    timeline's only AU and a cut of the caller's or one made for a refused
///    AU (below), is not told from reordering.
///
///    After a cut of the caller's ([`MuxPublisher::cut_segment`]) the shell
///    has no segment open. Such a step back is a reset there too: what the
///    publisher holds open without video is closed, timed by the publisher
///    (a cut with a zero duration), and the segment this AU opens is
///    marked discontinuous. A jump forward there is not marked, unless the
///    publisher has ended a segment by itself since the last AU: the segment
///    it opens is listed as the next one of the same timeline. The
///    same holds behind a cut that was made for a refused AU.
///
///    The 1 s is also the presentation-reorder limit. When a cut opens a
///    segment on an AU whose decode-order successors present more than 1 s
///    earlier (B-frames at about one frame per second), the first of them
///    reads as an encoder reset: the segment closes and the next one is
///    marked discontinuous.
///
/// A keyframe or forced cut closes the segment with EXTINF = the exact PTS
/// span `segment_start..this AU`. Every cut asks the caller to re-emit
/// PAT/PMT, so the new segment opens with PSI and, on a keyframe cut,
/// PAT → PMT → IDR, independently decodable (RFC 8216 §3). The stream-head
/// AU, with no open segment yet, opens the first segment without a
/// zero-duration cut.
///
/// When `min` is `Some`, [`Publisher::keyframe_driven`] comes before the
/// first bytes of every video AU, so never for one the muxer refuses:
/// nothing is closed, and the publisher learns that explicit cuts drive
/// segmentation. Metadata or audio pushed before the first AU stays in
/// segment 0, which the shell cuts once its media span from the first video
/// AU reaches `min`. A stream without video sends no such signal and keeps
/// the publisher's own rule.
///
/// When video stops and the publisher cuts by itself meanwhile, or when it
/// gives up a segment ([`Publisher::forced_cuts`] counts both), the next AU, a
/// keyframe or not, begins a segment. The one it closes began without the
/// shell, so the publisher times it (a cut with a zero duration); the new one
/// is marked discontinuous when rule 4 would mark it.
///
/// [`MuxPublisher`] lets the publisher make such a cut before it muxes a unit
/// that is not video ([`Publisher::cut_if_due`]), so that segment begins with
/// PAT and PMT too. Used on its own, this transport does not ask, and the
/// publisher cuts when the bytes reach it.
///
/// An AU that the muxer refuses (a full buffer, a malformed NAL) is no part
/// of the timeline: no later cut is timed by it
/// ([`Transport::on_video_au_refused`]). A cut that was made for it stands,
/// with its duration, and the next AU begins the new segment without another
/// one, unless it is a reset itself or the publisher has ended a segment by
/// itself in between. After a cut for a refused AU whose stale PTS read as a
/// reset, a stream that goes on where it was is judged as a new timeline: a
/// later picture reordered by more than 1 s can read as a reset.
pub struct Segmented<P: Publisher> {
    publisher: P,
    /// PTS of the first AU pushed into the segment currently being built;
    /// `None` immediately after a cut (the next AU re-baselines it).
    segment_start_pts: Option<Pts90khz>,
    /// PTS of the most recent video AU (drives an explicit cut, and gives
    /// the previous inter-AU gap the forced-cut prediction uses).
    last_video_pts: Option<Pts90khz>,
    /// Ticks from the previous video AU to the most recent one, never
    /// negative: the frame interval a gap cut adds after the last AU.
    last_gap_ticks: i64,
    /// The highest video PTS of the timeline, and the highest before the AU
    /// that holds it. A picture reordered behind a later one lies between
    /// the two; a restarted timeline begins at or before the second.
    highest_pts: Option<Pts90khz>,
    highest_before: Option<Pts90khz>,
    /// The PTS marks as the next AU must find them if the muxer refuses the
    /// one the hook has just seen; `None` once that AU's first bytes come.
    before_au: Option<Marks>,
    /// The publisher's [`Publisher::segment_duration`], read once: the
    /// media-time bound a segment may reach. `None` cuts on every keyframe.
    min_segment: Option<Duration>,
    /// [`Publisher::forced_cuts`] at the last video AU.
    forced_cuts_seen: u64,
    /// A cut failed after it closed the segment: the next unit opens one, and
    /// is reported as a cut so that the program tables come first.
    tables_owed: bool,
    /// Whether a media-time forced cut has been logged at warn level yet.
    warned_forced_cut: bool,
    counters: Arc<Counters>,
    /// The publisher error behind the last `TransportError::Broken` this
    /// transport returned, kept typed for [`MuxPublisher`] to hand back. It
    /// is stored under the failing thread's id inside the sender's critical
    /// section, so concurrent failing callers each get their own error back.
    /// Only the [`MuxPublisher`] shell can take these errors back, so a
    /// standalone adapter keeps none: they would only accumulate.
    last_error: Vec<(std::thread::ThreadId, P::Error)>,
    keep_typed_errors: bool,
}

/// A copy of the PTS marks of a [`Segmented`], under the same names.
struct Marks {
    segment_start_pts: Option<Pts90khz>,
    last_video_pts: Option<Pts90khz>,
    last_gap_ticks: i64,
    highest_pts: Option<Pts90khz>,
    highest_before: Option<Pts90khz>,
}

impl<P: Publisher> Segmented<P> {
    /// Wrap a publisher.
    pub fn new(publisher: P) -> Self {
        Self::build(publisher, false)
    }

    /// Wrap a publisher for [`MuxPublisher`], which hands typed errors back.
    pub(crate) fn for_shell(publisher: P) -> Self {
        Self::build(publisher, true)
    }

    fn build(publisher: P, keep_typed_errors: bool) -> Self {
        let min_segment = publisher.segment_duration();
        Self {
            publisher,
            segment_start_pts: None,
            last_video_pts: None,
            last_gap_ticks: 0,
            highest_pts: None,
            highest_before: None,
            before_au: None,
            min_segment,
            forced_cuts_seen: 0,
            tables_owed: false,
            warned_forced_cut: false,
            counters: Arc::default(),
            last_error: Vec::new(),
            keep_typed_errors,
        }
    }

    /// Return the wrapped publisher.
    pub fn into_publisher(self) -> P {
        self.publisher
    }

    /// Keep the typed error and report it to the sender as a broken transport.
    fn fail(&mut self, e: P::Error) -> TransportError {
        let msg = format!("publisher error: {e}");
        if self.keep_typed_errors {
            let me = std::thread::current().id();
            self.last_error.retain(|(t, _)| *t != me);
            self.last_error.push((me, e));
        }
        TransportError::Broken {
            msg,
            errno_code: None,
            cause: BrokenCause::Unspecified,
        }
    }

    /// Take the error the current thread's last failed call stored.
    fn take_error(&mut self) -> Option<P::Error> {
        let me = std::thread::current().id();
        let i = self.last_error.iter().position(|(t, _)| *t == me)?;
        Some(self.last_error.swap_remove(i).1)
    }

    /// Why the access unit at `pts`, `span` past the open segment's
    /// `start`, begins a new segment, or `None` if it does not, per the
    /// rules on [`Segmented`].
    fn cut_reason(
        &self,
        start: Pts90khz,
        pts: Pts90khz,
        span: Duration,
        key_frame: bool,
    ) -> Option<Cut> {
        if is_reset(start, pts) || self.restarts_behind_last(pts) {
            return Some(Cut::Discontinuity);
        }
        let Some(min) = self.min_segment else {
            return key_frame.then_some(Cut::Keyframe);
        };
        let bound = min.saturating_add(FORCED_CUT_MARGIN);
        if span >= bound {
            return Some(Cut::Gap);
        }
        if key_frame && span >= min {
            return Some(Cut::Keyframe);
        }
        // Extrapolate in ticks, not in rounded-down `Duration`s, so the
        // prediction lands exactly on the boundary when the gaps are even.
        let gap = self
            .last_video_pts
            .map_or(0, |p| media_delta(p, pts).max(0));
        let next = media_delta(start, pts).saturating_add(gap);
        (ticks_duration(next) >= bound).then_some(Cut::Forced)
    }

    /// Whether the AU at `pts` restarts the timeline as seen from the AU
    /// pushed last: further before it than reordering goes, and no later
    /// than the highest AU pushed before the timeline's highest one.
    fn restarts_behind_last(&self, pts: Pts90khz) -> bool {
        self.last_video_pts.is_some_and(|last| is_reset(last, pts))
            && self
                .highest_before
                .is_some_and(|before| media_delta(before, pts) <= 0)
    }

    /// Whether the publisher has ended a segment by itself since the last
    /// video AU: the open one then did not begin with a video AU.
    fn publisher_cut(&self) -> bool {
        self.publisher.forced_cuts() != self.forced_cuts_seen
    }

    /// The open segment's media duration up to its last video AU; zero, which
    /// leaves it to the publisher's clock, when the publisher began it. `None`
    /// when the shell has none open.
    fn open_duration(&self) -> Option<Duration> {
        let (start, last) = (self.segment_start_pts?, self.last_video_pts?);
        Some(if self.publisher_cut() {
            Duration::ZERO
        } else {
            media_span(start, last)
        })
    }

    /// Cut the open segment with its media duration and start a new one,
    /// marked as a new timeline when `discontinuous`.
    fn cut(&mut self, media_dur: Duration, discontinuous: bool) -> Result<(), P::Error> {
        let cut = if discontinuous {
            self.publisher.cut_segment_discontinuous(media_dur)
        } else {
            self.publisher.cut_segment_with_duration(media_dur)
        };
        cut.inspect_err(|_| self.note_failed_cut())?;
        count(&self.counters.cut_calls, 1);
        self.segment_start_pts = None;
        Ok(())
    }

    /// Ask the publisher's clock, before a unit that is not video: whether the
    /// unit opens a segment that needs the program tables.
    fn cut_if_due(&mut self) -> Result<bool, P::Error> {
        let cut = self.publisher.cut_if_due();
        let cut = cut.inspect_err(|_| self.note_failed_cut())?;
        Ok(std::mem::take(&mut self.tables_owed) || cut)
    }

    /// After a failed cut: a publisher without an open segment has closed it
    /// (HLS: the playlist could not be written), and with it the media time
    /// counted from its start.
    fn note_failed_cut(&mut self) {
        if self.publisher.stats().current_segment_age.is_none() {
            self.tables_owed = true;
            self.segment_start_pts = None;
        }
    }
}

impl<P: Publisher + Send> Transport for Segmented<P> {
    fn send_bytes(&mut self, msg: &[u8]) -> Result<(), TransportError> {
        if self.before_au.take().is_some() && self.min_segment.is_some() {
            // The first bytes of a video AU, so the muxer accepted it.
            // Keyframes drive this stream's cuts while video arrives, so a
            // wall-clock fallback (HLS: the raw-relay cut at
            // `segment_duration`) does not apply. Not sent at construction,
            // so a stream without video keeps the publisher's own rule; sent
            // even after metadata or audio bytes, so the segment they opened
            // is cut by the shell's media-time bound instead of mid-GOP by
            // the wall clock.
            self.publisher.keyframe_driven();
        }
        match self.publisher.push_muxed_ts(msg) {
            Ok(()) => {
                count(&self.counters.bytes_pushed, msg.len() as u64);
                count(&self.counters.drain_calls, 1);
                Ok(())
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    fn max_payload(&self) -> usize {
        16 * 1024
    }

    fn is_alive(&self) -> bool {
        true
    }

    fn close(&mut self) {}

    fn on_video_au(&mut self, pts: Pts90khz, key_frame: bool) -> Result<bool, TransportError> {
        let mut cut = false;
        let mut restarted = false;
        if let (Some(last), true) = (self.last_video_pts, self.publisher_cut()) {
            // The open segment, if any, began without the shell.
            let start = self.segment_start_pts.unwrap_or(last);
            let reason = self.cut_reason(start, pts, media_span(start, pts), key_frame);
            let discontinuous = matches!(reason, Some(Cut::Discontinuity | Cut::Gap));
            restarted = matches!(reason, Some(Cut::Discontinuity));
            tracing::debug!(
                discontinuous,
                "segment cut on the first access unit after the publisher ended one by itself"
            );
            if let Err(e) = self.cut(Duration::ZERO, discontinuous) {
                return Err(self.fail(e));
            }
            cut = true;
        } else if let Some(start) = self.segment_start_pts {
            let span = media_span(start, pts);
            if let Some(reason) = self.cut_reason(start, pts, span, key_frame) {
                let to_last = self.last_video_pts.map_or(0, |p| media_delta(start, p));
                let (closed, discontinuous) = match reason {
                    // The segment ends at the last AU of the old timeline;
                    // `span` would saturate to zero.
                    Cut::Discontinuity => (ticks_duration(to_last), true),
                    // The segment ends one frame interval after its last AU,
                    // never at this AU, which would overshoot the target.
                    // With no known interval (a lone AU after the stream
                    // head or a reset) it ends at the cap: its AU displays
                    // for at least that long, and zero would hide it.
                    Cut::Gap => {
                        let cap = self.min_segment.map_or(Duration::ZERO, |min| {
                            min.saturating_add(FORCED_CUT_MARGIN)
                                .saturating_sub(ticks_duration(1))
                        });
                        let closed = if self.last_gap_ticks == 0 {
                            cap
                        } else {
                            ticks_duration(to_last.saturating_add(self.last_gap_ticks)).min(cap)
                        };
                        (closed, true)
                    }
                    Cut::Keyframe | Cut::Forced => (span, false),
                };
                self.log_cut(reason, closed, key_frame);
                if let Err(e) = self.cut(closed, discontinuous) {
                    return Err(self.fail(e));
                }
                cut = true;
                restarted = matches!(reason, Cut::Discontinuity);
            }
        } else if self.restarts_behind_last(pts) {
            // No segment of the shell's is open (the caller cut), and the
            // timeline restarts all the same: what the publisher holds open
            // without video is closed, and the next segment is marked.
            tracing::debug!("segment marked on a backward PTS step behind a cut");
            if let Err(e) = self.cut(Duration::ZERO, true) {
                return Err(self.fail(e));
            }
            cut = true;
            restarted = true;
        }
        if restarted {
            // The old timeline's marks end with the cut, also when the muxer
            // refuses this AU: the next one, on the new timeline, would read
            // as a second restart.
            (self.highest_pts, self.highest_before) = (None, None);
        }
        // After the cut, so that a refused AU leaves the segment it closed
        // closed: the start is then `None`.
        self.before_au = Some(Marks {
            segment_start_pts: self.segment_start_pts,
            last_video_pts: self.last_video_pts,
            last_gap_ticks: self.last_gap_ticks,
            highest_pts: self.highest_pts,
            highest_before: self.highest_before,
        });
        if self.segment_start_pts.is_none() {
            self.segment_start_pts = Some(pts);
        }
        if self
            .highest_pts
            .is_none_or(|high| media_delta(high, pts) > 0)
        {
            self.highest_before = self.highest_pts.replace(pts);
        }
        self.last_gap_ticks = self
            .last_video_pts
            .map_or(0, |p| media_delta(p, pts).max(0));
        self.last_video_pts = Some(pts);
        self.forced_cuts_seen = self.publisher.forced_cuts();
        Ok(std::mem::take(&mut self.tables_owed) || cut)
    }

    /// Puts the PTS marks back. `forced_cuts_seen` stays: the publisher's own
    /// cut has been answered, and the next AU would answer it again.
    fn on_video_au_refused(&mut self) {
        if let Some(before) = self.before_au.take() {
            self.segment_start_pts = before.segment_start_pts;
            self.last_video_pts = before.last_video_pts;
            self.last_gap_ticks = before.last_gap_ticks;
            self.highest_pts = before.highest_pts;
            self.highest_before = before.highest_before;
        }
    }
}

impl<P: Publisher> Segmented<P> {
    /// Log a cut the shell decided on its own: a forced cut means the GOP
    /// exceeds the target, so the first one is a warning.
    fn log_cut(&mut self, reason: Cut, span: Duration, key_frame: bool) {
        let span_ms = span.as_millis() as u64;
        match reason {
            Cut::Keyframe => {}
            Cut::Forced if !self.warned_forced_cut => {
                self.warned_forced_cut = true;
                tracing::warn!(
                    span_ms,
                    key_frame,
                    "segment cut before a keyframe to hold the target duration: the GOP is \
                     longer than segment_duration (further such cuts log at debug)"
                );
            }
            Cut::Forced => tracing::debug!(
                span_ms,
                key_frame,
                "forced segment cut: the next access unit would pass the target duration"
            ),
            Cut::Discontinuity => tracing::debug!(
                span_ms,
                "segment cut on a backward PTS step: the stream restarted its timeline"
            ),
            Cut::Gap => tracing::debug!(
                span_ms,
                "segment cut on a forward PTS gap: the access unit is past the target duration"
            ),
        }
    }
}

/// Why [`Segmented`] cuts before a video access unit.
#[derive(Clone, Copy)]
enum Cut {
    Keyframe,
    Forced,
    Discontinuity,
    Gap,
}

/// Shell that owns a muxer and pushes its output to a [`Publisher`].
/// Mirrors [`crate::MuxSender`]: it is a [`MuxSender`] over a [`Segmented`]
/// transport, so it drains and applies back-pressure the same way.
///
/// # After a failed push
///
/// [`MuxPublisherError`] does not tell whether the push's input was taken
/// (a [`MuxSender`]'s error does, in `input_consumed`):
///
/// - [`MuxPublisherError::Mux`] and [`MuxPublisherError::Closed`]: not taken.
/// - [`MuxPublisherError::Publisher`]: either. The publisher may have refused
///   an earlier push's retained output or the segment cut, before this input
///   was touched, or this input's own output. In the second case the input is
///   muxed and retained, the next push sends it, and pushing it again puts it
///   into the stream twice.
///
/// So after a `Publisher` error go on with the next access unit, a keyframe
/// if one can be had: a repeat can duplicate the unit, going on can lose it.
///
/// # Poison policy
///
/// No method panics on a poisoned inner mutex. If a prior call panicked
/// mid-mutation and poisoned the lock, each method falls back gracefully:
/// fallible methods (`push_*`, `cut_segment`) return
/// [`MuxPublisherError::LockPoisoned`]; the infallible methods return the
/// last observed value (`stats` reads counters kept outside the lock,
/// `publisher_stats` recovers the poisoned guard). `finish` recovers the
/// poisoned guard and returns the owned publisher — the publisher's state
/// may be partial if the panic occurred during a push, but the caller
/// receives it for its own disposal.
pub struct MuxPublisher<P: Publisher + Send>(MuxSender<Segmented<P>>, Arc<Counters>);

impl<P: Publisher + Send> std::fmt::Debug for MuxPublisher<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("MuxPublisher").field(&self.0).finish()
    }
}

impl<P: Publisher + Send> MuxPublisher<P> {
    /// Build a publisher shell from a publisher + muxer config.
    pub fn with_config(
        publisher: P,
        config: MuxerConfig,
    ) -> Result<Self, MuxPublisherError<P::Error>> {
        let segmented = Segmented::for_shell(publisher);
        let counters = Arc::clone(&segmented.counters);
        MuxSender::new(segmented, config)
            .map(|sender| Self(sender, counters))
            .map_err(MuxPublisherError::Mux)
    }

    /// Turn a sender error back into this shell's error type: a muxer
    /// rejection stays one, a poisoned lock is reported as such, and a
    /// transport failure hands back the publisher's own error.
    fn map_err(&self, e: MuxSenderError) -> MuxPublisherError<P::Error> {
        if self.0.is_poisoned() {
            return MuxPublisherError::LockPoisoned;
        }
        match e.source {
            MuxSenderErrorSource::Mux(m) => MuxPublisherError::Mux(m),
            _ => match self.0.with_transport(Segmented::take_error) {
                Some(pe) => MuxPublisherError::Publisher(pe),
                None => MuxPublisherError::Closed,
            },
        }
    }

    fn done(&self, r: Result<(), MuxSenderError>) -> Result<(), MuxPublisherError<P::Error>> {
        r.map_err(|e| self.map_err(e))
    }

    /// Push one video access unit (Annex-B framing required).
    ///
    /// When this AU begins a new segment, the closing segment is flushed
    /// and cut before the AU is pushed, then PSI (PAT/PMT) is re-emitted, so
    /// the AU's bytes land at the head of a fresh segment that opens with
    /// PSI. A keyframe or forced cut closes the segment at the exact PTS span
    /// `segment_start..this AU`. A forward gap closes it at the previous AU
    /// plus its frame interval, held below `min + 499 ms`, and an encoder
    /// reset closes it at the previous AU; both mark the next segment
    /// discontinuous ([`Publisher::cut_segment_discontinuous`]).
    /// With the publisher's [`Publisher::segment_duration`] `min`, a keyframe
    /// begins a segment once the open one has reached `min`, and any AU does
    /// when the segment would otherwise reach `min + 499 ms` by the next AU
    /// (so, at a steady frame cadence, no `#EXTINF` rounds above the
    /// target); without one, every keyframe does. An AU more than 1 s before
    /// the segment's start, or one that steps back behind the AU pushed last
    /// as rule 4 on [`Segmented`] describes (a restarted timeline; a raw
    /// 33-bit PTS wrap is not one), also begins one, as does, with `min`, an
    /// AU already `min + 499 ms` past the segment's start (a forward gap).
    /// See [`Segmented`] for the full rules. Choose the GOP so that a
    /// multiple of it is at least `min` and less than `min + 499 ms`, and in
    /// a stream that starts on a keyframe, at a steady cadence, every segment
    /// opens PAT → PMT → IDR (RFC 8216 §3). The stream-head AU (no open
    /// segment yet) opens the first segment without a spurious zero-duration
    /// cut.
    pub fn push_video(
        &self,
        nal: &[u8],
        pts: Pts90khz,
        key_frame: bool,
    ) -> Result<(), MuxPublisherError<P::Error>> {
        self.done(self.0.send_video(nal, pts, key_frame))
    }

    /// [`Self::push_video`] with an explicit decode timestamp, for a stream
    /// whose DTS differs from its PTS. Requires exactly one configured video
    /// stream (like [`Self::push_video_misp`]); with several there is no
    /// targeted DTS push on a `MuxPublisher`.
    ///
    /// **Caller invariant:** `dts <= pts` per H.222.0 §2.4.3.6. The muxer
    /// does not enforce it, and segment cuts and pacing follow the PTS.
    /// A reorder of more than 1 s after a cut reads as an encoder reset;
    /// see rule 4 on [`Segmented`].
    pub fn push_video_with_dts(
        &self,
        nal: &[u8],
        pts: Pts90khz,
        dts: Pts90khz,
        key_frame: bool,
    ) -> Result<(), MuxPublisherError<P::Error>> {
        let handles = self.0.video_handles();
        let [handle] = handles.as_slice() else {
            return Err(MuxPublisherError::Mux(MuxError::AmbiguousTarget {
                kind: MuxStreamKind::Video,
                count: handles.len(),
            }));
        };
        self.done(
            self.0
                .send_video_to_with_dts(*handle, nal, pts, dts, key_frame),
        )
    }

    /// [`Self::push_video`] plus an ST 0604 MISP timestamp SEI spliced
    /// before the first VCL NAL (see `Muxer::push_video_misp_to`).
    /// Requires exactly one configured video stream (like `push_video`).
    pub fn push_video_misp(
        &self,
        nal: &[u8],
        pts: Pts90khz,
        key_frame: bool,
        misp: &tst_core::codec::misp_time::MispTimestamp,
    ) -> Result<(), MuxPublisherError<P::Error>> {
        let handles = self.0.video_handles();
        let [handle] = handles.as_slice() else {
            return Err(MuxPublisherError::Mux(MuxError::AmbiguousTarget {
                kind: MuxStreamKind::Video,
                count: handles.len(),
            }));
        };
        self.done(
            self.0
                .send_video_misp_to(*handle, nal, pts, key_frame, misp),
        )
    }

    /// Push a unit that is not video. A cut that the publisher's own clock
    /// has due comes first, and then PAT and PMT, so that they begin the new
    /// segment ([`Publisher::cut_if_due`]).
    fn push_other(
        &self,
        site: &'static str,
        push: impl FnOnce(&mut Muxer) -> Result<(), MuxError>,
    ) -> Result<(), MuxPublisherError<P::Error>> {
        let before = |seg: &mut Segmented<P>| {
            let cut = seg.cut_if_due();
            cut.map_err(|e| seg.fail(e))
        };
        self.done(self.0.push_after(site, before, push))
    }

    /// Push one KLV unit.
    ///
    /// `metadata_service_id` is the metadata service id written into the
    /// Metadata AU cell for synchronous carriage; it is ignored for
    /// PrivateData and does not select a stream.
    pub fn push_klv(
        &self,
        klv: &[u8],
        pts: Pts90khz,
        metadata_service_id: u8,
    ) -> Result<(), MuxPublisherError<P::Error>> {
        self.push_other("push_klv", |m| m.push_klv(klv, pts, metadata_service_id))
    }

    /// Push one audio frame.
    pub fn push_audio(
        &self,
        frames: &[u8],
        pts: Pts90khz,
    ) -> Result<(), MuxPublisherError<P::Error>> {
        self.push_other("push_audio", |m| m.push_audio(frames, pts))
    }

    /// Push one subtitle payload.
    pub fn push_subtitle(
        &self,
        payload: &[u8],
        pts: Pts90khz,
    ) -> Result<(), MuxPublisherError<P::Error>> {
        self.push_other("push_subtitle", |m| m.push_subtitle(pts, payload))
    }

    /// Push one data payload on the muxer's single data stream.
    ///
    /// Data streams are a PES pass-through — no AU-cell wrap, no framing;
    /// [`Muxer::push_data_to`] holds the contract (`pts` is written into
    /// the PES header only for `carries_pts: true` streams).
    ///
    /// [`Muxer::push_data_to`]: tst_core::mpegts::mux::Muxer::push_data_to
    pub fn push_data(&self, data: &[u8], pts: Pts90khz) -> Result<(), MuxPublisherError<P::Error>> {
        self.push_other("push_data", |m| m.push_data(data, pts))
    }

    /// Explicit segment-cut hint.
    ///
    /// Bytes retained from an earlier failed push are sent before the cut.
    /// If they cannot be sent, the publisher's error is returned and nothing
    /// is cut.
    pub fn cut_segment(&self) -> Result<(), MuxPublisherError<P::Error>> {
        let cut = self.0.with_parts(|muxer, seg| {
            seg.cut(seg.open_duration().unwrap_or_default(), false)?;
            muxer.request_psi();
            Ok(())
        });
        match cut {
            Ok(r) => r.map_err(MuxPublisherError::Publisher),
            Err(PartsError::Poisoned) => Err(MuxPublisherError::LockPoisoned),
            Err(PartsError::Closed) => Err(MuxPublisherError::Closed),
            Err(PartsError::Drain(e)) => Err(self.map_err(e)),
        }
    }

    /// Snapshot stats. Never waits for a push in progress on another
    /// thread: the counters live outside the sender's lock, and each is read
    /// on its own (see [`MuxPublisherStatsHandle`]).
    pub fn stats(&self) -> MuxPublisherStats {
        self.1.snapshot()
    }

    /// A reader of [`Self::stats`] that outlives the shell and never waits
    /// for it: it answers during a push and after [`Self::finish`] or
    /// [`Self::abort`].
    #[must_use]
    pub fn stats_handle(&self) -> MuxPublisherStatsHandle {
        MuxPublisherStatsHandle(Arc::clone(&self.1))
    }

    /// Publisher-side stats (universal subset across publisher impls).
    ///
    /// Unlike [`Self::stats`], this waits for a push in progress on another
    /// thread: the record is the publisher's own, and the publisher lives
    /// behind the sender's lock, which a push holds until the publisher has
    /// taken its bytes. A publisher may also guard the record with a lock of
    /// its own.
    pub fn publisher_stats(&self) -> PublisherStats {
        self.0.with_transport(|t| t.publisher.stats())
    }

    /// Consume the shell and return the owned inner publisher.
    ///
    /// Bytes a failed earlier push left queued are sent to the publisher
    /// before the closing cut, because they belong to the segment about to
    /// close. If they cannot be sent, `finish` returns the publisher's error
    /// and closes nothing: cutting anyway would leave those bytes to be
    /// offered after the cut of the segment they belong to.
    ///
    /// Otherwise the open segment is closed with its media duration, the PTS
    /// span from its first access unit to the last one pushed. That access
    /// unit's own display time is unknown, so the final `#EXTINF` ends at
    /// its presentation time. A stream with no open segment (no video, or
    /// one just cut) closes nothing.
    ///
    /// No end-of-stream marker is written: if the caller needs to finalize
    /// the publisher (flush the pending segment, write an HLS
    /// `#EXT-X-ENDLIST` tag, tear down sinks, etc.), they should call
    /// [`Publisher::finish`] on the returned publisher.
    ///
    /// If the inner lock was poisoned, the publisher is still returned:
    /// `into_inner` recovers the poisoned guard, and the publisher
    /// (possibly in partial state if the panic interrupted a push) is
    /// handed back for caller disposal.
    pub fn finish(self) -> Result<P, MuxPublisherError<P::Error>> {
        // `with_parts` sends queued tail bytes before the cut runs.
        let cut = self.0.with_parts(|_, seg| match seg.open_duration() {
            Some(media_dur) => seg.cut(media_dur, false),
            None => Ok(()),
        });
        match cut {
            Ok(r) => r.map_err(MuxPublisherError::Publisher)?,
            Err(PartsError::Poisoned) => {}
            // Unreachable: only `MuxSender::close` and `finish` mark the
            // sender closed, and this shell calls neither.
            Err(PartsError::Closed) => return Err(MuxPublisherError::Closed),
            // No cut was issued, so the sender's best-effort drain on drop
            // may still offer the retained bytes to their own segment.
            Err(PartsError::Drain(e)) => return Err(self.map_err(e)),
        }
        Ok(self.0.into_inner().into_publisher())
    }

    /// Return the publisher without draining or cutting.
    ///
    /// Bytes retained by a failed push and the muxer's undrained packets are
    /// discarded, no closing cut is issued, and [`Publisher::finish`] is not
    /// called, so the publisher comes back unfinished. [`Drop`] keeps its
    /// best-effort drain; this is the abortive counterpart to [`finish`].
    ///
    /// [`finish`]: MuxPublisher::finish
    pub fn abort(self) -> P {
        self.0.discard_pending();
        self.0.into_inner().into_publisher()
    }
}

/// Error returned by [`MuxPublisher`] methods.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MuxPublisherError<E: std::error::Error + Send + Sync + 'static> {
    /// The inner muxer rejected the input.
    #[error("muxer error: {0}")]
    Mux(#[source] MuxError),

    /// The publisher sink returned an error. It does not tell whether the
    /// push's input was taken; see [`MuxPublisher`], "After a failed push".
    #[error("publisher error: {0}")]
    Publisher(#[source] E),

    /// The shell has been consumed via [`MuxPublisher::finish`].
    #[error("MuxPublisher closed")]
    Closed,

    /// The inner mutex was poisoned because a previous call panicked
    /// mid-mutation. All subsequent fallible calls on this shell return
    /// this error. The infallible methods (`stats`, `publisher_stats`)
    /// return the last observed value.
    #[error("MuxPublisher lock poisoned")]
    LockPoisoned,
}

impl<E: std::error::Error + Send + Sync + 'static> MuxPublisherError<E> {
    /// Cross-impl categorization for bindings.
    pub fn kind(&self) -> ShellErrorKind {
        match self {
            Self::Mux(e) => coarsen(kind_of_mux(e)),
            Self::Publisher(_) => ShellErrorKind::TransportBroken,
            Self::Closed => ShellErrorKind::Closed,
            Self::LockPoisoned => ShellErrorKind::TransportBroken,
        }
    }
}

/// Just under half a second: an `#EXTINF` below
/// `segment_duration + FORCED_CUT_MARGIN` rounds to at most
/// `ceil(segment_duration)`, the advertised target. Not a full 500 ms: a
/// span of 4.4999 s prints as `4.500` (`#EXTINF` carries three decimals),
/// which a client rounding half up reads as 5.
const FORCED_CUT_MARGIN: Duration = Duration::from_millis(499);

/// How far a video AU's PTS may fall before its segment's start, or before
/// the AU pushed last, and still count as frame reordering rather than a
/// restarted timeline whatever came before: 1 s.
const REORDER_TOLERANCE_TICKS: i64 = 90_000;

/// Whether an AU at `pts` lies further before `from` than reordering goes.
fn is_reset(from: Pts90khz, pts: Pts90khz) -> bool {
    media_delta(from, pts) < -REORDER_TOLERANCE_TICKS
}

/// The 33-bit PTS period, in 90 kHz ticks.
const PTS_PERIOD: i64 = 1 << 33;

/// Signed 90 kHz delta from `start` to `end`. Raw 33-bit timestamps (both in
/// `0..2^33`) are compared modulo the period, so a wrap is a small forward
/// step; unwrapped ticks are subtracted directly.
fn media_delta(start: Pts90khz, end: Pts90khz) -> i64 {
    let (s, e) = (start.as_ticks(), end.as_ticks());
    if (0..PTS_PERIOD).contains(&s) && (0..PTS_PERIOD).contains(&e) {
        let d = (e - s).rem_euclid(PTS_PERIOD);
        if d < PTS_PERIOD / 2 {
            d
        } else {
            d - PTS_PERIOD
        }
    } else {
        e.saturating_sub(s)
    }
}

/// Media-presentation duration spanned from `start` to `end` PTS (90 kHz),
/// measured by [`media_delta`]: a raw 33-bit wrap between them is a small
/// forward step. Zero when `end` is not after `start`.
fn media_span(start: Pts90khz, end: Pts90khz) -> Duration {
    ticks_duration(media_delta(start, end))
}

/// `ticks` of 90 kHz media time as a `Duration`; zero when negative.
fn ticks_duration(ticks: i64) -> Duration {
    let ticks = ticks.max(0) as u64;
    // Split into whole seconds + sub-second nanos rather than computing
    // `ticks * 1e9` (which overflows u64 past ~56.9 h of delta). `ticks / 90_000`
    // always fits u64 and `(ticks % 90_000) * 1e9 < 9e13` cannot overflow, so
    // this is exact for every representable tick count — no clamp, no truncation.
    let secs = ticks / 90_000;
    let subsec_nanos = ((ticks % 90_000) * 1_000_000_000 / 90_000) as u32;
    Duration::new(secs, subsec_nanos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct MemoryPublisher {
        buffers: Vec<Vec<u8>>,
    }

    #[derive(Debug, thiserror::Error)]
    #[error("memory")]
    struct MemErr;

    impl Publisher for MemoryPublisher {
        type Error = MemErr;
        fn push_ts(&mut self, ts: &[u8]) -> Result<(), MemErr> {
            if self.buffers.is_empty() {
                self.buffers.push(Vec::new());
            }
            self.buffers.last_mut().unwrap().extend_from_slice(ts);
            Ok(())
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            self.buffers.push(Vec::new());
            Ok(())
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            let mut s = PublisherStats::default();
            s.segments_written = self.buffers.len() as u64;
            s.bytes_written = self.buffers.iter().map(|v| v.len() as u64).sum();
            s
        }
    }

    fn test_muxer_config() -> MuxerConfig {
        use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x100, VideoCodec::H264);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        b.psi_interval_ms(10);
        b.build().unwrap()
    }

    /// A publisher whose every push fails with the id of the failing thread.
    struct ThreadErrPublisher;

    #[derive(Debug, thiserror::Error)]
    #[error("failed on {0}")]
    struct ThreadErr(String);

    impl Publisher for ThreadErrPublisher {
        type Error = ThreadErr;
        fn push_ts(&mut self, _: &[u8]) -> Result<(), ThreadErr> {
            Err(ThreadErr(format!("{:?}", std::thread::current().id())))
        }
        fn cut_segment(&mut self) -> Result<(), ThreadErr> {
            Ok(())
        }
        fn finish(self) -> Result<(), ThreadErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            PublisherStats::default()
        }
    }

    #[test]
    fn a_standalone_segmented_sender_keeps_no_error_per_failing_thread() {
        let sender = std::sync::Arc::new(
            MuxSender::new(Segmented::new(ThreadErrPublisher), test_muxer_config()).unwrap(),
        );
        let handles: Vec<_> = (0..32)
            .map(|i| {
                let s = sender.clone();
                std::thread::spawn(move || {
                    let _ = s.send_video(&h264_au(), Pts90khz::new(i * 3000), true);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(sender.with_transport(|t| t.last_error.len()), 0);
    }

    #[test]
    fn concurrent_failing_pushes_each_get_their_own_publisher_error() {
        use std::sync::Barrier;
        let shell = MuxPublisher::with_config(ThreadErrPublisher, test_muxer_config()).unwrap();
        let rounds = 5_000;
        let barrier = Barrier::new(4);
        let wrong = std::sync::atomic::AtomicUsize::new(0);
        let au = [0u8, 0, 0, 1, 0x65, 1, 2, 3];
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let me = format!("{:?}", std::thread::current().id());
                    for i in 0..rounds {
                        barrier.wait();
                        // Count instead of panicking: a panic here would leave
                        // the other threads parked at the barrier.
                        match shell.push_video(&au, Pts90khz::new(i), true) {
                            Err(MuxPublisherError::Publisher(e)) if e.0 == me => {}
                            _ => {
                                wrong.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        };
                    }
                });
            }
        });
        assert_eq!(
            wrong.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "a caller got another thread's error or Closed"
        );
    }

    #[test]
    fn media_span_does_not_overflow_on_large_pts_delta() {
        // A PTS delta beyond ~56.9 h (u64::MAX / 1e9 ticks) overflowed the
        // intermediate `ticks * 1e9` multiply — debug panic / release wrap.
        // 20e9 ticks is above that threshold; the span must be computed
        // exactly (20e9 / 90_000 = 222_222.222222222 s) without panicking.
        let start = Pts90khz::new(0);
        let end = Pts90khz::new(20_000_000_000);
        let span = media_span(start, end);
        assert_eq!(span, Duration::new(222_222, 222_222_222));
    }

    #[test]
    fn cut_creates_new_segment() {
        let p = MemoryPublisher { buffers: vec![] };
        let pub_ = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        pub_.cut_segment().unwrap();
        pub_.cut_segment().unwrap();
        let publisher = pub_.finish().unwrap();
        assert_eq!(publisher.buffers.len(), 2);
    }

    #[test]
    fn stats_track_cut_calls() {
        let p = MemoryPublisher { buffers: vec![] };
        let pub_ = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        pub_.cut_segment().unwrap();
        pub_.cut_segment().unwrap();
        assert_eq!(pub_.stats().cut_calls, 2);
    }

    #[test]
    fn push_data_pushes_ts_bytes() {
        use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x100, VideoCodec::H264);
        prog.add_data(0x101, 0xF0, /*carries_pts=*/ true);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        let cfg = b.build().unwrap();
        let p = MemoryPublisher { buffers: vec![] };
        let pub_ = MuxPublisher::with_config(p, cfg).unwrap();
        pub_.push_data(&[0x42; 64], Pts90khz::new(0)).unwrap();
        assert!(pub_.stats().bytes_pushed > 0);
    }

    #[test]
    fn debug_impl_does_not_panic() {
        let p = MemoryPublisher { buffers: vec![] };
        let pub_ = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        let _ = format!("{:?}", pub_);
    }

    /// A publisher that panics inside `push_ts` — used to poison the inner
    /// mutex while it is held, simulating a mid-mutation panic.
    struct PanicPublisher;

    impl Publisher for PanicPublisher {
        type Error = MemErr;
        fn push_ts(&mut self, _ts: &[u8]) -> Result<(), MemErr> {
            panic!("intentional panic to poison MuxPublisher mutex");
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            Ok(())
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            PublisherStats::default()
        }
    }

    /// After the inner mutex is poisoned by a mid-mutation panic,
    /// every public method must NOT panic:
    ///   - fallible send/cut methods → `Err(MuxPublisherError::LockPoisoned)`
    ///   - infallible stats methods → return a value without panicking
    ///   - `finish` → returns `Ok(publisher)` by recovering the poisoned guard
    #[test]
    fn lock_poison_no_panic_and_correct_error() {
        // Build a publisher whose push_ts panics.  The muxer will produce TS
        // bytes on the first valid video push, calling push_ts and triggering
        // the panic while the inner Mutex guard is held — poisoning the mutex.
        let pub_ = MuxPublisher::with_config(PanicPublisher, test_muxer_config()).unwrap();

        // Catch the panic so the test thread survives.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let nal = h264_au();
            let _ = pub_.push_video(&nal, Pts90khz::new(0), true);
        }));
        assert!(result.is_err(), "expected a panic from push_ts");

        // The inner mutex is now poisoned.  No subsequent call must panic.

        // All fallible push methods → LockPoisoned.
        assert!(
            matches!(
                pub_.push_video(&[], Pts90khz::new(0), false),
                Err(MuxPublisherError::LockPoisoned)
            ),
            "push_video: expected LockPoisoned"
        );
        assert!(
            matches!(
                pub_.push_klv(&[], Pts90khz::new(0), 0),
                Err(MuxPublisherError::LockPoisoned)
            ),
            "push_klv: expected LockPoisoned"
        );
        assert!(
            matches!(
                pub_.push_audio(&[], Pts90khz::new(0)),
                Err(MuxPublisherError::LockPoisoned)
            ),
            "push_audio: expected LockPoisoned"
        );
        assert!(
            matches!(
                pub_.push_subtitle(&[], Pts90khz::new(0)),
                Err(MuxPublisherError::LockPoisoned)
            ),
            "push_subtitle: expected LockPoisoned"
        );
        assert!(
            matches!(
                pub_.push_data(&[], Pts90khz::new(0)),
                Err(MuxPublisherError::LockPoisoned)
            ),
            "push_data: expected LockPoisoned"
        );
        assert!(
            matches!(pub_.cut_segment(), Err(MuxPublisherError::LockPoisoned)),
            "cut_segment: expected LockPoisoned"
        );

        // LockPoisoned kind → TransportBroken.
        assert_eq!(
            pub_.push_video(&[], Pts90khz::new(0), false)
                .unwrap_err()
                .kind(),
            crate::shell_error::ShellErrorKind::TransportBroken,
        );

        // Infallible methods recover the poisoned guard — must not panic.
        let _ = pub_.stats();
        let _ = pub_.publisher_stats();

        // finish recovers the poisoned guard and returns the publisher.
        pub_.finish()
            .expect("finish must succeed even on a poisoned lock");
    }

    /// A publisher whose `push_ts` says it was entered and then waits until
    /// the test drops the gate's sender: a push parked inside the sender's
    /// lock for as long as the test wants.
    struct GatedPublisher {
        entered: std::sync::mpsc::Sender<()>,
        gate: std::sync::mpsc::Receiver<()>,
    }

    impl Publisher for GatedPublisher {
        type Error = MemErr;
        fn push_ts(&mut self, _ts: &[u8]) -> Result<(), MemErr> {
            let _ = self.entered.send(());
            // An error is the dropped sender: the gate is open for good.
            let _ = self.gate.recv();
            Ok(())
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            Ok(())
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            PublisherStats::default()
        }
    }

    fn fields(s: MuxPublisherStats) -> (u64, u64, u64) {
        (s.bytes_pushed, s.drain_calls, s.cut_calls)
    }

    #[test]
    fn stats_answer_while_a_push_holds_the_sender() {
        use std::sync::mpsc;
        let (entered_tx, entered_rx) = mpsc::channel();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let mp = MuxPublisher::with_config(
            GatedPublisher {
                entered: entered_tx,
                gate: gate_rx,
            },
            test_muxer_config(),
        )
        .unwrap();
        let handle = mp.stats_handle();
        let deadline = tst_test_helpers::timing::scaled(Duration::from_secs(5));
        let (answer_tx, answer_rx) = mpsc::channel();
        std::thread::scope(|s| {
            let pusher = s.spawn(|| mp.push_video(&h264_au(), Pts90khz::new(0), true));
            entered_rx
                .recv_timeout(deadline)
                .expect("the push reached the publisher");
            // The push is now parked in `push_ts`, inside the sender's lock.
            s.spawn(|| {
                let _ = answer_tx.send(mp.stats());
            });
            let during = answer_rx.recv_timeout(deadline);
            let parked = !pusher.is_finished();
            // Open the gate before any assertion: the scope joins both
            // threads, and a reader still waiting for the lock needs the
            // push to end.
            drop(gate_tx);
            pusher.join().unwrap().unwrap();
            let during = during.expect("stats() answered while the push held the sender");
            assert!(parked, "the push ended before the read was made");
            assert_eq!(
                fields(during),
                (0, 0, 0),
                "the parked push had not counted anything yet"
            );
        });
        assert!(mp.stats().bytes_pushed > 0);
        assert_eq!(fields(handle.stats()), fields(mp.stats()));
    }

    #[test]
    fn the_stats_handle_is_send_sync_clone_and_debug() {
        fn check<T: Send + Sync + Clone + std::fmt::Debug>() {}
        check::<MuxPublisherStatsHandle>();
    }

    #[test]
    fn the_handle_and_stats_agree_after_every_push_and_cut() {
        let mp =
            MuxPublisher::with_config(MemoryPublisher { buffers: vec![] }, test_muxer_config())
                .unwrap();
        let handle = mp.stats_handle();
        // `MemoryPublisher` counts the bytes it was handed and opens a
        // buffer per cut: a record of the same pushes kept by other code.
        let check = |cuts: u64| {
            let s = handle.stats();
            assert_eq!(fields(s), fields(mp.stats()));
            assert_eq!(s.bytes_pushed, mp.publisher_stats().bytes_written);
            assert_eq!(s.cut_calls, cuts);
            s
        };
        assert_eq!(fields(check(0)), (0, 0, 0));
        let mut last = 0;
        let mut cuts = 0;
        for i in 0..6 {
            // Every keyframe after the first cuts: this publisher has no
            // segment duration.
            let key_frame = i % 2 == 0;
            mp.push_video(&h264_au(), Pts90khz::new(i * 3000), key_frame)
                .unwrap();
            if key_frame && i > 0 {
                cuts += 1;
            }
            let s = check(cuts);
            assert!(s.bytes_pushed > last, "push {i} added no bytes");
            assert!(s.drain_calls > 0);
            last = s.bytes_pushed;
        }
        mp.cut_segment().unwrap();
        assert_eq!(check(cuts + 1).cut_calls, 3);
    }

    #[test]
    fn the_handle_answers_after_finish_and_after_abort() {
        let build = || {
            let mp =
                MuxPublisher::with_config(MemoryPublisher { buffers: vec![] }, test_muxer_config())
                    .unwrap();
            mp.push_video(&h264_au(), Pts90khz::new(0), true).unwrap();
            mp.push_video(&h264_au(), Pts90khz::new(3000), false)
                .unwrap();
            let handle = mp.stats_handle();
            let before = handle.stats();
            assert!(before.bytes_pushed > 0);
            (mp, handle, before)
        };

        let (mp, handle, before) = build();
        let publisher = mp.finish().unwrap();
        let after = handle.stats();
        // `finish` closes the open segment: one more cut, no byte lost.
        assert_eq!(after.cut_calls, before.cut_calls + 1);
        assert_eq!(after.bytes_pushed, publisher.stats().bytes_written);
        drop(publisher);
        assert_eq!(fields(handle.clone().stats()), fields(after));

        let (mp, handle, before) = build();
        drop(mp.abort());
        assert_eq!(fields(handle.stats()), fields(before));
    }

    /// A publisher that counts the bytes it is handed and says when it is
    /// dropped, both through cells the test keeps.
    struct WatchedPublisher {
        handed: Arc<AtomicU64>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Drop for WatchedPublisher {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl Publisher for WatchedPublisher {
        type Error = MemErr;
        fn push_ts(&mut self, ts: &[u8]) -> Result<(), MemErr> {
            self.handed.fetch_add(ts.len() as u64, Ordering::SeqCst);
            Ok(())
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            Ok(())
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            PublisherStats::default()
        }
    }

    type Watched = (
        MuxPublisher<WatchedPublisher>,
        Arc<AtomicU64>,
        Arc<std::sync::atomic::AtomicBool>,
    );

    fn watched_publisher() -> Watched {
        let handed = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mp = MuxPublisher::with_config(
            WatchedPublisher {
                handed: handed.clone(),
                dropped: dropped.clone(),
            },
            test_muxer_config(),
        )
        .unwrap();
        (mp, handed, dropped)
    }

    #[test]
    fn the_handle_answers_the_last_values_after_the_publisher_is_dropped() {
        let (mp, handed, _dropped) = watched_publisher();
        let handle = mp.stats_handle();
        mp.push_video(&h264_au(), Pts90khz::new(0), true).unwrap();
        mp.push_video(&h264_au(), Pts90khz::new(3000), true)
            .unwrap();
        let before = mp.stats();
        assert!(before.bytes_pushed > 0 && before.cut_calls == 1);

        // Neither finished nor aborted: the shell just goes away.
        drop(mp);

        let after = handle.stats();
        // Whatever the drop's own drain sent is counted too.
        assert_eq!(after.bytes_pushed, handed.load(Ordering::SeqCst));
        assert!(after.bytes_pushed >= before.bytes_pushed);
        assert!(after.drain_calls >= before.drain_calls);
        assert_eq!(after.cut_calls, before.cut_calls, "a drop cuts nothing");
        assert_eq!(fields(handle.stats()), fields(after));
    }

    #[test]
    fn a_live_handle_does_not_keep_the_publisher_alive() {
        let (mp, _handed, dropped) = watched_publisher();
        let handle = mp.stats_handle();
        let second = handle.clone();
        mp.push_video(&h264_au(), Pts90khz::new(0), true).unwrap();
        assert!(!dropped.load(Ordering::SeqCst));

        drop(mp);

        assert!(
            dropped.load(Ordering::SeqCst),
            "the publisher outlived its shell because a statistics handle exists"
        );
        assert!(handle.stats().bytes_pushed > 0);
        assert_eq!(fields(second.stats()), fields(handle.stats()));
    }

    /// A publisher that takes its first push and panics inside the second.
    struct PanicsOnSecondPush(u32);

    impl Publisher for PanicsOnSecondPush {
        type Error = MemErr;
        fn push_ts(&mut self, _ts: &[u8]) -> Result<(), MemErr> {
            self.0 += 1;
            assert!(self.0 < 2, "intentional panic to poison the sender's lock");
            Ok(())
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            Ok(())
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            PublisherStats::default()
        }
    }

    #[test]
    fn the_handle_answers_after_the_senders_lock_was_poisoned() {
        let mp = MuxPublisher::with_config(PanicsOnSecondPush(0), test_muxer_config()).unwrap();
        let handle = mp.stats_handle();
        mp.push_video(&h264_au(), Pts90khz::new(0), true).unwrap();
        let before = handle.stats();
        assert_eq!(before.drain_calls, 1);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = mp.push_video(&h264_au(), Pts90khz::new(3000), false);
        }));
        assert!(panicked.is_err(), "the second push panics in the publisher");
        assert!(matches!(
            mp.push_video(&h264_au(), Pts90khz::new(6000), false),
            Err(MuxPublisherError::LockPoisoned)
        ));
        assert_eq!(fields(handle.stats()), fields(before));
        assert_eq!(fields(mp.stats()), fields(before));
    }

    struct RecordingPublisher {
        cuts: Vec<Duration>,
        /// Index into `cuts` of each cut that marked the next segment
        /// discontinuous.
        discontinuous: Vec<usize>,
        segment_duration: Option<Duration>,
    }

    impl Publisher for RecordingPublisher {
        type Error = MemErr;
        fn push_ts(&mut self, _ts: &[u8]) -> Result<(), MemErr> {
            Ok(())
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            self.cuts.push(Duration::ZERO);
            Ok(())
        }
        fn cut_segment_with_duration(&mut self, d: Duration) -> Result<(), MemErr> {
            self.cuts.push(d);
            Ok(())
        }
        fn cut_segment_discontinuous(&mut self, d: Duration) -> Result<(), MemErr> {
            self.discontinuous.push(self.cuts.len());
            self.cuts.push(d);
            Ok(())
        }
        fn segment_duration(&self) -> Option<Duration> {
            self.segment_duration
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            PublisherStats::default()
        }
    }

    fn h264_au() -> Vec<u8> {
        // AUD + one slice NAL + filler — the muxer packetizes the bytes; the
        // key_frame *bool* (not the NAL type) drives the segment cut.
        let mut v = vec![0x00, 0x00, 0x00, 0x01, 0x09, 0x10];
        v.extend([0x00, 0x00, 0x00, 0x01, 0x65]);
        v.extend(std::iter::repeat_n(0xab, 64));
        v
    }

    #[test]
    fn push_video_derives_media_duration_from_pts() {
        // Keyframes BEGIN segments (cut-before-push): IDR@0 is the stream
        // head — it opens the first segment and emits NO cut. P@9000, P@18000
        // extend it; IDR@270000 closes it with the PTS span 0..270000 =
        // 270000 ticks = 3.0 s, then begins the next segment.
        let p = RecordingPublisher {
            cuts: vec![],
            discontinuous: vec![],
            segment_duration: None,
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        let au = h264_au();
        mp.push_video(&au, Pts90khz::new(0), true).unwrap();
        mp.push_video(&au, Pts90khz::new(9000), false).unwrap();
        mp.push_video(&au, Pts90khz::new(18000), false).unwrap();
        mp.push_video(&au, Pts90khz::new(270000), true).unwrap();
        let p = mp.finish().unwrap();
        // One cut for the second IDR, one from `finish` closing the segment
        // it opened; the stream-head IDR emits none.
        assert_eq!(p.cuts.len(), 2, "stream-head IDR must not emit a cut");
        assert_eq!(p.cuts[1], Duration::ZERO, "single-AU segment");
        assert_eq!(
            p.cuts[0],
            Duration::from_nanos(270_000 * 1_000_000_000 / 90_000)
        );
    }

    #[test]
    fn finish_cuts_the_open_segment_with_its_media_duration() {
        // Fast ingestion: the open segment spans 0..2.5 s of media time.
        // `finish` must close it with that span, not leave the publisher to
        // fall back to wall-clock time.
        let p = RecordingPublisher {
            cuts: vec![],
            discontinuous: vec![],
            segment_duration: None,
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        let au = h264_au();
        mp.push_video(&au, Pts90khz::new(0), true).unwrap();
        mp.push_video(&au, Pts90khz::new(120_000), false).unwrap();
        mp.push_video(&au, Pts90khz::new(225_000), false).unwrap();
        let p = mp.finish().unwrap();
        assert_eq!(p.cuts, vec![Duration::from_millis(2500)]);
    }

    #[test]
    fn finish_without_video_cuts_nothing() {
        let p = RecordingPublisher {
            cuts: vec![],
            discontinuous: vec![],
            segment_duration: None,
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        assert!(mp.finish().unwrap().cuts.is_empty());
    }

    /// One recorded publisher operation, in call order.
    #[derive(Debug, PartialEq)]
    enum Op {
        /// A `push_ts` of this many bytes.
        Push(usize),
        /// A `cut_segment_with_duration` of this media duration.
        Cut(Duration),
        /// A `keyframe_driven` signal.
        KeyframeDriven,
    }

    /// Test double that records the exact interleaving of pushes and cuts so
    /// tests can prove a GOP's bytes land in the segment that BEGINS with its
    /// keyframe (i.e. all bytes of one GOP come before the cut, and the next
    /// keyframe's bytes come after it).
    struct OpLogPublisher {
        ops: Vec<Op>,
    }

    /// `ops` without the cut `finish` appends to close the open segment.
    fn without_closing_cut(mut ops: Vec<Op>) -> Vec<Op> {
        assert!(matches!(ops.last(), Some(Op::Cut(_))), "ops: {ops:?}");
        ops.pop();
        ops
    }

    impl Publisher for OpLogPublisher {
        type Error = MemErr;
        fn push_ts(&mut self, ts: &[u8]) -> Result<(), MemErr> {
            self.ops.push(Op::Push(ts.len()));
            Ok(())
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            self.ops.push(Op::Cut(Duration::ZERO));
            Ok(())
        }
        fn cut_segment_with_duration(&mut self, d: Duration) -> Result<(), MemErr> {
            self.ops.push(Op::Cut(d));
            Ok(())
        }
        fn keyframe_driven(&mut self) {
            self.ops.push(Op::KeyframeDriven);
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            PublisherStats::default()
        }
    }

    #[test]
    fn keyframe_begins_segment_push_before_cut() {
        // AU sequence K1 P P K2 P K3 at 9000-tick spacing. Segments begin with
        // their keyframe: the first GOP (K1 P P) is pushed BEFORE the first cut,
        // and K2's bytes land AFTER it. Exactly two cuts (for K2 and K3 — the
        // stream-head K1 emits none). First cut span = pts(K2) - pts(K1).
        let p = OpLogPublisher { ops: vec![] };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        let au = h264_au();
        let k1 = 0;
        let k2 = 3 * 9000; // K1 + 3 AUs (K1 P P) → K2 at index 3
        let k3 = 5 * 9000; // K2 + 2 AUs (K2 P) → K3 at index 5
        mp.push_video(&au, Pts90khz::new(k1), true).unwrap(); // K1
        mp.push_video(&au, Pts90khz::new(9000), false).unwrap(); // P
        mp.push_video(&au, Pts90khz::new(18000), false).unwrap(); // P
        mp.push_video(&au, Pts90khz::new(k2), true).unwrap(); // K2
        mp.push_video(&au, Pts90khz::new(4 * 9000), false).unwrap(); // P
        mp.push_video(&au, Pts90khz::new(k3), true).unwrap(); // K3
        let p = OpLogPublisher {
            ops: without_closing_cut(mp.finish().unwrap().ops),
        };

        // Exactly two cuts (K2, K3 — none for the stream-head K1).
        let cut_positions: Vec<usize> = p
            .ops
            .iter()
            .enumerate()
            .filter(|(_, op)| matches!(op, Op::Cut(_)))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(cut_positions.len(), 2, "ops: {:?}", p.ops);

        // Some GOP bytes were pushed before the first cut (K1 P P), and some
        // after it (K2 …) — proving segments begin with the keyframe.
        let first_cut = cut_positions[0];
        assert!(
            p.ops[..first_cut]
                .iter()
                .any(|op| matches!(op, Op::Push(_))),
            "K1 GOP bytes must precede the first cut; ops: {:?}",
            p.ops
        );
        assert!(
            p.ops[first_cut + 1..]
                .iter()
                .any(|op| matches!(op, Op::Push(_))),
            "K2 bytes must follow the first cut; ops: {:?}",
            p.ops
        );

        // First cut duration == pts(K2) - pts(K1).
        let first_cut_dur = match &p.ops[first_cut] {
            Op::Cut(d) => *d,
            _ => unreachable!(),
        };
        assert_eq!(
            first_cut_dur,
            Duration::from_nanos((k2 - k1) as u64 * 1_000_000_000 / 90_000)
        );
    }

    /// `MuxSender<Segmented<P>>` records the same pushes and cuts as the
    /// `MuxPublisher` shell over it, for the same access units.
    #[test]
    fn segmented_sender_matches_mux_publisher_ops() {
        use crate::mux_sender::MuxSender;
        let au = h264_au();
        // (PTS, key frame, accepted): the keyframe is refused once, and the
        // cut made for it is not made again.
        let feed = [
            (0i64, true, true),
            (9000, false, true),
            (270_000, true, false),
            (270_000, true, true),
        ];

        let mp =
            MuxPublisher::with_config(OpLogPublisher { ops: vec![] }, test_muxer_config()).unwrap();
        for (t, key, accepted) in feed {
            if accepted {
                mp.push_video(&au, Pts90khz::new(t), key).unwrap();
            } else {
                refuse(&mp, t, key);
            }
        }
        let expected = without_closing_cut(mp.finish().unwrap().ops);

        let sender = MuxSender::new(
            Segmented::new(OpLogPublisher { ops: vec![] }),
            test_muxer_config(),
        )
        .unwrap();
        for (t, key, accepted) in feed {
            let pts = Pts90khz::new(t);
            if accepted {
                sender.send_video(&au, pts, key).unwrap();
            } else {
                let refused = sender.send_video(&[0xAB; 64], pts, key).unwrap_err();
                assert_eq!(refused.input_consumed, Some(false), "{refused:?}");
            }
        }
        let got = sender.into_inner().into_publisher().ops;

        assert_eq!(got, expected);
        // The vector the shell recorded before it drained through a
        // `MuxSender`: one cut, 3 s wide, between the first two AUs' bytes
        // and the keyframe's.
        assert_eq!(
            got,
            [
                Op::Push(564),
                Op::Push(564),
                Op::Cut(Duration::from_secs(3)),
                Op::Push(564)
            ]
        );
    }

    /// `push_video_with_dts` writes a PES whose header carries both
    /// timestamps, and the demuxer reads the distinct DTS back.
    #[test]
    fn push_video_with_dts_serves_distinct_dts() {
        use tst_core::mpegts::demux::{DemuxEvent, Demuxer, SamplePayload};
        let mp =
            MuxPublisher::with_config(MemoryPublisher { buffers: vec![] }, test_muxer_config())
                .unwrap();
        mp.push_video_with_dts(&h264_au(), Pts90khz::new(18000), Pts90khz::new(0), true)
            .unwrap();
        let ts: Vec<u8> = mp.finish().unwrap().buffers.concat();

        // PES flags byte 0xC0 (PTS and DTS present) follows the 6-byte
        // start-code prefix and the two marker bytes.
        let pes = ts
            .windows(4)
            .position(|w| w == [0x00, 0x00, 0x01, 0xE0])
            .expect("a video PES start");
        assert_eq!(ts[pes + 7], 0xC0, "PTS+DTS flags");
        assert_eq!(ts[pes + 8], 10, "PES header data length");

        let mut demux = Demuxer::new();
        demux.feed(&ts).unwrap();
        demux.flush();
        let mut saw_video = false;
        while let Some(event) = demux.next_event() {
            if let DemuxEvent::Sample {
                pts,
                dts,
                payload: SamplePayload::Video { .. },
                ..
            } = event
            {
                assert_eq!(pts, Pts90khz::new(18000));
                assert_eq!(dts, Some(Pts90khz::new(0)));
                saw_video = true;
            }
        }
        assert!(saw_video, "expected a video sample");
    }

    /// Two configured video streams leave `push_video_with_dts` without a
    /// target.
    #[test]
    fn push_video_with_dts_with_two_video_streams_is_ambiguous() {
        use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x100, VideoCodec::H264);
        prog.add_video(0x101, VideoCodec::H264);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        let mp = MuxPublisher::with_config(MemoryPublisher { buffers: vec![] }, b.build().unwrap())
            .unwrap();
        let err = mp
            .push_video_with_dts(&h264_au(), Pts90khz::new(3000), Pts90khz::new(0), true)
            .unwrap_err();
        assert!(
            matches!(
                err,
                MuxPublisherError::Mux(MuxError::AmbiguousTarget {
                    kind: MuxStreamKind::Video,
                    count: 2
                })
            ),
            "got {err:?}"
        );
    }

    /// A publisher failure surfaces as `MuxPublisherError::Publisher` with
    /// the publisher's own error, and the sender keeps the unsent bytes.
    #[test]
    fn publisher_error_is_handed_back_typed() {
        struct FailPush;
        impl Publisher for FailPush {
            type Error = MemErr;
            fn push_ts(&mut self, _: &[u8]) -> Result<(), MemErr> {
                Err(MemErr)
            }
            fn cut_segment(&mut self) -> Result<(), MemErr> {
                Ok(())
            }
            fn finish(self) -> Result<(), MemErr> {
                Ok(())
            }
            fn stats(&self) -> PublisherStats {
                PublisherStats::default()
            }
        }
        let mp = MuxPublisher::with_config(FailPush, test_muxer_config()).unwrap();
        let err = mp
            .push_video(&h264_au(), Pts90khz::new(0), true)
            .unwrap_err();
        assert!(matches!(err, MuxPublisherError::Publisher(MemErr)), "{err}");
        assert_eq!(
            err.kind(),
            crate::shell_error::ShellErrorKind::TransportBroken
        );
        assert_eq!(err.to_string(), "publisher error: memory");
    }

    /// `push_video_misp` splices the ST 0604 SEI; bytes demux to a Video
    /// sample from which `misp_time::extract` recovers the timestamp.
    #[test]
    fn push_video_misp_recovers_timestamp() {
        use tst_core::codec::misp_time::MispTimestamp;
        use tst_core::mpegts::demux::event::{DemuxEvent, SamplePayload};
        use tst_core::mpegts::demux::{Demuxer, DemuxerConfig};
        use tst_core::mpegts::mux::VideoCodec;

        let p = MemoryPublisher { buffers: vec![] };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();

        // AUD + SPS + PPS + IDR — canonical H.264 keyframe AU.
        let au: Vec<u8> = {
            fn nal(nal_type: u8, nri: u8, body: &[u8]) -> Vec<u8> {
                let mut v = vec![0x00, 0x00, 0x00, 0x01, (nri << 5) | nal_type];
                v.extend_from_slice(body);
                v
            }
            let mut au = Vec::new();
            au.extend(nal(9, 0b00, &[0xF0])); // AUD
            au.extend(nal(7, 0b11, &[0x42, 0xC0, 0x28])); // SPS
            au.extend(nal(8, 0b11, &[0xCE, 0x38])); // PPS
            au.extend(nal(5, 0b11, &[0x88, 0x84, 0x0A])); // IDR
            au
        };
        let misp = MispTimestamp::micros(0xDEAD_BEEF_0000_0001, 0x3F);
        mp.push_video_misp(&au, Pts90khz::new(0), true, &misp)
            .unwrap();

        let publisher = mp.finish().unwrap();
        // The MemoryPublisher accumulates TS bytes in its first buffer.
        let ts_bytes: Vec<u8> = publisher.buffers.into_iter().flatten().collect();
        assert!(
            !ts_bytes.is_empty(),
            "publisher must have received TS bytes"
        );

        let mut demuxer = Demuxer::with_config(DemuxerConfig::builder().build());
        demuxer.feed(&ts_bytes).unwrap();
        demuxer.flush();
        let mut found_misp: Option<MispTimestamp> = None;
        loop {
            match demuxer.next_event() {
                Some(DemuxEvent::Sample {
                    payload: SamplePayload::Video { raw, .. },
                    ..
                }) => {
                    let extracted =
                        tst_core::codec::misp_time::extract(&raw, VideoCodec::H264).unwrap();
                    if extracted.is_some() {
                        found_misp = extracted;
                        break;
                    }
                }
                Some(_) => {}
                None => break,
            }
        }
        let recovered = found_misp.expect("MISP timestamp must be present in demuxed AU");
        assert_eq!(recovered.value, misp.value, "timestamp value mismatch");
        assert_eq!(
            recovered.time_status, misp.time_status,
            "status byte mismatch"
        );
    }

    /// A publisher whose first `push_ts` fails; every offered buffer is
    /// recorded, failed or not.
    struct FailOncePublisher {
        offered: Vec<Vec<u8>>,
        has_failed: bool,
    }

    impl Publisher for FailOncePublisher {
        type Error = MemErr;
        fn push_ts(&mut self, ts: &[u8]) -> Result<(), MemErr> {
            self.offered.push(ts.to_vec());
            if self.has_failed {
                Ok(())
            } else {
                self.has_failed = true;
                Err(MemErr)
            }
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            Ok(())
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            PublisherStats::default()
        }
    }

    /// Fails `push_ts` on the listed call indices (counting every call) and
    /// records every offer and cut in order.
    struct FailAt {
        ops: Vec<Op>,
        fail: Vec<usize>,
    }

    impl Publisher for FailAt {
        type Error = MemErr;
        fn push_ts(&mut self, ts: &[u8]) -> Result<(), MemErr> {
            let call = self.ops.iter().filter(|o| matches!(o, Op::Push(_))).count();
            self.ops.push(Op::Push(ts.len()));
            if self.fail.contains(&call) {
                Err(MemErr)
            } else {
                Ok(())
            }
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            Ok(())
        }
        fn cut_segment_with_duration(&mut self, d: Duration) -> Result<(), MemErr> {
            self.ops.push(Op::Cut(d));
            Ok(())
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            PublisherStats::default()
        }
    }

    /// A keyframe access unit large enough that its muxer output spans
    /// three of the shell's 16 KiB chunks.
    fn big_au() -> Vec<u8> {
        let mut v = h264_au();
        v.extend(std::iter::repeat_n(0xab, 40 * 1024));
        v
    }

    /// Bytes the publisher accepted before the first cut: failed offers
    /// (the listed call indices) carry nothing.
    fn accepted_before_cut(ops: &[Op], fail: &[usize]) -> usize {
        ops.iter()
            .take_while(|o| !matches!(o, Op::Cut(_)))
            .filter_map(|o| match o {
                Op::Push(n) => Some(*n),
                _ => None,
            })
            .enumerate()
            .filter(|(i, _)| !fail.contains(i))
            .map(|(_, n)| n)
            .sum()
    }

    /// What `big_au()` muxes to when every push succeeds.
    fn big_au_reference_len() -> usize {
        let p = FailAt {
            ops: vec![],
            fail: vec![],
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        mp.push_video(&big_au(), Pts90khz::new(0), true).unwrap();
        accepted_before_cut(&mp.finish().unwrap().ops, &[])
    }

    /// `abort` returns the publisher without re-offering retained bytes or cutting.
    #[test]
    fn abort_discards_retained_bytes_and_cuts_nothing() {
        let mp = MuxPublisher::with_config(
            FailAt {
                ops: vec![],
                fail: vec![0],
            },
            test_muxer_config(),
        )
        .unwrap();
        assert!(mp.push_video(&h264_au(), Pts90khz::new(0), true).is_err());
        let p = mp.abort();
        let pushes = p.ops.iter().filter(|o| matches!(o, Op::Push(_))).count();
        assert_eq!(
            pushes, 1,
            "only the failed offer; abort re-offered: {:?}",
            p.ops
        );
        assert!(
            !p.ops.iter().any(|o| matches!(o, Op::Cut(_))),
            "abort cut a segment: {:?}",
            p.ops
        );
    }

    #[test]
    fn an_explicit_cut_after_a_failed_push_drains_the_tail_first() {
        let p = FailAt {
            ops: vec![],
            fail: vec![1],
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        mp.push_video(&big_au(), Pts90khz::new(0), true)
            .unwrap_err();
        mp.cut_segment().unwrap();
        let ops = mp.finish().unwrap().ops;
        let cut = ops.iter().position(|o| matches!(o, Op::Cut(_))).unwrap();
        assert!(
            ops[cut + 1..].iter().all(|o| !matches!(o, Op::Push(_))),
            "no old bytes after the cut: {ops:?}"
        );
        assert_eq!(
            accepted_before_cut(&ops, &[1]),
            big_au_reference_len(),
            "every byte of the AU lands before the cut: {ops:?}"
        );
    }

    #[test]
    fn finish_never_offers_bytes_after_its_closing_cut() {
        // The push fails, and finish's first retry fails too. `finish`
        // consumes the shell, so the op log is out of reach: the property
        // follows from `finish` failing before any cut is issued.
        let p = FailAt {
            ops: vec![],
            fail: vec![1, 2],
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        mp.push_video(&big_au(), Pts90khz::new(0), true)
            .unwrap_err();
        assert!(matches!(mp.finish(), Err(MuxPublisherError::Publisher(_))));
    }

    #[test]
    fn finish_after_a_recovered_retry_cuts_last() {
        let p = FailAt {
            ops: vec![],
            fail: vec![1],
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        mp.push_video(&big_au(), Pts90khz::new(0), true)
            .unwrap_err();
        let ops = mp.finish().unwrap().ops;
        assert!(matches!(ops.last(), Some(Op::Cut(_))), "{ops:?}");
        assert_eq!(
            accepted_before_cut(&ops, &[1]),
            big_au_reference_len(),
            "every byte of the AU lands before the cut: {ops:?}"
        );
    }

    /// Bytes a failed push left queued are offered before the closing cut,
    /// so they land in the segment it closes and no segment opens after it.
    #[test]
    fn finish_drains_queued_bytes_before_the_closing_cut() {
        let p = FailAt {
            ops: vec![],
            fail: vec![0],
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        mp.push_video(&h264_au(), Pts90khz::new(0), true)
            .unwrap_err();
        let ops = mp.finish().unwrap().ops;
        assert!(
            matches!(ops.last(), Some(Op::Cut(_))),
            "the closing cut comes last: {ops:?}"
        );
        assert!(
            ops.iter().filter(|o| matches!(o, Op::Push(_))).count() >= 2,
            "the failed bytes are offered again: {ops:?}"
        );
    }

    /// A failed `push_ts` keeps its bytes queued, and the next call offers
    /// them to the publisher again before anything newer.
    #[test]
    fn failed_push_ts_keeps_its_bytes_and_the_next_call_reoffers_them() {
        let p = FailOncePublisher {
            offered: vec![],
            has_failed: false,
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        let au = h264_au();
        let err = mp.push_video(&au, Pts90khz::new(0), true).unwrap_err();
        assert!(matches!(err, MuxPublisherError::Publisher(_)), "{err:?}");

        mp.push_video(&au, Pts90khz::new(3000), false).unwrap();
        let p = mp.finish().unwrap();
        assert!(p.offered.len() >= 2, "{} offers", p.offered.len());
        assert_eq!(
            p.offered[0], p.offered[1],
            "the failed buffer is the first thing offered again"
        );
    }

    /// `push_video_misp` with other than one video stream errors before the
    /// keyframe cuts a segment.
    #[test]
    fn push_video_misp_with_two_video_streams_errors_before_any_cut() {
        use tst_core::codec::misp_time::MispTimestamp;
        use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};

        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x100, VideoCodec::H264);
        prog.add_video(0x101, VideoCodec::H264);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        let cfg = b.build().unwrap();

        let mp = MuxPublisher::with_config(
            RecordingPublisher {
                cuts: vec![],
                discontinuous: vec![],
                segment_duration: None,
            },
            cfg,
        )
        .unwrap();
        let au = h264_au();
        let err = mp
            .push_video_misp(
                &au,
                Pts90khz::new(270_000),
                true,
                &MispTimestamp::micros(1, 0x1F),
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                MuxPublisherError::Mux(MuxError::AmbiguousTarget { count: 2, .. })
            ),
            "{err:?}"
        );
        assert_eq!(mp.stats().cut_calls, 0);
        assert!(mp.finish().unwrap().cuts.is_empty());
    }

    /// 90 kHz ticks as the `Duration` the shell computes for that span.
    fn ticks(t: i64) -> Duration {
        Duration::from_nanos(t as u64 * 1_000_000_000 / 90_000)
    }

    /// Push `feed` as `(pts ticks, key_frame)` video AUs through a publisher
    /// that reports `segment_duration`, and return the cut durations it
    /// received.
    fn cuts_for_feed(segment_duration: Option<Duration>, feed: &[(i64, bool)]) -> Vec<Duration> {
        feed_through(segment_duration, feed).cuts
    }

    /// Push `feed` as in [`cuts_for_feed`] and return the index of each cut
    /// that marked the next segment discontinuous.
    fn discontinuities_for_feed(
        segment_duration: Option<Duration>,
        feed: &[(i64, bool)],
    ) -> Vec<usize> {
        feed_through(segment_duration, feed).discontinuous
    }

    /// The publisher after `feed` and `finish`, with `finish`'s closing cut
    /// removed from `cuts`.
    fn feed_through(
        segment_duration: Option<Duration>,
        feed: &[(i64, bool)],
    ) -> RecordingPublisher {
        let p = RecordingPublisher {
            cuts: vec![],
            discontinuous: vec![],
            segment_duration,
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        let au = h264_au();
        for &(t, key) in feed {
            mp.push_video(&au, Pts90khz::new(t), key).unwrap();
        }
        let cut_calls = mp.stats().cut_calls;
        let mut p = mp.finish().unwrap();
        // `finish` closes the open segment last, never as a discontinuity.
        let closing = p.cuts.pop();
        assert!(closing.is_some(), "finish must close the open segment");
        assert!(
            p.discontinuous.iter().all(|&i| i < p.cuts.len()),
            "finish marked its cut discontinuous: {:?}",
            p.discontinuous
        );
        assert_eq!(cut_calls, p.cuts.len() as u64, "cuts: {:?}", p.cuts);
        p
    }

    /// Frames `0..=last_frame`, `frame_ticks` apart, with `keys` marked as
    /// keyframes, through [`cuts_for_feed`].
    fn cuts_for(
        segment_duration: Option<Duration>,
        frame_ticks: i64,
        last_frame: i64,
        keys: &[i64],
    ) -> Vec<Duration> {
        let feed: Vec<(i64, bool)> = (0..=last_frame)
            .map(|f| (f * frame_ticks, keys.contains(&f)))
            .collect();
        cuts_for_feed(segment_duration, &feed)
    }

    /// Wraps an [`OpLogPublisher`] and reports `.1` as its bound.
    struct Bounded(OpLogPublisher, Option<Duration>);

    impl Publisher for Bounded {
        type Error = MemErr;
        fn push_ts(&mut self, ts: &[u8]) -> Result<(), MemErr> {
            self.0.push_ts(ts)
        }
        fn push_muxed_ts(&mut self, ts: &[u8]) -> Result<(), MemErr> {
            self.0.push_muxed_ts(ts)
        }
        fn cut_if_due(&mut self) -> Result<bool, MemErr> {
            self.0.cut_if_due()
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            self.0.cut_segment()
        }
        fn cut_segment_with_duration(&mut self, d: Duration) -> Result<(), MemErr> {
            self.0.cut_segment_with_duration(d)
        }
        fn segment_duration(&self) -> Option<Duration> {
            self.1
        }
        fn keyframe_driven(&mut self) {
            self.0.keyframe_driven();
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            PublisherStats::default()
        }
    }

    /// A publisher that reports a bound gets a `keyframe_driven` signal before
    /// each video AU's bytes, none at construction and none for an AU the
    /// muxer refuses; one that reports no bound gets nothing. No cut is sent
    /// for it.
    #[test]
    fn a_bounded_publisher_is_told_of_every_accepted_video_au() {
        for bound in [TARGET, None] {
            let p = Bounded(OpLogPublisher { ops: vec![] }, bound);
            let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
            assert!(
                mp.0.with_transport(|t| t.publisher.0.ops.is_empty()),
                "nothing reaches the publisher at construction"
            );
            refuse(&mp, 0, true);
            assert!(
                mp.0.with_transport(|t| t.publisher.0.ops.is_empty()),
                "nor does anything of a refused AU"
            );
            mp.push_video(&h264_au(), Pts90khz::new(0), true).unwrap();
            mp.push_video(&h264_au(), Pts90khz::new(3000), false)
                .unwrap();
            assert_eq!(mp.stats().cut_calls, 0, "no segment was closed");
            let ops = without_closing_cut(mp.finish().unwrap().0.ops);
            match bound {
                Some(_) => {
                    let signals = ops.iter().filter(|o| **o == Op::KeyframeDriven).count();
                    assert_eq!(signals, 2, "ops: {ops:?}");
                    assert_eq!(ops[0], Op::KeyframeDriven, "ops: {ops:?}");
                    assert!(matches!(ops.last(), Some(Op::Push(_))), "ops: {ops:?}");
                }
                None => assert!(ops.iter().all(|o| matches!(o, Op::Push(_))), "{ops:?}"),
            }
        }
    }

    /// The signal comes once for each accepted picture, right before its first
    /// bytes and after the cut it causes; a picture's further bytes, other
    /// units and refused pictures send none.
    #[test]
    fn what_the_publisher_sees_in_order() {
        let p = Bounded(OpLogPublisher { ops: vec![] }, TARGET);
        let mp = MuxPublisher::with_config(p, all_kinds_config()).unwrap();
        let klv = |pts| mp.push_klv(&[0x11; 40], Pts90khz::new(pts), 0).unwrap();
        let video = |au: &[u8], pts, key| mp.push_video(au, Pts90khz::new(pts), key).unwrap();
        // More than two sends of 16 KiB.
        let mut big = vec![0, 0, 0, 1, 0x65];
        big.resize(40 * 1024, 0x55);

        klv(0);
        video(&h264_au(), 0, true);
        video(&h264_au(), 9_000, false);
        // Cuts, and is not told of.
        refuse(&mp, 360_000, true);
        klv(360_000);
        video(&big, 360_090, false);
        refuse(&mp, 361_000, false);
        klv(361_000);
        video(&h264_au(), 720_090, true);

        let ops = without_closing_cut(mp.finish().unwrap().0.ops);
        let seen: Vec<&str> = ops
            .iter()
            .map(|op| match op {
                Op::Push(_) => "push",
                Op::Cut(_) => "cut",
                Op::KeyframeDriven => "told",
            })
            .collect();
        let want = "push told push told push cut push told push push push push cut told push";
        assert_eq!(seen.join(" "), want, "{ops:?}");
    }

    /// Records each cut as (media duration, marks the next segment), and says
    /// it has cut `forced` times by itself.
    #[derive(Default)]
    struct SelfCutting {
        cuts: Vec<(Duration, bool)>,
        forced: u64,
    }

    impl Publisher for SelfCutting {
        type Error = MemErr;
        fn push_ts(&mut self, _ts: &[u8]) -> Result<(), MemErr> {
            Ok(())
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            unreachable!("the shell states a duration")
        }
        fn cut_segment_with_duration(&mut self, d: Duration) -> Result<(), MemErr> {
            self.cuts.push((d, false));
            Ok(())
        }
        fn cut_segment_discontinuous(&mut self, d: Duration) -> Result<(), MemErr> {
            self.cuts.push((d, true));
            Ok(())
        }
        fn segment_duration(&self) -> Option<Duration> {
            TARGET
        }
        fn forced_cuts(&self) -> u64 {
            self.forced
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            PublisherStats::default()
        }
    }

    /// Video at 10 s and 10.1 s, then the publisher cuts by itself.
    fn shell_after_a_publisher_cut() -> MuxPublisher<SelfCutting> {
        let mp = MuxPublisher::with_config(SelfCutting::default(), test_muxer_config()).unwrap();
        for pts in [900_000, 909_000] {
            mp.push_video(&h264_au(), Pts90khz::new(pts), pts == 900_000)
                .unwrap();
        }
        mp.0.with_transport(|t| t.publisher.forced += 1);
        mp
    }

    /// The first AU after the publisher's own cut begins a segment, leaves the
    /// closed one's duration to the publisher, and marks the new one only when
    /// its PTS left the timeline. Media time is counted from that AU again.
    #[test]
    fn video_after_a_publishers_own_cut_begins_a_segment() {
        for (pts, key, marked) in [
            (918_000, true, false),
            (918_000, false, false),
            (1_800_000, true, true),
            (1_800_000, false, true),
            (0, false, true),
        ] {
            let mp = shell_after_a_publisher_cut();
            mp.push_video(&h264_au(), Pts90khz::new(pts), key).unwrap();
            mp.push_video(&h264_au(), Pts90khz::new(pts + 9_000), false)
                .unwrap();
            assert_eq!(
                mp.finish().unwrap().cuts,
                [
                    (Duration::ZERO, marked),
                    (Duration::from_millis(100), false)
                ],
                "video returns at {pts}, keyframe {key}"
            );
        }
    }

    /// The segment open after the publisher's own cut holds no video: the
    /// span of the video before it is not its duration.
    #[test]
    fn a_segment_without_video_is_timed_by_its_publisher() {
        let mp = shell_after_a_publisher_cut();
        mp.cut_segment().unwrap();
        assert_eq!(mp.finish().unwrap().cuts, [(Duration::ZERO, false)]);
        let mp = shell_after_a_publisher_cut();
        assert_eq!(mp.finish().unwrap().cuts, [(Duration::ZERO, false)]);
    }

    /// Video, KLV, audio, subtitle and data, on the PIDs 0x100 to 0x104.
    fn all_kinds_config() -> MuxerConfig {
        use tst_core::mpegts::mux::{
            AudioCodec, KlvStreamType, MuxerProgramConfigBuilder, SubtitleCodec, VideoCodec,
        };
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x100, VideoCodec::H264);
        prog.add_klv(0x101, KlvStreamType::PrivateData, true);
        prog.add_audio(0x102, AudioCodec::Aac);
        prog.add_subtitle(0x103, SubtitleCodec::WebVttInTs);
        prog.add_data(0x104, 0xF0, true);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        b.build().unwrap()
    }

    /// Push one unit of each kind, 1 ms apart, in the order of the PIDs.
    fn push_all_kinds<P: Publisher + Send>(
        mp: &MuxPublisher<P>,
        at_ms: i64,
    ) -> Result<(), MuxPublisherError<P::Error>> {
        let pts = |i| Pts90khz::from_millis(at_ms + i);
        mp.push_video(&h264_au(), pts(0), true)?;
        mp.push_klv(&[0x11; 40], pts(1), 0)?;
        mp.push_audio(&[0x22; 40], pts(2))?;
        mp.push_subtitle(&[0x33; 40], pts(3))?;
        mp.push_data(&[0x44; 40], pts(4))
    }

    fn pids(ts: &[u8]) -> Vec<u16> {
        ts.chunks(188)
            .map(|p| u16::from_be_bytes([p[1] & 0x1F, p[2]]))
            .collect()
    }

    /// Cuts by its own clock when asked, `due` times; `broken` fails the ask
    /// and the shell's cut, after it `closes` the segment or with it open.
    #[derive(Default)]
    struct Clocked {
        segments: Vec<Vec<u8>>,
        asked: u32,
        due: u32,
        broken: bool,
        closes: bool,
        closed: bool,
    }

    impl Clocked {
        fn fail_if_broken(&mut self) -> Result<(), MemErr> {
            if !self.broken {
                return Ok(());
            }
            self.closed |= self.closes;
            Err(MemErr)
        }
    }

    impl Publisher for Clocked {
        type Error = MemErr;
        fn push_ts(&mut self, ts: &[u8]) -> Result<(), MemErr> {
            if self.segments.is_empty() || std::mem::take(&mut self.closed) {
                self.segments.push(Vec::new());
            }
            self.segments.last_mut().unwrap().extend_from_slice(ts);
            Ok(())
        }
        fn cut_if_due(&mut self) -> Result<bool, MemErr> {
            self.asked += 1;
            self.fail_if_broken()?;
            let cut = self.due > 0;
            if cut {
                self.due -= 1;
                self.segments.push(Vec::new());
            }
            Ok(cut)
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            self.fail_if_broken()
        }
        fn segment_duration(&self) -> Option<Duration> {
            TARGET
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            let mut s = PublisherStats::default();
            let open = !self.segments.is_empty() && !self.closed;
            s.current_segment_age = open.then_some(Duration::ZERO);
            s
        }
    }

    /// The publisher is asked before every unit but video, and the unit it
    /// cuts for comes after PAT and PMT, whatever its kind.
    #[test]
    fn a_cut_by_the_publishers_clock_is_followed_by_pat_and_pmt() {
        let mp = MuxPublisher::with_config(Clocked::default(), all_kinds_config()).unwrap();
        push_all_kinds(&mp, 0).unwrap();
        mp.0.with_transport(|t| {
            assert_eq!(t.publisher.asked, 4);
            t.publisher.due = 4;
        });
        push_all_kinds(&mp, 10).unwrap();
        let p = mp.finish().unwrap();
        assert_eq!(p.asked, 8);
        let begins: Vec<Vec<u16>> = p.segments.iter().map(|s| pids(s)[..3].to_vec()).collect();
        let want = [0x100, 0x101, 0x102, 0x103, 0x104].map(|pid| vec![0, 0x1000, pid]);
        assert_eq!(begins, want);
    }

    /// A cut that fails is the publisher's error, and nothing of the unit is
    /// muxed: the caller may push it again.
    #[test]
    fn a_failed_cut_by_the_publishers_clock_refuses_the_unit() {
        let mp = MuxPublisher::with_config(Clocked::default(), all_kinds_config()).unwrap();
        push_all_kinds(&mp, 0).unwrap();
        let before = mp.0.with_transport(|t| {
            t.publisher.broken = true;
            t.publisher.segments.clone()
        });
        let err = mp.push_klv(&[0x11; 40], Pts90khz::from_millis(10), 0);
        assert!(matches!(err, Err(MuxPublisherError::Publisher(MemErr))));
        mp.0.with_transport(|t| t.publisher.broken = false);
        assert_eq!(mp.finish().unwrap().segments, before);
    }

    /// A cut that fails with its segment closed is followed by PAT and PMT,
    /// once; one that leaves the segment open adds no table to it.
    #[test]
    fn a_failed_cut_is_followed_by_tables_only_if_it_closed_the_segment() {
        for what in ["clock", "caller", "video", "caller, video next"] {
            for closes in [true, false] {
                let mp = MuxPublisher::with_config(Clocked::default(), all_kinds_config()).unwrap();
                push_all_kinds(&mp, 0).unwrap();
                let broken = |broken| {
                    mp.0.with_transport(|t| {
                        t.publisher.broken = broken;
                        t.publisher.closes = closes;
                    });
                };
                let klv = |at| mp.push_klv(&[0x11; 40], Pts90khz::from_millis(at), 0);
                broken(true);
                let failed = match what {
                    "clock" => klv(10),
                    "caller" | "caller, video next" => mp.cut_segment(),
                    // Past the bound: a cut whatever the frame is.
                    _ => mp.push_video(&h264_au(), Pts90khz::from_millis(60_000), true),
                };
                assert!(matches!(failed, Err(MuxPublisherError::Publisher(MemErr))));
                broken(false);
                let next = if what == "caller, video next" {
                    mp.push_video(&h264_au(), Pts90khz::from_millis(11), false)
                        .unwrap();
                    0x100
                } else {
                    klv(11).unwrap();
                    0x101
                };
                klv(12).unwrap();
                let segments = mp.finish().unwrap().segments;
                let got: Vec<Vec<u16>> = segments.iter().map(|s| pids(s)).collect();
                let first = vec![0, 0x1000, 0x100, 0x101, 0x102, 0x103, 0x104];
                let want = if closes {
                    vec![first, vec![0, 0x1000, next, 0x101]]
                } else {
                    vec![[first, vec![next, 0x101]].concat()]
                };
                assert_eq!(got, want, "{what}, closes: {closes}");
            }
        }
    }

    /// Records the media duration of each cut that closed a segment. A cut
    /// made while `fails` is set fails: after it closed its segment, as when
    /// the playlist cannot be written, or with the segment `kept_open`.
    #[derive(Default)]
    struct FailsACut {
        cuts: Vec<Duration>,
        open: bool,
        fails: bool,
        kept_open: bool,
    }

    impl Publisher for FailsACut {
        type Error = MemErr;
        fn push_ts(&mut self, _ts: &[u8]) -> Result<(), MemErr> {
            self.open = true;
            Ok(())
        }
        fn cut_segment(&mut self) -> Result<(), MemErr> {
            unreachable!("the shell states a duration")
        }
        fn cut_segment_with_duration(&mut self, d: Duration) -> Result<(), MemErr> {
            let fails = std::mem::take(&mut self.fails);
            if fails && self.kept_open {
                return Err(MemErr);
            }
            if std::mem::take(&mut self.open) {
                self.cuts.push(d);
            }
            if fails { Err(MemErr) } else { Ok(()) }
        }
        fn segment_duration(&self) -> Option<Duration> {
            TARGET
        }
        fn finish(self) -> Result<(), MemErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            let mut s = PublisherStats::default();
            s.current_segment_age = self.open.then_some(Duration::ZERO);
            s
        }
    }

    /// A cut that fails after it closed its segment has ended that segment's
    /// media time: the next one is timed from its own first video unit. One
    /// that fails with the segment open leaves its start where it was.
    #[test]
    fn a_failed_cut_that_closed_its_segment_ends_its_media_time() {
        for (kept_open, want) in [
            (false, vec![ticks(90_000), ticks(3_600)]),
            (true, vec![ticks(97_200)]),
        ] {
            let mp = MuxPublisher::with_config(FailsACut::default(), test_muxer_config()).unwrap();
            let video = |pts, key| mp.push_video(&h264_au(), Pts90khz::new(pts), key);
            video(0, true).unwrap();
            video(90_000, false).unwrap();
            mp.0.with_transport(|t| {
                t.publisher.fails = true;
                t.publisher.kept_open = kept_open;
            });
            let failed = mp.cut_segment();
            assert!(matches!(failed, Err(MuxPublisherError::Publisher(MemErr))));
            video(93_600, false).unwrap();
            video(97_200, false).unwrap();
            mp.cut_segment().unwrap();
            let cuts = mp.finish().unwrap().cuts;
            assert_eq!(
                cuts, want,
                "the failed cut kept its segment open: {kept_open}"
            );
        }
    }

    /// A publisher that does not take part gets what the muxer makes, byte for
    /// byte: no cut and no extra table.
    #[test]
    fn a_publisher_without_a_clock_gets_the_muxers_bytes() {
        let p = MemoryPublisher { buffers: vec![] };
        let mp = MuxPublisher::with_config(p, all_kinds_config()).unwrap();
        push_all_kinds(&mp, 0).unwrap();
        // No second keyframe: this publisher has no bound, so one would cut.
        let mut muxer = Muxer::new(all_kinds_config()).unwrap();
        let pts = |ms| Pts90khz::from_millis(ms);
        muxer.push_video(&h264_au(), pts(0), true).unwrap();
        muxer.push_klv(&[0x11; 40], pts(1), 0).unwrap();
        muxer.push_audio(&[0x22; 40], pts(2)).unwrap();
        muxer.push_subtitle(pts(3), &[0x33; 40]).unwrap();
        muxer.push_data(&[0x44; 40], pts(4)).unwrap();
        for i in 5..60 {
            mp.push_klv(&[0x11; 40], pts(i), 0).unwrap();
            muxer.push_klv(&[0x11; 40], pts(i), 0).unwrap();
        }
        let mut want = vec![0; 188 * 200];
        let n = muxer.pull(&mut want);
        assert_eq!(
            mp.0.with_transport(|t| t.publisher.buffers.concat()),
            want[..n]
        );
    }

    /// Bytes that reach the publisher before the first video AU (metadata
    /// pushed first) do not suppress the signal, and it closes nothing: the
    /// metadata stays in the segment the first GOP joins.
    #[test]
    fn metadata_before_the_first_video_au_still_signals_keyframe_driven() {
        use tst_core::mpegts::mux::{MuxerProgramConfigBuilder, VideoCodec};
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x100, VideoCodec::H264);
        prog.add_data(0x101, 0xF0, /*carries_pts=*/ true);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        let cfg = b.build().unwrap();
        let mp = MuxPublisher::with_config(Bounded(OpLogPublisher { ops: vec![] }, TARGET), cfg)
            .unwrap();
        mp.push_data(&[0x42; 64], Pts90khz::new(0)).unwrap();
        mp.push_video(&h264_au(), Pts90khz::new(0), true).unwrap();
        let ops = without_closing_cut(mp.finish().unwrap().0.ops);
        let signal = ops.iter().position(|o| *o == Op::KeyframeDriven);
        assert!(matches!(signal, Some(i) if i > 0), "ops: {ops:?}");
        assert!(matches!(ops[0], Op::Push(_)), "ops: {ops:?}");
        assert_eq!(
            ops.iter().filter(|o| matches!(o, Op::Cut(_))).count(),
            0,
            "nothing is cut: {ops:?}"
        );
        assert_eq!(
            ops.iter().filter(|o| **o == Op::KeyframeDriven).count(),
            1,
            "ops: {ops:?}"
        );
    }

    const TARGET: Option<Duration> = Some(Duration::from_secs(4));
    /// One frame at 30 fps.
    const FRAME_30FPS: i64 = 3000;

    #[test]
    fn keyframes_every_second_cut_at_the_target() {
        // 1 s GOPs under a 4 s target: the keyframes at 1, 2 and 3 s do not
        // cut; the ones at 4 and 8 s do, each closing exactly four GOPs.
        let keys: Vec<i64> = (0..=9).map(|s| s * 30).collect();
        let cuts = cuts_for(TARGET, FRAME_30FPS, 9 * 30, &keys);
        assert_eq!(cuts, [Duration::from_secs(4), Duration::from_secs(4)]);
    }

    #[test]
    fn a_five_second_gop_is_cut_before_the_rounding_boundary() {
        // Keyframes at 0 and 5 s under a 4 s target. The frame at 402 000
        // ticks is the first whose next frame would end the segment at
        // 4.5 s, so the segment is cut before it; the keyframe at 5 s opens
        // no segment because only 0.533 s have passed since that cut.
        let cuts = cuts_for(TARGET, FRAME_30FPS, 6 * 30, &[0, 150]);
        assert_eq!(cuts, [ticks(402_000)], "cuts: {cuts:?}");
        assert!(
            cuts[0] >= Duration::from_millis(4400) && cuts[0] < Duration::from_millis(4500),
            "forced cut {:?} must round to the 4 s target",
            cuts[0]
        );
    }

    #[test]
    fn a_keyframe_after_a_forced_cut_waits_for_the_target() {
        // Forced cut at 402 000 ticks (4.467 s), then keyframes at 5, 6, 7
        // and 8 s: all under 4 s from the forced cut, so none cuts. The
        // keyframe at 8.5 s is 4.033 s after it and cuts.
        let cuts = cuts_for(TARGET, FRAME_30FPS, 9 * 30, &[0, 150, 180, 210, 240, 255]);
        assert_eq!(
            cuts,
            [ticks(402_000), ticks(765_000 - 402_000)],
            "cuts: {cuts:?}"
        );
    }

    #[test]
    fn a_publisher_without_a_segment_duration_cuts_on_every_keyframe() {
        // No bound: every keyframe after the first cuts, and a 5 s GOP is
        // not cut early.
        let cuts = cuts_for(None, FRAME_30FPS, 8 * 30, &[0, 30, 60, 210]);
        assert_eq!(
            cuts,
            [
                Duration::from_secs(1),
                Duration::from_secs(1),
                Duration::from_secs(5)
            ]
        );
    }

    #[test]
    fn one_frame_per_second_never_exceeds_the_target() {
        // At 1 fps the frame at 4 s would let the segment run to 5 s, so it
        // opens the next segment; the keyframe at 5 s is 1 s into that one.
        let cuts = cuts_for(TARGET, 90_000, 6, &[0, 5]);
        assert_eq!(cuts, [Duration::from_secs(4)]);
    }

    /// 1 s GOPs at 30 fps from 20 s to 25 s, then the same from 15 s: the
    /// timeline restarts 10 s earlier.
    fn backward_step_feed() -> Vec<(i64, bool)> {
        let base = 20 * 90_000;
        let mut feed: Vec<(i64, bool)> = (0..=150)
            .map(|f| (base + f * FRAME_30FPS, f % 30 == 0))
            .collect();
        let restart = 15 * 90_000;
        feed.extend((0..=150).map(|f| (restart + f * FRAME_30FPS, f % 30 == 0)));
        feed
    }

    #[test]
    fn a_backward_pts_step_cuts_and_restarts_the_timeline() {
        // One cut at 24 s (4.000). Then the timeline restarts at 15 s: the
        // open segment (24 s .. 25 s) closes at the last AU of the old
        // timeline, 1.000 s, and the new timeline cuts again 4 s in, at 19 s.
        let cuts = cuts_for_feed(TARGET, &backward_step_feed());
        assert_eq!(
            cuts,
            [
                Duration::from_secs(4),
                Duration::from_secs(1),
                Duration::from_secs(4)
            ],
            "cuts: {cuts:?}"
        );
    }

    const W: i64 = 1 << 33;

    #[test]
    fn an_unbounded_publisher_spans_a_raw_pts_wrap() {
        let cuts = cuts_for_feed(None, &[(W - 9000, true), (W - 6000, false), (3000, true)]);
        assert_eq!(cuts, [ticks(12_000)]);
    }

    #[test]
    fn a_bounded_publisher_continues_across_a_raw_pts_wrap() {
        let feed: Vec<(i64, bool)> = (0..=150)
            .map(|f| ((W - 180_000 + f * FRAME_30FPS).rem_euclid(W), f % 30 == 0))
            .collect();
        assert_eq!(cuts_for_feed(TARGET, &feed), [Duration::from_secs(4)]);
        assert!(discontinuities_for_feed(TARGET, &feed).is_empty());
    }

    #[test]
    fn an_encoder_reset_is_marked_discontinuous() {
        // The feed of a_backward_pts_step_cuts_and_restarts_the_timeline.
        assert_eq!(discontinuities_for_feed(TARGET, &backward_step_feed()), [1]);
    }

    #[test]
    fn an_unbounded_publisher_cuts_and_marks_a_backward_reset_on_a_non_keyframe() {
        let feed = [(900_000, true), (903_000, false), (0, false)];
        assert_eq!(cuts_for_feed(None, &feed), [ticks(3000)]);
        assert_eq!(discontinuities_for_feed(None, &feed), [0]);
    }

    /// RFC 8216 §4.3.3.1: no EXTINF may round above the target.
    #[test]
    fn a_gap_longer_than_the_last_closes_at_the_previous_unit_and_starts_a_new_timeline() {
        let feed = [(0, true), (90_000, false), (261_000, true)];
        let bound = Some(Duration::from_secs(1));
        assert_eq!(
            cuts_for_feed(bound, &feed),
            [Duration::from_secs(1), Duration::from_secs(1)]
        );
        assert_eq!(discontinuities_for_feed(bound, &feed), [1]);
    }

    #[test]
    fn a_lost_run_of_frames_does_not_overshoot_the_target() {
        // 40 ms frames to 4.440 s, then the next AU at 4.800 s (target 4).
        let mut feed: Vec<(i64, bool)> = (0..=111).map(|f| (f * 3600, f == 0)).collect();
        feed.push((432_000, false));
        let cuts = cuts_for_feed(TARGET, &feed);
        assert_eq!(cuts, [ticks(111 * 3600 + 3600)]); // 4.480 s
        assert!(cuts.iter().all(|d| d.as_secs_f64().round() <= 4.0));
        assert_eq!(discontinuities_for_feed(TARGET, &feed), [0]);
    }

    /// The cap a gap cut closes at under `bound`: just below
    /// `bound + FORCED_CUT_MARGIN`.
    fn gap_cap(bound: Duration) -> Duration {
        bound + FORCED_CUT_MARGIN - ticks(1)
    }

    #[test]
    fn a_gap_after_the_stream_head_alone_closes_at_the_cap() {
        // The segment's only AU is the stream head, so no frame interval is
        // known: the cut closes at the cap, not at zero.
        let feed = [(0, true), (180_000, false)];
        let bound = Some(Duration::from_secs(1));
        assert_eq!(
            cuts_for_feed(bound, &feed),
            [gap_cap(Duration::from_secs(1))]
        );
        assert_eq!(discontinuities_for_feed(bound, &feed), [0]);
    }

    #[test]
    fn a_gap_after_a_lone_reset_unit_closes_at_the_cap() {
        // The reset closes the one-AU segment at its previous AU (zero); the
        // restart AU then stands alone, its backward step giving no
        // interval, so the gap that follows closes at the cap.
        let feed = [(900_000, true), (0, false), (180_000, false)];
        let bound = Some(Duration::from_secs(1));
        assert_eq!(
            cuts_for_feed(bound, &feed),
            [Duration::ZERO, gap_cap(Duration::from_secs(1))]
        );
        assert_eq!(discontinuities_for_feed(bound, &feed), [0, 1]);
    }

    /// A source that plays the same 2 s again and again under a 4 s target:
    /// each restart lies after the open segment's start, and more than 1 s
    /// before the unit pushed last.
    #[test]
    fn a_restart_to_after_the_segments_start_cuts_and_is_marked() {
        let lap: Vec<(i64, bool)> = (0..60).map(|f| (f * FRAME_30FPS, f == 0)).collect();
        let feed = [lap.clone(), lap.clone(), lap].concat();
        let to_last = ticks(59 * FRAME_30FPS);
        assert_eq!(cuts_for_feed(TARGET, &feed), [to_last, to_last]);
        assert_eq!(discontinuities_for_feed(TARGET, &feed), [0, 1]);
    }

    /// The step back that counts is one of more than 1 s from the unit pushed
    /// last, to no later than the highest unit pushed before the timeline's
    /// highest one: a picture reordered behind a later one lies after it.
    #[test]
    fn a_step_back_is_a_restart_by_its_length_and_by_where_it_lands() {
        // No cut of another kind under this bound.
        let bound = Some(Duration::from_secs(60));
        let cuts = |back: &[i64]| {
            let feed: Vec<(i64, bool)> = back.iter().map(|&t| (t, t == 0)).collect();
            let seen = feed_through(bound, &feed);
            (seen.cuts, seen.discontinuous)
        };
        let none = (vec![], vec![]);
        // Exactly 1 s back, and one tick more.
        assert_eq!(cuts(&[0, 90_000, 180_000, 90_000]), none);
        let restart = (vec![ticks(180_000)], vec![0]);
        assert_eq!(cuts(&[0, 90_000, 180_000, 89_999]), restart);
        // As far back, behind a unit that came after the timeline's first.
        assert_eq!(cuts(&[0, 180_000, 89_999]), none);
        // 2 s back: onto the unit before the highest, and one tick after it.
        let restart = (vec![ticks(270_000)], vec![0]);
        assert_eq!(cuts(&[0, 90_000, 270_000, 90_000]), restart);
        assert_eq!(cuts(&[0, 90_000, 270_000, 90_001]), none);
        // Pictures reordered among themselves, behind one 8 s on.
        assert_eq!(cuts(&[0, 720_000, 360_000, 180_000, 540_000]), none);
    }

    /// The two marks belong to one timeline: after a restart from 100 s to
    /// zero, a picture reordered by 2 s on the new timeline is judged by
    /// that timeline's units, not by the 100 s it lies behind.
    #[test]
    fn after_a_restart_reordered_pictures_are_judged_on_the_new_timeline() {
        let old = [(9_000_000, true), (9_045_000, false)];
        let new = [0, 225_000, 45_000, 90_000, 135_000, 180_000].map(|t| (t, t == 0));
        let seen = feed_through(
            Some(Duration::from_secs(60)),
            &[&old[..], &new[..]].concat(),
        );
        assert_eq!(seen.cuts, [ticks(45_000)]);
        assert_eq!(seen.discontinuous, [0]);
    }

    /// Two frames a second, a keyframe every 5 s, four B pictures between
    /// the reference pictures, in decode order: each group's B pictures lie
    /// up to 2 s before the picture pushed before them, and none restarts
    /// the timeline. What is cut is what the segment's bound and its start
    /// give: a forced cut at 9.5 s, whose segment opens on a picture later
    /// than the ones that follow it.
    #[test]
    fn pictures_reordered_by_more_than_a_second_are_no_restart() {
        const HALF: i64 = 45_000;
        // In half seconds: I0 P2.5 B0.5 B1 B1.5 B2, P4.5 B3 B3.5 B4, the
        // same from the keyframe at 5 s, and the keyframe at 10 s.
        let order = [
            0, 5, 1, 2, 3, 4, 9, 6, 7, 8, 10, 15, 11, 12, 13, 14, 19, 16, 17, 18, 20,
        ];
        let feed = order.map(|at| (at * HALF, at % 10 == 0));
        let bound = Some(Duration::from_secs(10));
        let seen = feed_through(bound, &feed);
        assert_eq!(seen.cuts, [ticks(19 * HALF), Duration::ZERO]);
        assert_eq!(seen.discontinuous, [1]);
    }

    /// The caller's cut leaves no segment of the shell's open, and the
    /// timeline restarts all the same: the segment the next unit opens is
    /// marked, and one that goes on or is only reordered is not.
    #[test]
    fn a_restart_behind_the_callers_cut_is_marked() {
        for pts in [0, 10_800_000 - 90_001] {
            let seen = cuts_behind_a_callers_cut(3_000, pts);
            assert_eq!(seen.cuts[1..], [Duration::ZERO], "video returns at {pts}");
            assert_eq!(seen.discontinuous, [1], "video returns at {pts}");
        }
        for (first, pts) in [
            (3_000, 10_800_000 + 3_000),
            (3_000, 10_800_000 - 90_000),
            // Behind the last unit, after the one before it.
            (180_000, 10_800_000 - 90_001),
        ] {
            let seen = cuts_behind_a_callers_cut(first, pts);
            assert_eq!(seen.cuts.len(), 1, "video returns at {pts}");
            assert!(seen.discontinuous.is_empty(), "video returns at {pts}");
        }
    }

    /// Video `first` ticks before 120 s and at 120 s, the caller's cut, then
    /// a unit at `pts`: the cuts the publisher saw, without `finish`'s.
    fn cuts_behind_a_callers_cut(first: i64, pts: i64) -> RecordingPublisher {
        let p = RecordingPublisher {
            cuts: vec![],
            discontinuous: vec![],
            segment_duration: TARGET,
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        let au = h264_au();
        mp.push_video(&au, Pts90khz::new(10_800_000 - first), true)
            .unwrap();
        mp.push_video(&au, Pts90khz::new(10_800_000), false)
            .unwrap();
        mp.cut_segment().unwrap();
        mp.push_video(&au, Pts90khz::new(pts), true).unwrap();
        let mut p = mp.finish().unwrap();
        p.cuts.pop();
        assert_eq!(p.cuts[0], ticks(first));
        p
    }

    /// A picture the muxer refuses: it has no start code.
    fn refuse<P: Publisher + Send>(mp: &MuxPublisher<P>, pts: i64, key_frame: bool)
    where
        P::Error: std::fmt::Debug,
    {
        let refused = mp.push_video(&[0xAB; 64], Pts90khz::new(pts), key_frame);
        assert!(
            matches!(refused, Err(MuxPublisherError::Mux(MuxError::InvalidNal))),
            "{refused:?}"
        );
    }

    /// The cuts of a feed of `(pts ticks, key_frame, accepted)` pictures, the
    /// one of `finish` included.
    fn cuts_with_refusals(
        segment_duration: Option<Duration>,
        feed: &[(i64, bool, bool)],
    ) -> RecordingPublisher {
        let p = RecordingPublisher {
            cuts: vec![],
            discontinuous: vec![],
            segment_duration,
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        for &(pts, key, accepted) in feed {
            if accepted {
                mp.push_video(&h264_au(), Pts90khz::new(pts), key).unwrap();
            } else {
                refuse(&mp, pts, key);
            }
        }
        mp.finish().unwrap()
    }

    /// A refused picture 1.7 s ahead of the stream cuts nothing, and the
    /// picture after it, which goes on where the stream was, is no restart.
    #[test]
    fn a_picture_the_muxer_refuses_is_no_part_of_the_timeline() {
        let seen = cuts_with_refusals(
            TARGET,
            &[
                (90_000, true, true),
                (126_000, false, true),
                (279_000, false, false),
                (108_000, false, true),
                (135_000, false, true),
            ],
        );
        assert_eq!(seen.cuts, [ticks(45_000)], "the cut of finish alone");
        assert!(seen.discontinuous.is_empty(), "{:?}", seen.discontinuous);
    }

    /// The frame interval and the highest pictures stay as they were too: a
    /// gap behind the refused picture closes the segment one interval on, a
    /// picture reordered behind it is no restart, and a restart is one.
    #[test]
    fn a_refused_picture_leaves_the_interval_and_the_highest_pictures() {
        let long = Some(Duration::from_secs(60));
        let gap = cuts_with_refusals(
            TARGET,
            &[
                (0, true, true),
                (3_000, false, true),
                (200_000, false, false),
                (900_000, false, true),
                (909_000, false, true),
            ],
        );
        assert_eq!(gap.cuts, [ticks(6_000), ticks(9_000)]);
        assert_eq!(gap.discontinuous, [0]);

        let reordered = cuts_with_refusals(
            long,
            &[
                (0, true, true),
                (200_000, false, true),
                (600_000, false, false),
                (100_000, false, true),
                (203_000, false, true),
            ],
        );
        assert_eq!(reordered.cuts, [ticks(203_000)], "the cut of finish alone");
        assert!(reordered.discontinuous.is_empty());

        let restarted = cuts_with_refusals(
            long,
            &[
                (0, true, true),
                (200_000, false, true),
                (600_000, false, false),
                (203_000, false, true),
                (10_000, false, true),
                (19_000, false, true),
            ],
        );
        assert_eq!(restarted.cuts, [ticks(203_000), ticks(9_000)]);
        assert_eq!(restarted.discontinuous, [0]);
    }

    /// The same through every video push of the shell, and for a picture that
    /// the muxer's buffer cannot hold.
    #[test]
    fn every_video_push_forgets_a_refused_picture() {
        use tst_core::codec::misp_time::MispTimestamp;
        use tst_core::mpegts::mux::{MuxerProgramConfigBuilder, VideoCodec};
        let misp = MispTimestamp::micros(0xDEAD_BEEF_0000_0001, 0x3F);
        let mut oversized = vec![0, 0, 0, 1, 0x65];
        oversized.resize(188 * 40, 0xAB);
        for (path, too_large) in [
            ("push_video", false),
            ("push_video", true),
            ("push_video_with_dts", false),
            ("push_video_misp", false),
        ] {
            let mut program = MuxerProgramConfigBuilder::new(1, 0x1000);
            program.add_video(0x100, VideoCodec::H264);
            let mut config = MuxerConfig::builder();
            config.add_program(program.build());
            config.buffer_packets(10);
            let p = RecordingPublisher {
                cuts: vec![],
                discontinuous: vec![],
                segment_duration: TARGET,
            };
            let mp = MuxPublisher::with_config(p, config.build().unwrap()).unwrap();
            let push = |nal: &[u8], pts: i64, key: bool| {
                let pts = Pts90khz::new(pts);
                match path {
                    "push_video" => mp.push_video(nal, pts, key),
                    "push_video_with_dts" => mp.push_video_with_dts(nal, pts, pts, key),
                    _ => mp.push_video_misp(nal, pts, key, &misp),
                }
            };
            push(&h264_au(), 90_000, true).unwrap();
            push(&h264_au(), 126_000, false).unwrap();
            if too_large {
                let refused = push(&oversized, 279_000, false);
                assert!(
                    matches!(
                        refused,
                        Err(MuxPublisherError::Mux(MuxError::BufferFull { .. }))
                    ),
                    "{refused:?}"
                );
            } else {
                let refused = push(&[0xAB; 64], 279_000, false);
                assert!(
                    matches!(refused, Err(MuxPublisherError::Mux(MuxError::InvalidNal))),
                    "{path}: {refused:?}"
                );
            }
            push(&h264_au(), 108_000, false).unwrap();
            push(&h264_au(), 135_000, false).unwrap();
            let seen = mp.finish().unwrap();
            assert_eq!(seen.cuts, [ticks(45_000)], "{path}, {too_large}");
            assert!(seen.discontinuous.is_empty(), "{path}, {too_large}");
        }
    }

    /// The segment cut for a refused picture begins with PAT and PMT,
    /// whichever unit comes next.
    #[test]
    fn the_segment_cut_for_a_refused_picture_begins_with_pat_and_pmt() {
        for (next_is_klv, pid) in [(false, 0x100), (true, 0x101)] {
            let mp = MuxPublisher::with_config(Clocked::default(), all_kinds_config()).unwrap();
            mp.push_video(&h264_au(), Pts90khz::new(0), true).unwrap();
            mp.push_video(&h264_au(), Pts90khz::new(90), false).unwrap();
            refuse(&mp, 360_000, true);
            assert_eq!(mp.stats().cut_calls, 1);
            let closed = mp.0.with_transport(|t| t.publisher.segments[0].len());
            let next = Pts90khz::new(360_090);
            if next_is_klv {
                mp.push_klv(&[0x11; 40], next, 0).unwrap();
            } else {
                mp.push_video(&h264_au(), next, false).unwrap();
            }
            let bytes = mp.finish().unwrap().segments.concat();
            assert_eq!(pids(&bytes[closed..])[..3], [0, 0x1000, pid]);
        }
    }

    #[test]
    fn a_callers_cut_behind_a_refused_picture_ends_at_the_last_accepted_one() {
        let p = RecordingPublisher {
            cuts: vec![],
            discontinuous: vec![],
            // Keyframes alone cut, so none comes before the caller's.
            segment_duration: None,
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        mp.push_video(&h264_au(), Pts90khz::new(0), true).unwrap();
        mp.push_video(&h264_au(), Pts90khz::new(9_000), false)
            .unwrap();
        refuse(&mp, 270_000, false);
        mp.cut_segment().unwrap();
        assert_eq!(mp.finish().unwrap().cuts, [ticks(9_000)]);
    }

    #[test]
    fn a_refused_first_picture_does_not_start_the_segment() {
        let seen = cuts_with_refusals(
            TARGET,
            &[
                (0, true, false),
                (270_000, true, true),
                (279_000, false, true),
            ],
        );
        assert_eq!(seen.cuts, [ticks(9_000)]);
    }

    /// A segment that was cut for a refused picture stays cut, and the next
    /// accepted picture begins the new one without a second cut, whether it
    /// goes on where the refused one was or where the stream was before it.
    #[test]
    fn the_segment_cut_for_a_refused_picture_begins_with_the_next_accepted_one() {
        let long = Some(Duration::from_secs(60));
        // (target, accepted pictures, the refused one, where the stream goes
        // on, the closed segment, marked)
        type Case = (Option<Duration>, &'static [i64], i64, i64, i64, bool);
        let cases: [Case; 7] = [
            // A restart, seen from the picture pushed last.
            (long, &[0, 90_000, 180_000], 0, 3_000, 180_000, true),
            (long, &[0, 90_000, 180_000], 0, 183_000, 180_000, true),
            // A restart to before the segment's start.
            (long, &[900_000, 990_000, 999_000], 0, 3_000, 99_000, true),
            // A forward gap: the segment ends one frame interval on.
            (TARGET, &[0, 3_000], 900_000, 903_000, 6_000, true),
            (TARGET, &[0, 3_000], 900_000, 6_000, 6_000, true),
            // A keyframe, tried again.
            (TARGET, &[0, 180_000], 360_000, 360_000, 360_000, false),
            (None, &[0, 180_000], 270_000, 270_000, 270_000, false),
        ];
        for (target, accepted, refused, next, closed, marked) in cases {
            let mut feed: Vec<_> = accepted.iter().map(|&t| (t, t == 0, true)).collect();
            feed.push((refused, true, false));
            // Refused twice: the second one cuts nothing either.
            feed.push((refused, true, false));
            feed.extend([(next, true, true), (next + 9_000, false, true)]);
            let seen = cuts_with_refusals(target, &feed);
            let marks: &[usize] = if marked { &[0] } else { &[] };
            assert_eq!(seen.cuts, [ticks(closed), ticks(9_000)], "{feed:?}");
            assert_eq!(seen.discontinuous, marks, "{feed:?}");
        }
    }

    /// The same for the segment the publisher had begun by itself: its cut is
    /// answered once, not again for the next picture.
    #[test]
    fn a_refused_picture_after_a_publishers_own_cut_leaves_no_second_cut() {
        for (refused, marked) in [(918_000, false), (1_800_000, true), (0, true)] {
            let mp = shell_after_a_publisher_cut();
            refuse(&mp, refused, false);
            for pts in [refused + 9_000, refused + 18_000] {
                mp.push_video(&h264_au(), Pts90khz::new(pts), false)
                    .unwrap();
            }
            assert_eq!(
                mp.finish().unwrap().cuts,
                [
                    (Duration::ZERO, marked),
                    (Duration::from_millis(100), false)
                ],
                "refused at {refused}"
            );
        }
    }

    /// A publisher that fails to take a muxed picture's bytes does not undo
    /// the picture: the shell keeps the bytes and sends them before the cut.
    #[test]
    fn an_accepted_picture_whose_bytes_the_publisher_refused_is_part_of_the_timeline() {
        let p = FailAt {
            ops: vec![],
            fail: vec![1],
        };
        let mp = MuxPublisher::with_config(p, test_muxer_config()).unwrap();
        mp.push_video(&h264_au(), Pts90khz::new(0), true).unwrap();
        let failed = mp.push_video(&h264_au(), Pts90khz::new(9_000), false);
        assert!(
            matches!(failed, Err(MuxPublisherError::Publisher(MemErr))),
            "{failed:?}"
        );
        mp.cut_segment().unwrap();
        let ops = mp.finish().unwrap().ops;
        assert_eq!(ops.last(), Some(&Op::Cut(ticks(9_000))), "{ops:?}");
    }

    #[test]
    fn a_reordered_b_frame_does_not_cut() {
        let feed = [
            (0, true),
            (9000, false),
            (3000, false),
            (6000, false),
            (18_000, false),
        ];
        assert!(cuts_for_feed(TARGET, &feed).is_empty());
        assert!(discontinuities_for_feed(TARGET, &feed).is_empty());
    }

    #[test]
    fn a_forced_cut_rounds_below_the_target_even_when_printed() {
        // 9-tick (0.1 ms) frames, one keyframe. A 500 ms margin would cut
        // before the AU whose successor ends at exactly 4.5 s, closing a
        // 4.4999 s segment that `#EXTINF` prints as `4.500`. The 499 ms
        // margin cuts at 404 901 ticks (4.4989 s), printed `4.499`.
        let cuts = cuts_for(TARGET, 9, 45_010, &[0]);
        assert_eq!(cuts, [ticks(404_901)], "cuts: {cuts:?}");
        assert_eq!(format!("{:.3}", cuts[0].as_secs_f64()), "4.499");
    }

    #[tracing_test::traced_test]
    #[test]
    fn the_first_media_time_forced_cut_warns_once() {
        // A 20 s GOP under a 4 s target: four forced cuts, one warning.
        let cuts = cuts_for(TARGET, FRAME_30FPS, 20 * 30, &[0]);
        assert_eq!(cuts.len(), 4, "cuts: {cuts:?}");
        logs_assert(|lines: &[&str]| {
            let warns = lines
                .iter()
                .filter(|l| l.contains("WARN") && l.contains("hold the target duration"))
                .count();
            if warns == 1 {
                Ok(())
            } else {
                Err(format!("expected one warning, saw {warns}"))
            }
        });
    }
}
