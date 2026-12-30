//! KLV-to-video alignment from RTCP sender reports (design spec §2 "Track
//! alignment").
//!
//! Each elementary track's RTP timestamp has its own random origin. The
//! video track is the master: its PTS line starts at the depacketizer's
//! PTS zero. KLV units carry a different, unrelated RTP clock and must be
//! placed on that same PTS line before they can be muxed alongside the
//! video. [`Aligner`] holds KLV units (bounded in units, bytes and age,
//! drop-oldest, every drop counted) until an RTCP
//! sender report has arrived for both tracks, at which point each report's
//! `(ntp, rtp)` pair lets every held unit's RTP timestamp be converted to an
//! NTP instant and then to the video track's RTP clock at that instant. If
//! two seconds pass without both reports, alignment falls back to
//! first-packet coincidence instead (the first KLV unit, or the oldest one
//! still held if older ones aged out before the video started, lands at
//! the video line's PTS 0) — [`ClockAlignment::Provisional`] rather than
//! [`ClockAlignment::SenderReport`]. A sender-report mapping is checked
//! once, at the first KLV placement it makes: one that would place the
//! unit more than [`SR_PLAUSIBILITY_TICKS`] from the newest video PTS seen
//! is abandoned for the fallback (counted as one step; the same offset is
//! not re-adopted). A mapping that has validated is kept through later
//! video stalls. A unit placed less than [`STEP_TOLERANCE_TICKS`] before
//! PTS 0 lands on PTS 0: the report offset is rounded to whole ticks (down,
//! so a unit is never placed later than the sender's own reports put it),
//! so the unit captured at the video origin can otherwise be implied a tick
//! early. How close that is to the unit's frame is up to the sender's
//! reports: for a sender whose reports are tick-exact (this library's push
//! client and ffmpeg 6.1, measured; ffmpeg with another track in the KLV
//! track's place, since it sends no KLV) the placement is exact and no
//! unit is late; a sender whose reports carry an error of their own (GStreamer
//! 1.24.2: up to 2 ticks, measured) can be placed that much after its
//! frame as well as before it. A later report pair
//! always recomputes the mapping and may move KLV units' PTS as a result
//! (no continuity requirement for metadata); a move of more than
//! [`STEP_TOLERANCE_TICKS`] ticks [`Aligner::steps`].
//!
//! The alignment mode ([`Aligner::mode`]) moves like this:
//!
//! ```text
//!   Pending ───── both reports known ─────────────────────► SenderReport
//!   Pending ───── 2 s from the first unit of the hold,
//!                 video origin known ─────────────────────► Provisional
//!   Provisional ─ a report pair arrives ──────────────────► SenderReport
//!   SenderReport  a later pair replaces the mapping; a move of more
//!                 than the step tolerance counts one step
//!   SenderReport  mapping judged implausible, no validated
//!                 one to restore ─────────────────────────► Provisional
//!   any mode ──── source restart on either track,
//!                 or the video PTS zero moves ────────────► Pending
//! ```
//!
//! RTP timestamps are 32-bit and wrap. Each track keeps one
//! nearest-continuation unwrap chain in [`TrackClock`], and EVERY RTP value
//! the aligner uses goes through its track's chain in arrival order: KLV
//! units and KLV sender reports through the KLV chain, video sender reports
//! and the video origin through the video chain. All offset and PTS math
//! then happens in unwrapped `i64` ticks, so a wrap of either clock
//! mid-session moves nothing.
//!
//! A source restart on either track (a new SSRC, with a new random RTP
//! origin) invalidates that track's chain and report, and with them the
//! offset: [`Aligner::on_video_source_change`] and
//! [`Aligner::on_klv_source_change`] restart the track's chain, discard
//! the held units (counted in [`Aligner::dropped`]) and return alignment
//! to [`ClockAlignment::Pending`] until a fresh report pair or the
//! fallback re-establishes it. The fallback then anchors where the video
//! line is at the restart, not at its start. The adapter detects the SSRC
//! change and only feeds a track the sender reports of its current SSRC.
//!
//! A placed unit is not released at once: it waits until the video pushed
//! into the muxer has reached its PTS ([`Aligner::on_video_muxed`]). KLV
//! stamped at capture leads the encoder's output by the encoder latency.
//! Muxed at once, its PES would sit in the multiplex ahead of the frame it
//! describes, and if the video then stalled for a second the muxer would
//! take the clock from the waiting metadata and leave the PCR ahead of
//! the video's next frames. Placed units
//! leave in arrival order, so emission into the muxer stays in order.
//! The KLV PID's PTS can therefore step backwards (after a KLV restart
//! while units are waiting, or a backward report step), but it never
//! runs ahead of the muxed video. Placed units share the hold budgets
//! with the units still waiting for alignment, and a placed unit the
//! video has not reached [`PLACED_WAIT_MAX`] after its placement is
//! dropped and counted.
//! [`Aligner::drain`] releases every placed unit up to
//! [`PLACED_WAIT_MAX`] (in 90 kHz ticks) past the last muxed video PTS,
//! and drops and counts the rest: a unit further ahead than that could
//! never have been reached in its lifetime, so muxing it at flush would
//! only move the muxer's PCR away from the video.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::depacketizer::KlvUnit;
use crate::rtcp::SenderReport;
use crate::timestamp::Unwrap32;

/// How a publish mount aligns the timestamps of its announced tracks to
/// one clock. Only elementary shapes with a metadata (KLV) track need it;
/// an MP2T or video-only mount reads `NotApplicable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ClockAlignment {
    /// Nothing to align: the mount's shape carries its own timing (MP2T),
    /// the publisher announced video only, or no publisher has announced
    /// yet.
    #[default]
    NotApplicable,
    /// The publisher announced a KLV track, but its clock is not yet
    /// related to the video clock: KLV units are held (not emitted) until
    /// RTCP sender reports arrive for both tracks or the two-second
    /// first-packet-coincidence fallback engages. Also reported after a
    /// video or KLV source restart (an SSRC change) until alignment is
    /// re-established. A mount that stays here receives no KLV.
    Pending,
    /// Tracks are aligned by first-packet coincidence because RTCP sender
    /// reports for every track did not arrive in time.
    Provisional,
    /// Tracks are aligned through RTCP sender reports (RFC 3550 §6.4.1).
    SenderReport,
}

/// How long [`Aligner`] waits, from the first KLV unit it holds, for sender
/// reports on both tracks before falling back to first-packet coincidence.
pub(crate) const ALIGN_FALLBACK: Duration = Duration::from_secs(2);

/// How long a placed KLV unit waits for the video pushed into the muxer
/// to reach its PTS before it is dropped and counted. Separate from
/// [`ALIGN_FALLBACK`] and much longer: a KLV clock that disagrees with
/// the video clock by seconds (GPS-stamped KLV, encoder-clocked video) or
/// an encoder chain with seconds of latency puts KLV that far ahead, and
/// must not lose all its metadata. Memory stays bounded by
/// [`ALIGN_HOLD_MAX_UNITS`] and [`ALIGN_HOLD_MAX_BYTES`], and the PCR
/// guarantee is unchanged: a unit still leaves only once the video has
/// reached it (or is dropped).
pub(crate) const PLACED_WAIT_MAX: Duration = Duration::from_secs(10);

/// [`PLACED_WAIT_MAX`] in 90 kHz ticks: how far past the last muxed video
/// PTS [`Aligner::drain`] still releases a placed unit.
pub(crate) const PLACED_WAIT_MAX_TICKS: i64 = PLACED_WAIT_MAX.as_millis() as i64 * 90;

/// Maximum number of KLV units [`Aligner`] holds, waiting for alignment
/// and placed but waiting for the video together. Bounded, drop-oldest —
/// see [`Aligner::on_klv_unit`].
pub(crate) const ALIGN_HOLD_MAX_UNITS: usize = 4096;

/// Maximum total payload bytes [`Aligner`] holds, waiting for alignment
/// and placed but waiting for the video together, drop-oldest. With units capped at the muxer's KLV ceiling
/// (`MAX_KLV_UNIT_BYTES`, about 64 KiB) this is the bound that binds for
/// large units; [`ALIGN_HOLD_MAX_UNITS`] binds for small ones.
pub(crate) const ALIGN_HOLD_MAX_BYTES: usize = 4 * 1024 * 1024;

/// A new sender-report mapping that moves the KLV-to-video offset by at
/// most this many ticks (1 ms at 90 kHz) replaces the old one without
/// counting a step. Each report is sampled independently from the
/// sender's wall clock and RTP clock, so consecutive pairs routinely
/// differ by a tick or two; only a real move is worth counting.
pub(crate) const STEP_TOLERANCE_TICKS: i64 = 90;

/// How far from the newest video PTS seen a sender-report mapping may put
/// the first KLV unit it places before the mapping is judged unusable
/// (30 s at 90 kHz). Wider than any encoder start-up skew between a
/// KLV-first publisher's tracks, far narrower than any clock disagreement:
/// the observed failures were hours to decades off. Separate from
/// [`PLACED_WAIT_MAX`], which bounds how long a placed unit waits.
pub(crate) const SR_PLAUSIBILITY_TICKS: i64 = 30 * 90_000;

/// A video PTS zero (`rtp − pts`) that moves by more than this many ticks
/// is a re-anchored depacketizer (a new video SSRC), not the same line.
const ORIGIN_TOLERANCE_TICKS: u32 = 1;

/// One track's RTP clock: its 32-bit unwrap chain and its latest RTCP
/// sender report, with the report's RTP value already unwrapped through
/// the chain.
#[derive(Debug, Default)]
pub(crate) struct TrackClock {
    /// This track's most recent RTCP sender report, as `(ntp 32.32,
    /// unwrapped rtp)`.
    sr: Option<(u64, i64)>,
    /// Nearest-continuation unwrap state for this track's RTP timestamps.
    unwrap: Unwrap32,
}

impl TrackClock {
    fn new() -> Self {
        Self::default()
    }

    /// Unwrap `raw` against this track's chain, advancing it.
    fn unwrap(&mut self, raw: u32) -> i64 {
        self.unwrap.unwrap(raw)
    }
}

/// The video track's PTS zero point.
#[derive(Debug, Clone, Copy)]
struct VideoOrigin {
    /// `rtp − pts` as the depacketizer reported it, mod 2^32: how a
    /// re-anchored depacketizer is recognised.
    raw_zero: u32,
    /// The same zero in the video chain's unwrapped space.
    unwrapped: i64,
    /// Where first-packet coincidence puts the first KLV unit, in the
    /// video chain's unwrapped space: the zero itself (PTS 0, spec §2's
    /// `pts_k = t_k − t_k_first`) for the session's first origin, and the
    /// re-anchoring AU's own RTP time after a new video source, so the
    /// fallback lands KLV where the video line now is rather than at its
    /// start.
    fallback_anchor: i64,
}

/// The video-line PTS of a KLV unit at unwrapped RTP time `t_k`, given the
/// KLV-to-video `offset` and the video origin's unwrapped RTP time.
///
/// The sender-report offset is rounded to whole ticks (each report's RTP
/// stamp is rounded on its own, and the NTP delta floors, never rounding up
/// past the instant the sender's reports name), so the unit captured at the
/// video origin can be implied a tick or two before PTS 0 (and, by a
/// sender whose reports carry an error of their own, a tick or two after
/// its frame: see the module docs), which the adapter drops as
/// "placed before the video origin". Within
/// [`STEP_TOLERANCE_TICKS`] before the origin (less than 1 ms, so exactly that many ticks is excluded) it IS the origin; anything
/// earlier keeps its negative PTS for the adapter to drop.
fn placed_pts(t_k: i64, offset: i64, origin: i64) -> i64 {
    let pts = t_k + offset - origin;
    if (-STEP_TOLERANCE_TICKS..0).contains(&pts) {
        0
    } else {
        pts
    }
}

/// A KLV unit waiting for alignment, with its RTP timestamp already
/// unwrapped through the KLV chain.
#[derive(Debug)]
struct Held {
    unit: KlvUnit,
    t_k: i64,
    /// When the unit was queued.
    at: Instant,
}

