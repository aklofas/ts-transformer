//! H.264 / H.265 parameter sets kept by kind and id, inside a byte budget.
//!
//! **Stability: Provisional** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
//!
//! An encoder may keep several parameter sets of one kind live at once
//! (two PPS ids, say), and a picture names the ones it uses by id. A cache
//! that keeps one set per kind injects the wrong set, or none, before a
//! random-access picture. [`ParameterSetCache`] keeps every set it is given
//! under its [`ParameterSetKey`] (kind and id), for a consumer that must
//! hand a decoder the sets a picture needs: an RTP depacketizer injecting
//! them before a random-access picture, a WebRTC mount sending them with a
//! keyframe.
//!
//! [`parameter_set_key`] reads only a set's id, never the rest of it: a
//! set the typed parsers in [`crate::codec::h264`] or [`crate::codec::h265`]
//! cannot read still gets its key. A set whose id cannot be read (cut short,
//! out of the standard's range, or an H.265 set of a layer above the base
//! layer) has no key; the cache does not keep it, and a caller passes it on
//! as it came.
//!
//! The cache holds at most the byte budget its caller gives it, counted as
//! NAL bytes (header included, no start codes); an insert that would go
//! over it is refused and leaves the cache as it was.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::codec::VideoCodec;
use crate::codec::bitreader::BitReader;
use crate::codec::h265::profile_tier_level;
use crate::codec::nal::nal_unit_type;

/// The kind of a parameter set. The derived order is decoding order: VPS,
/// SPS, PPS.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ParameterSetKind {
    /// Video parameter set (H.265 NAL type 32).
    Vps,
    /// Sequence parameter set (H.264 NAL type 7, H.265 NAL type 33).
    Sps,
    /// Picture parameter set (H.264 NAL type 8, H.265 NAL type 34).
    Pps,
}

/// A parameter set's kind and id. The derived order is decoding order:
/// by kind, then by ascending id.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParameterSetKey {
    /// The kind of the set.
    pub kind: ParameterSetKind,
    /// The set's id: `seq_parameter_set_id` / `pic_parameter_set_id`
    /// (H.264), `vps_video_parameter_set_id` / `sps_seq_parameter_set_id` /
    /// `pps_pic_parameter_set_id` (H.265).
    pub id: u8,
}

impl ParameterSetKey {
    /// The key of the set of `kind` with id `id`.
    pub const fn new(kind: ParameterSetKind, id: u8) -> Self {
        Self { kind, id }
    }
}

fn kind_of(codec: VideoCodec, nal: &[u8]) -> Option<ParameterSetKind> {
    match (codec, nal_unit_type(codec, nal)?) {
        (VideoCodec::H265, 32) => Some(ParameterSetKind::Vps),
        (VideoCodec::H264, 7) | (VideoCodec::H265, 33) => Some(ParameterSetKind::Sps),
        (VideoCodec::H264, 8) | (VideoCodec::H265, 34) => Some(ParameterSetKind::Pps),
        _ => None,
    }
}

