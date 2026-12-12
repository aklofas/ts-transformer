//! The RTP depacketization state machine (rules 1–8 of the `h264`
//! depacketizer's module doc): SSRC reset, sequence-gap poisoning,
//! timestamp boundaries, the marker fast path, access-unit completion,
//! the oversize cap and parameter-set injection. Codec-neutral; a
//! [`Format`] supplies the payload-header rules.

use std::collections::VecDeque;

use tst_core::codec::VideoCodec;
use tst_core::codec::parameter_set_cache::{ParameterSetKey, ParameterSetKind, parameter_set_key};
use tst_core::mpegts::common::Pts90khz;

use crate::depay::parameter_sets::ParameterSets;
use crate::depay::{AccessUnit, DepayConfig, DepayStats, ParameterSetInjection};
use crate::packet::RtpHeader;
use crate::timestamp::Unwrap32;

/// What one RTP payload is, from its payload header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Payload {
    /// One whole NAL unit.
    Single,
    /// Several NAL units, each behind a 16-bit size (STAP-A, AP).
    Aggregation,
    /// A fragment of one NAL unit (FU-A, FU).
    Fragment,
    /// A packet type this depacketizer cannot reassemble: discard and
    /// poison the access unit.
    Poison,
    /// A reserved type: discard without poisoning.
    Reserved,
}

/// The payload-header rules of one RTP payload format.
pub(crate) trait Format {
    /// The codec whose parameter sets the cache keeps.
    const CODEC: VideoCodec;
    /// Bytes before an aggregation packet's first size field.
    const AGG_PREFIX_LEN: usize;
    /// Bytes before a fragmentation unit's data (payload header + FU header).
    const FU_PREFIX_LEN: usize;
    /// Whether a fragmentation unit may carry no data.
    const EMPTY_FRAGMENT_ALLOWED: bool;
    /// Whether a fragmentation unit with its start and end bits both set is
    /// taken as one whole NAL unit. Both formats forbid a sender to send it.
    const WHOLE_NAL_IN_ONE_FRAGMENT: bool;
    /// Whether a size field of 0 followed only by zero bytes, after an
    /// aggregation packet's units, is padding that ends the packet.
    const ZERO_PADDING_AFTER_AGGREGATION: bool;
    /// Classify a non-empty payload.
    fn classify(payload: &[u8]) -> Payload;
    /// The NAL type of a non-empty NAL unit (header first).
    fn nal_type(nal: &[u8]) -> u8;
    /// `true` for the slice type of a random-access picture: one a decoder
    /// can start at once it has the parameter sets.
    fn is_random_access(nal_type: u8) -> bool;
    /// `true` for an access unit delimiter's NAL type.
    fn is_aud(nal_type: u8) -> bool;
    /// The NAL header a fragmentation unit stands for, rebuilt from its
    /// first `FU_PREFIX_LEN` bytes (callers guarantee the length).
    fn fu_nal_header(fu: &[u8]) -> Vec<u8>;
    /// The NAL type a fragmentation unit's FU header names (callers
    /// guarantee `FU_PREFIX_LEN` bytes).
    fn fu_type(fu: &[u8]) -> u8;
}

/// Parameter-set kinds, in decoding order: VPS, SPS, PPS.
const PS_KINDS: usize = 3;

/// The place of a parameter-set kind in decoding order.
fn kind_index(kind: ParameterSetKind) -> usize {
    match kind {
        ParameterSetKind::Vps => 0,
        ParameterSetKind::Sps => 1,
        _ => 2,
    }
}

/// Step between the last emitted PTS and the re-anchor point after an SSRC
/// reset. Nominal one 30 fps frame at 90 kHz (3003 ticks). Chosen to be
/// non-zero and monotonically-increasing; the exact value is not meaningful.
const SSRC_RESET_PTS_STEP: i64 = 3003;

/// A timestamp step from one AU to the next further back than this (10 s at
/// 90 kHz) is taken as a sender that restarted its timestamps, not as a
/// picture sent out of presentation order.
const TS_REANCHOR_BACK_TICKS: i64 = 900_000;

/// A timestamp step from one AU to the next further ahead than this (one
/// hour at 90 kHz) is taken as a sender that restarted its timestamps, not
/// as a pause.
const TS_REANCHOR_AHEAD_TICKS: i64 = 324_000_000;

