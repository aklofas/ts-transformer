//! RFC 6184 H.264 RTP depacketizer — AU reassembly state machine.
//!
//! # Overview
//!
//! [`H264Depacketizer`] reassembles Access Units (AUs) from RTP packets
//! carrying H.264 NAL units per RFC 6184. It follows the `feed()` / `next_au()`
//! idiom used by [`tst_core::mpegts::demux::Demuxer`]: call [`feed`] for each
//! received RTP packet, then drain [`next_au`] until it returns `None`.
//!
//! The state machine is shared with the H.265 depacketizer (`crate::depay`); this
//! module supplies RFC 6184's payload-header rules.
//!
//! # AU boundary rules (state-machine contract)
//!
//! 1. **SSRC**: the first packet latches the SSRC. A different SSRC signals a
//!    source restart — the open AU is discarded (it counts in `aus_dropped`
//!    only when it was already poisoned: over the cap, behind a gap or
//!    damaged), seq/
//!    timestamp state is reset, the parameter-set cache returns to the sets
//!    of `initial_parameter_sets`, and `ssrc_changes` is incremented. PTS stays
//!    monotonic across SSRC resets (the re-anchor adds one nominal frame step
//!    to the last emitted value before anchoring the new stream).
//!
//! 2. **Sequence gaps**: a gap (`delta ≠ 1`) poisons the currently-accumulating
//!    AU (if any) *before* boundary handling, then also poisons the AU this
//!    packet joins *after* boundary handling (sticky `gap_pending` flag).
//!    Duplicate packets (`delta = 0`) are silently ignored.
//!
//! 3. **Timestamp boundary**: when `header.timestamp` differs from the ongoing
//!    AU's timestamp, `complete_au()` is called first, then the new timestamp is
//!    adopted. One AU per RTP timestamp per RFC 6184 §5.1. A step from one
//!    AU's timestamp to the next of more than 10 s back (900 000 ticks) or
//!    more than one hour ahead (324 000 000 ticks) is a sender that restarted
//!    its timestamps without changing its SSRC: the PTS is re-anchored as
//!    after an SSRC change (one nominal frame step after the last emitted
//!    value). A smaller step back is a picture sent out of presentation
//!    order and is passed through.
//!
//! 4. **Marker fast-path**: `M=1` calls `complete_au()` immediately after
//!    dispatching the packet's payload. This is an early-emission hint, not the
//!    sole boundary mechanism — rule 3 is the correctness path.
//!
//! 5. **`complete_au()`**: an open FU at completion counts as a discarded NALU
//!    and poisons the AU. Empty unpoisoned AUs reset silently. Poisoned AUs
//!    increment `aus_dropped`. Clean AUs push an [`H264Au`] onto the ready queue.
//!
//! 6. **Payload dispatch** on `payload[0] & 0x1F` (NALU type): types 1–23 are
//!    single NAL units; type 24 = STAP-A aggregation packets; type 28 = FU-A
//!    fragmentation units; types 25/26/27/29 are interleaved-mode-only and poison
//!    the AU; types 0/30/31 are reserved and are discarded without poisoning.
//!    The same classes apply to each unit inside a STAP-A and to the unit an
//!    FU-A's fragments rebuild: a reserved type is left out, and a unit that
//!    is itself an aggregation packet, a fragmentation unit or an
//!    interleaved-mode type poisons the AU. Every fragment of one unit must
//!    name the type its start fragment named, or the AU is poisoned; a later
//!    fragment's NRI is not compared (the start fragment's header is kept).
//!    Two shapes a sender must not send are taken because cameras send them:
//!    an FU-A with its start and end bits both set is one whole NAL unit, and
//!    a STAP-A size field of 0 after the packet's units, followed only by zero
//!    bytes, is padding.
//!
//! 7. **`push_nalu(bytes)`**: if the F bit (`bytes[0] & 0x80`) is set the NALU
//!    is discarded and the AU is poisoned. Otherwise `[0,0,0,1]` + bytes is
//!    appended. An IDR slice (type 5) marks the AU as a key frame; an SPS or
//!    PPS (types 7/8) is offered to the parameter-set cache.
//!
//! 8. **[`flush`](H264Depacketizer::flush)**: equivalent to `complete_au()` then
//!    [`next_au`](H264Depacketizer::next_au). The caller should drain `next_au()`
//!    before calling `flush`.
//!
//! # B-frames
//!
//! This depacketizer targets low-latency, no-B-frame camera streams (the primary
//! use case for gimbaled-platform video). RTP timestamps are presentation times
//! sent in decode order, so [`H264Au::pts`] is each access unit's presentation
//! timestamp, delivered in decode order — B-frame content produces
//! non-monotonic PTS values, which are passed through unaltered.
//! DTS is not derivable from RTP; callers with B-frame sources must derive DTS
//! themselves and supply it to `push_video_to_with_dts`.
//!
//! [`feed`]: H264Depacketizer::feed
//! [`next_au`]: H264Depacketizer::next_au

use crate::packet::RtpHeader;

/// An H.264 access unit (the shared [`crate::depay::AccessUnit`]).
pub type H264Au = crate::depay::AccessUnit;
/// Configuration of an [`H264Depacketizer`] (the shared [`crate::depay::DepayConfig`]).
pub type H264DepayConfig = crate::depay::DepayConfig;
/// Counters of an [`H264Depacketizer`] (the shared [`crate::depay::DepayStats`]).
pub type H264DepayStats = crate::depay::DepayStats;

/// RFC 6184 payload-header rules (packetization modes 0 and 1).
pub(crate) struct H264;

impl crate::depay::core::Format for H264 {
    const CODEC: tst_core::codec::VideoCodec = tst_core::codec::VideoCodec::H264;
    const AGG_PREFIX_LEN: usize = 1; // STAP-A header
    const FU_PREFIX_LEN: usize = 2; // FU indicator + FU header
    const EMPTY_FRAGMENT_ALLOWED: bool = true; // §5.8
    // Two shapes RFC 6184 does not allow and real cameras send: a small
    // picture as one FU-A with its start and end bits both set, and zero
    // bytes after a STAP-A's last unit.
    const WHOLE_NAL_IN_ONE_FRAGMENT: bool = true;
    const ZERO_PADDING_AFTER_AGGREGATION: bool = true;

    fn classify(payload: &[u8]) -> crate::depay::core::Payload {
        use crate::depay::core::Payload;
        match payload[0] & 0x1F {
            1..=23 => Payload::Single,
            24 => Payload::Aggregation,
            28 => Payload::Fragment,
            // Interleaved-mode types (STAP-B, MTAP16, MTAP24, FU-B).
            25 | 26 | 27 | 29 => Payload::Poison,
            // 0 and 30–31: reserved, ignored (RFC 6184 §5.4 Table 3).
            _ => Payload::Reserved,
        }
    }

    fn nal_type(nal: &[u8]) -> u8 {
        nal[0] & 0x1F
    }

    fn is_random_access(nal_type: u8) -> bool {
        // An IDR picture (type 5) is H.264's only random-access picture type.
        tst_core::codec::nal::is_idr(tst_core::codec::VideoCodec::H264, nal_type)
    }

    fn is_aud(nal_type: u8) -> bool {
        nal_type == 9
    }

    fn fu_nal_header(fu: &[u8]) -> Vec<u8> {
        // F + NRI from the FU indicator, type from the FU header (§5.8).
        vec![(fu[0] & 0xE0) | (fu[1] & 0x1F)]
    }

    fn fu_type(fu: &[u8]) -> u8 {
        fu[1] & 0x1F
    }
}

/// RFC 6184 H.264 RTP depacketizer.
///
/// Call [`feed`](Self::feed) for each received RTP packet (in order of
/// arrival), then drain [`next_au`](Self::next_au) until it returns `None`.
///
/// # Panic-freedom
///
/// `feed` never panics on any input byte pattern — adversarial payloads are
/// handled by silently discarding and ticking the appropriate stat counter.
///
/// # Parameter-set cache and BeforeIdr injection
///
/// The depacketizer keeps one cached set per SPS id and per PPS id (an
/// encoder may keep several ids of a kind live, and a picture names the ones
/// it uses). The id is read from the set itself; a set whose id cannot be
/// read is passed on in-band and is never cached. The cache is seeded from
/// [`H264DepayConfig::initial_parameter_sets`] at construction (type 7 → SPS,
/// type 8 → PPS; the last body given for an id is kept when it fits; seeding
/// does NOT tick `parameter_set_updates`). An in-band SPS or PPS replaces only the cached
/// set of its own id, and only when its bytes differ; each new id and each
/// replaced body ticks `parameter_set_updates`. An SSRC change returns the
/// cache to the seeded sets: a new source is not given the sets the previous
/// source sent in-band.
///
/// The cached sets together hold at most 64 KiB, or
/// [`max_au_bytes`](H264DepayConfig::max_au_bytes) when that is smaller (a set
/// that would take the cache past it is not cached, and one sent in-band for
/// an id already cached takes that id out of effect: nothing is injected for
/// it until the SSRC changes or a body for it that fits arrives; what differs
/// for a set sent in fragments and cut off by the cap is stated at
/// [`max_au_bytes`](H264DepayConfig::max_au_bytes)), and the seeded sets are
/// kept beside them under the same bound. An IDR AU therefore
/// grows by at most that bound plus four bytes a set.
///
/// When [`ParameterSetInjection::BeforeIdr`](crate::depay::ParameterSetInjection::BeforeIdr) is active (the default), every
/// IDR AU receives each cached set whose id it does not carry itself — SPS
/// by ascending id, then PPS by ascending id — each with a 4-byte Annex B
/// start code. They are written after an access unit delimiter the AU starts
/// with (H.264 §7.4.1.2.3: a delimiter is the first NAL unit of its access
/// unit), and an injected PPS after the SPS the AU carries itself ahead of
/// its first slice; the AU's own NAL units keep the order they came in.
/// [`ParameterSetInjection::None`](crate::depay::ParameterSetInjection::None) passes
/// NALUs through unchanged.
///
/// # AU boundary / marker / poisoning contract summary
///
/// See the [module-level doc](self) for the full 8-rule state-machine contract.
pub struct H264Depacketizer {
    core: crate::depay::core::Core<H264>,
}

impl H264Depacketizer {
    /// Construct a new depacketizer with the given configuration.
    pub fn new(config: H264DepayConfig) -> Self {
        Self {
            core: crate::depay::core::Core::new(config),
        }
    }

    /// Feed one RTP packet into the depacketizer.
    ///
    /// This never fails and never panics — any malformed or unexpected input
    /// is handled by discarding and ticking the appropriate stat counter.
    pub fn feed(&mut self, header: &RtpHeader, payload: &[u8]) {
        self.core.feed(header, payload);
    }

    /// Pull the next completed Access Unit, if one is available.
    ///
    /// Call repeatedly until `None` after each [`feed`](Self::feed) call.
    pub fn next_au(&mut self) -> Option<H264Au> {
        self.core.next_au()
    }