/// The key of the parameter set `nal` (the NAL unit with its header, no
/// start code), read from its id field without parsing the rest.
///
/// - H.264 SPS: the id follows `profile_idc`, the constraint flags and
///   `level_idc` (§7.3.2.1.1), 0 to 31 (§7.4.2.1.1). PPS: the id comes
///   first (§7.3.2.2), 0 to 255 (§7.4.2.2).
/// - H.265 VPS: the first four bits (§7.3.2.1). SPS: the id follows the
///   VPS id, `sps_max_sub_layers_minus1` (0 to 6), the nesting flag and
///   `profile_tier_level()` (§7.3.2.2.1), 0 to 15 (§7.4.3.2.1). PPS: the
///   id comes first (§7.3.2.3.1), 0 to 63 (§7.4.3.3.1). A set whose
///   `nuh_layer_id` is not 0 has no key (a layer above the base layer has
///   its own sets).
///
/// Emulation-prevention bytes are skipped. `None` for any other NAL type,
/// for H.266 and AV1, and when the id cannot be read or is out of range.
pub fn parameter_set_key(codec: VideoCodec, nal: &[u8]) -> Option<ParameterSetKey> {
    let kind = kind_of(codec, nal)?;
    let (id, max) = match codec {
        VideoCodec::H264 => {
            let mut br = BitReader::new(nal.get(1..)?);
            match kind {
                ParameterSetKind::Sps => {
                    br.skip(24).ok()?;
                    (br.read_ue().ok()?, 31)
                }
                ParameterSetKind::Pps => (br.read_ue().ok()?, 255),
                ParameterSetKind::Vps => return None,
            }
        }
        VideoCodec::H265 => {
            let nuh_layer_id = ((nal.first()? & 0x01) << 5) | (nal.get(1)? >> 3);
            if nuh_layer_id != 0 {
                return None;
            }
            let mut br = BitReader::new(nal.get(2..)?);
            match kind {
                ParameterSetKind::Vps => (br.read_u(4).ok()?, 15),
                ParameterSetKind::Sps => {
                    br.skip(4).ok()?;
                    let max_sub_layers_minus1 = br.read_u(3).ok()?;
                    if max_sub_layers_minus1 > 6 {
                        return None;
                    }
                    br.skip(1).ok()?;
                    let _ = profile_tier_level::parse(&mut br, max_sub_layers_minus1 as u8).ok()?;
                    (br.read_ue().ok()?, 15)
                }
                ParameterSetKind::Pps => (br.read_ue().ok()?, 63),
            }
        }
        VideoCodec::H266 | VideoCodec::Av1 => return None,
    };
    if id > max {
        return None;
    }
    Some(ParameterSetKey::new(kind, id as u8))
}

/// What [`ParameterSetCache::insert`] did with a NAL unit.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheInsert {
    /// A set under a key the cache did not hold: kept.
    Added,
    /// A new body for a key the cache held: kept in place of the old one.
    Replaced,
    /// The same bytes the cache already held under that key.
    Unchanged,
    /// The NAL unit is no parameter set.
    NotParameterSet,
    /// A parameter set with no key ([`parameter_set_key`] answers `None`):
    /// not kept.
    Unparseable,
    /// Keeping the set would take the cache over its byte budget: not kept,
    /// and the cache is as it was.
    OverBudget,
}

/// Parameter sets of one codec by kind and id, inside a byte budget.
///
/// Holds one body per [`ParameterSetKey`]; iteration is in decoding order
/// (VPS, SPS, PPS, each kind by ascending id). The budget counts NAL bytes
/// (header included, no start codes); the caller chooses it (an RTP
/// depacketizer uses its access-unit cap).
#[derive(Debug, Clone)]
pub struct ParameterSetCache {
    codec: VideoCodec,
    max_bytes: usize,
    retained: usize,
    sets: BTreeMap<ParameterSetKey, Vec<u8>>,
    latest_sps: Option<ParameterSetKey>,
}

impl ParameterSetCache {
    /// An empty cache for `codec` that holds at most `max_bytes` bytes.
    pub fn new(codec: VideoCodec, max_bytes: usize) -> Self {
        Self {
            codec,
            max_bytes,
            retained: 0,
            sets: BTreeMap::new(),
            latest_sps: None,
        }
    }

    /// Offers `nal` (the NAL unit with its header, no start code) to the
    /// cache: a parameter set with a key is kept under it unless that would
    /// take the cache over its budget. A kept SPS becomes the
    /// [`latest_sps`](Self::latest_sps).
    pub fn insert(&mut self, nal: &[u8]) -> CacheInsert {
        if kind_of(self.codec, nal).is_none() {
            return CacheInsert::NotParameterSet;
        }
        let Some(key) = parameter_set_key(self.codec, nal) else {
            return CacheInsert::Unparseable;
        };
        let held = self.sets.get(&key).map(Vec::as_slice);
        if held == Some(nal) {
            return CacheInsert::Unchanged;
        }
        let retained = self.retained - held.map_or(0, <[u8]>::len) + nal.len();
        if retained > self.max_bytes {
            return CacheInsert::OverBudget;
        }
        let replaced = self.sets.insert(key, nal.to_vec()).is_some();
        self.retained = retained;
        if key.kind == ParameterSetKind::Sps {
            self.latest_sps = Some(key);
        }
        if replaced {
            CacheInsert::Replaced
        } else {
            CacheInsert::Added
        }
    }