/// Annex B framing start code prepended to each NALU.
const ANNEXB_START_CODE: [u8; 4] = [0, 0, 0, 1];

/// Bytes the parameter sets in effect may hold together (NAL bytes, no start
/// codes), announced and in-band alike; `max_au_bytes` when that is smaller.
/// Every set is injected into every bare key frame, so a peer's announcement
/// can add to each one at most this plus four bytes a set (its start code).
/// A set that does not fit is not kept; an in-band body refused for an id
/// already in effect takes that id out of effect until the source changes
/// or until a body for it that fits arrives (nothing is injected for it
/// meanwhile). A set sent in fragments and cut off by `max_au_bytes`: see
/// `drop_oversize_fragment`. Real streams hold tens of bytes.
pub(crate) const PARAMETER_SET_BUDGET: usize = 64 * 1024;

/// Bytes from the start of a fragmented unit dropped for size in which its
/// parameter-set key is looked for: more than [`parameter_set_key`] reads
/// for an id in range. That is at most 133 bytes, for an H.265 SPS of id 15
/// whose `profile_tier_level` describes six sub-layers with every profile
/// and level byte zero: 2 header bytes, 89 RBSP bytes and one
/// emulation-prevention byte after each of the 42 pairs of zero bytes (a
/// conformant stream needs 40; the reader strips all 42).
const PS_KEY_WINDOW: usize = 256;

/// Whether a parameter set is small enough to retain in the cache.
///
/// A parameter set whose Annex-B-framed length (`start code + NALU`) exceeds
/// `max_au_bytes` can never appear in a conformant emitted AU, so caching it
/// would only make every later injection fail the cap.
fn ps_within_cap(nalu_len: usize, max_au_bytes: usize) -> bool {
    ANNEXB_START_CODE.len() + nalu_len <= max_au_bytes
}

pub(crate) struct Core<F: Format> {
    config: DepayConfig,
    /// Parameter sets of the current source by kind and id (raw NAL bytes,
    /// no start code): the sets of `initial_parameter_sets`, kept for the
    /// depacketizer's life, and over them the sets the source sent in-band,
    /// which an SSRC change drops. The sets in effect hold at most
    /// [`PARAMETER_SET_BUDGET`] (`max_au_bytes` when smaller), and so do the
    /// configured ones alone.
    ps: ParameterSets,
    stats: DepayStats,

    // SSRC state (rule 1)
    ssrc: Option<u32>,

    // Seq tracking (rule 2)
    last_seq: Option<u16>,

    // RTP timestamp unwrapping (rule 3)
    /// Nearest-continuation unwrap chain over the RTP timestamps.
    ts_unwrap: Unwrap32,

    // PTS anchoring
    /// Extended timestamp at which the current AU started.
    au_ts_ext: i64,
    /// PTS offset: `pts_raw = au_ts_ext - pts_base`. Set on first AU after
    /// construction, an SSRC reset or a timestamp restart.
    pts_base: Option<i64>,
    /// Extended timestamp at which the previous AU started: the next AU's
    /// step is measured from it.
    last_au_ts_ext: Option<i64>,
    /// Last PTS emitted. Initialised to `-SSRC_RESET_PTS_STEP` so the first
    /// AU lands at PTS 0 through the same re-anchor path used after resets.
    last_emitted_pts: i64,

    // Per-AU accumulator (rule 5)
    /// The RTP timestamp for the open AU (u32 wrapping form).
    au_ts: Option<u32>,
    /// Annex B buffer for the open AU.
    au_buf: Vec<u8>,
    /// Open fragmentation-unit accumulation buffer (filled by fragment reassembly; exists for
    /// rule 2 gap-clearing and rule 5 completion checks).
    fu: Option<Vec<u8>>,
    /// True if the AU should be dropped when completed.
    au_poisoned: bool,
    /// True if the next AU start should be poisoned (sticky from a seq gap).
    gap_pending: bool,
    /// The open AU holds a random-access picture (rules 7, 5): it is a key
    /// frame and gets the cached parameter sets.
    au_random_access: bool,
    /// Keys of the parameter sets the open AU carries in-band, each once.
    au_ps_keys: Vec<ParameterSetKey>,
    /// The open AU has taken a coded slice.
    au_has_vcl: bool,
    /// Length of `au_buf` after the access unit delimiter the open AU starts
    /// with: where injected parameter sets begin.
    au_aud_end: Option<usize>,
    /// Per kind: length of `au_buf` after the open AU's own last parameter
    /// set of that kind that came ahead of its first coded slice (0: none).
    au_ps_end: [usize; PS_KINDS],

