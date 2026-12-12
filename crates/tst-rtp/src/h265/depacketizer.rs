//! RFC 7798 H.265 RTP depacketizer: the shared state machine
//! (`crate::depay`, the same rules as the H.264 depacketizer) with RFC
//! 7798's payload-header rules — single NAL unit packets (types 0–47),
//! aggregation packets (48) and fragmentation units (49). PACI packets
//! (50) poison the access unit; types 51–63 are ignored. The same classes
//! apply to each unit inside an aggregation packet and to the unit a
//! fragmentation unit's fragments rebuild (a nested aggregation packet or
//! fragmentation unit poisons the access unit, as does an aggregation unit
//! shorter than its two-byte header), and every fragment of one unit must
//! name the type its start fragment named; a fragment without data poisons
//! the access unit (§4.4.3). Assumes `sprop-max-don-diff` = 0
//! (no DONL fields), the default.

use tst_core::codec::VideoCodec;

use crate::depay::core::{Core, Format, Payload};
use crate::depay::{AccessUnit, DepayConfig, DepayStats};
use crate::packet::RtpHeader;

/// RFC 7798 payload-header rules.
pub(crate) struct H265;

impl Format for H265 {
    const CODEC: VideoCodec = VideoCodec::H265;
    const AGG_PREFIX_LEN: usize = 2; // AP payload header
    const FU_PREFIX_LEN: usize = 3; // payload header + FU header
    const EMPTY_FRAGMENT_ALLOWED: bool = false; // §4.4.3
    const WHOLE_NAL_IN_ONE_FRAGMENT: bool = false; // §4.4.3
    const ZERO_PADDING_AFTER_AGGREGATION: bool = false;

    fn classify(payload: &[u8]) -> Payload {
        if payload.len() < 2 {
            // A payload header is two bytes; anything shorter is malformed.
            return Payload::Poison;
        }
        match (payload[0] >> 1) & 0x3F {
            0..=47 => Payload::Single,
            48 => Payload::Aggregation,
            49 => Payload::Fragment,
            50 => Payload::Poison,
            _ => Payload::Reserved,
        }
    }

    fn nal_type(nal: &[u8]) -> u8 {
        (nal[0] >> 1) & 0x3F
    }

    fn is_random_access(nal_type: u8) -> bool {
        // An IRAP picture a decoder can start at: BLA (16 to 18), IDR (19,
        // 20) and CRA (21); H.265 §3.73 and Table 7-1. An open-GOP encoder's
        // keyframes after the first are CRA pictures. Types 22 and 23 are
        // reserved.
        (16..=21).contains(&nal_type)
    }

    fn is_aud(nal_type: u8) -> bool {
        nal_type == 35
    }

    fn fu_nal_header(fu: &[u8]) -> Vec<u8> {
        // F and the LayerId high bit from the payload header, Type from the
        // FU header, byte 1 (LayerId low bits, TID) unchanged.
        vec![(fu[0] & 0x81) | ((fu[2] & 0x3F) << 1), fu[1]]
    }

    fn fu_type(fu: &[u8]) -> u8 {
        fu[2] & 0x3F
    }
}

/// RFC 7798 H.265 RTP depacketizer. Same contract as
/// [`crate::h264::H264Depacketizer`]: [`feed`](Self::feed) every packet in
/// arrival order, drain [`next_au`](Self::next_au); never panics on any
/// input.
///
/// The cached VPS, SPS and PPS are injected, and
/// [`key_frame`](AccessUnit::key_frame) is set, at every random-access
/// picture: BLA, IDR and CRA (NAL types 16 to 21).
pub struct H265Depacketizer {
    core: Core<H265>,
}

impl H265Depacketizer {
    /// Construct a depacketizer.
    pub fn new(config: DepayConfig) -> Self {
        Self {
            core: Core::new(config),
        }
    }

    /// Feed one RTP packet.
    pub fn feed(&mut self, header: &RtpHeader, payload: &[u8]) {
        self.core.feed(header, payload);
    }

    /// The next completed access unit, if any.
    pub fn next_au(&mut self) -> Option<AccessUnit> {
        self.core.next_au()
    }

    /// Complete any open access unit and return it. Drain
    /// [`Self::next_au`] first.
    pub fn flush(&mut self) -> Option<AccessUnit> {
        self.core.flush()
    }