/// A KLV unit placed on the video line, waiting for the video pushed into
/// the muxer to reach its PTS.
#[derive(Debug)]
struct Placed {
    unit: KlvUnit,
    pts: i64,
    /// When the unit was placed: the clock its age bound runs against.
    at: Instant,
}

/// Places KLV units on the video track's PTS line using RTCP sender
/// reports, with a first-packet-coincidence fallback. See the
/// [module docs](self).
pub(crate) struct Aligner {
    video: TrackClock,
    klv: TrackClock,
    /// The depacketizer's PTS zero, from [`Self::on_video_au`].
    video_origin: Option<VideoOrigin>,
    /// Unwrapped RTP timestamp of the first KLV unit since the aligner
    /// started (or since the video line was re-anchored) — the anchor for
    /// first-packet-coincidence fallback. While no video origin exists it
    /// moves to the oldest unit still held when [`Self::evict_stale`] ages
    /// units out or [`Self::drop_oldest`] drops them before an offset is
    /// known: those units never meet the first frame. Once the video has
    /// started it stays, also when the unit itself is dropped for room.
    klv_first: Option<i64>,
    /// When the fallback window began: the arrival of the first unit of
    /// the current hold (a unit queued into an empty hold starts a new
    /// window). It moves with `klv_first`, and only then: a unit dropped
    /// for room after the video has started leaves it where it is, or a
    /// publisher that fills the hold in less than [`ALIGN_FALLBACK`] would
    /// never reach the end of the window.
    wait_started: Option<Instant>,
    /// KLV units held until alignment is known. Bounded at
    /// [`ALIGN_HOLD_MAX_UNITS`] and [`ALIGN_HOLD_MAX_BYTES`], drop-oldest;
    /// while no video origin exists, also at [`ALIGN_FALLBACK`] of age.
    hold: VecDeque<Held>,
    /// Sum of `hold`'s payload lengths.
    held_bytes: usize,
    mode: ClockAlignment,
    steps: u64,
    /// `unwrap(klv_rtp) + offset == unwrap(video_rtp)` (both 90 kHz), once
    /// known — from a sender-report pair or the first-packet-coincidence
    /// fallback.
    offset: Option<i64>,
    /// A sender-report offset [`Self::place_held`] found unusable (it
    /// placed the newest held unit outside [`SR_PLAUSIBILITY_TICKS`]). A later
    /// pair that recomputes within [`STEP_TOLERANCE_TICKS`] of it is
    /// ignored, so the same two disagreeing clocks do not re-adopt and
    /// re-abandon the mapping every RTCP interval.
    rejected_offset: Option<i64>,
    /// The current sender-report offset has passed the plausibility check
    /// in [`Self::place_held`]; it is not checked again, so a later video
    /// stall cannot abandon it.
    offset_validated: bool,
    /// The most recent sender-report offset that passed the plausibility
    /// check: restored when a later pair's offset is rejected.
    last_validated_offset: Option<i64>,
    /// Unplaced KLV units the aligner discarded.
    dropped: u64,
    /// A video source restart cleared `video_origin`: the next origin
    /// is a re-anchor, so its fallback anchor is that AU's own RTP time.
    reanchor_next: bool,
    /// Highest PTS [`Self::on_video_au`] has seen: where the video line
    /// is, for re-anchoring the fallback after a KLV source restart. The
    /// depacketizer keeps PTS monotonic across video restarts, so this
    /// stays meaningful across them.
    video_pts_max: Option<i64>,
    /// Placed units waiting for the video to reach them, in arrival order.
    /// Shares [`ALIGN_HOLD_MAX_UNITS`] and [`ALIGN_HOLD_MAX_BYTES`] with
    /// `hold`; each waits at most [`PLACED_WAIT_MAX`] from its placement.
    placed: VecDeque<Placed>,
    /// Sum of `placed`'s payload lengths.
    placed_bytes: usize,
    /// Highest video PTS pushed into the muxer, from
    /// [`Self::on_video_muxed`]: placed units at or below it leave.
    video_reach: Option<i64>,
    /// Placed units the aligner discarded (budget, age, or too far past
    /// the muxed video at flush).
    dropped_placed: u64,
}

// Only the RTSP server's publish path builds an aligner.
#[cfg_attr(not(feature = "rtsp-server"), allow(dead_code))]
impl Aligner {
    pub(crate) fn new() -> Self {
        Self {
            video: TrackClock::new(),
            klv: TrackClock::new(),
            video_origin: None,
            klv_first: None,
            wait_started: None,
            hold: VecDeque::new(),
            held_bytes: 0,
            mode: ClockAlignment::Pending,
            steps: 0,
            offset: None,
            rejected_offset: None,
            offset_validated: false,
            last_validated_offset: None,
            dropped: 0,
            reanchor_next: false,
            video_pts_max: None,
            placed: VecDeque::new(),
            placed_bytes: 0,
            video_reach: None,
            dropped_placed: 0,
        }
    }

    /// Everything that relates the two clocks belongs to the old clock
    /// pair after either track's source restarts: the offset, the
    /// fallback's KLV anchor, the sender-report plausibility state (the
    /// rejected and last validated offsets), and the held units (placed
    /// through the old clocks they would land on the wrong part of the
    /// line; counted in [`Self::dropped`]). Alignment reads
    /// [`ClockAlignment::Pending`] until a fresh report pair or the
    /// fallback re-establishes it.
    fn forget_mapping(&mut self) {
        self.offset = None;
        self.rejected_offset = None;
        self.offset_validated = false;
        self.last_validated_offset = None;
        self.mode = ClockAlignment::Pending;
        self.klv_first = None;
        self.discard_held();
    }

    /// The video track's SSRC changed. The video chain and report belong
    /// to the old source and are discarded with the mapping (see
    /// [`Self::forget_mapping`]); so is the video origin, until the new
    /// source's first AU re-anchors it in [`Self::on_video_au`]. Called
    /// on the new source's first RTP packet, so a report the new source
    /// sends before its first AU completes goes through the new chain and
    /// survives the re-anchor.
    pub(crate) fn on_video_source_change(&mut self) {
        tracing::debug!(
            target: "tst_rtp::server::publish",
            held = self.hold.len(),
            "new video source; KLV alignment restarts"
        );
        self.video = TrackClock::new();
        self.forget_mapping();
        self.reanchor_next |= self.video_origin.take().is_some();
    }

    /// The KLV track's SSRC changed. The KLV chain and report belong to
    /// the old source and are discarded with the mapping (see
    /// [`Self::forget_mapping`]). The video line is unchanged, so the
    /// fallback re-anchors the new source's first unit where the video
    /// line is now (the highest video PTS seen), rather than at its start.
    pub(crate) fn on_klv_source_change(&mut self) {
        tracing::debug!(
            target: "tst_rtp::server::publish",
            held = self.hold.len(),
            "new KLV source; KLV alignment restarts"
        );
        self.klv = TrackClock::new();
        self.forget_mapping();
        if let (Some(o), Some(pts)) = (self.video_origin.as_mut(), self.video_pts_max) {
            o.fallback_anchor = o.unwrapped + pts;
        }
    }

    /// A video AU at `pts` reached the muxer. Placed units at or below
    /// the highest such PTS may leave on the next [`Self::poll`].
    pub(crate) fn on_video_muxed(&mut self, pts: i64) {
        self.video_reach = Some(self.video_reach.map_or(pts, |r| r.max(pts)));
    }

    /// Record the video track's RTCP sender report and recompute the
    /// sender-report offset if the KLV track's report is also known.
    pub(crate) fn on_video_sr(&mut self, sr: &SenderReport) {
        let rtp = self.video.unwrap(sr.rtp_timestamp);
        self.video.sr = Some((sr.ntp_timestamp, rtp));
        self.recompute_sr_offset();
    }

    /// Record the KLV track's RTCP sender report and recompute the
    /// sender-report offset if the video track's report is also known.
    pub(crate) fn on_klv_sr(&mut self, sr: &SenderReport) {
        let rtp = self.klv.unwrap(sr.rtp_timestamp);
        self.klv.sr = Some((sr.ntp_timestamp, rtp));
        self.recompute_sr_offset();
    }

    /// With both sender reports known, recompute
    /// `offset = (rtp_video_sr - rtp_klv_sr) + (ntp_klv_sr - ntp_video_sr) in ticks`,
    /// both RTP values unwrapped. The first time an offset becomes known
    /// this establishes alignment (mode becomes
    /// [`ClockAlignment::SenderReport`]) without counting a step; a later
    /// report pair replaces an already-known offset and ticks
    /// [`Self::steps`] when it moved by more than [`STEP_TOLERANCE_TICKS`].
    /// A pair that recomputes within [`STEP_TOLERANCE_TICKS`] of an offset
    /// [`Self::place_held`] already rejected is ignored. An adopted
    /// candidate that moved by more than [`STEP_TOLERANCE_TICKS`] from the
    /// current offset is a new mapping and must pass the plausibility check
    /// again; report jitter on a validated mapping keeps it validated.
    fn recompute_sr_offset(&mut self) {
        let (Some((ntp_v, rtp_v)), Some((ntp_k, rtp_k))) = (self.video.sr, self.klv.sr) else {
            return;
        };
        // NTP values are 32.32 fixed-point seconds, and the seconds wrap to
        // zero in 2036. Only the difference of the pair is used, so it is
        // taken modulo 2^64 and read as signed (RFC 3550 §4: modular
        // arithmetic makes the wraparound irrelevant while the two times
        // are within 68 years of each other): a pair on both sides of the
        // wrap gives the delta it would give a second earlier. The delta in
        // 90 kHz ticks is computed in i128 to avoid overflow, then narrowed.
        // The shift floors, so the offset is never later than the sender's
        // own reports put it: no unit is late for a sender whose reports are
        // tick-exact, while a sender whose reports carry an error of their
        // own can still be placed that much after its frame. The guard of
        // two NTP units (each report's time was itself cut to one) lifts a
        // delta that the sender's own truncation left just under a whole
        // tick, and is far too small to lift one that is really short.
        let ntp_delta = ntp_k.wrapping_sub(ntp_v) as i64;
        let ntp_delta_ticks = ((i128::from(ntp_delta) * 90_000) + 180_000) >> 32;
        let candidate = (rtp_v - rtp_k) + ntp_delta_ticks as i64;
        if self
            .rejected_offset
            .is_some_and(|r| (candidate - r).abs() <= STEP_TOLERANCE_TICKS)
        {
            return;
        }
        let moved = self
            .offset
            .is_some_and(|old| (candidate - old).abs() > STEP_TOLERANCE_TICKS);
        if moved {
            self.steps += 1;
        }
        if moved || self.mode != ClockAlignment::SenderReport {
            self.offset_validated = false;
        }
        self.offset = Some(candidate);
        self.mode = ClockAlignment::SenderReport;
    }

    /// Record the video track's PTS zero point from an emitted AU's RTP
    /// timestamp and PTS. The first call sets the origin; later calls with
    /// the same zero (`rtp − pts`, mod 2^32) change nothing. The first
    /// origin after [`Self::on_video_source_change`] is a re-anchor. A
    /// CHANGED zero without that call also means the depacketizer
    /// re-anchored on a new video source: the new zero is adopted, the
    /// video chain restarts from it, and everything tied to the old video
    /// clock is discarded — the video sender report and the mapping (see
    /// [`Self::forget_mapping`]).
    ///
    /// Before an origin is set where there was none, held units that are
    /// [`ALIGN_FALLBACK`] old at `now` are evicted (see
    /// [`Self::evict_stale`]): once the origin exists nothing ages out, and
    /// a unit that old did not meet this picture.
    pub(crate) fn on_video_au(&mut self, rtp_timestamp: u32, pts: i64, now: Instant) {
        self.video_pts_max = Some(self.video_pts_max.map_or(pts, |m| m.max(pts)));
        let raw_zero = rtp_timestamp.wrapping_sub(pts as u32);
        let restarted = if let Some(o) = self.video_origin {
            let moved = (raw_zero.wrapping_sub(o.raw_zero) as i32).unsigned_abs();
            if moved <= ORIGIN_TOLERANCE_TICKS {
                return;
            }
            tracing::debug!(
                target: "tst_rtp::server::publish",
                held = self.hold.len(),
                "video PTS zero moved (new video source); KLV alignment restarts"
            );
            self.video = TrackClock::new();
            self.forget_mapping();
            true
        } else {
            self.evict_stale(now);
            std::mem::take(&mut self.reanchor_next)
        };
        let rtp = self.video.unwrap(rtp_timestamp);
        let unwrapped = rtp - pts;
        self.video_origin = Some(VideoOrigin {
            raw_zero,
            unwrapped,
            fallback_anchor: if restarted { rtp } else { unwrapped },
        });
    }