    /// Fully reassembled AUs waiting to be consumed.
    ready: VecDeque<AccessUnit>,

    _format: core::marker::PhantomData<F>,
}

impl<F: Format> Core<F> {
    /// Construct a new depacketizer with the given configuration.
    pub(crate) fn new(mut config: DepayConfig) -> Self {
        // Seed the parameter sets from initial_parameter_sets: one set per
        // kind and id, the last body given for an id that fits. Does NOT tick
        // parameter_set_updates (seeding ≠ an update). What is no parameter
        // set is ignored, and what would take the sets over the budget is
        // refused; a set too large to fit the AU cap (see ps_within_cap) is
        // skipped.
        let max_au_bytes = config.max_au_bytes;
        let ps = ParameterSets::new(
            F::CODEC,
            PARAMETER_SET_BUDGET.min(max_au_bytes),
            config
                .initial_parameter_sets
                .iter()
                .map(Vec::as_slice)
                .filter(|nalu| ps_within_cap(nalu.len(), max_au_bytes)),
        );
        // The seed vectors were copied into `ps` and are never read again
        // (nothing accesses `config.initial_parameter_sets` after
        // construction, and there is no config accessor). Drop them so the
        // caller's copy is not retained beside the seed.
        config.initial_parameter_sets = Vec::new();
        Self {
            config,
            ps,
            stats: DepayStats::default(),
            ssrc: None,
            last_seq: None,
            ts_unwrap: Unwrap32::default(),
            au_ts_ext: 0,
            pts_base: None,
            last_au_ts_ext: None,
            last_emitted_pts: -SSRC_RESET_PTS_STEP,
            au_ts: None,
            au_buf: Vec::new(),
            fu: None,
            au_poisoned: false,
            gap_pending: false,
            au_random_access: false,
            au_ps_keys: Vec::new(),
            au_has_vcl: false,
            au_aud_end: None,
            au_ps_end: [0; PS_KINDS],
            ready: VecDeque::new(),
            _format: core::marker::PhantomData,
        }
    }