    /// A snapshot of the counters.
    pub fn stats(&self) -> DepayStats {
        self.core.stats()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::depay::ParameterSetInjection;
    use crate::h265::packetizer::{MIN_MAX_PAYLOAD, packetize};
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn depacketize_after_packetize_is_the_access_unit(
            nals in proptest::collection::vec((0u8..=47, proptest::collection::vec(any::<u8>(), 0..3000)), 1..8),
            max_payload in MIN_MAX_PAYLOAD..1500usize,
            ssrc in any::<u32>(),
        ) {
            // F = 0, LayerId 0, TID 1.
            let nals: Vec<Vec<u8>> = nals.into_iter().map(|(t, body)| { let mut n = vec![t << 1, 0x01]; n.extend(body); n }).collect();
            let chunks = packetize(nals.iter().map(Vec::as_slice), max_payload);
            let mut d = H265Depacketizer::new(DepayConfig {
                parameter_set_injection: ParameterSetInjection::None,
                ..DepayConfig::default()
            });
            for (i, c) in chunks.iter().enumerate() {
                let mut h = RtpHeader::new(i as u16, 90_000, ssrc);
                h.marker = c.marker;
                d.feed(&h, &c.payload);
            }
            let au = d.next_au().expect("one access unit");
            let annexb: Vec<u8> = nals.iter().flat_map(|n| [0u8, 0, 0, 1].into_iter().chain(n.iter().copied())).collect();
            prop_assert_eq!(&au.annexb, &annexb);
            prop_assert_eq!(au.key_frame, nals.iter().any(|n| matches!(n[0] >> 1, 16..=21)));
            prop_assert!(d.next_au().is_none());
        }
    }

    fn hdr(seq: u16, marker: bool) -> RtpHeader {
        let mut h = RtpHeader::new(seq, 3000, 1);
        h.marker = marker;
        h
    }

    #[test]
    fn an_aggregation_packet_unpacks_its_units_in_order() {
        // AP header (type 48), then [size][VPS][size][IDR].
        let ap = [
            0x60, 0x01, 0x00, 0x03, 0x40, 0x01, 0xAA, 0x00, 0x03, 0x26, 0x01, 0xBB,
        ];
        let mut d = H265Depacketizer::new(DepayConfig {
            parameter_set_injection: ParameterSetInjection::None,
            ..DepayConfig::default()
        });
        d.feed(&hdr(1, true), &ap);
        let au = d.next_au().unwrap();
        assert_eq!(
            au.annexb,
            vec![0, 0, 0, 1, 0x40, 0x01, 0xAA, 0, 0, 0, 1, 0x26, 0x01, 0xBB]
        );
        assert!(au.key_frame);
    }

    fn plain() -> H265Depacketizer {
        H265Depacketizer::new(DepayConfig {
            parameter_set_injection: ParameterSetInjection::None,
            ..DepayConfig::default()
        })
    }

    /// One fragmentation unit packet: payload header (type 49, LayerId 0,
    /// the given TID), FU header (S, E, the fragmented unit's type), data.
    fn fu(tid: u8, s: bool, e: bool, typ: u8, frag: &[u8]) -> Vec<u8> {
        let mut v = vec![49 << 1, tid, (u8::from(s) << 7) | (u8::from(e) << 6) | typ];
        v.extend_from_slice(frag);
        v
    }

    // ── The units inside aggregation packets and fragments ───────────────────

