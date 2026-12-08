//! ST 0903 typed model — `VmtiLs` flat struct and its manual `PartialEq`.

use crate::error::KlvFieldError;
use crate::klv::pack::OwnedRawField;
use crate::klv::st0903::vtarget_pack::VTargetPack;
use alloc::string::String;
use alloc::vec::Vec;

crate::binding_record! {
    /// MISB ST 0903.6 VMTI (Video Moving Target Indicator) Local Set typed view.
    ///
    /// Every instance carries `version_number` (Item 4, ST 0903.5-99) and
    /// `num_targets_reported` (Item 6, ST 0903.4-19); a standalone one also
    /// the checksum, `precision_time_stamp`, both fields of view and `miis_id`
    /// (ST 0903.4-15, ST 0903.6-117, -122, -123, -125). Lenient decode
    /// tolerates a missing required item and surfaces per-field decode
    /// failures in `field_errors`; the strict decoders refuse a set without
    /// Item 4 or 6, and the standalone strict decoder a standalone one
    /// without the others.
    ///
    /// `algorithm_series` and `ontology_series` are top-level nested LS
    /// pass-through bytes (typed inner layers deferred); `miis_id` is the MISB
    /// ST 1204 Motion Imagery Identification System (MIIS) Core Identifier,
    /// also pass-through bytes, which [`crate::klv::st1204::decode`] reads.
    #[must_use]
    #[derive(Debug, Clone, Default)]
    pub struct VmtiLs {
        /// Tag 1 (checkSum) per ST 0903.6 §10.1.1. Populated on decode
        /// for observability on standalone-VMTI captures.
        ///
        /// Encode-side semantics are asymmetric and load-bearing: the
        /// embedded-VMTI body encoders always drop this field per
        /// ST 0903.6-120, while the standalone-VMTI encoders ignore it,
        /// compute the running 16-bit checksum from the UL + body framing and
        /// emit Tag 1 last per ST 0903.4-17 / ST 0903.6-119. A captured
        /// standalone-VMTI that is decoded and re-encoded therefore gets a
        /// fresh computed checksum, not a passthrough of the original.
        pub checksum: Option<u16>,
        pub precision_time_stamp: Option<u64>,
        pub vmti_system_name: Option<String>,
        /// Tag 4 `vmtiLsVersionNum` per ST 0903.6 §10.1.4 — V2 (1..=2 wire
        /// bytes, value range 1..=65535) packed BE with leading zeros
        /// stripped. Tracks the spec revision the encoder followed (e.g.
        /// 6 for ST 0903.6).
        pub version_number: Option<u16>,
        pub total_targets_in_frame: Option<u32>,
        pub num_targets_reported: Option<u32>,
        // Tag 7 (motionImageryFrameNumber) is deprecated in ST 0903.6 — no
        // typed field. Wire occurrences land in `unknown` per ST 0107.5 §6.
        pub frame_width: Option<u32>,
        pub frame_height: Option<u32>,
        pub source_sensor: Option<String>,
        /// Tag 11 `vmtiHorizontalFov` per ST 0903.6 §10.1.11, in degrees
        /// (IMAPB(0, 180, 2)).
        ///
        /// An item sent as an ST 1201 special (ST 0903.6 §9.1.1: "below
        /// minimum", "above maximum", "Invalid") is legal and leaves this
        /// field unset, but "below minimum" and "above maximum" leave the
        /// range's end in it (ST 1201's default); the special is kept in
        /// `imapb_specials` and written back.
        pub horizontal_fov: Option<f64>,
        /// Tag 12 `vmtiVerticalFov` per ST 0903.6 §10.1.12, in degrees
        /// (IMAPB(0, 180, 2)). For a special as `horizontal_fov`: the range's
        /// end for an out-of-range signal, else unset.
        pub vertical_fov: Option<f64>,
        pub miis_id: Option<Vec<u8>>,
        pub targets: Vec<VTargetPack>,
        pub algorithm_series: Option<Vec<u8>>,
        pub ontology_series: Option<Vec<u8>>,
        @[custom] pub unknown: Vec<OwnedRawField>,
        /// What the lenient decode met in the top-level items and no encoder
        /// writes back: an item that does not decode, a framing error (tag 0,
        /// or tag 101 inside the series). An item sent as an ST 1201 special
        /// is a legal value, kept in `imapb_specials`, not listed here. A
        /// pack's own items are listed in that pack's `field_errors`. The
        /// strict decoders leave the list empty; the encoders do not read it.
        @[custom] pub field_errors: Vec<KlvFieldError>,
        /// Items that were sent as an ST 1201 special value (below the minimum,
        /// above the maximum, an infinity, a NaN, a user-defined value such as
        /// the VMTI "Invalid" signal), as (tag, special) entries. A decode lists
        /// the special and leaves the item's field unset; for the two
        /// out-of-range signals (below the minimum, above the maximum) the
        /// field holds that end of the range beside the entry (ST 1201's
        /// default), and the encoder writes the signal while the field still
        /// holds it; the encoder writes it back at the item's fixed length. A
        /// populated field wins over an entry, except that signal. The last
        /// entry for a tag decides. An entry for a tag that is not one of the
        /// set's IMAPB items writes nothing.
        ///
        /// The IMAPB items of this set are Items 11 and 12, two bytes each;
        /// ST 0903.6 §9.1.1 has a VMTI system send these signals in place of
        /// the measurement. ST 0903.6's "Invalid" signal is
        /// the user-defined special with the signal 0x100 on a two-byte item
        /// (Items 11 and 12 of the VMTI set, Item 12 of a VTarget pack) and
        /// with the signal 0x1_0000 on a three-byte item (Items 10, 11 and 13
        /// to 16 of a VTarget pack); an entry is written at the item's length,
        /// so the value for the other width is a different signal or is
        /// refused. The strict encoders count an entry
        /// as the item's value.
        ///
        /// A decode lists the entries in the wire order of their last
        /// occurrences. The encoder writes the same bytes whatever the order
        /// of the entries for different tags (of several for one tag the last
        /// decides), but records that differ only in the order compare
        /// unequal.
        @[custom] pub imapb_specials: Vec<(u32, crate::klv::imapb::ImapbSpecial)>,
        /// Tags of the items that were sent with a zero length, which a receiver
        /// reads as "the value is unknown" (MISB ST 0107). A decode lists each
        /// such tag once and leaves the item's field unset; the encoder writes
        /// each listed item with a zero length at the item's place. A populated
        /// field wins over an entry. An entry for a tag that cannot be sent with
        /// a zero length writes nothing. Two rules of ST 0107 are the caller's,
        /// because the encoder sees one set: a zero-length item is meant only
        /// after the item was reported with a value, and a zero-length nested
        /// set or pack is discouraged.
        ///
        /// The tags that cannot be sent with a zero length are the checksum
        /// (Item 1), which no encoder writes from the record, and the mandatory
        /// Items 4 and 6, and in standalone carriage also Items 2, 11, 12 and 13:
        /// a mandatory item always has a positive length (ST 0107.4-16). A
        /// decoder does not list them for its carriage, and the encoders of
        /// that carriage write nothing for an entry naming them (the strict
        /// encoders report the missing item). Item 101 is written with a zero
        /// length only while `targets` is empty; the nested sets of the set are
        /// Items 101 to 103. For Item 11 or 12 a special entry wins over a
        /// zero-length one, and is written in every carriage.
        ///
        /// A decode lists the tags in the wire order of their last
        /// occurrences. The encoder writes the same bytes whatever the order
        /// and however often a tag is listed, but records that differ only
        /// in the order compare unequal.
        @[custom] pub zero_length_tags: Vec<u32>,
    }
}