    /// Feed one RTP packet into the depacketizer.
    ///
    /// This never fails and never panics — any malformed or unexpected input
    /// is handled by discarding and ticking the appropriate stat counter.
    pub(crate) fn feed(&mut self, header: &RtpHeader, payload: &[u8]) {
        // ── Rule 1: SSRC ──────────────────────────────────────────────────
        if let Some(known) = self.ssrc {
            if header.ssrc != known {
                // Source restart: the open AU is discarded. One that was
                // already to be dropped (over the cap, behind a gap, damaged)
                // is counted here, because its own boundary never comes; a
                // sound one is not counted.
                if self.au_ts.is_some() && self.au_poisoned {
                    self.stats.aus_dropped += 1;
                }
                self.reset_au();
                self.gap_pending = false;
                // Back to the SDP's parameter sets: the old source's in-band
                // sets are not the new source's. Only those are dropped; the
                // SDP's sets are not copied, so a peer that changes its SSRC
                // on every packet buys no work with the sets it announced.
                self.ps.forget_in_band();
                // Reset seq/ts tracking.
                self.last_seq = None;
                self.ts_unwrap = Unwrap32::default();
                // PTS stays monotonic; next AU re-anchors at
                // last_emitted_pts + SSRC_RESET_PTS_STEP.
                self.pts_base = None;
                self.last_au_ts_ext = None;
                self.ssrc = Some(header.ssrc);
                self.stats.ssrc_changes += 1;
            }
        } else {
            self.ssrc = Some(header.ssrc);
        }

        // ── Rule 2: seq-gap / duplicate detection ─────────────────────────
        // Do this BEFORE boundary handling (rule 2 says "poison the
        // currently-accumulating AU before boundary handling").
        let is_gap;
        if let Some(last) = self.last_seq {
            let delta = header.seq.wrapping_sub(last);
            if delta == 0 {
                self.stats.duplicate_packets += 1;
                return; // whole packet ignored
            } else if delta == 1 {
                is_gap = false;
            } else {
                // Gap: poison the open AU right now (before boundary handling).
                if self.au_ts.is_some() {
                    self.au_poisoned = true;
                }
                // Also discard any open FU so its bytes cannot leak into a
                // later NALU after the gap (§7.3 discard guidance).
                if self.fu.take().is_some() {
                    self.stats.nalus_discarded += 1;
                }
                self.stats.seq_gaps += 1;
                is_gap = true;
            }
        } else {
            is_gap = false;
        }
        // last_seq is updated before the early return so the next packet's
        // delta is computed correctly (e.g. the empty-payload discard path).
        self.last_seq = Some(header.seq);

        // ── Rule 3: timestamp boundary ────────────────────────────────────
        // Unwrap the RTP timestamp. The chain anchors at the first value;
        // only differences matter (`pts_base` is taken from the same chain).
        let ts_ext = self.ts_unwrap.unwrap(header.timestamp);

        if let Some(open_ts) = self.au_ts
            && header.timestamp != open_ts
        {
            // Different timestamp → complete the open AU first.
            self.complete_au();
        }

        // Adopt this timestamp for the current AU.
        let is_new_au = self.au_ts.is_none();
        if is_new_au {
            self.au_ts = Some(header.timestamp);
            self.au_ts_ext = ts_ext;

            // A step outside the window from the previous AU is a sender that
            // restarted its timestamps on the same SSRC: re-anchor as after
            // an SSRC change instead of carrying the whole step into the PTS.
            if let Some(prev) = self.last_au_ts_ext
                && !(-TS_REANCHOR_BACK_TICKS..=TS_REANCHOR_AHEAD_TICKS).contains(&(ts_ext - prev))
            {
                self.pts_base = None;
            }
            self.last_au_ts_ext = Some(ts_ext);

            // Anchor PTS on first AU after construction, an SSRC reset or a
            // timestamp restart.
            if self.pts_base.is_none() {
                self.pts_base = Some(ts_ext - (self.last_emitted_pts + SSRC_RESET_PTS_STEP));
            }

            // Apply sticky gap poison to this newly-started AU.
            if is_gap || self.gap_pending {
                self.au_poisoned = true;
            }
            // gap_pending was consumed by the new-AU check above; clear it so
            // it does not cascade to the AU AFTER this one.  If is_gap is also
            // true the gap has already poisoned THIS AU — no further carry-over.
            self.gap_pending = false;
        }
        // For subsequent packets of the SAME (already-open) AU, a gap poisons
        // and sets gap_pending so the NEXT AU (which we may be about to start
        // after a markerless boundary) also gets poisoned.
        if is_gap && !is_new_au {
            self.au_poisoned = true;
            self.gap_pending = true;
        } else if !is_gap {
            self.gap_pending = false;
        }

        // ── Rule 6: payload dispatch ──────────────────────────────────────
        if payload.is_empty() {
            self.stats.packets_discarded += 1;
            return;
        }
        match F::classify(payload) {
            Payload::Single => {
                // Single NALU packet.
                self.push_nalu(payload);
            }
            Payload::Aggregation => {
                // ── Rule 6: aggregation packet ───────────────────────────────
                self.push_aggregation(payload);
            }
            Payload::Fragment => {
                // Fragmentation unit.
                self.push_fragment(payload);
            }
            Payload::Poison => {
                // Interleaved-mode-only types — unrecoverable, poison the AU.
                self.stats.packets_discarded += 1;
                self.au_poisoned = true;
            }
            Payload::Reserved => {
                // Reserved types: discard WITHOUT poisoning.
                self.stats.packets_discarded += 1;
            }
        }

        // ── Rule 4: marker fast-path ──────────────────────────────────────
        if header.marker {
            self.complete_au();
            // A marker establishes a firm AU boundary — the gap ambiguity
            // from any in-flight `gap_pending` is resolved; the next AU
            // starts clean unless it has its own gap.
            self.gap_pending = false;
        }
    }

    /// Pull the next completed Access Unit, if one is available.
    ///
    /// Call repeatedly until `None` after each [`feed`](Self::feed) call.
    pub(crate) fn next_au(&mut self) -> Option<AccessUnit> {
        self.ready.pop_front()
    }