    /// RFC 7798 §4.4.3: "FuType MUST be equal to the field Type of the
    /// fragmented NAL unit", so every fragment of one unit names the same one.
    #[test]
    fn an_fu_continuation_with_another_type_poisons() {
        let mut d = plain();
        d.feed(&hdr(1, false), &fu(1, true, false, 19, &[0xAA]));
        d.feed(&hdr(2, true), &fu(1, false, true, 1, &[0xBB]));
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().nalus_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// A later fragment's LayerId and TID are not compared: the unit is
    /// joined under the start fragment's header.
    #[test]
    fn an_fu_continuation_with_another_tid_is_joined_under_the_start_header() {
        let mut d = plain();
        d.feed(&hdr(1, false), &fu(1, true, false, 19, &[0xAA]));
        d.feed(&hdr(2, true), &fu(2, false, true, 19, &[0xBB]));
        assert_eq!(
            d.next_au().unwrap().annexb,
            [0, 0, 0, 1, 0x26, 0x01, 0xAA, 0xBB]
        );
        assert_eq!(d.stats().nalus_discarded, 0);
    }

    /// RFC 7798 §4.4.3: "An FU payload MUST NOT be empty."
    #[test]
    fn an_empty_fu_fragment_poisons() {
        let mut d = plain();
        d.feed(&hdr(1, false), &fu(1, true, false, 1, &[0xAA]));
        d.feed(&hdr(2, false), &fu(1, false, false, 1, &[]));
        d.feed(&hdr(3, true), &fu(1, false, true, 1, &[0xBB]));
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().packets_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// RFC 7798 §4.4.3: "a fragmented NAL unit MUST NOT be transmitted in
    /// one FU". No H.265 sender is known to do it; it stays malformed.
    #[test]
    fn an_fu_with_start_and_end_set_is_malformed() {
        let mut d = plain();
        d.feed(&hdr(1, true), &fu(1, true, true, 19, &[0xAA]));
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().packets_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// A zero size field in an aggregation packet stays malformed, also
    /// ahead of zero bytes only.
    #[test]
    fn an_ap_with_a_zero_size_poisons() {
        let ap = [0x60, 0x01, 0, 3, 0x26, 0x01, 0xAA, 0, 0, 0, 0];
        let mut d = plain();
        d.feed(&hdr(1, true), &ap);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().packets_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// RFC 7798 §4.4.3: aggregation packets are not fragmented.
    #[test]
    fn an_fu_rebuilding_an_ap_poisons() {
        let mut d = plain();
        d.feed(&hdr(1, false), &fu(1, true, false, 48, &[0xAA]));
        d.feed(&hdr(2, true), &fu(1, false, true, 48, &[0xBB]));
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().packets_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// An aggregation unit is a NAL unit with its two-byte header.
    #[test]
    fn a_one_byte_ap_child_poisons() {
        let ap = [0x60, 0x01, 0, 1, 0x26, 0, 3, 0x26, 0x01, 0xAA];
        let mut d = plain();
        d.feed(&hdr(1, true), &ap);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().packets_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    /// RFC 7798 §4.4.2: an aggregation packet carries no fragmentation unit.
    #[test]
    fn an_ap_carrying_an_fu_poisons() {
        let ap = [0x60, 0x01, 0, 3, 0x62, 0x01, 0xAA, 0, 3, 0x26, 0x01, 0xAA];
        let mut d = plain();
        d.feed(&hdr(1, true), &ap);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().packets_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 1);
    }

    #[test]
    fn a_reserved_type_inside_an_ap_is_ignored() {
        let ap = [0x60, 0x01, 0, 3, 0x7E, 0x01, 0xAA, 0, 3, 0x26, 0x01, 0xAA]; // type 63, then an IDR
        let mut d = plain();
        d.feed(&hdr(1, true), &ap);
        assert_eq!(d.next_au().unwrap().annexb, [0, 0, 0, 1, 0x26, 0x01, 0xAA]);
        assert_eq!(d.stats().nalus_discarded, 1);
        assert_eq!(d.stats().aus_dropped, 0);
    }

    #[test]
    fn paci_poisons_and_short_payloads_are_discarded() {
        let mut d = H265Depacketizer::new(DepayConfig::default());
        d.feed(&hdr(1, false), &[0x64, 0x01, 0x00]); // type 50, PACI
        d.feed(&hdr(2, true), &[0x26, 0x01, 0xCC]);
        assert!(d.next_au().is_none());
        assert_eq!(d.stats().aus_dropped, 1);
        d.feed(&hdr(3, true), &[0x26]); // 1-byte payload
        assert_eq!(d.stats().packets_discarded, 2);
    }

    /// A VPS and a PPS of id 0, and an SPS of id 0 whose
    /// `profile_tier_level` is all there (twelve bytes for one sub-layer),
    /// so that its id can be read.
    const VPS: &[u8] = &[0x40, 0x01, 0x0C];
    const SPS: &[u8] = &[
        0x42, 0x01, 0x01, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11,
        0xA0,
    ];
    const PPS0: &[u8] = &[0x44, 0x01, 0xC1];
    /// A PPS of id 1.
    const PPS1: &[u8] = &[0x44, 0x01, 0x58];
    const AUD: &[u8] = &[0x46, 0x01, 0x50];
    const IDR: &[u8] = &[0x26, 0x01, 0xDD];

    fn annexb(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|n| [&[0u8, 0, 0, 1][..], n].concat())
            .collect()
    }

    #[test]
    fn cached_vps_sps_pps_are_injected_before_an_idr_in_that_order() {
        let mut d = H265Depacketizer::new(DepayConfig {
            initial_parameter_sets: vec![PPS0.into(), SPS.into(), VPS.into()],
            ..DepayConfig::default()
        });
        d.feed(&hdr(1, true), IDR);
        assert_eq!(d.next_au().unwrap().annexb, annexb(&[VPS, SPS, PPS0, IDR]));
    }

    /// H.265 §7.4.2.4.4: an access unit delimiter, when present, is the
    /// first NAL unit of its access unit. Real encoder parameter sets.
    #[test]
    fn h265_injection_goes_after_a_leading_aud_in_vps_sps_pps_order() {
        let real = |header: [u8; 2], body: &[u8]| [&header[..], body].concat();
        let vps = real(
            [0x40, 0x01],
            include_bytes!("../../../tst-core/tests/fixtures/codec/h265/h265_1080p_main40_vps.bin"),
        );
        let sps = real(
            [0x42, 0x01],
            include_bytes!("../../../tst-core/tests/fixtures/codec/h265/h265_1080p_main40_sps.bin"),
        );
        let pps = real(
            [0x44, 0x01],
            include_bytes!("../../../tst-core/tests/fixtures/codec/h265/h265_1080p_main40_pps.bin"),
        );
        let mut d = H265Depacketizer::new(DepayConfig {
            initial_parameter_sets: vec![pps.clone(), vps.clone(), sps.clone()],
            ..DepayConfig::default()
        });
        d.feed(&hdr(1, false), AUD);
        d.feed(&hdr(2, true), IDR);
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[AUD, &vps, &sps, &pps, IDR])
        );
    }

    /// An injected PPS is written after the VPS and SPS the access unit
    /// carries itself (a PPS is read against the SPS it names).
    #[test]
    fn an_injected_h265_pps_goes_after_the_access_units_own_vps_and_sps() {
        let mut d = H265Depacketizer::new(DepayConfig {
            initial_parameter_sets: vec![VPS.into(), SPS.into(), PPS0.into(), PPS1.into()],
            ..DepayConfig::default()
        });
        for (seq, nal) in [VPS, SPS, PPS0].into_iter().enumerate() {
            d.feed(&hdr(seq as u16, false), nal);
        }
        d.feed(&hdr(3, true), IDR);
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[VPS, SPS, PPS1, PPS0, IDR])
        );
    }