    /// The set held under `key`.
    pub fn get(&self, key: ParameterSetKey) -> Option<&[u8]> {
        self.sets.get(&key).map(Vec::as_slice)
    }

    /// The keys held, in decoding order.
    pub fn keys(&self) -> impl Iterator<Item = ParameterSetKey> + '_ {
        self.sets.keys().copied()
    }

    /// The sets held, in decoding order.
    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        self.sets.values().map(Vec::as_slice)
    }

    /// At least one SPS and one PPS, and for H.265 one VPS.
    pub fn is_complete(&self) -> bool {
        let has = |kind| self.sets.keys().any(|key| key.kind == kind);
        has(ParameterSetKind::Sps)
            && has(ParameterSetKind::Pps)
            && (self.codec != VideoCodec::H265 || has(ParameterSetKind::Vps))
    }

    /// The SPS kept last (added or replaced).
    pub fn latest_sps(&self) -> Option<&[u8]> {
        self.latest_sps.and_then(|key| self.get(key))
    }

    /// The bytes held, counted against the budget.
    pub fn retained_bytes(&self) -> usize {
        self.retained
    }

    /// The number of sets held.
    pub fn len(&self) -> usize {
        self.sets.len()
    }

    /// No set held.
    pub fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_prelude::*;

    // H.264 §7.3.2.1.1: seq_parameter_set_id ue(v) follows profile_idc, the
    // constraint flags and level_idc. §7.3.2.2: pic_parameter_set_id ue(v)
    // comes first.
    const SPS0: &[u8] = &[0x67, 0x42, 0x00, 0x1E, 0xF4]; // ue '1' → id 0
    const SPS1: &[u8] = &[0x67, 0x42, 0x00, 0x1E, 0x5F]; // ue '010' → id 1
    const PPS0: &[u8] = &[0x68, 0xCE, 0x38, 0x80]; // ue '1' → id 0
    const PPS1: &[u8] = &[0x68, 0x5E, 0x38, 0x80]; // ue '010' → id 1

    /// Twelve bytes of `profile_tier_level()` general fields (H.265 §7.3.3).
    const PTL: [u8; 12] = [0x11; 12];

    fn with_header(header: &[u8], body: &[u8]) -> Vec<u8> {
        [header, body].concat()
    }

    /// An H.265 SPS with `sps_max_sub_layers_minus1 = 0` and the given bytes
    /// after its profile_tier_level.
    fn h265_sps(after_ptl: &[u8]) -> Vec<u8> {
        let mut nal = vec![0x42, 0x01, 0x01];
        nal.extend(PTL);
        nal.extend(after_ptl);
        nal
    }

    fn key(kind: ParameterSetKind, id: u8) -> Option<ParameterSetKey> {
        Some(ParameterSetKey::new(kind, id))
    }

    #[test]
    fn h264_keys_come_from_the_id_fields() {
        use ParameterSetKind::*;
        assert_eq!(parameter_set_key(VideoCodec::H264, SPS0), key(Sps, 0));
        assert_eq!(parameter_set_key(VideoCodec::H264, SPS1), key(Sps, 1));
        assert_eq!(parameter_set_key(VideoCodec::H264, PPS0), key(Pps, 0));
        assert_eq!(parameter_set_key(VideoCodec::H264, PPS1), key(Pps, 1));
        // Stops after level_idc: no id to read.
        assert_eq!(
            parameter_set_key(VideoCodec::H264, &[0x67, 0x42, 0x00, 0x1E]),
            None
        );
        assert_eq!(parameter_set_key(VideoCodec::H264, &[0x67]), None);
        // An IDR slice is no parameter set.
        assert_eq!(parameter_set_key(VideoCodec::H264, &[0x65, 0x88]), None);
        // Real encoder output (header stripped in the fixtures).
        for (header, body) in [
            (
                0x67,
                &include_bytes!("../../tests/fixtures/codec/h264/h264_720p_main31_sps.bin")[..],
            ),
            (
                0x68,
                &include_bytes!("../../tests/fixtures/codec/h264/h264_720p_main31_pps.bin")[..],
            ),
            (
                0x67,
                &include_bytes!("../../tests/fixtures/codec/h264/h264_1080p_high40_bt709_sps.bin")
                    [..],
            ),
            (
                0x68,
                &include_bytes!("../../tests/fixtures/codec/h264/h264_1080p_high40_bt709_pps.bin")
                    [..],
            ),
        ] {
            let kind = if header == 0x67 { Sps } else { Pps };
            let nal = with_header(&[header], body);
            assert_eq!(parameter_set_key(VideoCodec::H264, &nal), key(kind, 0));
        }
    }

    #[test]
    fn h265_keys_read_past_profile_tier_level() {
        use ParameterSetKind::*;
        let vps = with_header(
            &[0x40, 0x01],
            include_bytes!("../../tests/fixtures/codec/h265/h265_1080p_main40_vps.bin"),
        );
        let sps = with_header(
            &[0x42, 0x01],
            include_bytes!("../../tests/fixtures/codec/h265/h265_1080p_main40_sps.bin"),
        );
        let pps = with_header(
            &[0x44, 0x01],
            include_bytes!("../../tests/fixtures/codec/h265/h265_1080p_main40_pps.bin"),
        );
        assert_eq!(parameter_set_key(VideoCodec::H265, &vps), key(Vps, 0));
        assert_eq!(parameter_set_key(VideoCodec::H265, &sps), key(Sps, 0));
        assert_eq!(parameter_set_key(VideoCodec::H265, &pps), key(Pps, 0));
        // H.265 §7.3.2.2.1 and §7.3.3 with sps_max_sub_layers_minus1 = 1
        // (payload byte 0x03): twelve general bytes, then the sub-layer
        // flags '01' and fourteen reserved bits (0x40 0x00), one sub-layer
        // level byte (0x11), then sps_seq_parameter_set_id ue '011' = 2.
        let mut one_sub_layer = vec![0x42, 0x01, 0x03];
        one_sub_layer.extend(PTL);
        one_sub_layer.extend([0x40, 0x00, 0x11, 0x60]);
        assert_eq!(
            parameter_set_key(VideoCodec::H265, &one_sub_layer),
            key(Sps, 2)
        );
        // The profile_tier_level is cut short.
        assert_eq!(
            parameter_set_key(VideoCodec::H265, &[0x42, 0x01, 0x01, 0x01]),
            None
        );
        // A one-byte NAL has a type but no whole header.
        assert_eq!(parameter_set_key(VideoCodec::H265, &[0x40]), None);
        // An IDR slice is no parameter set.
        assert_eq!(
            parameter_set_key(VideoCodec::H265, &[0x26, 0x01, 0xAF]),
            None
        );
    }

    /// The public SPS parser reads this fixture too; the key needs only the
    /// fields before the id.
    #[test]
    fn an_hdr_main10_sps_key_is_read() {
        let sps = with_header(
            &[0x42, 0x01],
            include_bytes!("../../tests/fixtures/codec/h265/h265_1080p_main10_50_pq_sps.bin"),
        );
        assert_eq!(
            parameter_set_key(VideoCodec::H265, &sps),
            key(ParameterSetKind::Sps, 0)
        );
    }

    #[test]
    fn an_id_behind_an_emulation_prevention_byte_is_read() {
        // The 03 after 00 00 is skipped, so the id is read from F4.
        assert_eq!(
            parameter_set_key(VideoCodec::H264, &[0x67, 0x42, 0x00, 0x00, 0x03, 0xF4]),
            key(ParameterSetKind::Sps, 0)
        );
    }

    #[test]
    fn ids_out_of_range_are_unparseable() {
        use ParameterSetKind::*;
        // Each pair: the largest id the standard allows, then one more.
        // H.264 §7.4.2.1.1: seq_parameter_set_id 0 to 31 (ue 31, ue 32).
        let h264_sps_31 = [0x67, 0x42, 0x00, 0x1E, 0x04, 0x00];
        let h264_sps_32 = [0x67, 0x42, 0x00, 0x1E, 0x04, 0x20];
        // H.264 §7.4.2.2: pic_parameter_set_id 0 to 255 (ue 255, ue 256).
        let h264_pps_255 = [0x68, 0x00, 0x80, 0x00];
        let h264_pps_256 = [0x68, 0x00, 0x80, 0x80];
        // H.265 §7.4.3.2.1: sps_seq_parameter_set_id 0 to 15 (ue 15, ue 16).
        let h265_sps_15 = h265_sps(&[0x08, 0x00]);
        let h265_sps_16 = h265_sps(&[0x08, 0x80]);
        // H.265 §7.4.3.3.1: pps_pic_parameter_set_id 0 to 63 (ue 63, ue 64).
        let h265_pps_63 = [0x44, 0x01, 0x02, 0x00];
        let h265_pps_64 = [0x44, 0x01, 0x02, 0x08];
        // H.265 §7.4.3.2.1: sps_max_sub_layers_minus1 0 to 6. With every
        // sub-layer flag 0 the 16 flag and reserved bits are 00 00 for 6 and
        // for 7; the id after them is ue '1' = 0.
        let mut h265_msl_6 = vec![0x42, 0x01, 0x0D];
        h265_msl_6.extend(PTL);
        h265_msl_6.extend([0x00, 0x00, 0x80]);
        let mut h265_msl_7 = h265_msl_6.clone();
        h265_msl_7[2] = 0x0F;

        assert_eq!(
            parameter_set_key(VideoCodec::H264, &h264_sps_31),
            key(Sps, 31)
        );
        assert_eq!(
            parameter_set_key(VideoCodec::H264, &h264_pps_255),
            key(Pps, 255)
        );
        assert_eq!(
            parameter_set_key(VideoCodec::H265, &h265_sps_15),
            key(Sps, 15)
        );
        assert_eq!(
            parameter_set_key(VideoCodec::H265, &h265_pps_63),
            key(Pps, 63)
        );
        assert_eq!(
            parameter_set_key(VideoCodec::H265, &h265_msl_6),
            key(Sps, 0)
        );
        for (codec, nal) in [
            (VideoCodec::H264, &h264_sps_32[..]),
            (VideoCodec::H264, &h264_pps_256[..]),
            (VideoCodec::H265, &h265_sps_16[..]),
            (VideoCodec::H265, &h265_pps_64[..]),
            (VideoCodec::H265, &h265_msl_7[..]),
        ] {
            assert_eq!(parameter_set_key(codec, nal), None, "{nal:02x?}");
            let mut cache = ParameterSetCache::new(codec, 1024);
            assert_eq!(cache.insert(nal), CacheInsert::Unparseable, "{nal:02x?}");
            assert!(cache.is_empty());
        }
    }

    /// A set of a layer above the base layer (MV-HEVC, SHVC) has its own
    /// id space and syntax: it has no key, and the cache does not keep it.
    #[test]
    fn an_h265_set_above_layer_zero_has_no_key() {
        // vps id 3 at nuh_layer_id 0, 1 and 32 (the layer id's high bit is
        // the last bit of the first header byte).
        assert_eq!(
            parameter_set_key(VideoCodec::H265, &[0x40, 0x01, 0x3C, 0x01]),
            key(ParameterSetKind::Vps, 3)
        );
        for nal in [[0x40, 0x09, 0x3C, 0x01], [0x41, 0x01, 0x3C, 0x01]] {
            assert_eq!(
                parameter_set_key(VideoCodec::H265, &nal),
                None,
                "{nal:02x?}"
            );
            let mut cache = ParameterSetCache::new(VideoCodec::H265, 1024);
            assert_eq!(cache.insert(&nal), CacheInsert::Unparseable);
            assert!(cache.is_empty());
        }
    }

    #[test]
    fn sets_are_kept_per_id_and_iterated_in_decoding_order() {
        use ParameterSetKind::*;
        let mut c = ParameterSetCache::new(VideoCodec::H264, 1024);
        assert_eq!(c.insert(PPS1), CacheInsert::Added);
        assert_eq!(c.insert(SPS0), CacheInsert::Added);
        assert_eq!(c.insert(PPS0), CacheInsert::Added);
        assert_eq!(c.insert(PPS0), CacheInsert::Unchanged);
        assert_eq!(c.iter().collect::<Vec<_>>(), vec![SPS0, PPS0, PPS1]);
        assert_eq!(
            c.keys().collect::<Vec<_>>(),
            vec![
                ParameterSetKey::new(Sps, 0),
                ParameterSetKey::new(Pps, 0),
                ParameterSetKey::new(Pps, 1)
            ]
        );
        assert!(c.is_complete());
        assert_eq!(c.len(), 3);
        assert_eq!(c.retained_bytes(), SPS0.len() + PPS0.len() + PPS1.len());
        // Every SPS goes ahead of every PPS, whatever their ids.
        assert_eq!(c.insert(SPS1), CacheInsert::Added);
        assert_eq!(c.iter().collect::<Vec<_>>(), vec![SPS0, SPS1, PPS0, PPS1]);
    }

    #[test]
    fn a_new_body_for_a_known_id_replaces_only_that_id() {
        let mut c = ParameterSetCache::new(VideoCodec::H264, 1024);
        assert_eq!(c.insert(SPS0), CacheInsert::Added);
        assert_eq!(c.insert(SPS1), CacheInsert::Added);
        assert_eq!(c.latest_sps(), Some(SPS1));
        let sps0b = [0x67, 0x4D, 0x00, 0x1F, 0xF4];
        assert_eq!(c.insert(&sps0b), CacheInsert::Replaced);
        assert_eq!(
            c.get(ParameterSetKey::new(ParameterSetKind::Sps, 0)),
            Some(&sps0b[..])
        );
        assert_eq!(
            c.get(ParameterSetKey::new(ParameterSetKind::Sps, 1)),
            Some(SPS1)
        );
        assert_eq!(c.latest_sps(), Some(&sps0b[..]));
        // A PPS does not move the latest SPS.
        assert_eq!(c.insert(PPS0), CacheInsert::Added);
        assert_eq!(c.latest_sps(), Some(&sps0b[..]));
        assert_eq!(c.len(), 3);
    }

    #[test]
    fn replacing_a_set_inside_the_budget_is_allowed() {
        let mut c = ParameterSetCache::new(VideoCodec::H264, SPS0.len() + PPS0.len());
        assert_eq!(c.insert(SPS0), CacheInsert::Added);
        assert_eq!(c.insert(PPS0), CacheInsert::Added);
        // The budget is full; a body of the same length for a held id fits.
        let sps0b = [0x67, 0x4D, 0x00, 0x1F, 0xF4];
        assert_eq!(c.insert(&sps0b), CacheInsert::Replaced);
        assert_eq!(c.retained_bytes(), SPS0.len() + PPS0.len());
    }

    #[test]
    fn the_byte_budget_refuses_and_leaves_the_cache_unchanged() {
        let mut c = ParameterSetCache::new(VideoCodec::H264, SPS0.len() + PPS0.len());
        assert_eq!(c.insert(SPS0), CacheInsert::Added);
        assert_eq!(c.insert(PPS0), CacheInsert::Added);
        assert_eq!(c.insert(PPS1), CacheInsert::OverBudget);
        assert_eq!(c.len(), 2);
        assert_eq!(c.get(ParameterSetKey::new(ParameterSetKind::Pps, 1)), None);
        assert_eq!(c.iter().collect::<Vec<_>>(), vec![SPS0, PPS0]);
        assert_eq!(c.retained_bytes(), SPS0.len() + PPS0.len());
        // A longer body for a held id is over the budget too, and the old
        // body stays.
        let longer_sps0 = [0x67, 0x42, 0x00, 0x1E, 0xF4, 0x00];
        assert_eq!(c.insert(&longer_sps0), CacheInsert::OverBudget);
        assert_eq!(
            c.get(ParameterSetKey::new(ParameterSetKind::Sps, 0)),
            Some(SPS0)
        );
        assert_eq!(c.latest_sps(), Some(SPS0));
        assert_eq!(
            c.insert(&[0x67, 0x42, 0x00, 0x1E]),
            CacheInsert::Unparseable
        );
        assert_eq!(c.insert(&[0x65, 0x88]), CacheInsert::NotParameterSet);
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn h265_completeness_needs_a_vps() {
        let mut c = ParameterSetCache::new(VideoCodec::H265, 4096);
        // sps id 2, see h265_keys_read_past_profile_tier_level.
        let mut sps = vec![0x42, 0x01, 0x03];
        sps.extend(PTL);
        sps.extend([0x40, 0x00, 0x11, 0x60]);
        assert_eq!(c.insert(&sps), CacheInsert::Added);
        assert_eq!(c.insert(&[0x44, 0x01, 0xC0]), CacheInsert::Added); // pps id 0
        assert!(!c.is_complete());
        assert_eq!(c.insert(&[0x40, 0x01, 0x0C, 0x01]), CacheInsert::Added); // vps id 0
        assert!(c.is_complete());
        // H.264 has no VPS: an SPS and a PPS are a complete cache.
        let mut h264 = ParameterSetCache::new(VideoCodec::H264, 4096);
        assert_eq!(h264.insert(SPS0), CacheInsert::Added);
        assert!(!h264.is_complete());
        assert_eq!(h264.insert(PPS0), CacheInsert::Added);
        assert!(h264.is_complete());
    }

    #[test]
    fn any_bytes_give_a_key_in_range_or_none() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

        let mut runner = TestRunner::new_with_rng(
            Config::with_cases(20_000),
            TestRng::from_seed(RngAlgorithm::ChaCha, &[0x5A; 32]),
        );
        let input = (
            proptest::sample::select(vec![VideoCodec::H264, VideoCodec::H265]),
            // Most random bytes are no parameter set: put a parameter-set
            // header in front of most inputs.
            proptest::sample::select(vec![
                &[][..],
                &[0x67][..],
                &[0x68][..],
                &[0x40, 0x01][..],
                &[0x42, 0x01][..],
                &[0x44, 0x01][..],
            ]),
            proptest::collection::vec(any::<u8>(), 0..=64),
        );
        let keyed = core::cell::Cell::new(0u32);
        runner
            .run(
                &input,
                |(codec, header, body): (VideoCodec, &[u8], Vec<u8>)| {
                    let nal = with_header(header, &body);
                    if let Some(key) = parameter_set_key(codec, &nal) {
                        keyed.set(keyed.get() + 1);
                        let max = match (codec, key.kind) {
                            (VideoCodec::H264, ParameterSetKind::Sps) => 31,
                            (VideoCodec::H264, ParameterSetKind::Pps) => 255,
                            (VideoCodec::H265, ParameterSetKind::Vps | ParameterSetKind::Sps) => 15,
                            (VideoCodec::H265, ParameterSetKind::Pps) => 63,
                            other => panic!("no such key {other:?}"),
                        };
                        prop_assert!(key.id <= max, "{key:?} from {nal:02x?}");
                    }
                    let mut cache = ParameterSetCache::new(codec, 64);
                    let _ = cache.insert(&nal);
                    prop_assert!(cache.retained_bytes() <= 64);
                    Ok(())
                },
            )
            .unwrap();
        // The inputs reach the id reader, not only the type check (7 072 of
        // the 20 000 with this seed have a key).
        assert!(keyed.get() > 5_000, "{} keyed", keyed.get());
    }
}