    /// Force completion of any open AU and return it.
    ///
    /// The caller should drain [`Self::next_au`] before calling this. After
    /// `flush` the depacketizer state is clean.
    pub(crate) fn flush(&mut self) -> Option<AccessUnit> {
        self.complete_au();
        self.ready.pop_front()
    }

    /// Return a snapshot of the current statistics.
    pub(crate) fn stats(&self) -> DepayStats {
        self.stats
    }

    // ── Internal helpers ──────────────────────────────────────────────────────

    /// Complete the open AU (rule 5).
    fn complete_au(&mut self) {
        if self.au_ts.is_none() {
            // Nothing open.
            return;
        }

        // An open FU at completion → discard + poison.
        if self.fu.take().is_some() {
            self.stats.nalus_discarded += 1;
            self.au_poisoned = true;
        }

        if self.au_buf.is_empty() && !self.au_poisoned {
            // Empty unpoisoned AU — reset silently.
            self.reset_au();
            return;
        }

        if self.au_poisoned {
            self.stats.aus_dropped += 1;
            self.reset_au();
            return;
        }

        // ── BeforeIdr injection ───────────────────────────────────────────────
        // If the AU holds a random-access picture and BeforeIdr injection is
        // enabled, give it every cached parameter set it does not carry itself.
        if self.au_random_access
            && self.config.parameter_set_injection == ParameterSetInjection::BeforeIdr
        {
            // The cached sets the AU lacks, in decoding order.
            let au_ps_keys = &self.au_ps_keys;
            let missing = || self.ps.iter().filter(|(key, _)| !au_ps_keys.contains(key));
            let inject_len: usize = missing()
                .map(|(_, set)| ANNEXB_START_CODE.len() + set.len())
                .sum();
            if inject_len > 0 {
                // Preflight the cap BEFORE allocating/copying: the injected
                // sets come on top of the append-time checks, so sets that
                // each fit the cap can still take the IDR AU past it. Drop
                // early — never build an over-cap AU (fu is already None here).
                let total = inject_len.saturating_add(self.au_buf.len());
                if total > self.config.max_au_bytes {
                    self.stats.aus_dropped_oversize += 1;
                    self.stats.aus_dropped += 1;
                    self.reset_au();
                    return;
                }
                // Where each kind goes: after a leading access unit delimiter
                // (it stays the AU's first NAL unit) and after the AU's own
                // sets of an earlier kind, so that a decoder reads every SPS
                // before any PPS that names it. The AU's own units keep the
                // order they came in.
                let at_vps = self.au_aud_end.unwrap_or(0);
                let at_sps = at_vps.max(self.au_ps_end[kind_index(ParameterSetKind::Vps)]);
                let at_pps = at_sps.max(self.au_ps_end[kind_index(ParameterSetKind::Sps)]);
                let at = [at_vps, at_sps, at_pps];
                let mut au = Vec::with_capacity(total);
                let mut copied = 0;
                for (key, set) in missing() {
                    let here = at[kind_index(key.kind)];
                    au.extend_from_slice(&self.au_buf[copied..here]);
                    copied = here;
                    au.extend_from_slice(&ANNEXB_START_CODE);
                    au.extend_from_slice(set);
                }
                au.extend_from_slice(&self.au_buf[copied..]);
                self.au_buf = au;
            }
        }

        // Compute PTS.
        let pts_base = self.pts_base.unwrap_or(0);
        let pts_raw = self.au_ts_ext - pts_base;
        let pts = Pts90khz::new(pts_raw);
        self.last_emitted_pts = pts_raw;

        // Collect the completed AU.
        let annexb = core::mem::take(&mut self.au_buf);
        let au = AccessUnit {
            annexb,
            pts,
            key_frame: self.au_random_access,
            rtp_timestamp: self.au_ts.unwrap_or(0),
        };
        self.stats.aus_emitted += 1;
        self.ready.push_back(au);
        self.reset_au();
    }

    /// Whether `additional` more bytes would take the open AU (`au_buf` plus
    /// the open FU buffer) past [`DepayConfig::max_au_bytes`]. Asked before a
    /// unit is copied or appended, so an oversize unit costs no allocation.
    fn would_exceed_cap(&self, additional: usize) -> bool {
        let fu_len = self.fu.as_ref().map_or(0, Vec::len);
        self.au_buf
            .len()
            .saturating_add(fu_len)
            .saturating_add(additional)
            > self.config.max_au_bytes
    }