    /// An injected SPS is written after the access unit's own VPS.
    #[test]
    fn an_injected_h265_sps_goes_after_the_access_units_own_vps() {
        let mut d = H265Depacketizer::new(DepayConfig {
            initial_parameter_sets: vec![VPS.into(), SPS.into(), PPS0.into()],
            ..DepayConfig::default()
        });
        d.feed(&hdr(1, false), AUD);
        d.feed(&hdr(2, false), VPS);
        d.feed(&hdr(3, true), IDR);
        assert_eq!(
            d.next_au().unwrap().annexb,
            annexb(&[AUD, VPS, SPS, PPS0, IDR])
        );
    }

    // ── Random-access pictures ───────────────────────────────────────────────

    /// The access unit of one slice of `nal_type`, from a depacketizer that
    /// was given a VPS, an SPS and a PPS.
    fn one_picture(nal_type: u8) -> (AccessUnit, [u8; 3]) {
        let slice = [nal_type << 1, 0x01, 0xDD];
        let mut d = H265Depacketizer::new(DepayConfig {
            initial_parameter_sets: vec![VPS.into(), SPS.into(), PPS0.into()],
            ..DepayConfig::default()
        });
        d.feed(&hdr(1, true), &slice);
        (d.next_au().unwrap(), slice)
    }