    /// Queue a KLV unit; returns every unit now due, in order, as
    /// `(unit, pts_ticks)`. A unit is placed once the video origin is
    /// known and either a sender-report pair or the two-second fallback has
    /// established an offset — at which point every held unit (this one
    /// included) is placed in one pass — and due once the video pushed into
    /// the muxer has reached its PTS (see the [module docs](self)).
    ///
    /// Held and placed units together are bounded drop-oldest at
    /// [`ALIGN_HOLD_MAX_UNITS`] units and [`ALIGN_HOLD_MAX_BYTES`] bytes,
    /// placed units first (they arrived first). While no video origin
    /// exists the fallback cannot engage, so held units older than
    /// [`ALIGN_FALLBACK`] are evicted instead, here and when the first
    /// picture arrives ([`Self::on_video_au`]): a publisher that sends only
    /// KLV holds at most two seconds of it (spec §4). Every unit dropped
    /// here counts in [`Self::dropped`].
    pub(crate) fn on_klv_unit(&mut self, u: KlvUnit, now: Instant) -> Vec<(KlvUnit, i64)> {
        let t_k = self.klv.unwrap(u.rtp_timestamp);
        self.klv_first.get_or_insert(t_k);
        if self.hold.is_empty() {
            self.wait_started = Some(now);
        }
        self.held_bytes += u.bytes.len();
        self.hold.push_back(Held {
            unit: u,
            t_k,
            at: now,
        });
        while self.hold.len() + self.placed.len() > ALIGN_HOLD_MAX_UNITS
            || self.held_bytes + self.placed_bytes > ALIGN_HOLD_MAX_BYTES
        {
            self.drop_oldest();
        }
        self.release(now)
    }

    /// Drop the oldest unit the aligner holds, counting it: the front of
    /// `placed` if any (it arrived before everything in `hold`), else the
    /// front of `hold`. While no offset is known and no video origin
    /// exists, the dropped held unit will not meet the first frame, so the
    /// fallback anchor (`klv_first`) and the fallback window's start move
    /// to the oldest unit still held, as in [`Self::evict_stale`]. Once
    /// the video has started both stay: the first unit did meet the video
    /// (moving the anchor would place every unit early by the span that
    /// was dropped), and the window must end although the hold never
    /// spans it.
    fn drop_oldest(&mut self) {
        if let Some(p) = self.placed.pop_front() {
            self.placed_bytes -= p.unit.bytes.len();
            self.dropped_placed += 1;
        } else if let Some(h) = self.hold.pop_front() {
            self.held_bytes -= h.unit.bytes.len();
            self.dropped += 1;
            if self.offset.is_none() && self.video_origin.is_none() {
                self.klv_first = self.hold.front().map(|h| h.t_k);
                self.wait_started = self.hold.front().map(|h| h.at);
            }
        }
    }

    /// Drop every held unit, counting each.
    fn discard_held(&mut self) {
        self.dropped += self.hold.len() as u64;
        self.hold.clear();
        self.held_bytes = 0;
    }

    /// With no video origin there is no line to place on and no fallback
    /// to wait for: evict held (unplaced) units older than
    /// [`ALIGN_FALLBACK`]. Placed units have their own age bound, in
    /// [`Self::take_due`]. Besides every release this runs in
    /// [`Self::on_video_au`] just before an origin is set: a release comes
    /// only with a KLV unit or after a picture, so a unit can be stale when
    /// the first picture arrives.
    ///
    /// An eviction also moves the fallback anchor (`klv_first`) and the
    /// fallback window's start to the oldest unit still held, or clears
    /// them when nothing is held so the next unit sets them: the fallback
    /// places by first-packet coincidence, and the evicted units are no
    /// longer the first ones the video will meet. A window left running
    /// from an evicted unit would end at the first frame, before a report
    /// pair sent with it could be used. Nothing placed depends on the old
    /// anchor, since evictions happen only before any video origin exists.
    fn evict_stale(&mut self, now: Instant) {
        if self.video_origin.is_some() {
            return;
        }
        let mut evicted = false;
        while self
            .hold
            .front()
            .is_some_and(|h| now.saturating_duration_since(h.at) >= ALIGN_FALLBACK)
        {
            let h = self.hold.pop_front().expect("front exists");
            self.held_bytes -= h.unit.bytes.len();
            self.dropped += 1;
            evicted = true;
        }
        if evicted {
            self.klv_first = self.hold.front().map(|h| h.t_k);
            self.wait_started = self.hold.front().map(|h| h.at);
        }
    }

    /// If no offset is known yet and [`ALIGN_FALLBACK`] has elapsed since
    /// the first unit of the hold arrived (`wait_started`; an empty hold
    /// has no window), establish the first-packet-coincidence offset
    /// (the anchor unit, `klv_first`, lands at the video line's PTS 0, or where the
    /// line was re-anchored — see `VideoOrigin::fallback_anchor`). This is always the first establishment of
    /// an offset, so it never counts a step.
    fn maybe_engage_fallback(&mut self, now: Instant) {
        if self.offset.is_some() || self.hold.is_empty() {
            return;
        }
        let Some(started) = self.wait_started else {
            return;
        };
        if now.saturating_duration_since(started) >= ALIGN_FALLBACK {
            self.engage_fallback();
        }
    }

    fn engage_fallback(&mut self) {
        if let (Some(origin), Some(first)) = (self.video_origin, self.klv_first) {
            self.offset = Some(origin.fallback_anchor - first);
            self.mode = ClockAlignment::Provisional;
        }
    }

    /// Place everything currently held, if alignment is known, then
    /// return the placed units now due. Shared by [`Self::on_klv_unit`],
    /// [`Self::poll`] and [`Self::drain`].
    fn release(&mut self, now: Instant) -> Vec<(KlvUnit, i64)> {
        self.evict_stale(now);
        self.maybe_engage_fallback(now);
        self.place_held(now);
        self.take_due(now)
    }

    /// Move every held unit to `placed`, if alignment is known.
    ///
    /// A sender-report mapping is checked once, at the first placement it
    /// makes: if it would put the newest held unit more than
    /// [`SR_PLAUSIBILITY_TICKS`] from the newest video PTS seen, the pair's
    /// clocks disagree with the video line (a wall-clock KLV stamper against
    /// an uptime video stamper, say) and every unit would expire unreached
    /// or be dropped as negative while `alignment` read healthy. Such an
    /// offset is remembered so the same pair is not re-adopted, and the
    /// last validated mapping is restored if there was one; otherwise the
    /// aligner falls back to first-packet coincidence, counted as one step.
    /// A mapping that validated is never re-checked, so a video stall
    /// longer than the window cannot abandon it. The fallback's anchor
    /// (`klv_first`) is set whenever a unit is held: every unit sets it on
    /// arrival, and only [`Self::evict_stale`] (when nothing is left held)
    /// and [`Self::forget_mapping`] (which also discards the hold) clear it.
    fn place_held(&mut self, now: Instant) {
        if self.mode == ClockAlignment::SenderReport
            && !self.offset_validated
            && let (Some(origin), Some(offset), Some(vmax), Some(newest)) = (
                self.video_origin,
                self.offset,
                self.video_pts_max,
                self.hold.back(),
            )
        {
            let implied = placed_pts(newest.t_k, offset, origin.unwrapped);
            let window = SR_PLAUSIBILITY_TICKS;
            if implied > vmax.saturating_add(window) || implied < vmax.saturating_sub(window) {
                tracing::debug!(
                    target: "tst_rtp::server::publish",
                    implied_pts = implied,
                    video_pts_max = vmax,
                    "sender-report mapping places KLV outside the plausibility window; \
                     abandoning it"
                );
                self.rejected_offset = Some(offset);
                if let Some(last) = self.last_validated_offset {
                    self.offset = Some(last);
                    self.offset_validated = true;
                } else {
                    self.offset = None;
                    self.steps += 1;
                    self.engage_fallback();
                }
            } else {
                self.offset_validated = true;
                self.last_validated_offset = Some(offset);
            }
        }
        let (Some(origin), Some(offset)) = (self.video_origin, self.offset) else {
            return;
        };
        self.placed_bytes += self.held_bytes;
        self.held_bytes = 0;
        self.placed.extend(self.hold.drain(..).map(|h| Placed {
            pts: placed_pts(h.t_k, offset, origin.unwrapped),
            unit: h.unit,
            at: now,
        }));
    }

    /// Pop placed units from the front while the video pushed into the
    /// muxer has reached them. A front unit it has not reached waits
    /// (everything behind it too, keeping arrival order) until it is
    /// [`PLACED_WAIT_MAX`] old, then is dropped and counted.
    fn take_due(&mut self, now: Instant) -> Vec<(KlvUnit, i64)> {
        let mut due = Vec::new();
        while let Some(p) = self.placed.front() {
            let reached = self.video_reach.is_some_and(|r| p.pts <= r);
            if !reached && now.saturating_duration_since(p.at) < PLACED_WAIT_MAX {
                break;
            }
            let p = self.placed.pop_front().expect("front exists");
            self.placed_bytes -= p.unit.bytes.len();
            if reached {
                due.push((p.unit, p.pts));
            } else {
                tracing::debug!(
                    target: "tst_rtp::server::publish",
                    pts = p.pts,
                    video = ?self.video_reach,
                    "placed KLV unit never reached by the video; dropped"
                );
                self.dropped_placed += 1;
            }
        }
        due
    }

    /// Place held units on elapsed time alone: the same step
    /// [`Self::on_klv_unit`] runs, without queueing a new unit, so the
    /// [`ALIGN_FALLBACK`] window can expire while only video arrives.
    pub(crate) fn poll(&mut self, now: Instant) -> Vec<(KlvUnit, i64)> {
        self.release(now)
    }

    pub(crate) fn mode(&self) -> ClockAlignment {
        self.mode
    }

    pub(crate) fn steps(&self) -> u64 {
        self.steps
    }