    /// Drop the open AU for size: release both buffers at once (poisoning
    /// alone would keep their memory until the next AU boundary), poison the
    /// AU and tick `aus_dropped_oversize`. `complete_au()` ticks `aus_dropped`
    /// at the normal boundary site.
    fn drop_oversize(&mut self) {
        self.au_buf = Vec::new();
        self.fu = None;
        self.au_poisoned = true;
        self.stats.aus_dropped_oversize += 1;
    }

    /// Drop the open AU for size at a fragment of a unit whose bytes so far
    /// are `held` and then `fragment`. A parameter set lost so takes its id
    /// out of effect, as one refused whole does (see [`Self::push_nalu`]),
    /// when those bytes show its id: its body never arrived whole (also when
    /// it would have fit the cap alone), and the body held before may be one
    /// it replaces. Out of line: an oversize drop is rare, and the key's
    /// window would otherwise sit in the fragment path.
    #[cold]
    fn drop_oversize_fragment(&mut self, held: &[u8], fragment: &[u8]) {
        let mut head = [0u8; PS_KEY_WINDOW];
        let mut len = 0;
        for (slot, byte) in head.iter_mut().zip(held.iter().chain(fragment)) {
            *slot = *byte;
            len += 1;
        }
        if let Some(key) = parameter_set_key(F::CODEC, &head[..len]) {
            self.ps.withdraw(key);
        }
        self.drop_oversize();
    }

    /// Push one NALU into the open AU buffer (rule 7).
    ///
    /// If the F bit is set the NALU is corrupt — discard and poison.
    /// Otherwise the AU metadata flags and the parameter-set cache are
    /// updated, and the NALU is appended in Annex B framing unless it would
    /// take the AU past the cap.
    fn push_nalu(&mut self, bytes: &[u8]) {
        debug_assert!(!bytes.is_empty(), "dispatch guarantees non-empty NALUs");
        if bytes.is_empty() {
            // Unreachable via feed()'s dispatch guard; kept as a release-mode
            // safety net (aggregation unpacking also feeds sub-NALUs through here).
            return;
        }
        // Skip buffering entirely for poisoned AUs — their bytes are dropped
        // at `complete_au()` anyway, and continuing to extend `au_buf` would
        // defeat the `max_au_bytes` cap (attacker could still fill memory).
        if self.au_poisoned {
            return;
        }
        if bytes[0] & 0x80 != 0 {
            // F bit set → advertised corrupt, §5.3.
            self.stats.nalus_discarded += 1;
            self.au_poisoned = true;
            return;
        }
        let t = F::nal_type(bytes);
        if F::is_random_access(t) {
            self.au_random_access = true;
        }
        // A parameter set whose id can be read is offered to the cache; one
        // whose id cannot be read passes through in-band and is never cached.
        // The cache is updated before the cap is asked about the AU: a
        // parameter set that fits the cap alone is kept even when the AU it
        // arrives in is dropped for size. That holds for a whole unit: one in
        // fragments that a fragment takes past the cap is lost with its AU
        // (see `drop_oversize_fragment`).
        let ps_key = parameter_set_key(F::CODEC, bytes);
        if let Some(key) = ps_key {
            if !self.au_ps_keys.contains(&key) {
                self.au_ps_keys.push(key);
            }
            // Only a set that fits the AU cap (see ps_within_cap); the
            // counter ticks only when the cache changed. A set refused here
            // takes its id out of effect, as one the budget refuses does.
            if !ps_within_cap(bytes.len(), self.config.max_au_bytes) {
                self.ps.withdraw(key);
            } else if self.ps.offer(key, bytes) {
                self.stats.parameter_set_updates += 1;
            }
        }
        // Ask the cap before the append: this catches both accumulated growth
        // and a single enormous NALU without copying either.
        if self.would_exceed_cap(ANNEXB_START_CODE.len() + bytes.len()) {
            self.drop_oversize();
            return;
        }
        let first = self.au_buf.is_empty();
        self.au_buf.extend_from_slice(&ANNEXB_START_CODE);
        self.au_buf.extend_from_slice(bytes);
        // Remember where injected parameter sets may go (see complete_au).
        if tst_core::codec::nal::is_vcl(F::CODEC, t) {
            self.au_has_vcl = true;
        } else if first && F::is_aud(t) {
            self.au_aud_end = Some(self.au_buf.len());
        } else if let (false, Some(key)) = (self.au_has_vcl, ps_key) {
            self.au_ps_end[kind_index(key.kind)] = self.au_buf.len();
        }
    }