/// Manual `PartialEq` excluding [`VmtiLs::field_errors`]. The
/// `field_errors` vec is a decode-side diagnostic — two LSes that
/// produced identical field values are semantically equal regardless
/// of which fields failed strict-decode validation along the way.
/// Used by round-trip fuzz (decode → encode → decode → assert_eq);
/// `field_errors` is empty on the second decode since encode never
/// emits malformed bytes.
impl PartialEq for VmtiLs {
    fn eq(&self, other: &Self) -> bool {
        self.checksum == other.checksum
            && self.precision_time_stamp == other.precision_time_stamp
            && self.vmti_system_name == other.vmti_system_name
            && self.version_number == other.version_number
            && self.total_targets_in_frame == other.total_targets_in_frame
            && self.num_targets_reported == other.num_targets_reported
            && self.frame_width == other.frame_width
            && self.frame_height == other.frame_height
            && self.source_sensor == other.source_sensor
            && self.horizontal_fov == other.horizontal_fov
            && self.vertical_fov == other.vertical_fov
            && self.miis_id == other.miis_id
            && self.targets == other.targets
            && self.algorithm_series == other.algorithm_series
            && self.ontology_series == other.ontology_series
            && self.unknown == other.unknown
            && self.imapb_specials == other.imapb_specials
            && self.zero_length_tags == other.zero_length_tags
    }
}