    /// KLV units the aligner discarded, held or placed, cumulative.
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped + self.dropped_placed
    }

    /// Flush: place whatever is held, using the current mapping if one is
    /// already known, otherwise forcing the first-packet-coincidence
    /// fallback now (ignoring the [`ALIGN_FALLBACK`] window) so an
    /// end-of-stream flush doesn't lose units that never got a sender
    /// report, and release, in arrival order, every placed unit within
    /// [`PLACED_WAIT_MAX`] of the last muxed video PTS whether or not the
    /// video has reached it. A placed unit waits at most
    /// [`PLACED_WAIT_MAX`] for the video to reach it, so one further ahead
    /// than that at flush time could never have been reached in its
    /// lifetime: releasing it would only move the muxer's clock (with the
    /// video stopped, the PCR follows what is pushed), never align
    /// anything. It is dropped and counted in [`Self::dropped`] instead.
    /// Before any video has been muxed there is no video line to jump away
    /// from, so every placed unit is released at its placed PTS. While the
    /// video origin is unknown there is no line to place anything on: every
    /// held unit is abandoned and counted in [`Self::dropped`] (units
    /// already placed are still released under the same bound).
    pub(crate) fn drain(&mut self, now: Instant) -> Vec<(KlvUnit, i64)> {
        if self.video_origin.is_none() {
            self.discard_held();
        } else if self.offset.is_none() {
            self.engage_fallback();
        }
        self.place_held(now);
        self.placed_bytes = 0;
        let reach = self.video_reach;
        let mut out = Vec::with_capacity(self.placed.len());
        for p in self.placed.drain(..) {
            if reach.is_some_and(|r| p.pts > r.saturating_add(PLACED_WAIT_MAX_TICKS)) {
                tracing::debug!(
                    target: "tst_rtp::server::publish",
                    pts = p.pts,
                    video = ?reach,
                    "placed KLV unit beyond the muxed video at flush; dropped"
                );
                self.dropped_placed += 1;
            } else {
                out.push((p.unit, p.pts));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn sr(ntp_secs: u64, ntp_frac: u32, rtp: u32) -> crate::rtcp::SenderReport {
        crate::rtcp::SenderReport {
            ssrc: 1,
            ntp_timestamp: (ntp_secs << 32) | ntp_frac as u64,
            rtp_timestamp: rtp,
            sender_packet_count: 0,
            sender_octet_count: 0,
            report_blocks: vec![],
        }
    }
    fn unit(ts: u32) -> KlvUnit {
        KlvUnit {
            bytes: vec![1],
            rtp_timestamp: ts,
        }
    }

    impl Aligner {
        /// Test-only: an aligner whose video has already been pushed past
        /// any PTS, so placed units come back at once. For tests of the
        /// clock mapping; the hold behind the video has its own tests.
        fn caught_up() -> Self {
            let mut a = Aligner::new();
            a.on_video_muxed(i64::MAX);
            a
        }

        /// Test-only: `on_klv_sr` followed by the private "place everything
        /// placeable" step that [`Aligner::on_klv_unit`] also runs, so a
        /// test can observe a sender-report pair's effect on already-held
        /// units without feeding a new one.
        fn on_klv_sr_then_release(
            &mut self,
            sr: &SenderReport,
            now: Instant,
        ) -> Vec<(KlvUnit, i64)> {
            self.on_klv_sr(sr);
            self.release(now)
        }
    }

    /// Where the aligner puts a KLV unit sent at `pts_unit`, minus `pts_unit`,
    /// when both tracks' reports are made the way the push client makes them:
    /// every NTP time comes from one `PushTimeline`, whose anchor is the first
    /// time asked for.
    fn placement_error(
        anchor: i64,
        pts_v: i64,
        pts_k: i64,
        pts_unit: i64,
        base: std::time::SystemTime,
    ) -> i64 {
        let (base_v, base_k) = (1_000_000u32, 77_000_000u32);
        let mut timeline = crate::rtcp::sender::PushTimeline::new(base);
        let _ = timeline.ntp_at(anchor);
        let report = |ntp: u64, rtp: u32| crate::rtcp::SenderReport {
            ssrc: 1,
            ntp_timestamp: ntp,
            rtp_timestamp: rtp,
            sender_packet_count: 0,
            sender_octet_count: 0,
            report_blocks: vec![],
        };
        let mut a = Aligner::caught_up();
        a.on_video_au(base_v.wrapping_add(anchor as u32), 0, Instant::now());
        a.on_video_sr(&report(
            timeline.ntp_at(pts_v),
            base_v.wrapping_add(pts_v as u32),
        ));
        a.on_klv_sr(&report(
            timeline.ntp_at(pts_k),
            base_k.wrapping_add(pts_k as u32),
        ));
        let placed = a.on_klv_unit(
            KlvUnit {
                bytes: vec![1],
                rtp_timestamp: base_k.wrapping_add(pts_unit as u32),
            },
            Instant::now(),
        );
        assert_eq!(placed.len(), 1);
        assert_eq!(a.mode(), ClockAlignment::SenderReport);
        placed[0].1 - (pts_unit - anchor)
    }

    #[test]
    fn report_pairs_as_the_push_client_makes_them_place_every_unit_exactly() {
        let base = std::time::SystemTime::UNIX_EPOCH + Duration::new(1_795_000_000, 123_456_789);
        let anchor = 9_000i64;
        let mut rows = 0;
        // 29.97, 30 and 59.94 frames a second; the KLV unit half a frame
        // after, on, or before its access unit.
        for (step, half) in [(3003i64, 1501i64), (3000, 1500), (1501, 750)] {
            for klv_off in [half, 0, -half] {
                // Report points on both sides of the anchor, so the two NTP
                // times' truncation errors have every sign.
                for i in -40..=40i64 {
                    for j in [-3i64, -1, 0, 1, 2, 40] {
                        let pts_v = anchor + i * step;
                        let pts_k = pts_v + j * step + klv_off;
                        // Well after the video origin, so no clamp to it is involved.
                        let pts_unit = anchor + 90_000;
                        assert_eq!(
                            placement_error(anchor, pts_v, pts_k, pts_unit, base),
                            0,
                            "step {step}, KLV offset {klv_off}, video report {pts_v}, KLV report {pts_k}"
                        );
                        rows += 1;
                    }
                }
            }
        }
        assert!(rows > 1_000);
    }

    #[test]
    fn a_report_pair_from_independent_clocks_never_places_a_unit_late() {
        // Two reports stamped at arbitrary instants of one wall clock, each
        // RTP stamp rounded to nearest or floored, each NTP time cut to
        // 32.32: the true offset is zero, so a positive one is a late unit.
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for nearest in [true, false] {
            for _ in 0..100_000 {
                let (t_v, t_k) = (rnd() % (10u64 << 32), rnd() % (10u64 << 32));
                let rtp_of = |t: u64| {
                    let ticks = (t as f64) * 90_000.0 / 4_294_967_296.0;
                    (if nearest {
                        ticks.round()
                    } else {
                        ticks.floor()
                    }) as u32
                };
                let mut a = Aligner::new();
                a.on_video_sr(&sr(t_v >> 32, t_v as u32, rtp_of(t_v)));
                a.on_klv_sr(&sr(t_k >> 32, t_k as u32, rtp_of(t_k)));
                let offset = a.offset.expect("both reports are known");
                assert!(offset <= 0, "offset {offset} for {t_v} and {t_k}");
            }
        }
    }

    /// The offset a lone report pair gives: the video report at `ntp_v`,
    /// the KLV report at `ntp_k`, both RTP stamps fixed.
    fn offset_of_pair(ntp_v: u64, ntp_k: u64) -> i64 {
        let mut a = Aligner::new();
        a.on_video_sr(&sr(ntp_v >> 32, ntp_v as u32, 180_000));
        a.on_klv_sr(&sr(ntp_k >> 32, ntp_k as u32, 500_000));
        a.offset.expect("both reports are known")
    }

    #[test]
    fn a_report_pair_straddling_the_ntp_era_wrap_gives_the_same_offset_as_one_second_earlier() {
        const SECOND: u64 = 1 << 32;
        const HALF: u64 = 1 << 31;
        // The KLV report one second after the video report: 90 000 ticks.
        let expected = (180_000 - 500_000) + 90_000;
        // Both in the old era: 1.5 s and 0.5 s before the wrap.
        let v = 0u64.wrapping_sub(SECOND + HALF);
        assert_eq!(offset_of_pair(v, v.wrapping_add(SECOND)), expected);
        // One second later the KLV report is in the new era.
        let v = 0u64.wrapping_sub(HALF);
        assert_eq!(v.wrapping_add(SECOND), HALF, "the pair straddles the wrap");
        assert_eq!(offset_of_pair(v, v.wrapping_add(SECOND)), expected);
        // And the other way round: the video report is the later one.
        let k = 0u64.wrapping_sub(HALF);
        assert_eq!(
            offset_of_pair(k.wrapping_add(SECOND), k),
            (180_000 - 500_000) - 90_000
        );
    }

    #[test]
    fn a_mapping_keeps_its_line_and_counts_no_step_across_the_ntp_era_wrap() {
        // One clock on both tracks, a video report every second on the
        // second and a KLV report half a second after it, from 3 s before
        // the era wrap to 3 s after it: the video report at the wrap is
        // paired with the KLV report half a second before it.
        let mut a = Aligner::caught_up();
        let now = Instant::now();
        a.on_video_au(0, 0, Instant::now());
        let start = 0u64.wrapping_sub(3 << 32);
        for t in 0..6u32 {
            let ntp = start.wrapping_add(u64::from(t) << 32);
            a.on_video_sr(&sr(ntp >> 32, 0, t * 90_000));
            a.on_klv_sr(&sr(ntp >> 32, 1 << 31, 7_000 + t * 90_000 + 45_000));
            let k = 7_000 + t * 90_000 + 60_000;
            assert_eq!(
                a.on_klv_unit(unit(k), now),
                vec![(unit(k), i64::from(t) * 90_000 + 60_000)],
                "t = {t} s"
            );
        }
        assert_eq!((a.mode(), a.steps()), (ClockAlignment::SenderReport, 0));
    }

    #[test]
    fn report_times_half_the_ntp_range_apart_are_read_as_the_earlier_one_and_never_overflow() {
        // 2^63 NTP units apart there is no nearer reading: the modular
        // difference is the negative one, 2^31 s, whichever report is which.
        let far = -(1i64 << 31) * 90_000;
        assert_eq!(offset_of_pair(0, 1 << 63), (180_000 - 500_000) + far);
        assert_eq!(offset_of_pair(1 << 63, 0), (180_000 - 500_000) + far);
        // The extremes of both fields together.
        let mut a = Aligner::new();
        a.on_video_sr(&sr(0, 0, u32::MAX));
        a.on_klv_sr(&sr(1 << 31, 0, 0));
        assert!(a.offset.is_some());
    }

    #[test]
    fn a_report_without_a_wallclock_against_a_real_one_is_still_abandoned_as_implausible() {
        // RFC 3550 §6.4.1 lets a sender without a wallclock send an NTP
        // time of zero. Against a real wallclock (December 2026) the pair
        // is years apart under any reading: no rule of its own, the
        // plausibility check abandons it at its first placement.
        let mut a = Aligner::new();
        let t0 = Instant::now();
        a.on_video_au(90_000, 0, t0);
        a.on_video_muxed(0);
        a.on_video_sr(&sr(4_005_000_000, 0, 180_000));
        a.on_klv_sr(&sr(0, 0, 500_000));
        assert_eq!(a.mode(), ClockAlignment::SenderReport);
        let out = a.on_klv_unit(unit(500_000), t0);
        assert_eq!((a.mode(), a.steps()), (ClockAlignment::Provisional, 1));
        assert_eq!(out, vec![(unit(500_000), 0)]);
    }

    #[test]
    fn units_are_held_until_both_reports_then_placed_on_the_video_line() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(90_000, 0, t0); // video origin = 90 000 (PTS 0)
        assert!(a.on_klv_unit(unit(500_000), t0).is_empty(), "held");
        assert_eq!(a.mode(), ClockAlignment::Pending);
        // video SR: ntp 100.0 s ↔ rtp 180 000 ; klv SR: ntp 100.5 s ↔ rtp 500 000
        a.on_video_sr(&sr(100, 0, 180_000));
        let placed = a.on_klv_sr_then_release(&sr(100, 1 << 31, 500_000), t0); // helper = on_klv_sr + drain of now-placeable
        // klv rtp 500 000 is AT the klv SR instant = ntp 100.5 → video rtp at 100.5 = 180 000 + 45 000 = 225 000 → pts = 225 000 − 90 000 = 135 000
        assert_eq!(placed, vec![(unit(500_000), 135_000)]);
        assert_eq!(a.mode(), ClockAlignment::SenderReport);
        assert_eq!(a.steps(), 0);
    }

    #[test]
    fn fallback_after_two_seconds_without_reports() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(1_000, 0, t0);
        assert!(a.on_klv_unit(unit(7_000), t0).is_empty());
        let placed = a.on_klv_unit(unit(7_900), t0 + ALIGN_FALLBACK + Duration::from_millis(1));
        // first-packet coincidence: first klv unit ↔ pts 0; second is 900 ticks later
        assert_eq!(placed, vec![(unit(7_000), 0), (unit(7_900), 900)]);
        assert_eq!(a.mode(), ClockAlignment::Provisional);
    }

    #[test]
    fn poll_releases_held_units_after_the_fallback() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(1_000, 0, t0);
        assert!(a.on_klv_unit(unit(7_000), t0).is_empty());
        assert!(
            a.poll(t0 + ALIGN_FALLBACK - Duration::from_millis(1))
                .is_empty()
        );
        let placed = a.poll(t0 + ALIGN_FALLBACK + Duration::from_millis(1));
        assert_eq!(placed, vec![(unit(7_000), 0)]);
        assert_eq!(a.mode(), ClockAlignment::Provisional);
    }

    #[test]
    fn a_later_report_pair_replaces_the_mapping_and_counts_a_step() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(0, 0, t0);
        a.on_video_sr(&sr(10, 0, 0));
        a.on_klv_sr(&sr(10, 0, 0));
        assert_eq!(a.on_klv_unit(unit(900), t0), vec![(unit(900), 900)]);
        a.on_klv_sr(&sr(11, 0, 90_000 + 450)); // klv clock now reads 450 ticks ahead of where it should
        assert_eq!(a.steps(), 1);
        assert_eq!(
            a.on_klv_unit(unit(180_000 + 450), t0),
            vec![(unit(180_000 + 450), 180_000)]
        );
    }

    #[test]
    fn report_jitter_within_a_millisecond_is_not_a_step() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(0, 0, t0);
        a.on_video_sr(&sr(10, 0, 0));
        a.on_klv_sr(&sr(10, 0, 0));
        // One tick of sampling jitter on the next KLV report: no step.
        a.on_klv_sr(&sr(11, 0, 90_001));
        assert_eq!(a.steps(), 0);
        // A 100-tick move (> 90 ticks, 1 ms) is a step.
        a.on_klv_sr(&sr(12, 0, 180_100));
        assert_eq!(a.steps(), 1);
        assert_eq!(
            a.on_klv_unit(unit(180_100), t0),
            vec![(unit(180_100), 180_000)]
        );
    }

    #[test]
    fn reports_after_the_fallback_switch_to_the_report_mapping_with_one_step() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(1_000, 0, t0);
        assert!(a.on_klv_unit(unit(7_000), t0).is_empty());
        let late = t0 + ALIGN_FALLBACK;
        assert_eq!(
            a.on_klv_unit(unit(7_900), late),
            vec![(unit(7_000), 0), (unit(7_900), 900)]
        );
        assert_eq!((a.mode(), a.steps()), (ClockAlignment::Provisional, 0));
        // Reports arrive late: ntp 10.0 ↔ video 1 000 and KLV 2 500. KLV
        // 8 800 is 6 300 ticks after that instant: video 7 300, PTS 6 300
        // (the provisional mapping would have said 1 800).
        a.on_video_sr(&sr(10, 0, 1_000));
        a.on_klv_sr(&sr(10, 0, 2_500));
        assert_eq!((a.mode(), a.steps()), (ClockAlignment::SenderReport, 1));
        assert_eq!(a.on_klv_unit(unit(8_800), late), vec![(unit(8_800), 6_300)]);
    }

    #[test]
    fn hold_queue_is_bounded_drop_oldest() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(0, 0, t0);
        for i in 0..(ALIGN_HOLD_MAX_UNITS as u32 + 5) {
            assert!(a.on_klv_unit(unit(i), t0).is_empty());
        }
        a.on_video_sr(&sr(1, 0, 0));
        let placed = a.on_klv_sr_then_release(&sr(1, 0, 0), t0);
        assert_eq!(placed.len(), ALIGN_HOLD_MAX_UNITS);
        assert_eq!(placed[0].0.rtp_timestamp, 5, "oldest five dropped");
        assert_eq!(a.dropped(), 5, "and counted");
    }

    #[test]
    fn the_fallback_anchor_stays_on_the_first_unit_when_the_unit_budget_drops_it() {
        // No reports: the hold overflows before the fallback window ends,
        // so the oldest units go. The video had started, so the first unit
        // did meet the first frame: the fallback still anchors on it, and
        // the units left keep their distance from it.
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(0, 0, t0);
        for i in 0..(ALIGN_HOLD_MAX_UNITS as u32 + 5) {
            assert!(a.on_klv_unit(unit(i * 10), t0).is_empty());
        }
        assert_eq!(a.dropped(), 5);
        let placed = a.poll(t0 + ALIGN_FALLBACK);
        assert_eq!(a.mode(), ClockAlignment::Provisional);
        assert_eq!(placed.len(), ALIGN_HOLD_MAX_UNITS);
        assert_eq!(placed[0], (unit(50), 50), "the oldest kept unit");
        assert_eq!(placed[1], (unit(60), 60));
    }

    fn big_unit(ts: u32, len: usize) -> KlvUnit {
        KlvUnit {
            bytes: vec![0xAB; len],
            rtp_timestamp: ts,
        }
    }

    #[test]
    fn hold_queue_is_bounded_in_bytes_drop_oldest() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(0, 0, t0);
        // 100 units of 60 000 bytes = 6 MB offered, all at one instant.
        for i in 0..100u32 {
            assert!(a.on_klv_unit(big_unit(i, 60_000), t0).is_empty());
            assert!(a.held_bytes <= ALIGN_HOLD_MAX_BYTES);
        }
        let kept = ALIGN_HOLD_MAX_BYTES / 60_000; // 69
        assert_eq!(a.hold.len(), kept);
        assert_eq!(a.held_bytes, kept * 60_000);
        assert_eq!(a.dropped(), (100 - kept) as u64);
        assert_eq!(
            a.hold.front().unwrap().unit.rtp_timestamp,
            (100 - kept) as u32
        );
    }

    /// The KLV ceiling of the muxer, about 64 KiB: at 60 units a second
    /// the byte budget holds 64 of them, 1.07 s.
    const LARGE: usize = 65_527;
    /// When the 60 Hz source's unit `i` arrives, and its RTP timestamp.
    fn at_60hz(t0: Instant, i: u32) -> (Instant, u32) {
        (t0 + Duration::from_micros(u64::from(i) * 16_667), i * 1_500)
    }

    #[test]
    fn the_fallback_engages_two_seconds_after_the_first_unit_under_continuous_budget_eviction() {
        // More than 2 MiB of KLV a second with a video origin and no
        // reports: the first unit is dropped for room long before the
        // window ends, and so is every unit that follows it to the front.
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(0, 0, t0);
        let mut out = Vec::new();
        for i in 0..=130u32 {
            let (now, rtp) = at_60hz(t0, i);
            out.extend(a.on_klv_unit(big_unit(rtp, LARGE), now));
            let want = if now.duration_since(t0) >= ALIGN_FALLBACK {
                ClockAlignment::Provisional
            } else {
                ClockAlignment::Pending
            };
            assert_eq!(a.mode(), want, "after unit {i}");
        }
        // The first unit met the first frame (KLV RTP 0 at PTS 0), so every
        // unit belongs at the PTS its own timestamp names, the first one
        // placed included: it is the oldest the budget had left.
        let kept = (ALIGN_HOLD_MAX_BYTES / LARGE) as u32;
        assert_eq!(out[0].0.rtp_timestamp, (121 - kept) * 1_500);
        assert_eq!(out.len() as u32, kept + 10);
        for (u, pts) in &out {
            assert_eq!(*pts, i64::from(u.rtp_timestamp));
        }
        assert_eq!(a.dropped(), u64::from(121 - kept));
    }

    #[test]
    fn budget_evictions_before_any_video_move_the_fallback_anchor_and_its_wait() {
        // The same source three seconds before the video: the units dropped
        // for room never meet the first frame, so the anchor and the wait
        // follow the oldest unit left, as they do when units age out.
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        for i in 0..180u32 {
            let (now, rtp) = at_60hz(t0, i);
            assert!(a.on_klv_unit(big_unit(rtp, LARGE), now).is_empty());
        }
        let (anchor_at, anchor_rtp) = (a.hold[0].at, a.hold[0].unit.rtp_timestamp);
        a.on_video_au(1_000_000, 0, at_60hz(t0, 179).0);
        let mut out = Vec::new();
        for i in 180..360u32 {
            let (now, rtp) = at_60hz(t0, i);
            out.extend(a.on_klv_unit(big_unit(rtp, LARGE), now));
            // Not at the first unit after the first frame: two seconds from
            // the oldest unit that was left when the video started, however
            // many are dropped for room after it.
            let want = if now.duration_since(anchor_at) >= ALIGN_FALLBACK {
                ClockAlignment::Provisional
            } else {
                ClockAlignment::Pending
            };
            assert_eq!(a.mode(), want, "after unit {i}");
        }
        assert!(!out.is_empty());
        for (u, pts) in &out {
            assert_eq!(*pts, i64::from(u.rtp_timestamp - anchor_rtp));
        }
    }

    #[test]
    fn units_aged_out_before_the_video_move_the_fallback_wait_to_the_oldest_unit_left() {
        // One unit a second from t = 0, the video from t = 4.5 s: the units
        // of t = 0, 1 and 2 s aged out, so the wait runs from the unit of
        // t = 3 s and the first frame does not end it.
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        for i in 0..5u32 {
            let now = t0 + Duration::from_secs(u64::from(i));
            assert!(a.on_klv_unit(unit(i * 90_000), now).is_empty());
        }
        a.on_video_au(1_000_000, 0, t0 + Duration::from_millis(4_500));
        assert!(a.poll(t0 + Duration::from_millis(4_500)).is_empty());
        assert_eq!(a.mode(), ClockAlignment::Pending);
        let placed = a.poll(t0 + Duration::from_secs(5));
        assert_eq!(a.mode(), ClockAlignment::Provisional);
        assert_eq!(placed, vec![(unit(270_000), 0), (unit(360_000), 90_000)]);
    }

    #[test]
    fn a_unit_stale_at_the_first_picture_is_dropped_and_anchors_nothing() {
        // One unit, then nothing for fifteen seconds: no later unit came
        // to age it out before the first picture does.
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        assert!(a.on_klv_unit(unit(0), ms(0)).is_empty());
        a.on_video_au(1_000_000, 0, ms(15_000));
        assert!(
            a.poll(ms(15_000)).is_empty(),
            "the stale unit was placed on the first picture"
        );
        assert_eq!(a.dropped(), 1);
        assert_eq!(a.mode(), ClockAlignment::Pending);
        // The KLV goes on, fifteen seconds further on its own clock: its
        // next unit is the one that meets the video, after a wait of its
        // own.
        assert!(a.on_klv_unit(unit(1_350_000), ms(15_010)).is_empty());
        assert!(a.poll(ms(17_009)).is_empty());
        assert_eq!(a.poll(ms(17_010)), vec![(unit(1_350_000), 0)]);
        assert_eq!(a.mode(), ClockAlignment::Provisional);
        assert_eq!(a.dropped(), 1);
    }

    #[test]
    fn the_oldest_unit_still_fresh_at_the_first_picture_anchors_the_fallback() {
        // Units at 0 and 1.5 s, the first picture at 3 s: the first unit is
        // stale by then, the second is not, and the wait runs from it.
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        assert!(a.on_klv_unit(unit(0), ms(0)).is_empty());
        assert!(a.on_klv_unit(unit(135_000), ms(1_500)).is_empty());
        a.on_video_au(1_000_000, 0, ms(3_000));
        assert!(a.poll(ms(3_000)).is_empty());
        assert_eq!(a.dropped(), 1, "the unit of t = 0");
        assert!(a.poll(ms(3_499)).is_empty());
        assert_eq!(a.poll(ms(3_500)), vec![(unit(135_000), 0)]);
        assert_eq!(a.dropped(), 1);
    }

    #[test]
    fn a_unit_just_under_two_seconds_old_at_the_first_picture_is_kept() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        assert!(a.on_klv_unit(unit(0), ms(0)).is_empty());
        a.on_video_au(1_000_000, 0, ms(1_999));
        assert!(a.poll(ms(1_999)).is_empty());
        assert_eq!(a.poll(ms(2_000)), vec![(unit(0), 0)]);
        assert_eq!(a.dropped(), 0);

        // At two seconds it is stale, as it is without any video.
        let mut a = Aligner::caught_up();
        assert!(a.on_klv_unit(unit(0), ms(0)).is_empty());
        a.on_video_au(1_000_000, 0, ms(2_000));
        assert!(a.poll(ms(2_000)).is_empty());
        assert_eq!(a.dropped(), 1);
    }

    #[test]
    fn a_hold_that_was_emptied_starts_a_new_fallback_wait() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        a.on_video_au(0, 0, t0);
        assert!(a.on_klv_unit(unit(0), ms(0)).is_empty());
        assert!(a.on_klv_unit(unit(900), ms(1_500)).is_empty());
        // A new KLV source: the held units go, and the wait with them.
        a.on_klv_source_change();
        assert!(a.on_klv_unit(unit(5_000_000), ms(1_700)).is_empty());
        assert!(a.poll(ms(3_699)).is_empty());
        assert_eq!(a.mode(), ClockAlignment::Pending);
        assert_eq!(a.poll(ms(3_700)).len(), 1);
        assert_eq!(a.mode(), ClockAlignment::Provisional);
    }

    #[test]
    fn klv_only_publisher_holds_at_most_two_seconds_and_counts_evictions() {
        // No video origin ever: the fallback cannot engage, so age bounds
        // the hold. One 50 000-byte unit every 100 ms for 10 s.
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        for i in 0..100u32 {
            let now = t0 + Duration::from_millis(100 * u64::from(i));
            assert!(a.on_klv_unit(big_unit(i * 9_000, 50_000), now).is_empty());
            assert!(a.held_bytes <= ALIGN_HOLD_MAX_BYTES);
            let oldest = a.hold.front().unwrap().at;
            assert!(now.saturating_duration_since(oldest) < ALIGN_FALLBACK);
        }
        // 20 units fit in the window (ages 0..1.9 s); 80 were evicted.
        assert_eq!(a.hold.len(), 20);
        assert_eq!(a.held_bytes, 20 * 50_000);
        assert_eq!(a.dropped(), 80);
        assert_eq!(a.mode(), ClockAlignment::Pending);
    }

    /// KLV every 100 ms from t = 0, video from t = 5 s: by then the
    /// held units two seconds old were evicted (those up to t = 2.9 s as
    /// later units came, the one of t = 3 s at the first picture), so the
    /// fallback must anchor on the oldest unit still held (t = 3.1 s), not
    /// on an evicted one. Returns the aligner just after the first video
    /// AU and the drop count by then.
    fn klv_five_seconds_before_video(t0: Instant) -> (Aligner, u64) {
        let mut a = Aligner::new();
        for i in 0..50u32 {
            let now = t0 + Duration::from_millis(100 * u64::from(i));
            assert!(a.on_klv_unit(unit(i * 9_000), now).is_empty());
        }
        a.on_video_au(1_000_000, 0, t0 + Duration::from_secs(5));
        let evicted = a.dropped();
        (a, evicted)
    }

    #[test]
    fn the_fallback_anchors_on_the_oldest_unit_still_held_after_evictions() {
        let t0 = Instant::now();
        let (mut a, evicted) = klv_five_seconds_before_video(t0);
        assert_eq!(evicted, 31, "units from 0 to 3 s aged out");
        // Video at 25 fps (3 600 ticks a frame) and KLV every 100 ms, from
        // t = 5 s to just under 8 s, with no sender reports.
        let mut out = Vec::new();
        for ms in (5_000..7_960u64).step_by(20) {
            let now = t0 + Duration::from_millis(ms);
            if ms % 40 == 0 {
                let pts = (ms as i64 - 5_000) * 90;
                a.on_video_au(1_000_000 + pts as u32, pts, now);
                a.on_video_muxed(pts);
                out.extend(a.poll(now));
            }
            if ms % 100 == 0 {
                out.extend(a.on_klv_unit(unit(ms as u32 * 90), now));
            }
        }
        assert_eq!(a.mode(), ClockAlignment::Provisional);
        let (first, first_pts) = out.first().expect("units were emitted");
        assert_eq!(first.rtp_timestamp, 279_000, "the oldest surviving unit");
        assert!(
            (0..=3_600).contains(first_pts),
            "first unit at PTS {first_pts}, within one frame of the origin"
        );
        assert_eq!(
            a.dropped(),
            evicted,
            "only the evictions up to the first picture"
        );
    }

    #[test]
    fn drain_s_forced_fallback_uses_the_anchor_left_by_evictions() {
        let t0 = Instant::now();
        let (mut a, evicted) = klv_five_seconds_before_video(t0);
        let out = a.drain(t0 + Duration::from_millis(5_000));
        assert_eq!(out.len(), 19);
        assert_eq!(out[0], (unit(279_000), 0));
        assert_eq!(out[18], (unit(441_000), 162_000));
        assert_eq!(a.dropped(), evicted);
    }

    #[test]
    fn drain_without_a_video_origin_abandons_and_counts_held_units() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        assert!(a.on_klv_unit(unit(1), t0).is_empty());
        assert!(a.on_klv_unit(unit(2), t0).is_empty());
        assert!(a.drain(t0).is_empty());
        assert_eq!(a.dropped(), 2);
        assert_eq!(a.held_bytes, 0);
        assert!(a.hold.is_empty());
    }

    /// Ideal publisher: both tracks' 90 kHz clocks locked to NTP, an SR
    /// pair every 5 s, one KLV unit a second for 200 s, the video PTS zero
    /// at t = 0. Every unit must land at exactly `t × 90 000`, and no SR
    /// may count as a step: the mapping never really changes.
    fn assert_exact_line_across_a_wrap(v0: u32, k0: u32) {
        let v = |t: u32| v0.wrapping_add(t * 90_000);
        let k = |t: u32| k0.wrapping_add(t * 90_000);
        let mut a = Aligner::caught_up();
        let now = Instant::now();
        a.on_video_au(v(0), 0, Instant::now());
        for t in 0..=200u32 {
            if t % 5 == 0 {
                a.on_video_sr(&sr(1000 + u64::from(t), 0, v(t)));
                a.on_klv_sr(&sr(1000 + u64::from(t), 0, k(t)));
            }
            let placed = a.on_klv_unit(unit(k(t)), now);
            assert_eq!(
                placed,
                vec![(unit(k(t)), i64::from(t) * 90_000)],
                "t = {t} s"
            );
        }
        assert_eq!(a.steps(), 0);
        assert_eq!(a.mode(), ClockAlignment::SenderReport);
    }

    #[test]
    fn klv_clock_wrapping_mid_session_keeps_the_pts_line() {
        // The KLV clock wraps about 100 s in, with SR pairs on both sides.
        assert_exact_line_across_a_wrap(1_000_000, u32::MAX - 90_000 * 100);
    }

    #[test]
    fn video_clock_wrapping_mid_session_keeps_the_pts_line() {
        // The video clock wraps about 100 s in, with SR pairs on both sides.
        assert_exact_line_across_a_wrap(u32::MAX - 90_000 * 100, 1_000_000);
    }

    #[test]
    fn a_new_video_source_discards_the_stale_report_until_a_fresh_one() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(10_000, 0, t0);
        a.on_video_sr(&sr(100, 0, 10_000));
        a.on_klv_sr(&sr(100, 0, 50_000));
        assert_eq!(a.on_klv_unit(unit(59_000), t0), vec![(unit(59_000), 9_000)]);
        // The encoder restarts on a new SSRC with a new random RTP origin.
        // The depacketizer keeps its PTS line monotonic, so the zero
        // (`rtp − pts`) moves: 7 000 000 − 12 003.
        a.on_video_au(7_000_000, 12_003, t0);
        assert_eq!(a.mode(), ClockAlignment::Pending);
        // A later AU of the same source changes nothing.
        a.on_video_au(7_003_003, 15_006, t0);
        // The old video report no longer describes the video clock: held.
        assert!(a.on_klv_unit(unit(140_900), t0).is_empty());
        // A fresh video report: ntp 101.0 s ↔ the new clock's 7 000 000.
        // The KLV clock reads 50 000 + 90 000 = 140 000 at ntp 101.0, so
        // the unit at 140 900 is 900 ticks later: video rtp 7 000 900,
        // PTS 7 000 900 − (7 000 000 − 12 003) = 12 903.
        a.on_video_sr(&sr(101, 0, 7_000_000));
        assert_eq!(a.poll(t0), vec![(unit(140_900), 12_903)]);
        assert_eq!(a.mode(), ClockAlignment::SenderReport);
        assert_eq!(a.steps(), 0, "a re-established mapping is not a step");
        assert_eq!(a.dropped(), 0);
    }

    #[test]
    fn a_new_video_source_drops_held_units_and_restarts_the_fallback() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(10_000, 0, t0);
        assert!(a.on_klv_unit(unit(1), t0).is_empty());
        a.on_video_au(9_000_000, 3_003, t0);
        assert_eq!(a.dropped(), 1, "the held unit is discarded and counted");
        // The fallback window restarts from the next held unit.
        let t1 = t0 + Duration::from_secs(10);
        assert!(a.on_klv_unit(unit(5_000), t1).is_empty());
        let placed = a.poll(t1 + ALIGN_FALLBACK);
        // Coincidence with the re-anchoring AU, not the line's start.
        assert_eq!(placed, vec![(unit(5_000), 3_003)]);
        assert_eq!(a.mode(), ClockAlignment::Provisional);
    }

    #[test]
    fn a_new_klv_source_under_provisional_lands_on_the_video_line() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        // The video line has reached PTS 369 000.
        a.on_video_au(1_000, 0, t0);
        a.on_video_au(1_000 + 369_000, 369_000, t0);
        // KLV at 10 Hz from raw 50 000 for 4 s, no reports: Provisional.
        for i in 0..40u32 {
            let now = t0 + Duration::from_millis(100 * u64::from(i));
            a.on_klv_unit(unit(50_000 + 9_000 * i), now);
        }
        assert_eq!(a.mode(), ClockAlignment::Provisional);
        // The KLV payloader restarts on a new SSRC at raw 1 000 000 000.
        a.on_klv_source_change();
        assert_eq!(a.mode(), ClockAlignment::Pending);
        let t1 = t0 + Duration::from_secs(4);
        assert!(a.on_klv_unit(unit(1_000_000_000), t1).is_empty(), "held");
        assert!(
            a.on_klv_unit(unit(1_000_009_000), t1 + Duration::from_millis(100))
                .is_empty()
        );
        // Fallback from the new source's first unit, anchored where the
        // video line is now — not at the old chain's continuation.
        assert_eq!(
            a.poll(t1 + ALIGN_FALLBACK),
            vec![
                (unit(1_000_000_000), 369_000),
                (unit(1_000_009_000), 378_000)
            ]
        );
        assert_eq!(
            (a.mode(), a.steps(), a.dropped()),
            (ClockAlignment::Provisional, 0, 0)
        );
    }

    #[test]
    fn a_new_klv_source_drops_the_held_units_and_counts_them() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(0, 0, t0);
        assert!(a.on_klv_unit(unit(1), t0).is_empty());
        assert!(a.on_klv_unit(unit(2), t0).is_empty());
        a.on_klv_source_change();
        assert_eq!(a.dropped(), 2);
        assert!(a.hold.is_empty());
        assert_eq!(a.held_bytes, 0);
    }

    #[test]
    fn a_new_klv_source_waits_for_its_own_report() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(0, 0, t0);
        a.on_video_sr(&sr(10, 0, 0));
        a.on_klv_sr(&sr(10, 0, 0));
        assert_eq!(a.on_klv_unit(unit(900), t0), vec![(unit(900), 900)]);
        a.on_klv_source_change();
        // The old KLV report describes the old clock: held.
        assert!(a.on_klv_unit(unit(5_000_000), t0).is_empty());
        assert_eq!(a.mode(), ClockAlignment::Pending);
        // The new source's report: ntp 11.0 s ↔ KLV 4 999 100. The unit
        // is 900 ticks later; the video clock reads 90 000 at ntp 11.0.
        assert_eq!(
            a.on_klv_sr_then_release(&sr(11, 0, 4_999_100), t0),
            vec![(unit(5_000_000), 90_900)]
        );
        assert_eq!(a.mode(), ClockAlignment::SenderReport);
        assert_eq!(a.steps(), 0, "a re-established mapping is not a step");
    }

    #[test]
    fn a_new_video_sources_report_before_its_first_au_is_kept() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(10_000, 0, t0);
        a.on_video_sr(&sr(100, 0, 10_000));
        a.on_klv_sr(&sr(100, 0, 50_000));
        assert_eq!(a.on_klv_unit(unit(59_000), t0), vec![(unit(59_000), 9_000)]);
        // The new video source's first packet, then its report, then its
        // first whole AU (PTS kept monotonic by the depacketizer).
        a.on_video_source_change();
        assert_eq!(a.mode(), ClockAlignment::Pending);
        a.on_video_sr(&sr(101, 0, 7_000_000));
        a.on_video_au(7_000_000, 12_003, t0);
        assert_eq!(a.mode(), ClockAlignment::SenderReport);
        // KLV 140 900 is 900 ticks after ntp 101.0: video 7 000 900, PTS
        // 7 000 900 − (7 000 000 − 12 003) = 12 903.
        assert_eq!(
            a.on_klv_unit(unit(140_900), t0),
            vec![(unit(140_900), 12_903)]
        );
        assert_eq!(a.steps(), 0);
    }

    #[test]
    fn a_new_video_source_drops_held_units_at_the_change_and_reanchors_the_fallback() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(10_000, 0, t0);
        assert!(a.on_klv_unit(unit(1), t0).is_empty());
        a.on_video_source_change();
        assert_eq!(a.dropped(), 1, "the held unit is discarded and counted");
        let t1 = t0 + Duration::from_secs(10);
        assert!(a.on_klv_unit(unit(5_000), t1).is_empty());
        a.on_video_au(9_000_000, 3_003, t1);
        // Coincidence with the re-anchoring AU, not the line's start.
        assert_eq!(a.poll(t1 + ALIGN_FALLBACK), vec![(unit(5_000), 3_003)]);
        assert_eq!(a.mode(), ClockAlignment::Provisional);
    }

    /// An aligner with the video origin at RTP 0 and a report pair that
    /// makes KLV RTP == video RTP: a unit's PTS is its RTP timestamp.
    /// Nothing has been pushed to the muxer yet.
    fn aligned_at_zero() -> Aligner {
        let mut a = Aligner::new();
        a.on_video_au(0, 0, Instant::now());
        a.on_video_sr(&sr(10, 0, 0));
        a.on_klv_sr(&sr(10, 0, 0));
        a
    }

    #[test]
    fn a_placed_unit_waits_for_the_pushed_video_to_reach_its_pts() {
        let mut a = aligned_at_zero();
        let t0 = Instant::now();
        a.on_video_muxed(0);
        // Stamped 500 ms ahead of the video pushed so far.
        assert!(a.on_klv_unit(unit(45_000), t0).is_empty(), "waits");
        assert_eq!(
            a.mode(),
            ClockAlignment::SenderReport,
            "placed, not pending"
        );
        a.on_video_muxed(44_999);
        assert!(a.poll(t0).is_empty());
        a.on_video_muxed(45_000);
        assert_eq!(a.poll(t0), vec![(unit(45_000), 45_000)]);
        assert_eq!(a.dropped(), 0);
    }

    #[test]
    fn a_placed_unit_waits_for_the_first_pushed_video() {
        // The origin is known, but no AU has reached the muxer yet.
        let mut a = aligned_at_zero();
        let t0 = Instant::now();
        assert!(a.on_klv_unit(unit(0), t0).is_empty());
        a.on_video_muxed(0);
        assert_eq!(a.poll(t0), vec![(unit(0), 0)]);
    }

    #[test]
    fn placed_units_leave_in_arrival_order() {
        let mut a = aligned_at_zero();
        let t0 = Instant::now();
        a.on_video_muxed(50_000);
        // The first unit is ahead; the second, behind, waits behind it.
        assert!(a.on_klv_unit(unit(100_000), t0).is_empty());
        assert!(a.on_klv_unit(unit(10_000), t0).is_empty());
        a.on_video_muxed(100_000);
        assert_eq!(
            a.poll(t0),
            vec![(unit(100_000), 100_000), (unit(10_000), 10_000)]
        );
    }

    #[test]
    fn a_placed_unit_the_video_never_reaches_is_dropped_after_the_age_bound() {
        let mut a = aligned_at_zero();
        let t0 = Instant::now();
        a.on_video_muxed(0);
        assert!(a.on_klv_unit(unit(45_000), t0).is_empty());
        // Waiting past the 2 s alignment fallback is not an age-out: a KLV
        // clock seconds ahead of the video keeps its metadata.
        assert!(a.poll(t0 + ALIGN_FALLBACK).is_empty());
        assert!(
            a.poll(t0 + PLACED_WAIT_MAX - Duration::from_millis(1))
                .is_empty()
        );
        assert_eq!(a.dropped(), 0, "slow video alone does not drop it");
        assert!(a.poll(t0 + PLACED_WAIT_MAX).is_empty());
        assert_eq!(a.dropped(), 1, "aged out and counted");
        a.on_video_muxed(90_000);
        assert!(a.poll(t0 + PLACED_WAIT_MAX).is_empty(), "gone");
    }

    #[test]
    fn placed_and_unplaced_units_share_the_hold_budgets() {
        let mut a = aligned_at_zero();
        let t0 = Instant::now();
        a.on_video_muxed(0);
        let placed = ALIGN_HOLD_MAX_UNITS as u32 - 6;
        for i in 0..placed {
            assert!(a.on_klv_unit(unit(1_000 + i), t0).is_empty());
        }
        assert_eq!(a.dropped(), 0);
        // A new KLV source: its units are unplaced until its own report.
        a.on_klv_source_change();
        for i in 0..10u32 {
            assert!(a.on_klv_unit(unit(9_000_000 + i), t0).is_empty());
        }
        assert_eq!(a.hold.len() + a.placed.len(), ALIGN_HOLD_MAX_UNITS);
        assert_eq!(a.dropped(), 4, "the oldest placed units");
        assert_eq!(a.hold.len(), 10);
        assert_eq!(a.placed.front().unwrap().unit.rtp_timestamp, 1_004);
    }

    #[test]
    fn placed_units_count_toward_the_byte_budget() {
        let mut a = aligned_at_zero();
        let t0 = Instant::now();
        a.on_video_muxed(0);
        for i in 0..100u32 {
            assert!(a.on_klv_unit(big_unit(1_000 + i, 60_000), t0).is_empty());
            assert!(a.held_bytes + a.placed_bytes <= ALIGN_HOLD_MAX_BYTES);
        }
        let kept = ALIGN_HOLD_MAX_BYTES / 60_000;
        assert_eq!(a.placed.len(), kept);
        assert_eq!(a.dropped(), (100 - kept) as u64);
    }

    #[test]
    fn drain_releases_placed_units_the_video_has_not_reached() {
        let mut a = aligned_at_zero();
        let t0 = Instant::now();
        a.on_video_muxed(0);
        assert!(a.on_klv_unit(unit(45_000), t0).is_empty());
        assert_eq!(a.drain(t0), vec![(unit(45_000), 45_000)]);
        assert_eq!(a.placed_bytes, 0);
    }

    #[test]
    fn drain_drops_placed_units_further_than_the_wait_bound_past_the_muxed_video() {
        let mut a = aligned_at_zero();
        let t0 = Instant::now();
        let r = 900_000;
        a.on_video_muxed(r);
        let beyond = (r + PLACED_WAIT_MAX_TICKS + 1) as u32;
        assert!(a.on_klv_unit(unit(beyond), t0).is_empty());
        assert!(a.drain(t0).is_empty(), "a unit the video could never reach");
        assert_eq!(a.dropped(), 1, "dropped and counted");
        assert_eq!(a.placed_bytes, 0);
        assert!(a.placed.is_empty());
    }

    #[test]
    fn drain_releases_a_placed_unit_exactly_the_wait_bound_past_the_muxed_video() {
        let mut a = aligned_at_zero();
        let t0 = Instant::now();
        let r = 900_000;
        a.on_video_muxed(r);
        let at_bound = r + PLACED_WAIT_MAX_TICKS;
        let beyond = at_bound + 1;
        // Arrival order: beyond, at the bound, then one the video reached.
        assert!(a.on_klv_unit(unit(beyond as u32), t0).is_empty());
        assert!(a.on_klv_unit(unit(at_bound as u32), t0).is_empty());
        assert!(a.on_klv_unit(unit(r as u32 + 1), t0).is_empty());
        assert_eq!(
            a.drain(t0),
            vec![
                (unit(at_bound as u32), at_bound),
                (unit(r as u32 + 1), r + 1)
            ]
        );
        assert_eq!(a.dropped(), 1);
        assert_eq!(a.placed_bytes, 0);
    }

    #[test]
    fn drain_before_any_video_is_muxed_releases_at_the_placed_pts() {
        // Nothing muxed yet: no video line the KLV could pull the PCR
        // away from, so even a unit far ahead leaves at its placed PTS.
        let mut a = aligned_at_zero();
        let t0 = Instant::now();
        // 20 s ahead: past the drain bound, inside the sender-report
        // plausibility window, so the report mapping stands.
        let far = (2 * PLACED_WAIT_MAX_TICKS) as u32;
        assert!(a.on_klv_unit(unit(far), t0).is_empty());
        assert_eq!(a.drain(t0), vec![(unit(far), i64::from(far))]);
        assert_eq!(a.dropped(), 0);
    }

    #[test]
    fn placed_units_outlive_a_video_source_change() {
        // Placed units sit on the PTS line, which the depacketizer keeps
        // continuous across a video restart: they still wait for it.
        let mut a = aligned_at_zero();
        let t0 = Instant::now();
        a.on_video_muxed(0);
        assert!(a.on_klv_unit(unit(45_000), t0).is_empty());
        a.on_video_source_change();
        assert_eq!(a.dropped(), 0);
        a.on_video_au(7_000_000, 3_003, t0);
        a.on_video_muxed(45_000);
        assert_eq!(a.poll(t0), vec![(unit(45_000), 45_000)]);
    }

    #[test]
    fn rtp_timestamp_wrap_is_unwrapped() {
        let mut a = Aligner::caught_up();
        let t0 = Instant::now();
        a.on_video_au(u32::MAX - 1000, 0, t0);
        a.on_video_sr(&sr(1, 0, u32::MAX - 1000));
        a.on_klv_sr(&sr(1, 0, u32::MAX - 1000));
        assert_eq!(
            a.on_klv_unit(unit(u32::MAX - 1000), t0),
            vec![(unit(u32::MAX - 1000), 0)]
        );
        assert_eq!(a.on_klv_unit(unit(2000), t0), vec![(unit(2000), 3001)]);
    }

    #[test]
    fn a_report_pair_from_disagreeing_clocks_falls_back_instead_of_dropping_every_unit() {
        // Video at PTS 0 (origin rtp 90_000); the video SR says ntp 100 s, the
        // KLV SR says ntp 3700 s for the same instant: a wall-clock KLV
        // stamper against an uptime video stamper. The implied KLV position
        // is 3600 s ahead of the video — unreachable within PLACED_WAIT_MAX.
        let mut a = Aligner::new();
        let t0 = Instant::now();
        a.on_video_au(90_000, 0, t0);
        a.on_video_muxed(0);
        a.on_video_sr(&sr(100, 0, 180_000));
        a.on_klv_sr(&sr(3700, 0, 500_000));
        assert_eq!(
            a.mode(),
            ClockAlignment::SenderReport,
            "adopted before any unit tests it"
        );
        let mut out = a.on_klv_unit(unit(500_000), t0);
        out.extend(a.poll(t0));
        // Before the fix: nothing came out, the unit expired at PLACED_WAIT_MAX
        // and mode still read SenderReport.
        assert_eq!(
            a.mode(),
            ClockAlignment::Provisional,
            "an unusable pair is abandoned"
        );
        assert_eq!(a.steps(), 1, "abandoning a mapping is one step");
        assert_eq!(
            a.dropped(),
            0,
            "the unit is placed by the fallback, not lost"
        );
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].1, 0,
            "fallback places the first unit on the video line's PTS 0"
        );
    }

    #[test]
    fn the_same_implausible_pair_is_not_re_adopted_every_report_interval() {
        let mut a = Aligner::new();
        let t0 = Instant::now();
        a.on_video_au(90_000, 0, t0);
        a.on_video_muxed(0);
        a.on_video_sr(&sr(100, 0, 180_000));
        a.on_klv_sr(&sr(3700, 0, 500_000));
        let _ = a.on_klv_unit(unit(500_000), t0);
        assert_eq!((a.mode(), a.steps()), (ClockAlignment::Provisional, 1));
        // The next report pair from the same two clocks implies the same offset.
        a.on_video_sr(&sr(105, 0, 630_000));
        a.on_klv_sr(&sr(3705, 0, 950_000));
        let _ = a.on_klv_unit(unit(950_000), t0 + Duration::from_secs(5));
        assert_eq!(
            a.mode(),
            ClockAlignment::Provisional,
            "stays on the fallback"
        );
        assert_eq!(
            a.steps(),
            1,
            "a rejected offset is remembered, not re-stepped"
        );
        // A DIFFERENT, plausible pair is still adopted.
        a.on_video_sr(&sr(110, 0, 1_080_000));
        a.on_klv_sr(&sr(110, 0, 1_080_000));
        assert_eq!(a.mode(), ClockAlignment::SenderReport);
        assert_eq!(a.steps(), 2);
    }

    #[test]
    fn a_report_pair_that_places_within_the_window_is_kept() {
        let mut a = Aligner::new();
        let t0 = Instant::now();
        a.on_video_au(90_000, 0, t0);
        a.on_video_muxed(0);
        a.on_video_sr(&sr(100, 0, 180_000));
        a.on_klv_sr(&sr(100, 0, 180_000)); // same clock: KLV rtp 180_000 ≙ video rtp 180_000
        let out = a.on_klv_unit(unit(90_000), t0); // KLV captured at the video's PTS 0
        assert_eq!(a.mode(), ClockAlignment::SenderReport);
        assert_eq!(a.steps(), 0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, 0);
    }

    #[test]
    fn a_validated_mapping_survives_a_video_stall_longer_than_the_window() {
        let mut a = Aligner::new();
        let t0 = Instant::now();
        a.on_video_au(90_000, 0, t0);
        a.on_video_muxed(0);
        a.on_video_sr(&sr(100, 0, 180_000));
        a.on_klv_sr(&sr(100, 0, 180_000));
        let out = a.on_klv_unit(unit(90_000), t0); // PTS 0: validates the mapping
        assert_eq!(out.len(), 1);
        // 40 s of KLV time later, no video AU since PTS 0: past the window.
        let later = 90_000 + 40 * 90_000;
        assert!(
            a.on_klv_unit(unit(later), t0).is_empty(),
            "waits for the video"
        );
        assert_eq!(a.mode(), ClockAlignment::SenderReport, "never re-checked");
        assert_eq!(a.steps(), 0);
        assert!(a.poll(t0 + PLACED_WAIT_MAX).is_empty());
        assert!(
            a.dropped() >= 1,
            "expires via the placed-wait bound, not re-anchored"
        );
        assert_eq!(a.mode(), ClockAlignment::SenderReport);
        assert_eq!(a.steps(), 0);
    }

    /// A sender-report pair's offset is rounded to whole ticks, so the KLV
    /// unit captured at the video origin can be implied one tick before
    /// PTS 0; the adapter drops negative PTS. Within the step tolerance
    /// before the origin it IS the origin.
    #[test]
    fn a_unit_implied_a_tick_before_the_origin_is_placed_at_zero() {
        let mut a = Aligner::new();
        let t0 = Instant::now();
        a.on_video_au(90_000, 0, t0);
        a.on_video_muxed(0);
        // Same clock; the pair's rounding puts the mapping one tick low.
        a.on_video_sr(&sr(100, 0, 180_000));
        a.on_klv_sr(&sr(100, 0, 180_001));
        let out = a.on_klv_unit(unit(90_000), t0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, 0, "a tick before the origin is the origin");
        assert_eq!(a.mode(), ClockAlignment::SenderReport);
        assert_eq!(a.dropped(), 0);
    }

    #[test]
    fn a_unit_well_before_the_origin_stays_negative_for_the_adapter_to_drop() {
        let mut a = Aligner::new();
        let t0 = Instant::now();
        a.on_video_au(90_000, 0, t0);
        a.on_video_muxed(0);
        a.on_video_sr(&sr(100, 0, 180_000));
        a.on_klv_sr(&sr(100, 0, 180_000));
        // Captured 1 s before the first video frame.
        let out = a.on_klv_unit(unit(0), t0);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].1, -90_000,
            "a real pre-origin unit keeps its negative PTS"
        );
    }
}