    /// Unpack and reassemble a fragmentation unit.
    ///
    /// Payload layout: the payload header and FU header occupy the first
    /// `FU_PREFIX_LEN` bytes, the FU header (the last of them) carrying the
    /// `S` (start) and `E` (end) bits; the rest is fragment data. The
    /// reconstructed NAL header comes from [`Format::fu_nal_header`].
    fn push_fragment(&mut self, payload: &[u8]) {
        // ── Malformed: shorter than the payload header + FU header ───────────
        if payload.len() < F::FU_PREFIX_LEN {
            self.stats.packets_discarded += 1;
            // Discard open FU and poison.
            if self.fu.take().is_some() {
                self.stats.nalus_discarded += 1;
            }
            self.au_poisoned = true;
            return;
        }

        let ind = payload[0];
        let fh = payload[F::FU_PREFIX_LEN - 1];
        // An empty fragment is legal in RFC 6184 and forbidden in RFC 7798
        // (§4.4.3: "An FU payload MUST NOT be empty").
        let fragment = &payload[F::FU_PREFIX_LEN..];
        if fragment.is_empty() && !F::EMPTY_FRAGMENT_ALLOWED {
            self.stats.packets_discarded += 1;
            if self.fu.take().is_some() {
                self.stats.nalus_discarded += 1;
            }
            self.au_poisoned = true;
            return;
        }

        // ── F bit on the FU indicator → corrupt NALU ─────────────────────────
        if ind & 0x80 != 0 {
            self.stats.nalus_discarded += 1;
            if self.fu.take().is_some() {
                self.stats.nalus_discarded += 1;
            }
            self.au_poisoned = true;
            return;
        }

        let s = fh & 0x80 != 0; // Start bit
        let e = fh & 0x40 != 0; // End bit

        // ── S==1 && E==1 ─────────────────────────────────────────────────
        // A sender must not put a whole NAL unit into one fragmentation unit.
        // Where the format takes it anyway, the start branch below opens the
        // unit and the end branch closes it; otherwise it is malformed.
        if s && e && !F::WHOLE_NAL_IN_ONE_FRAGMENT {
            self.stats.packets_discarded += 1;
            if self.fu.take().is_some() {
                self.stats.nalus_discarded += 1;
            }
            self.au_poisoned = true;
            return;
        }

        if s {
            // ── Start of a new fragmented NALU ──────────────────────────────────────
            // If there is already an open FU, the previous NALU never finished.
            if self.fu.take().is_some() {
                self.stats.nalus_discarded += 1;
                self.au_poisoned = true;
            }
            // Skip buffering for already-poisoned AUs (cap enforcement or prior
            // error) — no point accumulating bytes we'll discard at completion.
            if self.au_poisoned {
                return;
            }
            // Reconstruct the NALU header and open the accumulation buffer,
            // unless the first fragment alone already takes the AU past the
            // cap (asked before the fragment is copied).
            let mut buf = F::fu_nal_header(payload);
            if self.would_exceed_cap(buf.len() + fragment.len()) {
                self.drop_oversize_fragment(&buf, fragment);
                return;
            }
            buf.reserve(fragment.len());
            buf.extend_from_slice(fragment);
            self.fu = Some(buf);
            // `fu` is now Some — safe to continue.
        } else {
            // ── Continuation or end fragment ──────────────────────────────────
            if self.au_poisoned {
                // Already poisoned (e.g. by cap enforcement on a prior packet):
                // discard continuation bytes without extending any buffer.
                return;
            }
            let Some(open) = self.fu.as_ref() else {
                // No open FU — the start packet was lost (§7.3 discard guidance).
                self.stats.nalus_discarded += 1;
                self.au_poisoned = true;
                return;
            };
            // Every fragment of one NAL unit names that unit's type (the open
            // buffer starts with the header the start fragment gave). The
            // other header fields of a later fragment are not compared: the
            // unit keeps the start fragment's header.
            if F::fu_type(payload) != F::nal_type(open) {
                self.fu = None;
                self.stats.nalus_discarded += 1;
                self.au_poisoned = true;
                return;
            }
            // Ask the cap before each append — a slow-drip attack feeds
            // small continuation fragments indefinitely.
            if self.would_exceed_cap(fragment.len()) {
                let held = self.fu.take().unwrap_or_default();
                self.drop_oversize_fragment(&held, fragment);
                return;
            }
            if let Some(buf) = self.fu.as_mut() {
                buf.extend_from_slice(fragment);
            }
        }

        if e {
            // ── End of the fragmented NALU: close and push ─────────────────────────
            let buf = self.fu.take().expect("fu is Some — set above or continued");
            self.push_enclosed(&buf);
        }
    }