    /// Force completion of any open AU and return it.
    ///
    /// The caller should drain [`Self::next_au`] before calling this. After
    /// `flush` the depacketizer state is clean.
    pub fn flush(&mut self) -> Option<H264Au> {
        self.core.flush()
    }

    /// Return a snapshot of the current statistics.
    pub fn stats(&self) -> H264DepayStats {
        self.core.stats()
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::depay::ParameterSetInjection;
    use tst_core::mpegts::common::Pts90khz;

    fn hdr(seq: u16, ts: u32, marker: bool) -> RtpHeader {
        let mut h = RtpHeader::new(seq, ts, 0xAABB);
        h.marker = marker;
        h.payload_type = 96;
        h
    }

    fn depay() -> H264Depacketizer {
        H264Depacketizer::new(H264DepayConfig {
            parameter_set_injection: ParameterSetInjection::None, // injection tested separately below
            ..H264DepayConfig::default()
        })
    }

    #[test]
    fn single_nalu_au_completed_by_marker() {
        let mut d = depay();
        d.feed(&hdr(1, 90_000, true), &[0x65, 0xAA]); // type-5 IDR slice
        let au = d.next_au().expect("marker completes AU");
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x65, 0xAA]);
        assert!(au.key_frame);
        assert_eq!(au.pts, Pts90khz::new(0)); // first AU zero-based
        assert_eq!(au.rtp_timestamp, 90_000);
    }

    #[test]
    fn markerless_au_completed_by_timestamp_change() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &[0x41, 0x01]); // non-IDR slice
        assert!(d.next_au().is_none()); // no marker → held
        d.feed(&hdr(2, 4003, false), &[0x41, 0x02]); // next AU's first packet
        let au = d.next_au().expect("ts change completes previous AU");
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x41, 0x01]);
        assert!(!au.key_frame);
        assert_eq!(au.pts, Pts90khz::new(0));
        // second AU: PTS = delta from first = 3003
        let au2 = d.flush().expect("flush emits final AU");
        assert_eq!(au2.pts, Pts90khz::new(3003));
    }

    #[test]
    fn two_nalus_one_timestamp_one_au() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &[0x67, 0x42]); // SPS
        d.feed(&hdr(2, 1000, true), &[0x65, 0x88]); // IDR, marker
        let au = d.next_au().unwrap();
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x65, 0x88]);
        assert!(au.key_frame);
    }

    #[test]
    fn timestamp_wrap_unwraps_monotonically() {
        let mut d = depay();
        // (u32::MAX - 1000) + 3003 wraps to 2002, so +3003 ticks across the u32 boundary.
        d.feed(&hdr(1, u32::MAX - 1000, true), &[0x41, 0x01]);
        d.feed(&hdr(2, 2002, true), &[0x41, 0x02]); // wrapped: +3003 across the u32 boundary
        let a = d.next_au().unwrap();
        let b = d.next_au().unwrap();
        assert_eq!(a.pts, Pts90khz::new(0));
        assert_eq!(b.pts, Pts90khz::new(3003));
    }

    #[test]
    fn reserved_types_ignored_without_poisoning() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &[0x41, 0x01]);
        d.feed(&hdr(2, 1000, false), &[30, 0xFF]); // reserved type 30: dropped, AU survives
        d.feed(&hdr(3, 1000, true), &[0x41, 0x02]);
        let au = d.next_au().expect("reserved type must not poison");
        assert_eq!(d.stats().packets_discarded, 1);
        assert_eq!(au.annexb.len(), 4 + 2 + 4 + 2);
    }

    #[test]
    fn duplicate_seq_ignored() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &[0x41, 0x01]);
        d.feed(&hdr(1, 1000, false), &[0x41, 0x01]); // exact dup
        d.feed(&hdr(2, 1000, true), &[0x41, 0x02]);
        let au = d.next_au().unwrap();
        assert_eq!(au.annexb.len(), 12);
        assert_eq!(d.stats().duplicate_packets, 1);
    }

    // ── Additional correctness tests ─────────────────────────────────────────

    #[test]
    fn ssrc_change_resets_and_keeps_pts_monotonic() {
        let mut d = depay();
        // First AU from SSRC 0xAABB (hdr() uses ssrc=0xAABB).
        d.feed(&hdr(1, 1000, true), &[0x41, 0x01]);
        let au1 = d.next_au().unwrap();
        assert_eq!(au1.pts, Pts90khz::new(0));

        // SSRC change → source restart. Use a different SSRC (0xCCDD).
        let mut h2 = RtpHeader::new(1, 4003, 0xCCDD);
        h2.marker = true;
        h2.payload_type = 96;
        d.feed(&h2, &[0x41, 0x02]);
        let au2 = d.next_au().unwrap();
        // After SSRC reset the next AU re-anchors at last_emitted_pts + SSRC_RESET_PTS_STEP.
        // last_emitted_pts was 0, so new anchor = 0 + 3003 = 3003.
        assert_eq!(au2.pts, Pts90khz::new(3003));
    }

    #[test]
    fn f_bit_poisons_au() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &[0x41, 0x01]); // clean NALU
        d.feed(&hdr(2, 1000, true), &[0xE1, 0xFF]); // F=1, type 1 — corrupt
        assert!(d.next_au().is_none()); // AU dropped
        assert_eq!(d.stats().aus_dropped, 1);
        assert_eq!(d.stats().nalus_discarded, 1);
    }

    #[test]
    fn interleaved_types_poison_au() {
        for &nalu_type in &[25u8, 26, 27, 29] {
            let mut d = depay();
            d.feed(&hdr(1, 1000, false), &[0x41, 0x01]); // clean NALU
            let payload = [nalu_type, 0xFF];
            d.feed(&hdr(2, 1000, true), &payload);
            assert!(d.next_au().is_none(), "type {} should poison", nalu_type);
            assert_eq!(d.stats().aus_dropped, 1, "type {}", nalu_type);
        }
    }

    #[test]
    fn empty_payload_discarded() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &[]); // empty
        d.feed(&hdr(2, 1000, true), &[0x41, 0x01]);
        // AU should succeed — empty packet only ticks packets_discarded.
        let au = d.next_au().expect("non-empty AU should complete");
        assert_eq!(d.stats().packets_discarded, 1);
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x41, 0x01]);
    }

    // ── STAP-A tests ──────────────────────────────────────────────────────────

    #[test]
    fn stap_a_unpacks_units_in_order() {
        // STAP-A header (24, NRI=3 → 0x78) + [size=2][SPS 0x67,0x42] + [size=3][PPS 0x68,0xCE,0x38]
        let stap = [0x78, 0, 2, 0x67, 0x42, 0, 3, 0x68, 0xCE, 0x38];
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &stap);
        let au = d.next_au().unwrap();
        assert_eq!(
            au.annexb,
            [0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xCE, 0x38]
        );
    }

    #[test]
    fn stap_a_zero_size_unit_poisons() {
        let stap = [0x78, 0, 0, 0x67]; // size=0 is degenerate (size includes the NALU header byte)
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &stap);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().packets_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// Some senders pad a STAP-A with zero bytes after its last unit: a size
    /// field of 0 followed only by zero bytes ends the packet.
    #[test]
    fn a_stap_a_ending_in_zero_padding_keeps_its_units() {
        let stap = [0x78, 0x00, 0x02, 0x41, 0x01, 0x00, 0x00, 0x00, 0x00];
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &stap);
        assert_eq!(d.next_au().unwrap().annexb, [0, 0, 0, 1, 0x41, 0x01]);
        let stats = d.stats();
        assert_eq!(stats.packets_discarded, 0);
        assert_eq!(stats.nalus_discarded, 0);

        // The zero size alone, with nothing behind it, is padding too.
        let mut d = depay();
        d.feed(
            &hdr(1, 1000, true),
            &[0x78, 0x00, 0x02, 0x41, 0x01, 0x00, 0x00],
        );
        assert_eq!(d.next_au().unwrap().annexb, [0, 0, 0, 1, 0x41, 0x01]);
    }

    /// A zero size followed by anything but zero bytes is no padding.
    #[test]
    fn a_zero_size_ahead_of_a_nonzero_byte_poisons() {
        let stap = [0x78, 0x00, 0x02, 0x41, 0x01, 0x00, 0x00, 0x00, 0x01];
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &stap);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().packets_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// One byte cannot hold a size field: a single trailing zero byte is a
    /// cut-off packet, not padding.
    #[test]
    fn a_single_zero_byte_after_a_stap_as_units_poisons() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &[0x78, 0x00, 0x02, 0x41, 0x01, 0x00]);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().packets_discarded, 1);
    }

    /// Padding comes after units: a STAP-A that holds none is malformed.
    #[test]
    fn a_stap_a_of_nothing_but_zero_bytes_poisons() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &[0x78, 0x00, 0x00, 0x00, 0x00]);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().packets_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    #[test]
    fn stap_a_truncated_unit_poisons() {
        let stap = [0x78, 0, 5, 0x67, 0x42]; // claims 5 bytes, only 2 present
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &stap);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().aus_dropped, 1);
    }

    // ── FU-A tests ────────────────────────────────────────────────────────────

    /// FU-A packet: indicator (F/NRI + type 28), header (S/E + orig type), fragment bytes.
    fn fua(nri: u8, s: bool, e: bool, typ: u8, frag: &[u8]) -> Vec<u8> {
        let ind = (nri << 5) | 28;
        let fh = (u8::from(s) << 7) | (u8::from(e) << 6) | (typ & 0x1F);
        let mut v = vec![ind, fh];
        v.extend_from_slice(frag);
        v
    }

    #[test]
    fn fu_a_reassembles_across_three_packets() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &fua(3, true, false, 5, &[0xAA]));
        d.feed(&hdr(2, 1000, false), &fua(3, false, false, 5, &[0xBB]));
        d.feed(&hdr(3, 1000, true), &fua(3, false, true, 5, &[0xCC]));
        let au = d.next_au().unwrap();
        // Reconstructed header: (ind & 0xE0) | (fh & 0x1F) = 0x60 | 5 = 0x65
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x65, 0xAA, 0xBB, 0xCC]);
        assert!(au.key_frame);
    }

    #[test]
    fn fu_middle_fragment_loss_drops_au() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &fua(3, true, false, 5, &[0xAA]));
        d.feed(&hdr(3, 1000, true), &fua(3, false, true, 5, &[0xCC])); // seq 2 lost
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().seq_gaps, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    #[test]
    fn fu_start_loss_discards_tail_fragments() {
        let mut d = depay();
        // First packet ever is a mid-NALU fragment: no gap detectable, but no open FU either.
        d.feed(&hdr(9, 1000, false), &fua(3, false, false, 5, &[0xBB]));
        d.feed(&hdr(10, 1000, true), &fua(3, false, true, 5, &[0xCC]));
        assert!(d.next_au().is_none()); // AU poisoned — its head is missing (§7.3 discard guidance)
        assert!(d.stats().nalus_discarded >= 1);
    }

    /// RFC 6184 §5.8 forbids a sender to set the start and the end bit in
    /// one FU header ("a fragmented NAL unit MUST NOT be transmitted in one
    /// FU"). Some cameras do it for small pictures: the unit is whole.
    #[test]
    fn an_fu_a_with_start_and_end_set_is_one_whole_nal_unit() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &fua(3, true, true, 5, &[0xAA]));
        let au = d.next_au().expect("the whole unit");
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x65, 0xAA]);
        assert!(au.key_frame);
        let stats = d.stats();
        assert_eq!(stats.packets_discarded, 0);
        assert_eq!(stats.nalus_discarded, 0);
        assert_eq!(stats.aus_dropped, 0);
    }

    /// Like any start fragment, it ends a unit that was still open: that
    /// unit is lost, and the access unit with it.
    #[test]
    fn an_fu_a_with_start_and_end_set_closes_an_open_fu() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &fua(3, true, false, 1, &[0xAA]));
        d.feed(&hdr(2, 1000, true), &fua(3, true, true, 1, &[0xBB]));
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().nalus_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// The unit it carries is checked like any other a fragment rebuilds.
    #[test]
    fn an_fu_a_with_start_and_end_set_rebuilding_a_stap_type_poisons() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &fua(3, true, true, 24, &[0xAA]));
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().packets_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    #[test]
    fn fu_empty_payload_is_legal() {
        let mut d = depay();
        // NRI=1, type=1: ind=0x3C → reconstructed header = (0x3C & 0xE0) | 1 = 0x21
        d.feed(&hdr(1, 1000, false), &fua(1, true, false, 1, &[0xAA]));
        d.feed(&hdr(2, 1000, false), &fua(1, false, false, 1, &[])); // empty fragment, §5.8 note
        d.feed(&hdr(3, 1000, true), &fua(1, false, true, 1, &[0xBB]));
        let au = d.next_au().expect("empty FU fragment is legal");
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x21, 0xAA, 0xBB]);
    }

    // ── The units inside aggregation packets and fragments ───────────────────

    /// RFC 6184 §5.8: the FU header's type is the fragmented NAL unit's
    /// type, so every fragment of one unit names the same one.
    #[test]
    fn an_fu_continuation_with_another_type_poisons_the_au() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &fua(3, true, false, 5, &[0xAA]));
        d.feed(&hdr(2, 1000, true), &fua(3, false, true, 1, &[0xBB]));
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().nalus_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// A later fragment's NRI is not compared: the unit is joined under the
    /// start fragment's header.
    #[test]
    fn an_fu_continuation_with_another_nri_is_joined_under_the_start_header() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &fua(3, true, false, 5, &[0xAA]));
        d.feed(&hdr(2, 1000, true), &fua(1, false, true, 5, &[0xBB]));
        assert_eq!(d.next_au().unwrap().annexb, [0, 0, 0, 1, 0x65, 0xAA, 0xBB]);
        assert_eq!(d.stats().nalus_discarded, 0);
    }

    /// RFC 6184 §5.4: a reserved type is ignored, also as an aggregation
    /// unit or as the unit a fragmentation unit carries.
    #[test]
    fn a_reserved_type_inside_stap_a_is_ignored() {
        let stap = [0x78, 0, 2, 0x1E, 0x01, 0, 2, 0x65, 0xAA]; // type 30, then an IDR
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &stap);
        assert_eq!(d.next_au().unwrap().annexb, [0, 0, 0, 1, 0x65, 0xAA]);
        assert_eq!(d.stats().nalus_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 0);
    }

    #[test]
    fn an_fu_a_rebuilding_a_reserved_type_is_ignored() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &fua(3, true, false, 30, &[0xAA]));
        d.feed(&hdr(2, 1000, false), &fua(3, false, true, 30, &[0xBB]));
        d.feed(&hdr(3, 1000, true), &[0x65, 0xCC]);
        assert_eq!(d.next_au().unwrap().annexb, [0, 0, 0, 1, 0x65, 0xCC]);
        assert_eq!(d.stats().nalus_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 0);
    }

    /// One STAP-A whose first unit has the header byte `child`, then an IDR.
    fn stap_a_child_poisons(child: u8) {
        let stap = [0x78, 0, 2, child, 0x00, 0, 2, 0x65, 0xAA];
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &stap);
        assert!(d.next_au().is_none(), "child {child:#04x}");
        assert_eq!(d.stats().packets_discarded, 1, "child {child:#04x}");
        assert_eq!(d.stats().aus_dropped, 1, "child {child:#04x}");
    }

    /// RFC 6184 §5.7: aggregation packets are not nested.
    #[test]
    fn a_stap_a_child_that_is_itself_an_aggregation_poisons() {
        stap_a_child_poisons(0x18); // STAP-A
    }

    /// RFC 6184 §5.7: an aggregation packet carries no fragmentation unit.
    #[test]
    fn a_stap_a_child_that_is_a_fragmentation_unit_poisons() {
        stap_a_child_poisons(0x1C); // FU-A
    }

    #[test]
    fn a_stap_a_child_that_is_an_interleaved_mode_aggregation_poisons() {
        stap_a_child_poisons(0x19); // STAP-B
    }

    /// The packet is given up at its first unit that is not a NAL unit: it
    /// counts once, however many such units follow.
    #[test]
    fn a_stap_a_with_two_nested_children_counts_one_discarded_packet() {
        let stap = [0x78, 0, 2, 0x18, 0x00, 0, 2, 0x1C, 0x85];
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &stap);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().packets_discarded, 1);
    }

    #[test]
    fn a_one_byte_stap_a_child_is_a_nal_unit() {
        let stap = [0x78, 0, 1, 0x41, 0, 2, 0x65, 0xAA];
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &stap);
        assert_eq!(
            d.next_au().unwrap().annexb,
            [0, 0, 0, 1, 0x41, 0, 0, 0, 1, 0x65, 0xAA]
        );
    }

    #[test]
    fn a_stap_a_child_with_the_f_bit_drops_the_au() {
        let stap = [0x78, 0, 2, 0x80 | 0x41, 0x01, 0, 2, 0x65, 0xAA];
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &stap);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().nalus_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// A fragmentation unit whose fragments rebuild a unit of type `typ`.
    fn fu_a_rebuilding_poisons(typ: u8) {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &fua(3, true, false, typ, &[0xAA]));
        d.feed(&hdr(2, 1000, true), &fua(3, false, true, typ, &[0xBB]));
        assert!(d.next_au().is_none(), "type {typ}");
        assert_eq!(d.stats().packets_discarded, 1, "type {typ}");
        assert_eq!(d.stats().aus_dropped, 1, "type {typ}");
    }

    /// RFC 6184 §5.8: aggregation packets are not fragmented.
    #[test]
    fn an_fu_a_rebuilding_a_stap_type_poisons() {
        fu_a_rebuilding_poisons(24);
    }

    /// RFC 6184 §5.8: fragmentation units are not nested.
    #[test]
    fn an_fu_a_rebuilding_an_fu_a_type_poisons() {
        fu_a_rebuilding_poisons(28);
    }

    #[test]
    fn gap_after_marker_terminated_au_kills_only_next_au() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &[0x41, 0x01]); // AU-1 complete (marker)
        d.feed(&hdr(5, 4003, true), &[0x41, 0x02]); // gap; AU-2 head may be lost → poisoned
        d.feed(&hdr(6, 7006, true), &[0x41, 0x03]); // AU-3 clean
        let a = d.next_au().unwrap();
        assert_eq!(a.annexb[4], 0x41);
        assert_eq!(a.annexb[5], 0x01);
        let c = d.next_au().unwrap();
        assert_eq!(c.annexb[5], 0x03); // AU-2 was dropped
        assert_eq!(d.stats().aus_dropped, 1);
        assert_eq!(c.pts, Pts90khz::new(6006)); // PTS still tracks timestamps, not emission count
    }

    #[test]
    fn markerless_boundary_gap_kills_both_aus() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &[0x41, 0x01]); // AU-1, no marker
        d.feed(&hdr(4, 4003, false), &[0x41, 0x02]); // gap spanning the boundary
        d.feed(&hdr(5, 7006, true), &[0x41, 0x03]); // AU-3
        let only = d.next_au().unwrap();
        assert_eq!(only.annexb[5], 0x03);
        assert_eq!(d.stats().aus_dropped, 2);
    }

    /// An SSRC change with a fragmentation unit open: the old source's
    /// fragments are discarded with the open AU (nothing but the change is
    /// counted) and never join the new source's unit.
    #[test]
    fn ssrc_change_resets_and_keeps_pts_monotonic_fua() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &[0x41, 0x01]);
        d.feed(&hdr(2, 4003, false), &fua(3, true, false, 1, &[0x11])); // old source, left open
        let mut start = hdr(7, 900_000, false); // new source, unrelated seq and ts base
        start.ssrc = 0xDEAD;
        let mut end = hdr(8, 900_000, true);
        end.ssrc = 0xDEAD;
        d.feed(&start, &fua(3, true, false, 1, &[0xAA]));
        d.feed(&end, &fua(3, false, true, 1, &[0xBB]));
        let a = d.next_au().unwrap();
        let b = d.next_au().unwrap();
        assert_eq!(a.pts, Pts90khz::new(0));
        assert_eq!(b.annexb, [0, 0, 0, 1, 0x61, 0xAA, 0xBB]);
        assert_eq!(b.pts, Pts90khz::new(3003)); // last_emitted + SSRC_RESET_PTS_STEP
        let stats = d.stats();
        assert_eq!(stats.ssrc_changes, 1);
        assert_eq!(stats.nalus_discarded, 0);
        assert_eq!(stats.aus_dropped, 0);
    }

    // ── Timestamp restarts on one SSRC ───────────────────────────────────────

    /// The PTS of each AU when one marker-closed slice is fed per timestamp.
    fn pts_of(timestamps: &[u32]) -> (Vec<Pts90khz>, H264DepayStats) {
        let mut d = depay();
        let mut out = Vec::new();
        for (i, ts) in timestamps.iter().enumerate() {
            d.feed(&hdr(i as u16, *ts, true), &[0x41, 0x01]);
            out.extend(std::iter::from_fn(|| d.next_au()).map(|au| au.pts));
        }
        (out, d.stats())
    }

    fn pts(values: &[i64]) -> Vec<Pts90khz> {
        values.iter().map(|v| Pts90khz::new(*v)).collect()
    }

    #[test]
    fn a_timestamp_jump_back_over_ten_seconds_reanchors() {
        // +3003, then back 10 002 003 ticks: the sender restarted its clock.
        let (got, stats) = pts_of(&[10_000_000, 10_003_003, 1_000]);
        assert_eq!(got, pts(&[0, 3003, 6006]));
        assert_eq!(stats.ssrc_changes, 0);
    }

    #[test]
    fn a_timestamp_jump_ahead_over_one_hour_reanchors() {
        let (got, _) = pts_of(&[1_000, 1_000 + 324_000_001]);
        assert_eq!(got, pts(&[0, 3003]));
    }

    /// A step of more than half the 32-bit range is read by the unwrap as a
    /// step back; either way it is far outside the window.
    #[test]
    fn a_jump_of_more_than_half_the_timestamp_range_reanchors() {
        let (got, _) = pts_of(&[1_000, 1_000 + 0x9000_0000]);
        assert_eq!(got, pts(&[0, 3003]));
    }

    /// Presentation times arrive in decode order: a small step back is an
    /// ordinary reordered picture.
    #[test]
    fn a_small_backward_step_is_passed_through() {
        let (got, _) = pts_of(&[10_000, 10_000 - 3003]);
        assert_eq!(got, pts(&[0, -3003]));
    }

    #[test]
    fn a_step_at_the_window_edges_is_kept() {
        let (got, _) = pts_of(&[1_000_000, 1_000_000 - 900_000]);
        assert_eq!(got, pts(&[0, -900_000]));
        let (got, _) = pts_of(&[1_000_000, 1_000_000 - 900_001]);
        assert_eq!(got, pts(&[0, 3003]));
        let (got, _) = pts_of(&[1_000, 1_000 + 324_000_000]);
        assert_eq!(got, pts(&[0, 324_000_000]));
    }

    /// The step is measured from the previous AU, never from the anchor: a
    /// stream that runs for more than an hour is not a restart.
    #[test]
    fn a_steady_stream_longer_than_an_hour_is_never_reanchored() {
        let timestamps: Vec<u32> = (0..3_700u32).map(|i| 5_000 + i * 90_000).collect();
        let (got, _) = pts_of(&timestamps);
        let want: Vec<i64> = (0..3_700i64).map(|i| i * 90_000).collect();
        assert_eq!(got, pts(&want));
    }

    // ── What an SSRC change counts ───────────────────────────────────────────

    /// The next packet of another source, closing its own one-slice AU.
    fn feed_other_source(d: &mut H264Depacketizer) {
        let mut h = hdr(1, 90_000, true);
        h.ssrc = 0xDEAD;
        d.feed(&h, &[0x41, 0x09]);
    }

    /// Every oversize drop is also counted in `aus_dropped`, also when the
    /// AU's own boundary never comes because the source changed first.
    #[test]
    fn an_oversize_au_cut_by_an_ssrc_change_counts_as_dropped() {
        let mut d = depay_capped(8);
        d.feed(&hdr(1, 1000, false), &[0x41; 9]); // 4 + 9 bytes: over the cap
        assert_eq!(d.stats().aus_dropped_oversize, 1);
        assert_eq!(d.stats().aus_dropped, 0); // counted at the AU's boundary
        feed_other_source(&mut d);
        assert_eq!(d.stats().aus_dropped, 1);
        assert_eq!(d.stats().aus_dropped_oversize, 1);
        assert_eq!(d.stats().aus_emitted, 1);
    }

    #[test]
    fn a_gap_poisoned_au_cut_by_an_ssrc_change_counts_as_dropped() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &[0x41, 0x01]);
        d.feed(&hdr(3, 1000, false), &[0x41, 0x03]); // seq 2 lost
        feed_other_source(&mut d);
        assert_eq!(d.stats().aus_dropped, 1);
        assert_eq!(d.stats().aus_emitted, 1);
    }

    /// A sound open AU that an SSRC change discards was not dropped for any
    /// fault of its own: it is not counted.
    #[test]
    fn an_unpoisoned_open_au_cut_by_an_ssrc_change_is_not_counted() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, false), &[0x41, 0x01]);
        feed_other_source(&mut d);
        assert_eq!(d.next_au().unwrap().annexb, [0, 0, 0, 1, 0x41, 0x09]);
        assert_eq!(d.stats().aus_dropped, 0);
        assert_eq!(d.stats().ssrc_changes, 1);
    }

    #[test]
    fn f_bit_nalu_discarded_and_poisons() {
        let mut d = depay();
        d.feed(&hdr(1, 1000, true), &[0x80 | 0x41, 0x01]); // F=1
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().nalus_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    // ── Parameter-set cache + BeforeIdr injection tests ──────────────────────

    /// SPS with `seq_parameter_set_id` 0 (the ue(v) after `level_idc`).
    const SPS0: &[u8] = &[0x67, 0x42, 0x00, 0x1E, 0xF4];
    /// SPS with `seq_parameter_set_id` 1.
    const SPS1: &[u8] = &[0x67, 0x42, 0x00, 0x1E, 0x5C];
    /// PPS with `pic_parameter_set_id` 0 and 1 (the first ue(v)).
    const PPS0: &[u8] = &[0x68, 0xCE, 0x38, 0x80];
    const PPS1: &[u8] = &[0x68, 0x5E, 0x38, 0x80];
    const AUD: &[u8] = &[0x09, 0xF0];
    const SEI: &[u8] = &[0x06, 0x05, 0x01, 0xAA, 0x80];
    const IDR: &[u8] = &[0x65, 0xAA];

    fn sps() -> Vec<u8> {
        SPS0.to_vec()
    }
    fn pps() -> Vec<u8> {
        PPS0.to_vec()
    }
    /// The NAL units in Annex B framing.
    fn annexb(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|n| [&[0u8, 0, 0, 1][..], n].concat())
            .collect()
    }
    fn depay_inject(sprop: Vec<Vec<u8>>) -> H264Depacketizer {
        H264Depacketizer::new(H264DepayConfig {
            initial_parameter_sets: sprop,
            ..H264DepayConfig::default() // BeforeIdr is the default
        })
    }

    #[test]
    fn sprop_injected_before_idr_when_absent_inband() {
        let mut d = depay_inject(vec![sps(), pps()]);
        d.feed(&hdr(1, 1000, true), &[0x65, 0xAA]); // bare IDR
        let au = d.next_au().unwrap();
        let mut expect = vec![0, 0, 0, 1];
        expect.extend(sps());
        expect.extend([0, 0, 0, 1]);
        expect.extend(pps());
        expect.extend([0, 0, 0, 1, 0x65, 0xAA]);
        assert_eq!(au.annexb, expect);
    }

    #[test]
    fn injection_idempotent_when_au_already_carries_ps() {
        let mut d = depay_inject(vec![sps(), pps()]);
        d.feed(&hdr(1, 1000, false), &sps());
        d.feed(&hdr(2, 1000, false), &pps());
        d.feed(&hdr(3, 1000, true), &[0x65, 0xAA]);
        let au = d.next_au().unwrap();
        // Byte-identical pass-through: the AU's own SPS + PPS + IDR, exactly
        // as fed — nothing prepended.
        let mut expected = vec![0, 0, 0, 1];
        expected.extend(sps());
        expected.extend([0, 0, 0, 1]);
        expected.extend(pps());
        expected.extend([0, 0, 0, 1, 0x65, 0xAA]);
        assert_eq!(au.annexb, expected);
        // Redundant with the byte-equality above, but states the intent:
        // exactly 3 NALUs, no duplicates prepended.
        assert_eq!(
            au.annexb.windows(4).filter(|w| *w == [0, 0, 0, 1]).count(),
            3
        );
    }

    #[test]
    fn non_idr_aus_never_get_injection() {
        let mut d = depay_inject(vec![sps(), pps()]);
        d.feed(&hdr(1, 1000, true), &[0x41, 0x01]);
        let au = d.next_au().unwrap();
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x41, 0x01]);
    }

    #[test]
    fn inband_ps_updates_cache_and_counter() {
        let mut d = depay_inject(vec![sps(), pps()]);
        let new_sps = vec![0x67, 0x42, 0x00, 0x28, 0xF4]; // another body for SPS id 0 arrives in-band
        d.feed(&hdr(1, 1000, true), &new_sps);
        d.feed(&hdr(2, 4003, true), &[0x65, 0xAA]); // bare IDR in the NEXT AU
        d.next_au().unwrap();
        let au = d.next_au().unwrap();
        // Second AU gets the UPDATED SPS (in-band replaced the seed) followed
        // by the SEEDED PPS (never seen in-band, still served from the cache).
        let mut expected = vec![0, 0, 0, 1];
        expected.extend(&new_sps);
        expected.extend([0, 0, 0, 1]);
        expected.extend(pps());
        expected.extend([0, 0, 0, 1, 0x65, 0xAA]);
        assert_eq!(au.annexb, expected);
        assert_eq!(d.stats().parameter_set_updates, 1); // sprop→in-band change counted once
    }

    #[test]
    fn injection_none_is_byte_faithful() {
        let mut d = H264Depacketizer::new(H264DepayConfig {
            parameter_set_injection: ParameterSetInjection::None,
            initial_parameter_sets: vec![sps(), pps()],
            ..H264DepayConfig::default()
        });
        d.feed(&hdr(1, 1000, true), &[0x65, 0xAA]);
        assert_eq!(d.next_au().unwrap().annexb, [0, 0, 0, 1, 0x65, 0xAA]);
    }

    /// RFC 6184 §8.1: `sprop-parameter-sets` conveys "any sequence and
    /// picture parameter set NAL units" as a comma-separated list, so it can
    /// name several PPS ids; each id is kept.
    #[test]
    fn sprop_with_two_pps_ids_injects_both_before_idr() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into(), PPS1.into()]);
        d.feed(&hdr(1, 1000, true), IDR);
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[SPS0, PPS0, PPS1, IDR])
        );
    }

    #[test]
    fn an_inband_pps_id_does_not_evict_another_id() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into()]);
        d.feed(&hdr(1, 1000, false), PPS1);
        d.feed(&hdr(2, 1000, true), &[0x41, 0x01]);
        d.feed(&hdr(3, 4003, true), IDR);
        d.next_au().unwrap();
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[SPS0, PPS0, PPS1, IDR])
        );
        assert_eq!(d.stats().parameter_set_updates, 1);
    }

    /// The AU carries one id of a kind and lacks another: only the lacking
    /// one is injected.
    #[test]
    fn an_au_carrying_pps0_still_gets_the_cached_pps1() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into(), PPS1.into()]);
        d.feed(&hdr(1, 1000, false), PPS0);
        d.feed(&hdr(2, 1000, true), IDR);
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[SPS0, PPS1, PPS0, IDR])
        );
    }

    #[test]
    fn an_au_carrying_sps0_still_gets_the_cached_sps1() {
        let mut d = depay_inject(vec![SPS0.into(), SPS1.into(), PPS0.into()]);
        d.feed(&hdr(1, 1000, false), SPS0);
        d.feed(&hdr(2, 1000, true), IDR);
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[SPS1, SPS0, PPS0, IDR])
        );
    }

    /// H.264 §7.4.1.2.3: "When an access unit delimiter NAL unit is present,
    /// it shall be the first NAL unit" of the access unit.
    #[test]
    fn injection_goes_after_a_leading_aud() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into()]);
        d.feed(&hdr(1, 1000, false), AUD);
        d.feed(&hdr(2, 1000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[AUD, SPS0, PPS0, IDR]));
    }

    /// An encoder that writes its delimiter after another unit keeps its
    /// order: only a delimiter that is the AU's first unit moves the sets.
    #[test]
    fn an_aud_that_is_not_first_leaves_the_sets_at_the_start() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into()]);
        d.feed(&hdr(1, 1000, false), SEI);
        d.feed(&hdr(2, 1000, false), AUD);
        d.feed(&hdr(3, 1000, true), IDR);
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[SPS0, PPS0, SEI, AUD, IDR])
        );
    }

    #[test]
    fn a_second_aud_stays_where_it_was() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into()]);
        d.feed(&hdr(1, 1000, false), AUD);
        d.feed(&hdr(2, 1000, false), AUD);
        d.feed(&hdr(3, 1000, true), IDR);
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[AUD, SPS0, PPS0, AUD, IDR])
        );
    }

    /// A PPS is read against the SPS it names (H.264 §7.3.2.2), so an
    /// injected PPS is written after the SPS the access unit carries itself:
    /// a decoder that starts here would otherwise meet the PPS first and
    /// drop it.
    #[test]
    fn an_injected_pps_goes_after_the_access_units_own_sps() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into(), PPS1.into()]);
        d.feed(&hdr(1, 1000, false), SPS0);
        d.feed(&hdr(2, 1000, false), PPS0);
        d.feed(&hdr(3, 1000, true), IDR);
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[SPS0, PPS1, PPS0, IDR])
        );

        d.feed(&hdr(4, 4003, false), AUD);
        d.feed(&hdr(5, 4003, false), SPS0);
        d.feed(&hdr(6, 4003, false), PPS0);
        d.feed(&hdr(7, 4003, true), IDR);
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[AUD, SPS0, PPS1, PPS0, IDR])
        );
    }

    /// A unit between the AU's own SPS and its slice does not move the
    /// place: the injected PPS still follows the SPS at once.
    #[test]
    fn an_injected_pps_follows_the_own_sps_ahead_of_other_units() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into()]);
        d.feed(&hdr(1, 1000, false), SPS0);
        d.feed(&hdr(2, 1000, false), SEI);
        d.feed(&hdr(3, 1000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, PPS0, SEI, IDR]));
    }

    /// A parameter set behind the AU's first slice is too late for that
    /// slice: it is no place to inject after.
    #[test]
    fn a_parameter_set_behind_the_first_slice_is_no_place_to_inject() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into()]);
        d.feed(&hdr(1, 1000, false), IDR);
        d.feed(&hdr(2, 1000, true), SPS0);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[PPS0, IDR, SPS0]));
    }

    /// Where the sets go is decided per access unit: a keyframe without a
    /// delimiter gets them at its start, whatever the access unit before it
    /// began with.
    #[test]
    fn a_keyframe_after_an_aud_led_au_gets_its_sets_at_the_start() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into()]);
        d.feed(&hdr(1, 1000, false), AUD);
        d.feed(&hdr(2, 1000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[AUD, SPS0, PPS0, IDR]));
        d.feed(&hdr(3, 4003, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, PPS0, IDR]));
        d.feed(&hdr(4, 7006, false), AUD);
        d.feed(&hdr(5, 7006, true), IDR);
        d.next_au().unwrap();
        d.feed(&hdr(6, 10009, true), &[0x65]); // shorter than the delimiter before it
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, PPS0, &[0x65]]));
    }

    /// The same for an access unit's own SPS: the keyframe after it, which
    /// carries none, gets every set at its start.
    #[test]
    fn a_keyframe_after_an_au_with_its_own_sps_gets_its_sets_at_the_start() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into(), PPS1.into()]);
        d.feed(&hdr(1, 1000, false), SPS0);
        d.feed(&hdr(2, 1000, false), PPS0);
        d.feed(&hdr(3, 1000, true), IDR);
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[SPS0, PPS1, PPS0, IDR])
        );
        d.feed(&hdr(4, 4003, true), &[0x65]); // shorter than the SPS before it
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[SPS0, PPS0, PPS1, &[0x65]])
        );
    }

    /// An SSRC change in the middle of an access unit that carried its own
    /// delimiter and SPS: nothing of that unit decides what the new source's
    /// keyframe gets or where.
    #[test]
    fn an_ssrc_change_mid_au_forgets_the_old_aus_own_sets() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into()]);
        d.feed(&hdr(1, 1000, false), AUD);
        d.feed(&hdr(2, 1000, false), SPS0);
        let mut h = hdr(9, 50_000, true);
        h.ssrc = 0xDEAD;
        d.feed(&h, IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, PPS0, IDR]));
    }

    /// The configured sets and the in-band ones are injected as one list,
    /// by kind and ascending id, whichever of the two an id came from.
    #[test]
    fn an_inband_set_is_injected_in_id_order_among_the_configured_ones() {
        let pps2: &[u8] = &[0x68, 0x6E, 0x38, 0x80]; // pic_parameter_set_id 2
        let mut d = depay_inject(vec![SPS1.into(), PPS0.into(), pps2.into()]);
        d.feed(&hdr(1, 1000, false), PPS1);
        d.feed(&hdr(2, 1000, true), SPS0);
        d.feed(&hdr(3, 4003, true), IDR);
        d.next_au().unwrap();
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[SPS0, SPS1, PPS0, PPS1, pps2, IDR])
        );
    }

    /// An in-band copy of a configured set changes nothing.
    #[test]
    fn an_inband_copy_of_a_configured_set_is_no_update() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into()]);
        d.feed(&hdr(1, 1000, false), SPS0);
        d.feed(&hdr(2, 1000, true), PPS0);
        assert_eq!(d.stats().parameter_set_updates, 0);
    }

    /// Another in-band body for a configured id stands in for the configured
    /// one in the budget: the two are not both counted.
    #[test]
    fn an_inband_body_for_a_configured_id_takes_that_ids_place_in_the_budget() {
        // 5 + 4 bytes configured; 12 leaves no room for a second SPS beside them.
        let mut d = H264Depacketizer::new(H264DepayConfig {
            initial_parameter_sets: vec![SPS0.into(), PPS0.into()],
            max_au_bytes: 12,
            ..H264DepayConfig::default()
        });
        let other_sps0: &[u8] = &[0x67, 0x4D, 0x00, 0x1F, 0xF4];
        d.feed(&hdr(1, 1000, true), other_sps0);
        assert_eq!(d.stats().parameter_set_updates, 1);
        let third_sps0: &[u8] = &[0x67, 0x64, 0x00, 0x28, 0xF4];
        d.feed(&hdr(2, 4003, true), third_sps0); // still one SPS and one PPS in effect
        assert_eq!(d.stats().parameter_set_updates, 2);
        d.feed(&hdr(3, 7006, true), SPS1); // a second SPS: no room
        assert_eq!(d.stats().parameter_set_updates, 2);
    }

    /// After an SSRC change the configured sets count in full again: what
    /// the old source's in-band body stood in for is not left out.
    #[test]
    fn the_budget_counts_the_configured_sets_in_full_after_an_ssrc_change() {
        let mut d = H264Depacketizer::new(H264DepayConfig {
            initial_parameter_sets: vec![SPS0.into(), PPS0.into()],
            max_au_bytes: 12,
            ..H264DepayConfig::default()
        });
        let other_sps0: &[u8] = &[0x67, 0x4D, 0x00, 0x1F, 0xF4];
        d.feed(&hdr(1, 1000, true), other_sps0);
        assert_eq!(d.stats().parameter_set_updates, 1);
        let mut h = hdr(1, 50_000, true);
        h.ssrc = 0xDEAD;
        d.feed(&h, PPS1); // 5 + 4 + 4 bytes: no room beside the configured sets
        assert_eq!(d.stats().parameter_set_updates, 1);
    }

    #[test]
    fn an_ssrc_change_restores_the_sdp_sets() {
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into()]);
        let other_sps0: &[u8] = &[0x67, 0x4D, 0x00, 0x1F, 0xF4];
        d.feed(&hdr(1, 1000, true), other_sps0);
        let mut h = hdr(1, 50_000, true);
        h.ssrc = 0xDEAD;
        d.feed(&h, IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[other_sps0]));
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, PPS0, IDR]));
    }

    /// The old source filled the cache; the new source starts from the SDP's
    /// sets with the whole budget again.
    #[test]
    fn an_ssrc_change_after_a_full_cache_restores_the_seed_inside_its_budget() {
        const CAP: usize = 40;
        // 31 bytes: with the seed's 5 + 4 the cache holds exactly 40.
        let pps1_big: Vec<u8> = [PPS1, &[0xAA; 27]].concat();
        let pps2: &[u8] = &[0x68, 0x6E, 0x38, 0x80]; // pic_parameter_set_id 2
        let mut d = H264Depacketizer::new(H264DepayConfig {
            initial_parameter_sets: vec![SPS0.into(), PPS0.into()],
            max_au_bytes: CAP,
            ..H264DepayConfig::default()
        });
        d.feed(&hdr(1, 1000, true), &pps1_big);
        d.feed(&hdr(2, 4003, true), pps2); // no room left: not cached
        assert_eq!(d.stats().parameter_set_updates, 1);

        let mut new_source = |seq, ts, payload: &[u8]| {
            let mut h = hdr(seq, ts, true);
            h.ssrc = 0xDEAD;
            d.feed(&h, payload);
        };
        new_source(1, 90_000, pps2); // room again
        new_source(2, 93_003, IDR);
        assert_eq!(d.stats().parameter_set_updates, 2);
        let aus: Vec<_> = std::iter::from_fn(|| d.next_au()).collect();
        assert_eq!(aus.last().unwrap().annexb, annexb(&[SPS0, PPS0, pps2, IDR]));
    }

    #[test]
    fn the_cache_never_holds_more_than_max_au_bytes() {
        // 15-byte PPS id 1: 5 + 4 + 15 = 24 cached bytes would exceed the 23-byte cap.
        let pps1_big: Vec<u8> = [PPS1, &[0xAA; 11]].concat();
        let mut d = H264Depacketizer::new(H264DepayConfig {
            initial_parameter_sets: vec![SPS0.into(), PPS0.into(), pps1_big],
            max_au_bytes: 4 + SPS0.len() + 4 + PPS0.len() + 4 + IDR.len(), // 23
            ..H264DepayConfig::default()
        });
        d.feed(&hdr(1, 1000, true), IDR);
        // The big PPS was refused by the cache budget, so the injected AU fits
        // exactly at the cap instead of being dropped as oversize.
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, PPS0, IDR]));
        assert_eq!(d.stats().aus_dropped_oversize, 0);
    }

    /// A set of five bytes fits an 8-byte budget but not an 8-byte access
    /// unit (a start code comes on top): it could never be injected, so it
    /// is not cached, neither from the configuration nor in-band.
    #[test]
    fn a_parameter_set_that_fits_the_budget_but_no_access_unit_is_not_cached() {
        const CAP: usize = 8;
        let mut d = H264Depacketizer::new(H264DepayConfig {
            initial_parameter_sets: vec![SPS0.into()],
            max_au_bytes: CAP,
            ..H264DepayConfig::default()
        });
        d.feed(&hdr(1, 1000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[IDR]));

        d.feed(&hdr(2, 4003, true), SPS0); // 4 + 5 bytes: dropped for size
        assert!(d.next_au().is_none());
        d.feed(&hdr(3, 7006, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[IDR]));
        assert_eq!(d.stats().parameter_set_updates, 0);
        assert_eq!(d.stats().aus_dropped_oversize, 1);
    }

    /// The bytes of `ue(v)` for `id`, a stop bit and zero padding.
    fn ue_then_stop(id: u32) -> Vec<u8> {
        let code = id + 1;
        let len = 32 - code.leading_zeros();
        let mut bits: Vec<bool> = vec![false; len as usize - 1];
        bits.extend((0..len).rev().map(|i| (code >> i) & 1 == 1));
        bits.push(true);
        bits.chunks(8)
            .map(|c| {
                (0..8).fold(0u8, |b, i| {
                    (b << 1) | u8::from(c.get(i).copied().unwrap_or(false))
                })
            })
            .collect()
    }

    /// Every H.264 parameter-set id there is: 32 SPS and 256 PPS.
    fn every_parameter_set_id() -> Vec<Vec<u8>> {
        let sps = (0..32).map(|id| [&[0x67, 0x42, 0x00, 0x1E][..], &ue_then_stop(id)].concat());
        let pps = (0..256).map(|id| [&[0x68][..], &ue_then_stop(id)].concat());
        sps.chain(pps).collect()
    }

    /// A sender that uses the whole id space cannot make the depacketizer
    /// hold or emit more than the cap: the cache refuses what does not fit
    /// its budget, and an IDR whose injected sets do not fit is dropped.
    #[test]
    fn a_flood_of_parameter_set_ids_stays_inside_the_budget() {
        let sets = every_parameter_set_id();
        let flood = |cap: usize| {
            let mut d = H264Depacketizer::new(H264DepayConfig {
                max_au_bytes: cap,
                ..H264DepayConfig::default()
            });
            for (i, set) in sets.iter().enumerate() {
                d.feed(&hdr(i as u16, 3000 * i as u32, true), set);
                assert!(d.next_au().unwrap().annexb.len() <= cap);
            }
            d.feed(&hdr(sets.len() as u16, 3000 * sets.len() as u32, true), IDR);
            (d.next_au(), d.stats())
        };

        // 512 bytes: the cache takes sets until its budget is used and
        // refuses the rest; the IDR's injected sets cannot fit the cap.
        let (au, stats) = flood(512);
        assert!(stats.parameter_set_updates < sets.len() as u64);
        assert!(au.is_none());
        assert_eq!(stats.aus_dropped_oversize, 1);

        // 1 KiB: the 931 bytes of all 288 sets fit the budget; with a start
        // code each they do not fit one access unit.
        let (au, stats) = flood(1024);
        assert_eq!(stats.parameter_set_updates, sets.len() as u64);
        assert!(au.is_none());
        assert_eq!(stats.aus_dropped_oversize, 1);

        // 8 KiB: every id fits, and the IDR carries all 288 inside the cap.
        let (au, stats) = flood(8 * 1024);
        assert_eq!(stats.parameter_set_updates, sets.len() as u64);
        let au = au.expect("the IDR with every set");
        assert!(au.annexb.len() <= 8 * 1024);
        let all: Vec<&[u8]> = sets.iter().map(Vec::as_slice).chain([IDR]).collect();
        assert_eq!(au.annexb, annexb(&all));
    }

    /// The bytes the parameter sets in effect may hold, as the docs state
    /// them.
    const BUDGET: usize = 64 * 1024;

    /// A PPS with `pic_parameter_set_id` `id`, `len` bytes long.
    fn pps_of_len(id: u32, len: usize) -> Vec<u8> {
        let mut nal = [&[0x68][..], &ue_then_stop(id)].concat();
        nal.resize(len, 0xAA);
        nal
    }

    /// A peer that announces far more parameter-set bytes than a stream
    /// uses (an SPS and 256 PPS of 2 900 bytes) grows each bare key frame by
    /// at most the budget and a start code per set: the sets are kept in
    /// the order given until the budget is used.
    #[test]
    fn a_large_announced_list_grows_a_bare_key_frame_by_at_most_the_budget() {
        const PPS_LEN: usize = 2_900;
        let pps: Vec<Vec<u8>> = (0..256).map(|id| pps_of_len(id, PPS_LEN)).collect();
        let mut sprop = vec![SPS0.to_vec()];
        sprop.extend(pps.iter().cloned());
        let mut d = depay_inject(sprop);
        let kept = (BUDGET - SPS0.len()) / PPS_LEN;
        let mut expected: Vec<&[u8]> = vec![SPS0];
        expected.extend(pps[..kept].iter().map(Vec::as_slice));
        expected.push(IDR);
        for k in 0..3u16 {
            d.feed(&hdr(k, 1000 + 3000 * u32::from(k), true), IDR);
            let au = d.next_au().expect("the key frame");
            let growth = au.annexb.len() - annexb(&[IDR]).len();
            assert!(
                growth <= BUDGET + 4 * (kept + 1),
                "a bare key frame of {} bytes",
                au.annexb.len()
            );
            assert_eq!(au.annexb, annexb(&expected));
        }
    }

    /// The sets a source sends in-band share the budget with the announced
    /// ones: past it a new id is not kept (it still reaches the decoder in
    /// the access unit it came in).
    #[test]
    fn in_band_sets_share_the_budget_with_the_announced_ones() {
        const PPS_LEN: usize = 2_900;
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into()]);
        let pps: Vec<Vec<u8>> = (1..256).map(|id| pps_of_len(id, PPS_LEN)).collect();
        for (i, set) in pps.iter().enumerate() {
            d.feed(&hdr(i as u16, 3000 * i as u32, true), set);
            assert_eq!(d.next_au().unwrap().annexb, annexb(&[set]));
        }
        let kept = (BUDGET - SPS0.len() - PPS0.len()) / PPS_LEN;
        assert_eq!(d.stats().parameter_set_updates, kept as u64);
        d.feed(&hdr(255, 3000 * 255, true), IDR);
        let mut expected: Vec<&[u8]> = vec![SPS0, PPS0];
        expected.extend(pps[..kept].iter().map(Vec::as_slice));
        expected.push(IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&expected));
    }

    /// The budget counts each set's NAL bytes once (no start code; a set
    /// given twice once): sets of exactly the budget are all kept, and with
    /// one byte more the set given last is not.
    #[test]
    fn announced_sets_of_exactly_the_budget_are_kept_and_one_byte_more_is_not() {
        let fill = pps_of_len(0, BUDGET - SPS0.len());
        let mut d = depay_inject(vec![SPS0.into(), fill.clone(), fill.clone()]);
        d.feed(&hdr(1, 1000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, &fill, IDR]));

        let over = pps_of_len(0, BUDGET - SPS0.len() + 1);
        let mut d = depay_inject(vec![SPS0.into(), over]);
        d.feed(&hdr(1, 1000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, IDR]));
    }

    /// Another body for a held id takes the old body's room: at a full
    /// budget a body of the same size is taken, and one a byte larger is
    /// not and takes the id out of effect: the in-band body it replaces is
    /// not injected either.
    #[test]
    fn an_in_band_body_for_a_held_id_takes_its_room_at_a_full_budget() {
        let full = pps_of_len(0, BUDGET - SPS0.len());
        let mut d = depay_inject(vec![SPS0.into(), full]);
        let mut same_size = pps_of_len(0, BUDGET - SPS0.len());
        *same_size.last_mut().unwrap() = 0xBB;
        d.feed(&hdr(1, 1000, true), &same_size);
        d.next_au().unwrap();
        assert_eq!(d.stats().parameter_set_updates, 1);
        let larger = pps_of_len(0, BUDGET - SPS0.len() + 1);
        d.feed(&hdr(2, 4000, true), &larger);
        d.next_au().unwrap();
        assert_eq!(d.stats().parameter_set_updates, 1);
        d.feed(&hdr(3, 7000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, IDR]));
    }

    /// An in-band body refused for an announced id takes that id out of
    /// effect: nothing is injected for it (the announced body describes what
    /// the source has replaced), and the refused body reaches the decoder
    /// only in its own access unit. A body that fits is kept for the id
    /// again, and a new source starts from the announced sets.
    #[test]
    fn a_refused_in_band_body_takes_its_announced_id_out_of_effect() {
        let held = pps_of_len(0, BUDGET - SPS0.len());
        let mut d = depay_inject(vec![SPS0.into(), held.clone()]);
        let mut refused = pps_of_len(0, BUDGET - SPS0.len() + 1);
        *refused.last_mut().unwrap() = 0xBB;
        d.feed(&hdr(1, 1000, true), &refused);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[&refused]));
        d.feed(&hdr(2, 4000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, IDR]));
        assert_eq!(d.stats().parameter_set_updates, 0);

        let fits = pps_of_len(0, 8);
        d.feed(&hdr(3, 7000, true), &fits);
        d.next_au().unwrap();
        d.feed(&hdr(4, 10_000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, &fits, IDR]));
        assert_eq!(d.stats().parameter_set_updates, 1);

        let mut h = hdr(1, 50_000, true);
        h.ssrc = 0xDEAD;
        d.feed(&h, IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, &held, IDR]));
    }

    /// An in-band body too large for an access unit is refused before the
    /// budget is asked, and takes its id out of effect the same way.
    #[test]
    fn an_in_band_body_over_max_au_bytes_takes_its_id_out_of_effect() {
        let mut d = H264Depacketizer::new(H264DepayConfig {
            initial_parameter_sets: vec![SPS0.into(), PPS0.into()],
            max_au_bytes: 64,
            ..H264DepayConfig::default()
        });
        d.feed(&hdr(1, 1000, true), &pps_of_len(0, 61));
        assert!(d.next_au().is_none(), "the set's own unit is over the cap");
        d.feed(&hdr(2, 4000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, IDR]));
    }

    /// So does one that comes in fragments, whichever fragment takes it past
    /// the cap: the first (also one that carries the whole unit) or a later
    /// one. A body that fits brings the id back.
    #[test]
    fn a_fragmented_body_over_max_au_bytes_takes_its_id_out_of_effect() {
        let body = pps_of_len(0, 100);
        let shapes = [
            vec![
                fua(3, true, false, 8, &body[1..80]),
                fua(3, false, true, 8, &body[80..]),
            ],
            vec![
                fua(3, true, false, 8, &body[1..40]),
                fua(3, false, true, 8, &body[40..]),
            ],
            vec![fua(3, true, true, 8, &body[1..])],
        ];
        for packets in shapes {
            let mut d = H264Depacketizer::new(H264DepayConfig {
                initial_parameter_sets: vec![SPS0.into(), PPS0.into()],
                max_au_bytes: 64,
                ..H264DepayConfig::default()
            });
            let mut seq = 0;
            for (i, packet) in packets.iter().enumerate() {
                seq += 1;
                d.feed(&hdr(seq, 1000, i + 1 == packets.len()), packet);
            }
            assert!(d.next_au().is_none(), "the set's own unit is over the cap");
            d.feed(&hdr(seq + 1, 4000, true), IDR);
            assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, IDR]));

            let fits = pps_of_len(0, 8);
            d.feed(&hdr(seq + 2, 7000, true), &fits);
            d.next_au().unwrap();
            d.feed(&hdr(seq + 3, 10_000, true), IDR);
            assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, &fits, IDR]));
        }
    }

    /// A fragmented body that is lost on the way (a fragment missing, one of
    /// another type, the end never sent) takes nothing out of effect: a
    /// repeat lost on the way is usually the body already in effect.
    #[test]
    fn a_fragmented_body_lost_on_the_way_takes_nothing_out_of_effect() {
        let body = pps_of_len(0, 30);
        let mut d = depay_inject(vec![SPS0.into(), PPS0.into()]);
        d.feed(&hdr(1, 1000, false), &fua(3, true, false, 8, &body[1..10]));
        d.feed(&hdr(3, 1000, true), &fua(3, false, true, 8, &body[20..])); // seq 2 lost
        assert!(d.next_au().is_none());
        d.feed(&hdr(4, 4000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, PPS0, IDR]));

        d.feed(&hdr(5, 7000, false), &fua(3, true, false, 8, &body[1..10]));
        d.feed(&hdr(6, 10_000, true), IDR); // the end never came
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, PPS0, IDR]));

        d.feed(
            &hdr(7, 13_000, false),
            &fua(3, true, false, 8, &body[1..10]),
        );
        d.feed(&hdr(8, 13_000, true), &fua(3, false, true, 5, &body[10..])); // another type
        assert!(d.next_au().is_none());
        d.feed(&hdr(9, 16_000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, PPS0, IDR]));
        assert_eq!(d.stats().aus_dropped, 3);
    }

    /// A set sent in an access unit already dropped for size is not read,
    /// whole or in fragments: nothing is taken out of effect.
    #[test]
    fn a_set_in_an_access_unit_already_dropped_takes_nothing_out_of_effect() {
        let body = pps_of_len(0, 100);
        let shapes = [
            vec![body.clone()],
            vec![
                fua(3, true, false, 8, &body[1..80]),
                fua(3, false, true, 8, &body[80..]),
            ],
        ];
        for packets in shapes {
            let mut d = H264Depacketizer::new(H264DepayConfig {
                initial_parameter_sets: vec![SPS0.into(), PPS0.into()],
                max_au_bytes: 64,
                ..H264DepayConfig::default()
            });
            d.feed(&hdr(1, 1000, false), &[0x41; 70]); // over the cap: dropped
            let mut seq = 1;
            for (i, packet) in packets.iter().enumerate() {
                seq += 1;
                d.feed(&hdr(seq, 1000, i + 1 == packets.len()), packet);
            }
            assert!(d.next_au().is_none());
            d.feed(&hdr(seq + 1, 4000, true), IDR);
            assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, PPS0, IDR]));
        }
    }

    /// A set that fits the cap alone, sent in fragments into an access unit
    /// that one of them takes past the cap, is lost with that unit and takes
    /// its id out of effect: its body never arrived whole (sent whole, it
    /// would be kept). The fragment that does it is the first or a later one.
    /// A whole body that fits brings the id back.
    #[test]
    fn a_fragmented_body_that_fits_alone_cut_off_by_the_cap_takes_its_id_out_of_effect() {
        let body = pps_of_len(0, 30); // 4 + 30 bytes: within the cap of 64
        // (SEI bytes ahead of the set, the set's first fragment's data)
        for (sei_len, first) in [(50, &body[1..20]), (40, &body[1..10])] {
            let mut d = H264Depacketizer::new(H264DepayConfig {
                initial_parameter_sets: vec![SPS0.into(), PPS0.into()],
                max_au_bytes: 64,
                ..H264DepayConfig::default()
            });
            let mut sei = vec![0x06];
            sei.resize(sei_len, 0x55);
            d.feed(&hdr(1, 1000, false), &sei);
            d.feed(&hdr(2, 1000, false), &fua(3, true, false, 8, first));
            d.feed(
                &hdr(3, 1000, true),
                &fua(3, false, true, 8, &body[1 + first.len()..]),
            );
            assert!(d.next_au().is_none(), "the access unit is over the cap");
            d.feed(&hdr(4, 4000, true), IDR);
            assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, IDR]));

            let fits = pps_of_len(0, 8);
            d.feed(&hdr(5, 7000, true), &fits);
            d.next_au().unwrap();
            d.feed(&hdr(6, 10_000, true), IDR);
            assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, &fits, IDR]));
        }
    }

    /// A `max_au_bytes` under the budget bounds the parameter sets instead.
    #[test]
    fn a_max_au_bytes_under_the_budget_bounds_the_sets_instead() {
        let pps0 = pps_of_len(0, 20_000);
        let mut d = H264Depacketizer::new(H264DepayConfig {
            initial_parameter_sets: vec![SPS0.into(), pps0.clone(), pps_of_len(1, 20_000)],
            max_au_bytes: BUDGET / 2,
            ..H264DepayConfig::default()
        });
        d.feed(&hdr(1, 1000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, &pps0, IDR]));
    }

    /// What is no parameter set with a readable id (empty, a bare header,
    /// an SPS cut before its id, a set given with its start code) is not
    /// kept and takes no room: the whole budget is left for the others.
    #[test]
    fn sets_without_a_readable_id_take_no_room_in_the_budget() {
        let full = pps_of_len(0, BUDGET - SPS0.len());
        let mut d = depay_inject(vec![
            Vec::new(),
            vec![0x68],
            vec![0x67, 0x42, 0x00, 0x1E],
            annexb(&[PPS1]),
            SPS0.into(),
            full.clone(),
        ]);
        d.feed(&hdr(1, 1000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[SPS0, &full, IDR]));
    }

    #[test]
    fn a_real_encoder_sps_pps_seed_is_injected() {
        let sps = [
            &[0x67u8][..],
            include_bytes!("../../../tst-core/tests/fixtures/codec/h264/h264_720p_main31_sps.bin"),
        ]
        .concat();
        let pps = [
            &[0x68u8][..],
            include_bytes!("../../../tst-core/tests/fixtures/codec/h264/h264_720p_main31_pps.bin"),
        ]
        .concat();
        let mut d = depay_inject(vec![sps.clone(), pps.clone()]);
        d.feed(&hdr(1, 1000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[&sps, &pps, IDR]));
    }

    /// A parameter set whose id cannot be read (here an SPS cut off before
    /// its id) is passed on as it came and is never cached.
    #[test]
    fn an_unreadable_parameter_set_passes_in_band_and_is_never_injected() {
        let cut_sps: &[u8] = &[0x67, 0x42, 0x00, 0x1E];
        let mut d = depay_inject(vec![cut_sps.into()]);
        d.feed(&hdr(1, 1000, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[IDR])); // not seeded

        d.feed(&hdr(2, 4003, false), cut_sps);
        d.feed(&hdr(3, 4003, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[cut_sps, IDR])); // in-band, as it came
        assert_eq!(d.stats().parameter_set_updates, 0);

        d.feed(&hdr(4, 7006, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[IDR])); // never injected
    }

    #[test]
    fn seq_gap_poisons_current_and_next_au() {
        // A gap poisons the AU it lands on.  When that AU is closed by a
        // marker the boundary is established: the NEXT AU starts clean.
        // gap_pending carries through markerless boundaries only.
        let mut d = depay();
        // AU1: clean, completed by marker.
        d.feed(&hdr(1, 1000, true), &[0x41, 0x01]);
        let au1 = d.next_au().expect("AU1 clean");
        assert_eq!(au1.pts, Pts90khz::new(0));

        // AU2: seq 2, marker-closed.
        d.feed(&hdr(2, 2000, true), &[0x41, 0x02]);
        let au2 = d.next_au().expect("AU2 clean");
        assert!(!au2.key_frame);

        // Gap: seq 5 (skipped 3,4) on AU3. AU3 is poisoned by the gap AND
        // closed by its own marker — boundary is known after this point.
        d.feed(&hdr(5, 3000, true), &[0x41, 0x03]);
        assert!(d.next_au().is_none(), "AU3 should be poisoned by gap");
        assert_eq!(d.stats().seq_gaps, 1);
        assert_eq!(d.stats().aus_dropped, 1);

        // AU4: seq 6, right after the marker-closed gap AU — boundary was
        // established by the marker so AU4 starts clean.
        d.feed(&hdr(6, 4000, true), &[0x41, 0x04]);
        assert!(d.next_au().is_some(), "AU4 clean: marker resolved boundary");
        assert_eq!(d.stats().aus_dropped, 1); // still 1 — AU4 is clean

        // AU5: seq 7, clean.
        d.feed(&hdr(7, 5000, true), &[0x41, 0x05]);
        assert!(d.next_au().is_some(), "AU5 should be clean");
    }

    // ── max_au_bytes cap tests ────────────────────────────────────────────────

    /// Build an `H264Depacketizer` with a tiny cap for oversize testing.
    fn depay_capped(max_bytes: usize) -> H264Depacketizer {
        H264Depacketizer::new(H264DepayConfig {
            max_au_bytes: max_bytes,
            parameter_set_injection: ParameterSetInjection::None,
            ..H264DepayConfig::default()
        })
    }

    /// FU-A fragments totalling > cap must be dropped and
    /// `aus_dropped_oversize` ticked. A subsequent clean AU must still work
    /// (depacketizer recovers cleanly). The test pins the drop and the
    /// recovery, not when the dropped bytes are released.
    #[test]
    fn oversize_fu_a_au_is_dropped_and_stats_ticked() {
        const CAP: usize = 32; // tiny cap for the test
        let mut d = depay_capped(CAP);

        // Feed FU-A packets for one AU with a constant timestamp.
        // Each fragment is 16 bytes; after 2 packets au_buf+fu exceeds CAP=32.
        // FU-A indicator: NRI=3→0x60, type 28→0x1C → ind=0x7C
        // Fragment type 1 (non-IDR): fh start = 0x80|1=0x81; mid = 0x01; end = 0x40|1=0x41
        let ind: u8 = (3 << 5) | 28; // NRI=3, type=FU-A
        let frag = vec![0xAAu8; 16];

        // Start fragment
        let mut start = vec![ind, 0x80 | 1]; // S=1, E=0, orig type=1
        start.extend_from_slice(&frag);
        d.feed(&hdr(1, 1000, false), &start);

        // Continuation fragment — pushes over CAP
        let mut cont = vec![ind, 0x01]; // S=0, E=0, orig type=1
        cont.extend_from_slice(&frag);
        d.feed(&hdr(2, 1000, false), &cont);

        // End fragment (would close the FU-A, but cap was already hit)
        let mut end = vec![ind, 0x40 | 1]; // S=0, E=1, orig type=1
        end.extend_from_slice(&[0xBBu8; 4]);
        d.feed(&hdr(3, 1000, true), &end); // marker → complete_au → drop

        // The AU must be dropped, not emitted.
        assert!(d.next_au().is_none(), "oversize AU must be dropped");
        let stats = d.stats();
        assert_eq!(
            stats.aus_dropped_oversize, 1,
            "aus_dropped_oversize must tick"
        );
        assert_eq!(stats.aus_dropped, 1, "aus_dropped must also tick");

        // The drop does not carry over: a clean subsequent AU comes out whole
        // and alone, with no bytes of the dropped one and no second oversize
        // drop.
        d.feed(&hdr(4, 4003, true), &[0x41, 0x01]); // clean non-IDR AU
        let clean = d.next_au().expect("subsequent clean AU must succeed");
        assert_eq!(clean.annexb, [0, 0, 0, 1, 0x41, 0x01]);
        assert_eq!(d.stats().aus_dropped_oversize, 1, "no new oversize drops");
    }

    /// Parameter-set injection must not bypass the cap. A bare IDR AU that
    /// fits under the cap on its own is pushed over once cached SPS/PPS are
    /// prepended in `complete_au()`; the injected AU must be dropped, never
    /// emitted above the advertised `max_au_bytes`.
    #[test]
    fn injection_cannot_bypass_max_au_bytes() {
        // Bare IDR au_buf = 4 (start code) + 2 = 6 bytes, under CAP=12; the
        // SPS (4+5) and the PPS (4+4) each fit it too, so both are cached.
        // Injection adds 9 + 8 = 17 bytes → 23 > 12.
        const CAP: usize = 12;
        let mut d = H264Depacketizer::new(H264DepayConfig {
            max_au_bytes: CAP,
            initial_parameter_sets: vec![sps(), pps()], // BeforeIdr default
            ..H264DepayConfig::default()
        });
        d.feed(&hdr(1, 1000, true), &[0x65, 0xAA]); // bare IDR, marker closes
        assert!(
            d.next_au().is_none(),
            "injected AU exceeding the cap must be dropped, not emitted"
        );
        assert_eq!(d.stats().aus_dropped_oversize, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// A build helper: an SPS (NAL type 7) whose Annex-B-framed length
    /// exceeds `cap` bytes.
    fn oversize_sps(cap: usize) -> Vec<u8> {
        let mut v = vec![0x67u8]; // NAL type 7 (SPS)
        v.resize(cap + 4, 0xAA); // 4 (start code) + (cap+4) len > cap
        v
    }

    /// An over-cap SPS arriving in-band must NOT be retained in the cache.
    /// If it were, every later IDR would rebuild an over-cap injection prefix
    /// and be dropped — `max_au_bytes` would fail to bound cached parameter-set
    /// memory. With the SPS uncached, a later tiny IDR emits clean.
    #[test]
    fn oversize_inband_sps_is_not_retained_in_cache() {
        const CAP: usize = 8;
        let mut d = H264Depacketizer::new(H264DepayConfig {
            max_au_bytes: CAP,
            ..H264DepayConfig::default() // BeforeIdr injection is the default
        });
        d.feed(&hdr(1, 1000, true), &oversize_sps(CAP)); // dropped oversize
        assert!(d.next_au().is_none(), "over-cap SPS AU dropped");
        assert_eq!(d.stats().aus_dropped_oversize, 1);

        // Tiny IDR must not inherit the over-cap SPS from cache.
        d.feed(&hdr(2, 4003, true), &[0x65, 0xAA]); // 4 + 2 = 6 <= CAP
        let au = d
            .next_au()
            .expect("tiny IDR emits clean (no stale over-cap SPS in cache)");
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x65, 0xAA]);
        assert_eq!(d.stats().aus_dropped_oversize, 1, "no second oversize drop");
    }

    /// Over-cap `initial_parameter_sets` (e.g. seeded from an SDP
    /// `sprop-parameter-sets`) must not be seeded into the cache either.
    #[test]
    fn oversize_initial_parameter_sets_are_not_seeded() {
        const CAP: usize = 8;
        let mut d = H264Depacketizer::new(H264DepayConfig {
            max_au_bytes: CAP,
            initial_parameter_sets: vec![oversize_sps(CAP)],
            ..H264DepayConfig::default()
        });
        d.feed(&hdr(1, 1000, true), &[0x65, 0xAA]); // tiny IDR
        let au = d
            .next_au()
            .expect("tiny IDR emits clean; over-cap seed was skipped");
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x65, 0xAA]);
        assert_eq!(d.stats().aus_dropped_oversize, 0);
    }

    /// SPS and PPS each fit the cap individually, but their combined injection
    /// plus a tiny IDR AU exceeds it. The AU must be dropped as oversize — the
    /// `complete_au` preflight computes the injected length and drops before
    /// allocating/copying the over-cap prefix.
    #[test]
    fn injection_preflights_combined_over_cap_and_drops() {
        const CAP: usize = 20;
        let sps6 = vec![0x67u8, 1, 2, 3, 4, 5]; // framed 4 + 6 = 10 <= CAP
        let pps6 = vec![0x68u8, 1, 2, 3, 4, 5]; // framed 4 + 6 = 10 <= CAP
        let mut d = H264Depacketizer::new(H264DepayConfig {
            max_au_bytes: CAP,
            initial_parameter_sets: vec![sps6, pps6],
            ..H264DepayConfig::default()
        });
        // Injection 10 + 10 = 20, plus IDR au_buf 6 = 26 > CAP.
        d.feed(&hdr(1, 1000, true), &[0x65, 0xAA]);
        assert!(
            d.next_au().is_none(),
            "combined over-cap injection AU dropped"
        );
        assert_eq!(d.stats().aus_dropped_oversize, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// Single-NALU AU that exceeds the cap: `aus_dropped_oversize` ticks and
    /// the AU is dropped. Verifies the single-NALU (non-FU-A) path.
    #[test]
    fn oversize_single_nalu_au_is_dropped() {
        const CAP: usize = 8; // only 8 bytes before oversize
        let mut d = depay_capped(CAP);

        // Push a clean small NALU to start filling au_buf (4+1 = 5 bytes).
        d.feed(&hdr(1, 1000, false), &[0x41, 0x01]);
        assert_eq!(d.stats().aus_dropped_oversize, 0);

        // Push another NALU at the same timestamp — this will push au_buf over 8.
        // 5 (current) + 4 (start code) + 2 (nalu) = 11 bytes > 8 → oversize.
        d.feed(&hdr(2, 1000, true), &[0x41, 0x02]); // marker closes AU

        assert!(d.next_au().is_none(), "oversize AU must be dropped");
        let stats = d.stats();
        assert_eq!(stats.aus_dropped_oversize, 1);
        assert_eq!(stats.aus_dropped, 1);
    }

    // The cap is compared before anything is copied; these pin that the
    // comparison is the one made after the copy before: a unit that fills the
    // cap exactly is kept, one byte over is dropped.

    #[test]
    fn a_nal_that_fits_the_cap_exactly_is_kept() {
        let nal = [0x41, 0x01, 0x02];
        let mut d = depay_capped(4 + nal.len());
        d.feed(&hdr(1, 1000, true), &nal);
        assert_eq!(d.next_au().unwrap().annexb, [0, 0, 0, 1, 0x41, 0x01, 0x02]);
        assert_eq!(d.stats().aus_dropped_oversize, 0);

        let mut d = depay_capped(4 + nal.len() - 1);
        d.feed(&hdr(1, 1000, true), &nal);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().aus_dropped_oversize, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    #[test]
    fn a_stap_a_unit_that_fits_the_cap_exactly_is_kept() {
        // Two units of 2 and 3 bytes: 4 + 2 + 4 + 3 = 13 bytes of Annex B.
        let stap = [0x78, 0, 2, 0x41, 0x01, 0, 3, 0x41, 0x02, 0x03];
        let mut d = depay_capped(13);
        d.feed(&hdr(1, 1000, true), &stap);
        assert_eq!(d.next_au().unwrap().annexb.len(), 13);

        let mut d = depay_capped(12);
        d.feed(&hdr(1, 1000, true), &stap);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().aus_dropped_oversize, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    #[test]
    fn an_fu_start_that_fits_the_cap_exactly_is_kept() {
        // The rebuilt header and four fragment bytes: 5 bytes held.
        let start = fua(3, true, false, 1, &[0xAA; 4]);
        let mut d = depay_capped(5);
        d.feed(&hdr(1, 1000, false), &start);
        assert_eq!(d.stats().aus_dropped_oversize, 0);

        let mut d = depay_capped(4);
        d.feed(&hdr(1, 1000, false), &start);
        assert_eq!(d.stats().aus_dropped_oversize, 1);
    }

    #[test]
    fn an_fu_continuation_that_fits_the_cap_exactly_is_kept() {
        // 5 bytes held after the start, 8 after the continuation.
        let start = fua(3, true, false, 1, &[0xAA; 4]);
        let cont = fua(3, false, false, 1, &[0xBB; 3]);
        let mut d = depay_capped(8);
        d.feed(&hdr(1, 1000, false), &start);
        d.feed(&hdr(2, 1000, false), &cont);
        assert_eq!(d.stats().aus_dropped_oversize, 0);

        let mut d = depay_capped(7);
        d.feed(&hdr(1, 1000, false), &start);
        d.feed(&hdr(2, 1000, false), &cont);
        assert_eq!(d.stats().aus_dropped_oversize, 1);
    }

    #[test]
    fn a_reassembled_nal_that_fits_the_cap_exactly_is_kept() {
        // The whole unit is 1 + 4 + 3 = 8 bytes; its Annex B form is 12.
        let start = fua(3, true, false, 1, &[0xAA; 4]);
        let end = fua(3, false, true, 1, &[0xBB; 3]);
        let mut d = depay_capped(12);
        d.feed(&hdr(1, 1000, false), &start);
        d.feed(&hdr(2, 1000, true), &end);
        assert_eq!(d.next_au().unwrap().annexb.len(), 12);

        let mut d = depay_capped(11);
        d.feed(&hdr(1, 1000, false), &start);
        d.feed(&hdr(2, 1000, true), &end);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().aus_dropped_oversize, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// A parameter set that fits the cap alone is cached even when the access
    /// unit it arrives in is dropped for size: a camera's parameter-set update
    /// must not be lost with the oversize picture it rides in. That holds for
    /// a set sent whole: one in fragments that a fragment takes past the cap
    /// is lost with its access unit.
    #[test]
    fn a_parameter_set_that_overflows_its_access_unit_still_updates_the_cache() {
        const CAP: usize = 64 * 1024;
        let mut d = H264Depacketizer::new(H264DepayConfig {
            max_au_bytes: CAP,
            ..H264DepayConfig::default() // BeforeIdr injection is the default
        });
        let slice = vec![0x41u8; 60 * 1024];
        let mut sps = vec![0x67u8, 0x42, 0x00, 0x1E, 0xF4]; // seq_parameter_set_id 0
        sps.resize(6 * 1024, 0x11);
        d.feed(&hdr(1, 1000, false), &slice);
        d.feed(&hdr(2, 1000, true), &sps); // fits the cap alone, overflows the AU
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().aus_dropped_oversize, 1);
        assert_eq!(d.stats().parameter_set_updates, 1);

        d.feed(&hdr(3, 4003, true), &[0x65, 0xAA]); // bare IDR
        let au = d.next_au().expect("the IDR is emitted");
        let mut want = vec![0, 0, 0, 1];
        want.extend(&sps);
        want.extend([0, 0, 0, 1, 0x65, 0xAA]);
        assert_eq!(au.annexb, want);
    }
}