/// Random interleavings of video AUs, KLV units and sender reports from a
/// publisher whose two RTP clocks share one wall clock.
#[cfg(test)]
mod interleaving_properties {
    use super::*;
    use proptest::prelude::*;

    #[derive(Debug, Clone)]
    enum Op {
        Video,
        Klv { size: usize },
        VideoSr,
        KlvSr,
        Advance { ms: u64 },
        Restart,
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            4 => Just(Op::Video),
            6 => prop_oneof![
                8 => Just(1usize),
                1 => 1usize..=2_000,
                1 => 60_000usize..=65_536,
            ]
            .prop_map(|size| Op::Klv { size }),
            2 => Just(Op::VideoSr),
            2 => Just(Op::KlvSr),
            2 => (1u64..=3_000).prop_map(|ms| Op::Advance { ms }),
            1 => Just(Op::Restart),
        ]
    }

    /// An RTP base that sometimes starts within a few frames of the u32
    /// wrap, so the chains unwrap mid-run.
    fn rtp_base() -> impl Strategy<Value = u32> {
        prop_oneof![any::<u32>(), (0u32..400_000).prop_map(|d| u32::MAX - d)]
    }

    fn ntp(wall: u64, secs0: u64) -> u64 {
        ((secs0 + wall / 90_000) << 32) | (((wall % 90_000) << 32) / 90_000)
    }

    fn report(wall: u64, secs0: u64, rtp: u32) -> SenderReport {
        SenderReport {
            ssrc: 1,
            ntp_timestamp: ntp(wall, secs0),
            rtp_timestamp: rtp,
            sender_packet_count: 0,
            sender_octet_count: 0,
            report_blocks: vec![],
        }
    }

    fn placed_pts(a: &Aligner) -> Vec<i64> {
        a.placed.iter().map(|p| p.pts).collect()
    }

    fn budgets_hold(a: &Aligner) -> Result<(), TestCaseError> {
        let units = a.hold.len() + a.placed.len();
        let bytes: usize = a.hold.iter().map(|h| h.unit.bytes.len()).sum::<usize>()
            + a.placed.iter().map(|p| p.unit.bytes.len()).sum::<usize>();
        prop_assert!(units <= ALIGN_HOLD_MAX_UNITS, "{units} units held");
        prop_assert!(bytes <= ALIGN_HOLD_MAX_BYTES, "{bytes} bytes held");
        prop_assert_eq!(bytes, a.held_bytes + a.placed_bytes);
        Ok(())
    }

    proptest! {
        /// With reports fed (and re-fed after every video restart) or none
        /// at all, whatever the interleaving: the hold stays inside its
        /// budgets, KLV emitted from one video epoch never steps back, and
        /// a video AU, re-anchoring or not, leaves every placed unit's PTS
        /// where it was.
        #[test]
        fn hold_stays_bounded_and_placement_never_moves_backwards(
            burst in prop_oneof![3 => Just(0usize), 1 => 4_090usize..=4_400],
            ops in proptest::collection::vec(op(), 0..=300),
            with_reports in any::<bool>(),
            vbase in rtp_base(),
            kbase in rtp_base(),
            secs0 in 0u64..=1_000_000,
            wall0 in 0u64..=1_000_000_000,
        ) {
            let base = Instant::now();
            let mut elapsed = Duration::ZERO;
            let mut wall = wall0;
            let (mut vbase, kbase) = (vbase, kbase);
            let mut epoch = 0u8;
            let mut video_started_at: Option<u64> = None;
            let mut a = Aligner::new();
            let mut last_pts: [Option<i64>; 256] = [None; 256];

            let mut emitted = |out: Vec<(KlvUnit, i64)>| -> Result<(), TestCaseError> {
                for (u, pts) in out {
                    let e = usize::from(u.bytes[0]);
                    if let Some(prev) = last_pts[e] {
                        prop_assert!(pts >= prev, "epoch {e}: {pts} after {prev}");
                    }
                    last_pts[e] = Some(pts);
                }
                Ok(())
            };

            // A publisher that has already sent its first frame and, with
            // reports, one report per track.
            let first = |wall: u64, vbase: u32| (vbase.wrapping_add(wall as u32), 0i64);
            let (rtp, pts) = first(wall, vbase);
            video_started_at.get_or_insert(wall);
            a.on_video_au(rtp, pts, base);
            a.on_video_muxed(pts);
            if with_reports {
                a.on_video_sr(&report(wall, secs0, vbase.wrapping_add(wall as u32)));
                a.on_klv_sr(&report(wall, secs0, kbase.wrapping_add(wall as u32)));
            }

            // A burst of small units at one instant, before any video
            // catches up: the count budget binds here, not the age bound.
            for _ in 0..burst {
                let unit = KlvUnit {
                    bytes: vec![epoch],
                    rtp_timestamp: kbase.wrapping_add(wall as u32),
                };
                emitted(a.on_klv_unit(unit, base))?;
                budgets_hold(&a)?;
            }

            for op in ops {
                elapsed += Duration::from_millis(7);
                wall += 600;
                let now = base + elapsed;
                match op {
                    Op::Video => {
                        let start = *video_started_at.get_or_insert(wall);
                        let rtp = vbase.wrapping_add(wall as u32);
                        let pts = (wall - start) as i64;
                        let before = placed_pts(&a);
                        a.on_video_au(rtp, pts, now);
                        prop_assert_eq!(&before, &placed_pts(&a), "a video AU moved a placed unit");
                        a.on_video_muxed(pts);
                        emitted(a.poll(now))?;
                    }
                    Op::Klv { size } => {
                        let mut bytes = vec![0u8; size];
                        bytes[0] = epoch;
                        let unit = KlvUnit {
                            bytes,
                            rtp_timestamp: kbase.wrapping_add(wall as u32),
                        };
                        emitted(a.on_klv_unit(unit, now))?;
                    }
                    Op::VideoSr if with_reports => {
                        a.on_video_sr(&report(wall, secs0, vbase.wrapping_add(wall as u32)));
                        emitted(a.poll(now))?;
                    }
                    Op::KlvSr if with_reports => {
                        a.on_klv_sr(&report(wall, secs0, kbase.wrapping_add(wall as u32)));
                        emitted(a.poll(now))?;
                    }
                    Op::VideoSr | Op::KlvSr => {}
                    Op::Advance { ms } => {
                        elapsed += Duration::from_millis(ms);
                        wall += ms * 90;
                        emitted(a.poll(base + elapsed))?;
                    }
                    Op::Restart => {
                        // A new video source: a fresh random RTP origin,
                        // the PTS line carrying on from the same wall clock.
                        epoch = epoch.wrapping_add(1);
                        vbase = vbase.wrapping_mul(2_654_435_761).wrapping_add(12_345);
                        let start = *video_started_at.get_or_insert(wall);
                        let (rtp, pts) = (vbase.wrapping_add(wall as u32), (wall - start) as i64);
                        a.on_video_source_change();
                        if with_reports {
                            a.on_video_sr(&report(wall, secs0, rtp));
                            a.on_klv_sr(&report(wall, secs0, kbase.wrapping_add(wall as u32)));
                        }
                        let before = placed_pts(&a);
                        a.on_video_au(rtp, pts, now);
                        prop_assert_eq!(&before, &placed_pts(&a), "a re-anchor moved a placed unit");
                        a.on_video_muxed(pts);
                    }
                }
                budgets_hold(&a)?;
            }
            emitted(a.drain(base + elapsed))?;
            budgets_hold(&a)?;
        }
    }
}