    /// Push a NAL unit that arrived inside an aggregation packet or was
    /// rebuilt from fragments. Such a unit must itself be a single NAL unit:
    /// a reserved type is left out (the AU is kept); an aggregation packet, a
    /// fragmentation unit or a type this depacketizer cannot reassemble
    /// poisons the AU, as does a unit shorter than its header. Returns
    /// `false` when the unit poisoned the AU this way.
    fn push_enclosed(&mut self, nal: &[u8]) -> bool {
        match F::classify(nal) {
            Payload::Single => {
                self.push_nalu(nal);
                true
            }
            Payload::Reserved => {
                self.stats.nalus_discarded += 1;
                true
            }
            Payload::Aggregation | Payload::Fragment | Payload::Poison => {
                self.stats.packets_discarded += 1;
                self.au_poisoned = true;
                false
            }
        }
    }

    /// Unpack an aggregation packet.
    ///
    /// Layout: `[header (AGG_PREFIX_LEN bytes)] [size u16 BE] [NALU] ... [size u16 BE] [NALU]`
    ///
    /// Malformed conditions (any → `packets_discarded += 1` + poison + return):
    /// - fewer than 2 bytes remain for the size field (trailing 1-byte remainder)
    /// - `size == 0` (degenerate), unless the format takes it as padding: a
    ///   zero size after at least one unit, followed by zero bytes only
    /// - `size` extends past the end of the payload (truncated NALU data)
    /// - a unit that is not a single NAL unit (see [`Self::push_enclosed`])
    fn push_aggregation(&mut self, payload: &[u8]) {
        // Skip the aggregation packet's header.
        let mut cursor = F::AGG_PREFIX_LEN;
        while cursor < payload.len() {
            // ── Need 2 bytes for the size field ──────────────────────────────
            if cursor + 2 > payload.len() {
                // Trailing 1-byte remainder — malformed.
                self.stats.packets_discarded = self.stats.packets_discarded.saturating_add(1);
                self.au_poisoned = true;
                return;
            }
            let size = u16::from_be_bytes([payload[cursor], payload[cursor + 1]]) as usize;

            // ── Zero padding after the packet's units ─────────────────────────
            if size == 0
                && F::ZERO_PADDING_AFTER_AGGREGATION
                && cursor > F::AGG_PREFIX_LEN
                && payload[cursor + 2..].iter().all(|b| *b == 0)
            {
                return;
            }

            // ── Zero size or data runs past end ───────────────────────────────
            if size == 0 || cursor + 2 + size > payload.len() {
                self.stats.packets_discarded = self.stats.packets_discarded.saturating_add(1);
                self.au_poisoned = true;
                return;
            }

            // ── Push this aggregation unit's NALU ────────────────────────────
            if !self.push_enclosed(&payload[cursor + 2..cursor + 2 + size]) {
                return;
            }

            cursor += 2 + size;
        }
    }

    /// Reset per-AU state (called after completing or discarding an AU).
    fn reset_au(&mut self) {
        self.au_ts = None;
        self.au_buf.clear();
        self.fu = None;
        self.au_poisoned = false;
        self.au_random_access = false;
        self.au_ps_keys.clear();
        self.au_has_vcl = false;
        self.au_aud_end = None;
        self.au_ps_end = [0; PS_KINDS];
        // gap_pending is NOT reset here — it must persist to poison the next
        // AU; consumed in the au_ts.is_none() new-AU block in feed().
    }
}