    /// H.265 §3.73 and Table 7-1: the slices of an IRAP picture have a
    /// nal_unit_type from BLA_W_LP (16) on; a CRA picture (21) is where an
    /// open-GOP encoder lets a decoder start, and a decoder that starts
    /// there needs the parameter sets.
    #[test]
    fn an_h265_cra_gets_the_cached_sets_and_is_a_key_frame() {
        let (au, cra) = one_picture(21);
        assert_eq!(au.annexb, annexb(&[VPS, SPS, PPS0, &cra]));
        assert!(au.key_frame);
    }

    #[test]
    fn an_h265_bla_gets_the_cached_sets() {
        for bla in 16..=18 {
            let (au, slice) = one_picture(bla);
            assert_eq!(au.annexb, annexb(&[VPS, SPS, PPS0, &slice]), "type {bla}");
            assert!(au.key_frame, "type {bla}");
        }
    }

    #[test]
    fn an_h265_idr_still_gets_the_cached_sets() {
        for idr in [19, 20] {
            let (au, slice) = one_picture(idr);
            assert_eq!(au.annexb, annexb(&[VPS, SPS, PPS0, &slice]), "type {idr}");
            assert!(au.key_frame, "type {idr}");
        }
    }

    /// Trailing and leading pictures get nothing, and neither do the two
    /// reserved IRAP types (22, 23).
    #[test]
    fn an_h265_trail_picture_gets_nothing() {
        for other in [0, 1, 8, 9, 15, 22, 23, 31] {
            let (au, slice) = one_picture(other);
            assert_eq!(au.annexb, annexb(&[&slice]), "type {other}");
            assert!(!au.key_frame, "type {other}");
        }
    }

    /// A peer that announces far more parameter-set bytes than a stream
    /// uses (four PPS of 30 000 bytes) grows each bare key frame by at most
    /// the budget and a start code per set: the sets are kept in the order
    /// given until the budget is used.
    #[test]
    fn a_large_announced_h265_list_grows_a_bare_key_frame_by_at_most_the_budget() {
        // The bytes the parameter sets in effect may hold, as the docs state
        // them.
        const BUDGET: usize = 64 * 1024;
        const PPS_LEN: usize = 30_000;
        // pps_pic_parameter_set_id 0 to 3: ue(v) and a stop bit in one byte.
        let pps: Vec<Vec<u8>> = [0xC0, 0x50, 0x70, 0x24]
            .into_iter()
            .map(|id_byte| {
                let mut nal = vec![0x44, 0x01, id_byte];
                nal.resize(PPS_LEN, 0xAA);
                nal
            })
            .collect();
        let mut announced = vec![VPS.to_vec(), SPS.to_vec()];
        announced.extend(pps.iter().cloned());
        let mut d = H265Depacketizer::new(DepayConfig {
            initial_parameter_sets: announced,
            ..DepayConfig::default()
        });
        let kept = (BUDGET - VPS.len() - SPS.len()) / PPS_LEN;
        let mut expected: Vec<&[u8]> = vec![VPS, SPS];
        expected.extend(pps[..kept].iter().map(Vec::as_slice));
        expected.push(IDR);
        for seq in 1..=3 {
            d.feed(&hdr(seq, true), IDR);
            let au = d.next_au().expect("the key frame");
            let growth = au.annexb.len() - annexb(&[IDR]).len();
            assert!(
                growth <= BUDGET + 4 * (kept + 2),
                "a bare key frame of {} bytes",
                au.annexb.len()
            );
            assert_eq!(au.annexb, annexb(&expected));
        }
    }

    /// An SPS of id 0, `len` bytes long, whose `profile_tier_level`
    /// describes six sub-layers: its id comes only after 90 bytes.
    fn sps_of_six_sub_layers(len: usize) -> Vec<u8> {
        let mut nal = vec![0x42, 0x01, 0x0D]; // six sub-layers, nesting on
        nal.extend([0x11; 12]); // the general profile and level
        nal.extend([0xFF, 0xF0]); // each sub-layer's profile and level present
        nal.extend([0x11; 6 * 12]); // the sub-layers' profiles and levels
        nal.push(0xA0); // sps_seq_parameter_set_id 0
        nal.resize(len, 0x11);
        nal
    }

    /// A body over `max_au_bytes` that comes in fragments takes its id out
    /// of effect when a fragment takes it past the cap, also when the id is
    /// read only with the bytes of the fragment that does: the body sent
    /// in-band before it is not injected.
    #[test]
    fn a_fragmented_h265_body_over_max_au_bytes_takes_its_id_out_of_effect() {
        let replacement = sps_of_six_sub_layers(300);
        // The first fragment alone takes the unit past the cap, or the end
        // does, behind a first fragment too short to show the id.
        for first in [250, 10] {
            let mut d = H265Depacketizer::new(DepayConfig {
                initial_parameter_sets: vec![VPS.into(), SPS.into(), PPS0.into()],
                max_au_bytes: 200,
                ..DepayConfig::default()
            });
            let mut in_band = SPS.to_vec();
            *in_band.last_mut().unwrap() = 0xB0; // id 0, another body
            d.feed(&hdr(1, true), &in_band);
            d.next_au().unwrap();
            let (head, tail) = replacement[2..].split_at(first);
            d.feed(&hdr(2, false), &fu(1, true, false, 33, head));
            d.feed(&hdr(3, true), &fu(1, false, true, 33, tail));
            assert!(d.next_au().is_none(), "the set's own unit is over the cap");
            d.feed(&hdr(4, true), IDR);
            assert_eq!(
                d.next_au().unwrap().annexb,
                annexb(&[VPS, PPS0, IDR]),
                "a first fragment of {first} bytes"
            );
        }
    }

    /// The SPS whose id is read last among conformant sets, `len` bytes long:
    /// six sub-layers whose profile and level bytes are all zero and id 15,
    /// so that its id ends at its 131st byte. Its two runs of zero bytes, 6
    /// and 36 pairs, carry an emulation-prevention byte after 5 of the 6 and
    /// 35 of the 36 pairs, where a conformant stream needs one.
    fn sps_with_the_furthest_id(len: usize) -> Vec<u8> {
        // `n` zero bytes, escaped, behind a byte that is not zero.
        let zeros = |n: usize| {
            let mut v = vec![0, 0];
            for _ in 1..n / 2 {
                v.extend([3, 0, 0]);
            }
            v
        };
        let mut nal = vec![0x42, 0x01, 0x0D]; // six sub-layers, nesting on
        nal.extend(zeros(12)); // the general profile and level
        nal.extend([0xFF, 0xF0]); // each sub-layer's profile and level present
        nal.extend(zeros(6 * 12)); // the sub-layers' profiles and levels
        nal.extend([0x08, 0x40]); // sps_seq_parameter_set_id 15
        nal.resize(len, 0x11);
        nal
    }

    /// The window a dropped fragment's id is read from holds the id read last
    /// among conformant sets.
    #[test]
    fn the_furthest_h265_sps_id_is_read_at_a_fragment_drop() {
        use tst_core::codec::parameter_set_cache::{
            ParameterSetKey, ParameterSetKind, parameter_set_key,
        };

        let replacement = sps_with_the_furthest_id(300);
        let key = |n: usize| parameter_set_key(VideoCodec::H265, &replacement[..n]);
        assert_eq!(
            key(131),
            Some(ParameterSetKey::new(ParameterSetKind::Sps, 15))
        );
        assert_eq!(key(130), None);
        // An SPS of id 15 with one sub-layer.
        let sps15 = [&SPS[..15], &[0x08, 0x40]].concat();
        for first in [250, 10] {
            let mut d = H265Depacketizer::new(DepayConfig {
                initial_parameter_sets: vec![VPS.into(), sps15.clone(), PPS0.into()],
                max_au_bytes: 200,
                ..DepayConfig::default()
            });
            let (head, tail) = replacement[2..].split_at(first);
            d.feed(&hdr(1, false), &fu(1, true, false, 33, head));
            d.feed(&hdr(2, true), &fu(1, false, true, 33, tail));
            assert!(d.next_au().is_none(), "the set's own unit is over the cap");
            d.feed(&hdr(3, true), IDR);
            assert_eq!(
                d.next_au().unwrap().annexb,
                annexb(&[VPS, PPS0, IDR]),
                "a first fragment of {first} bytes"
            );
        }
    }
}
