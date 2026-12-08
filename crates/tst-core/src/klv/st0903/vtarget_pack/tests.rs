use super::decode::{read_pack, read_pack_strict};
use super::encode::{encoded_len, write_pack};
use super::model::{PACK_TAGS, VTargetPack, VTargetPackError, pack_lookup};
use crate::error::KlvEncodeError;
use crate::error::KlvFieldError;
use crate::klv::pack::OwnedRawField;
use crate::test_prelude::*;

#[test]
fn pack_tags_table_has_unique_ids() {
    let mut ids: Vec<u8> = PACK_TAGS.iter().map(|t| t.id).collect();
    ids.sort();
    let len_before = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), len_before, "duplicate pack tag IDs");
}

#[test]
fn pack_tags_lookup_round_trips() {
    for tag in PACK_TAGS {
        assert_eq!(pack_lookup(tag.id), Some(tag));
    }
    assert_eq!(pack_lookup(0), None);
    assert_eq!(pack_lookup(255), None);
    // Deprecated tags per ST 0903.6 §10.2.2.22, §10.2.2.26,
    // §10.2.2.27 — intentionally absent from the table; lenient
    // decoders must treat any wire occurrence as an unknown tag
    // (preserved per ST 0107.5 §6).
    assert_eq!(pack_lookup(21), None);
    assert_eq!(pack_lookup(102), None);
    assert_eq!(pack_lookup(103), None);
}

#[test]
fn empty_pack_round_trips() {
    let pack = VTargetPack {
        target_id: 1,
        ..Default::default()
    };
    let mut bytes = Vec::new();
    let written = write_pack(&pack, &mut bytes).unwrap();
    assert_eq!(written, bytes.len());
    assert_eq!(written, encoded_len(&pack));
    let (decoded, consumed) = read_pack(&bytes).unwrap();
    assert_eq!(consumed, bytes.len());
    assert_eq!(decoded.target_id, 1);
    // Default fields should round-trip as None / empty.
    assert!(decoded.centroid_pixel.is_none());
    assert!(decoded.target_color.is_none());
    assert!(decoded.unknown.is_empty());
    assert!(decoded.field_errors.is_empty());
}

#[test]
fn populated_pack_round_trips() {
    let pack = VTargetPack {
        target_id: 42,
        centroid_pixel: Some(8_294_400),
        bbox_top_left_pixel: Some(8_293_000),
        bbox_bottom_right_pixel: Some(8_295_800),
        priority: Some(1),
        confidence_level: Some(95),
        history: Some(0),
        percentage_of_target_pixels: Some(60),
        target_color: Some([0xFF, 0x80, 0x40]),
        target_intensity: Some(220),
        centroid_lat_offset: Some(0.001234),
        centroid_lon_offset: Some(-0.005678),
        centroid_hae: Some(150.0),
        bbox_top_left_lat_offset: Some(0.000123),
        bbox_top_left_lon_offset: Some(-0.000456),
        bbox_bottom_right_lat_offset: Some(0.000789),
        bbox_bottom_right_lon_offset: Some(-0.001234),
        target_location: Some(vec![0xAA, 0xBB]),
        geospatial_contour_series: Some(vec![0xCC, 0xDD]),
        centroid_pix_row: Some(1080),
        centroid_pix_col: Some(1920),
        algorithm_id: Some(7),
        detection_status: Some(1),
        vmask: Some(vec![0xDE, 0xAD]),
        vtracker: Some(vec![0x42]),
        vchip: None,
        vchip_series: Some(vec![0x01, 0x02]),
        vobject_series: Some(vec![0x03, 0x04]),
        unknown: vec![],
        field_errors: vec![],
        imapb_specials: vec![],
        zero_length_tags: vec![],
    };
    let bytes = {
        let mut b = Vec::new();
        write_pack(&pack, &mut b).unwrap();
        b
    };
    let (decoded, _consumed) = read_pack(&bytes).unwrap();
    assert_eq!(decoded.target_id, 42);
    assert_eq!(decoded.centroid_pixel, Some(8_294_400));
    assert_eq!(decoded.priority, Some(1));
    assert_eq!(decoded.target_color, Some([0xFF, 0x80, 0x40]));
    assert_eq!(decoded.vmask, Some(vec![0xDE, 0xAD]));
    assert_eq!(decoded.detection_status, Some(1));
    assert_eq!(decoded.algorithm_id, Some(7));
    assert!((decoded.centroid_lat_offset.unwrap() - 0.001234).abs() < 1e-5);
    assert!((decoded.centroid_lon_offset.unwrap() - (-0.005678)).abs() < 1e-5);
    assert!((decoded.bbox_top_left_lat_offset.unwrap() - 0.000123).abs() < 1e-5);
    assert!((decoded.bbox_bottom_right_lon_offset.unwrap() - (-0.001234)).abs() < 1e-5);
}

#[test]
fn target_id_multibyte_round_trips() {
    // Target ID = 200 fits in 2 BER-OID bytes (0x81 0x48).
    let pack = VTargetPack {
        target_id: 200,
        ..Default::default()
    };
    let mut bytes = Vec::new();
    write_pack(&pack, &mut bytes).unwrap();
    assert_eq!(bytes[0], 0x81);
    assert_eq!(bytes[1], 0x48);
    let (decoded, _) = read_pack(&bytes).unwrap();
    assert_eq!(decoded.target_id, 200);
}

#[test]
fn truncated_target_id_rejected() {
    // 0x81 alone signals "more bytes follow" but buffer is empty.
    let bytes = [0x81u8];
    let err = read_pack(&bytes).unwrap_err();
    assert!(matches!(err, VTargetPackError::TruncatedTargetId));
}

#[test]
fn truncated_field_value_rejected() {
    // Target ID = 1 (1 byte 0x01), then tag 6 (Target History)
    // declares length 2 but provides 1 byte.
    let bytes = [0x01, 6, 2, 0xFF];
    let err = read_pack(&bytes).unwrap_err();
    assert!(matches!(
        err,
        VTargetPackError::LengthOverrun { tag: 6, .. }
    ));
}

#[test]
fn lenient_read_pack_records_field_error_and_keeps_the_pack() {
    // target_id 1, then tag 10 (centroid_lat_offset, 3-byte
    // IMAPB) with a 1-byte value — a per-field error, not a framing
    // error. Lenient decode keeps the pack and records the error.
    let bytes = [0x01, 0x0A, 0x01, 0x00];
    let (pack, consumed) = read_pack(&bytes).expect("per-field errors are recoverable");
    assert_eq!(consumed, 4);
    assert_eq!(pack.target_id, 1);
    assert_eq!(pack.centroid_lat_offset, None);
    assert_eq!(
        pack.field_errors,
        vec![KlvFieldError::InvalidLength {
            tag: 10,
            expected: 3,
            got: 1
        }]
    );
}

#[test]
fn strict_read_pack_still_rejects_a_field_error() {
    let bytes = [0x01, 0x0A, 0x01, 0x00];
    assert!(matches!(
        read_pack_strict(&bytes).unwrap_err(),
        VTargetPackError::MalformedImapb { tag: 10 }
    ));
}

#[test]
fn lenient_read_pack_still_rejects_framing_errors() {
    // LengthOverrun is framing, not a field value — stays fatal.
    let bytes = [0x01, 6, 2, 0xFF];
    assert!(matches!(
        read_pack(&bytes).unwrap_err(),
        VTargetPackError::LengthOverrun { tag: 6, .. }
    ));
}

#[test]
fn unknown_tags_preserved() {
    // Build by hand: target_id=1, then unknown tag 200 with 3 bytes [0xAA 0xBB
    // 0xCC]. The pack's tags are one byte (ST 0903.6 §10.2 follows the
    // embedded-LS rule of §9.2, byte 6 = 0x03), so tag 200 is the byte 0xC8.
    let bytes = [0x01u8, 0xC8, 3, 0xAA, 0xBB, 0xCC];
    let (decoded, _) = read_pack(&bytes).unwrap();
    assert_eq!(decoded.target_id, 1);
    assert_eq!(decoded.unknown.len(), 1);
    assert_eq!(decoded.unknown[0].tag, 200);
    assert_eq!(decoded.unknown[0].value, vec![0xAA, 0xBB, 0xCC]);
}

#[test]
fn deprecated_tag_preserved_as_unknown() {
    // Per ST 0107.5 §6, deprecated tag IDs (e.g., 21) should round-
    // trip as unknown bytes — the decoder doesn't reject them, just
    // treats them as opaque.
    let bytes = [0x01u8, 21, 2, 0xDE, 0xAD];
    let (decoded, _) = read_pack(&bytes).unwrap();
    assert_eq!(decoded.unknown.len(), 1);
    assert_eq!(decoded.unknown[0].tag, 21);
    assert_eq!(decoded.unknown[0].value, vec![0xDE, 0xAD]);
}

/// Locks in the canonical wire format of a known VTargetPack.
/// Catches accidental field-order changes in `write_pack` (which
/// round-trip tests miss because `read_pack` is order-agnostic) and
/// catches `encoded_len` drift relative to `write_pack`.
#[test]
fn write_pack_canonical_byte_layout() {
    let pack = VTargetPack {
        target_id: 7,
        centroid_pixel: Some(0x1234), // Tag 1, V6 → 2 bytes [0x12, 0x34]
        priority: Some(2),            // Tag 4, U8
        confidence_level: Some(95),   // Tag 5, U8
        target_color: Some([0xAA, 0xBB, 0xCC]), // Tag 8, 3-byte RGB
        detection_status: Some(1),    // Tag 23, U8
        vmask: Some(vec![0xDE, 0xAD]), // Tag 101
        ..Default::default()
    };

    let mut bytes = Vec::new();
    let written = write_pack(&pack, &mut bytes).unwrap();

    // Expected wire form (BER-OID Target ID + ascending-tag TLVs):
    let expected: Vec<u8> = vec![
        0x07, // BER-OID Target ID = 7
        // Tag 1, len 2, value [0x12, 0x34] (centroid_pixel)
        0x01, 0x02, 0x12, 0x34, // Tag 4, len 1, value [0x02] (priority)
        0x04, 0x01, 0x02, // Tag 5, len 1, value [0x5F] (confidence_level = 95 = 0x5F)
        0x05, 0x01, 0x5F, // Tag 8, len 3, value [0xAA, 0xBB, 0xCC] (target_color)
        0x08, 0x03, 0xAA, 0xBB, 0xCC, // Tag 23, len 1, value [0x01] (detection_status)
        0x17, 0x01, 0x01, // Tag 101, len 2, value [0xDE, 0xAD] (vmask)
        0x65, 0x02, 0xDE, 0xAD,
    ];
    assert_eq!(
        bytes, expected,
        "write_pack produced unexpected byte layout — \
        either field-order changed or a TLV got bogus bytes"
    );

    assert_eq!(written, bytes.len());
    assert_eq!(
        written,
        encoded_len(&pack),
        "write_pack length disagrees with encoded_len — drift between the two functions"
    );
}

#[test]
fn round_trip_with_unknown_preserved() {
    let mut pack = VTargetPack {
        target_id: 5,
        priority: Some(3),
        ..Default::default()
    };
    pack.unknown.push(OwnedRawField {
        tag: 200,
        value: vec![0xFF, 0xEE],
    });
    let mut bytes = Vec::new();
    write_pack(&pack, &mut bytes).unwrap();
    let (decoded, _) = read_pack(&bytes).unwrap();
    assert_eq!(decoded.target_id, 5);
    assert_eq!(decoded.priority, Some(3));
    assert_eq!(decoded.unknown.len(), 1);
    assert_eq!(decoded.unknown[0].tag, 200);
}

/// The pack's tags are one byte (ST 0903.6 §10.2, §9.2: byte 6 = 0x03),
/// so a future pack tag from 128 to 255 is written and read as that byte:
/// 127 and 128 bracket the old BER-OID boundary, 255 is the last tag.
#[test]
fn unknown_tag_one_byte_round_trips() {
    for tag in [127u32, 128, 200, 255] {
        let mut pack = VTargetPack {
            target_id: 1,
            ..Default::default()
        };
        pack.unknown.push(OwnedRawField {
            tag,
            value: vec![0xAA, 0xBB, 0xCC],
        });
        let mut bytes = Vec::new();
        write_pack(&pack, &mut bytes).unwrap();
        assert_eq!(
            bytes,
            [0x01, tag as u8, 0x03, 0xAA, 0xBB, 0xCC],
            "tag {tag}: one tag byte"
        );
        assert_eq!(encoded_len(&pack), bytes.len(), "tag {tag}: encoded_len");
        let (decoded, _) = read_pack(&bytes).unwrap();
        assert_eq!(
            decoded.unknown.len(),
            1,
            "tag {tag}: unknown count mismatch"
        );
        assert_eq!(
            decoded.unknown[0].tag, tag,
            "tag {tag}: round-trip lost tag ID"
        );
        assert_eq!(
            decoded.unknown[0].value,
            vec![0xAA, 0xBB, 0xCC],
            "tag {tag}: value bytes corrupted"
        );
    }
}

#[test]
fn unknown_tag_above_255_is_refused() {
    for tag in [256u32, 16384] {
        let mut pack = VTargetPack {
            target_id: 1,
            ..Default::default()
        };
        pack.unknown.push(OwnedRawField {
            tag,
            value: vec![0xAA],
        });
        let err = write_pack(&pack, &mut Vec::new()).unwrap_err();
        assert!(
            matches!(err, KlvEncodeError::TagNotOneByte { tag: t } if t == tag),
            "tag {tag}: {err:?}"
        );
    }
}

#[test]
fn vtarget_pack_one_byte_unknown_tag_keeps_the_series() {
    // A VMTI set (version 6, one target reported) whose Tag 101 series holds
    // one pack: target 1, priority 27, and unknown tag 200 written as the
    // one byte 0xC8, as the pack's one-byte tag syntax has it.
    let body = [
        0x04, 0x01, 0x06, // version
        0x06, 0x01, 0x01, // targets reported
        0x65, 0x08, // Tag 101, the VTarget series
        0x07, 0x01, 0x04, 0x01, 0x1B, 0xC8, 0x01, 0xAA, // one pack
    ];
    let expected_unknown = vec![OwnedRawField {
        tag: 200,
        value: vec![0xAA],
    }];
    for (mode, decoded) in [
        ("lenient", crate::klv::st0903::decode(&body).unwrap()),
        ("strict", crate::klv::st0903::decode_strict(&body).unwrap()),
    ] {
        assert!(decoded.field_errors.is_empty(), "{mode}: {decoded:?}");
        assert_eq!(decoded.targets.len(), 1, "{mode}");
        assert_eq!(decoded.targets[0].target_id, 1, "{mode}");
        assert_eq!(decoded.targets[0].priority, Some(27), "{mode}");
        assert_eq!(decoded.targets[0].unknown, expected_unknown, "{mode}");
    }
}

/// Every §10.2.2 pack tag is one byte (the highest is 107): four one-byte
/// items (4 priority, 5 confidence, 7 percentage, 23 detection status)
/// behind the one-byte BER-OID targetId 7.
#[test]
fn defined_pack_tags_are_written_as_one_byte_tags() {
    let pack = VTargetPack {
        target_id: 7,
        priority: Some(2),
        confidence_level: Some(95),
        percentage_of_target_pixels: Some(60),
        detection_status: Some(1),
        ..Default::default()
    };
    let mut bytes = Vec::new();
    write_pack(&pack, &mut bytes).unwrap();
    // Same exact layout as single-byte-tag emission
    // (single-byte tags, BER length, value): a hand-built reference
    // catches drift if a future change accidentally widened the
    // BER-OID emit path for tags ≤ 127.
    let expected: Vec<u8> = vec![
        0x07, // BER-OID Target ID = 7 (1 byte, value < 128)
        0x04, 0x01, 0x02, // Tag 4 priority
        0x05, 0x01, 0x5F, // Tag 5 confidence (0x5F = 95)
        0x07, 0x01, 0x3C, // Tag 7 percentage (0x3C = 60)
        0x17, 0x01, 0x01, // Tag 23 detection_status
    ];
    assert_eq!(bytes, expected);
}

/// The example values of ST 0903.6 §10.2.2.1 to §10.2.2.17 give the
/// example encodings printed there: targetId 1234 is the BER-OID `89 52`,
/// each item is the tag, length and value of its example, and those bytes
/// decode to the example values (the IMAPB items within one step of ST
/// 1201.5 §7.1.2: 2^-17 degrees for IMAPB(-19.2, 19.2, 3), 1 m for
/// IMAPB(-900, 19000, 2)).
#[test]
fn vtarget_pack_items_match_the_standards_examples() {
    let pack = VTargetPack {
        target_id: 1234,
        centroid_pixel: Some(409_600),
        bbox_top_left_pixel: Some(409_600),
        bbox_bottom_right_pixel: Some(409_600),
        priority: Some(27),
        confidence_level: Some(80),
        history: Some(2765),
        percentage_of_target_pixels: Some(50),
        target_color: Some([218, 165, 32]),
        target_intensity: Some(13_140),
        centroid_lat_offset: Some(10.0),
        centroid_lon_offset: Some(12.0),
        centroid_hae: Some(10_000.0),
        bbox_top_left_lat_offset: Some(10.0),
        bbox_top_left_lon_offset: Some(10.0),
        bbox_bottom_right_lat_offset: Some(10.0),
        bbox_bottom_right_lon_offset: Some(10.0),
        ..Default::default()
    };
    let parts: &[&[u8]] = &[
        &[0x89, 0x52],
        &[0x01, 0x03, 0x06, 0x40, 0x00],
        &[0x02, 0x03, 0x06, 0x40, 0x00],
        &[0x03, 0x03, 0x06, 0x40, 0x00],
        &[0x04, 0x01, 0x1B],
        &[0x05, 0x01, 0x50],
        &[0x06, 0x02, 0x0A, 0xCD],
        &[0x07, 0x01, 0x32],
        &[0x08, 0x03, 0xDA, 0xA5, 0x20],
        &[0x09, 0x02, 0x33, 0x54],
        &[0x0A, 0x03, 0x3A, 0x66, 0x67],
        &[0x0B, 0x03, 0x3E, 0x66, 0x67],
        &[0x0C, 0x02, 0x2A, 0x94],
        &[0x0D, 0x03, 0x3A, 0x66, 0x67],
        &[0x0E, 0x03, 0x3A, 0x66, 0x67],
        &[0x0F, 0x03, 0x3A, 0x66, 0x67],
        &[0x10, 0x03, 0x3A, 0x66, 0x67],
    ];
    let want = parts.concat();
    let mut bytes = Vec::new();
    write_pack(&pack, &mut bytes).unwrap();
    assert_eq!(bytes, want);

    let (decoded, n) = read_pack(&want).unwrap();
    assert_eq!(n, want.len());
    assert!(
        decoded.field_errors.is_empty(),
        "{:?}",
        decoded.field_errors
    );
    let offset_step = 1.0 / 131_072.0;
    for (got, want) in [
        (decoded.centroid_lat_offset, 10.0),
        (decoded.centroid_lon_offset, 12.0),
        (decoded.bbox_top_left_lat_offset, 10.0),
        (decoded.bbox_top_left_lon_offset, 10.0),
        (decoded.bbox_bottom_right_lat_offset, 10.0),
        (decoded.bbox_bottom_right_lon_offset, 10.0),
    ] {
        assert!(
            (got.unwrap() - want).abs() <= offset_step,
            "{got:?} vs {want}"
        );
    }
    assert!((decoded.centroid_hae.unwrap() - 10_000.0).abs() <= 1.0);
    let floats_cleared = |p: VTargetPack| VTargetPack {
        centroid_lat_offset: None,
        centroid_lon_offset: None,
        centroid_hae: None,
        bbox_top_left_lat_offset: None,
        bbox_top_left_lon_offset: None,
        bbox_bottom_right_lat_offset: None,
        bbox_bottom_right_lon_offset: None,
        ..p
    };
    assert_eq!(floats_cleared(decoded), floats_cleared(pack));
}

// -------- u64 field round-trip tests --------

#[test]
fn vtarget_pack_target_id_above_u32_round_trips() {
    let mut p = VTargetPack {
        target_id: (u32::MAX as u64) + 12345,
        ..Default::default()
    };
    p.centroid_pixel = Some(1); // a pack needs >= 1 TLV item beyond targetId
    let mut buf = Vec::new();
    write_pack(&p, &mut buf).unwrap();
    let (decoded, n) = read_pack(&buf).unwrap();
    assert_eq!(n, buf.len());
    assert_eq!(decoded.target_id, (u32::MAX as u64) + 12345);
}

#[test]
fn vtarget_pack_pixel_above_u32_round_trips() {
    let big_pixel = (u32::MAX as u64) + 1; // needs a 5-byte var-uint
    let p = VTargetPack {
        target_id: 1,
        centroid_pixel: Some(big_pixel),
        ..Default::default()
    };
    let mut buf = Vec::new();
    write_pack(&p, &mut buf).unwrap();
    let (decoded, _) = read_pack(&buf).unwrap();
    assert_eq!(decoded.centroid_pixel, Some(big_pixel));
}

// -------- wire-width cap enforcement --------

const V3_MAX: u64 = (1u64 << 24) - 1; // 16_777_215
const V4_MAX: u64 = u32::MAX as u64; // 4_294_967_295
const V6_MAX: u64 = (1u64 << 48) - 1; // 281_474_976_710_655

// V6 cap (tags 1, 2, 3): centroid_pixel / bbox corners

#[test]
fn centroid_pixel_over_v6_cap_rejects() {
    let p = VTargetPack {
        target_id: 1,
        centroid_pixel: Some(V6_MAX + 1),
        ..Default::default()
    };
    let err = write_pack(&p, &mut Vec::new()).unwrap_err();
    assert!(
        matches!(err, KlvEncodeError::OutOfRange { tag: 1, .. }),
        "expected OutOfRange tag 1, got {err:?}"
    );
}

#[test]
fn centroid_pixel_at_v6_cap_round_trips() {
    let p = VTargetPack {
        target_id: 1,
        centroid_pixel: Some(V6_MAX),
        ..Default::default()
    };
    let mut buf = Vec::new();
    write_pack(&p, &mut buf).unwrap();
    let (decoded, n) = read_pack(&buf).unwrap();
    assert_eq!(n, buf.len());
    assert_eq!(decoded.centroid_pixel, Some(V6_MAX));
}

#[test]
fn bbox_top_left_pixel_over_v6_cap_rejects() {
    let p = VTargetPack {
        target_id: 1,
        bbox_top_left_pixel: Some(V6_MAX + 1),
        ..Default::default()
    };
    let err = write_pack(&p, &mut Vec::new()).unwrap_err();
    assert!(matches!(err, KlvEncodeError::OutOfRange { tag: 2, .. }));
}

#[test]
fn bbox_bottom_right_pixel_over_v6_cap_rejects() {
    let p = VTargetPack {
        target_id: 1,
        bbox_bottom_right_pixel: Some(V6_MAX + 1),
        ..Default::default()
    };
    let err = write_pack(&p, &mut Vec::new()).unwrap_err();
    assert!(matches!(err, KlvEncodeError::OutOfRange { tag: 3, .. }));
}

#[test]
fn bbox_pixels_at_v6_cap_round_trip() {
    // Encode→decode must be a fixpoint AT the cap for both bbox tags.
    let p = VTargetPack {
        target_id: 1,
        bbox_top_left_pixel: Some(V6_MAX),
        bbox_bottom_right_pixel: Some(V6_MAX),
        ..Default::default()
    };
    let mut buf = Vec::new();
    write_pack(&p, &mut buf).unwrap();
    let (decoded, n) = read_pack(&buf).unwrap();
    assert_eq!(n, buf.len());
    assert_eq!(decoded.bbox_top_left_pixel, Some(V6_MAX));
    assert_eq!(decoded.bbox_bottom_right_pixel, Some(V6_MAX));
}

// V3 cap (tag 9: target_intensity, tag 22: algorithm_id)

#[test]
fn target_intensity_over_v3_cap_rejects() {
    let p = VTargetPack {
        target_id: 1,
        target_intensity: Some((V3_MAX + 1) as u32),
        ..Default::default()
    };
    let err = write_pack(&p, &mut Vec::new()).unwrap_err();
    assert!(
        matches!(err, KlvEncodeError::OutOfRange { tag: 9, .. }),
        "expected OutOfRange tag 9, got {err:?}"
    );
}

#[test]
fn target_intensity_at_v3_cap_round_trips() {
    let p = VTargetPack {
        target_id: 1,
        target_intensity: Some(V3_MAX as u32),
        ..Default::default()
    };
    let mut buf = Vec::new();
    write_pack(&p, &mut buf).unwrap();
    let (decoded, n) = read_pack(&buf).unwrap();
    assert_eq!(n, buf.len());
    assert_eq!(decoded.target_intensity, Some(V3_MAX as u32));
}

#[test]
fn algorithm_id_over_v3_cap_rejects() {
    let p = VTargetPack {
        target_id: 1,
        algorithm_id: Some((V3_MAX + 1) as u32),
        ..Default::default()
    };
    let err = write_pack(&p, &mut Vec::new()).unwrap_err();
    assert!(matches!(err, KlvEncodeError::OutOfRange { tag: 22, .. }));
}

#[test]
fn algorithm_id_at_v3_cap_round_trips() {
    let p = VTargetPack {
        target_id: 1,
        algorithm_id: Some(V3_MAX as u32),
        ..Default::default()
    };
    let mut buf = Vec::new();
    write_pack(&p, &mut buf).unwrap();
    let (decoded, n) = read_pack(&buf).unwrap();
    assert_eq!(n, buf.len());
    assert_eq!(decoded.algorithm_id, Some(V3_MAX as u32));
}

// V4 cap (tags 19, 20: centroid_pix_row / centroid_pix_col)

#[test]
fn centroid_pix_row_over_v4_cap_rejects() {
    let p = VTargetPack {
        target_id: 1,
        centroid_pix_row: Some(V4_MAX + 1),
        ..Default::default()
    };
    let err = write_pack(&p, &mut Vec::new()).unwrap_err();
    assert!(
        matches!(err, KlvEncodeError::OutOfRange { tag: 19, .. }),
        "expected OutOfRange tag 19, got {err:?}"
    );
}

#[test]
fn centroid_pix_row_at_v4_cap_round_trips() {
    let p = VTargetPack {
        target_id: 1,
        centroid_pix_row: Some(V4_MAX),
        ..Default::default()
    };
    let mut buf = Vec::new();
    write_pack(&p, &mut buf).unwrap();
    let (decoded, n) = read_pack(&buf).unwrap();
    assert_eq!(n, buf.len());
    assert_eq!(decoded.centroid_pix_row, Some(V4_MAX));
}

#[test]
fn centroid_pix_col_over_v4_cap_rejects() {
    let p = VTargetPack {
        target_id: 1,
        centroid_pix_col: Some(V4_MAX + 1),
        ..Default::default()
    };
    let err = write_pack(&p, &mut Vec::new()).unwrap_err();
    assert!(matches!(err, KlvEncodeError::OutOfRange { tag: 20, .. }));
}

#[test]
fn centroid_pix_col_at_v4_cap_round_trips() {
    let p = VTargetPack {
        target_id: 1,
        centroid_pix_col: Some(V4_MAX),
        ..Default::default()
    };
    let mut buf = Vec::new();
    write_pack(&p, &mut buf).unwrap();
    let (decoded, n) = read_pack(&buf).unwrap();
    assert_eq!(n, buf.len());
    assert_eq!(decoded.centroid_pix_col, Some(V4_MAX));
}

// -------- u64 encode-cap completeness pinning test --------
//
// All u64-typed VTargetPack fields (enumerated by grep for `u64` in
// vtarget_pack/model.rs):
//
//   target_id             — BER-OID var-len, lossless (10 bytes ≥ u64::MAX)
//   centroid_pixel        — V6_MAX cap, OutOfRange above cap
//   bbox_top_left_pixel   — V6_MAX cap, OutOfRange above cap
//   bbox_bottom_right_pixel — V6_MAX cap, OutOfRange above cap
//   centroid_pix_row      — V4_MAX cap, OutOfRange above cap
//   centroid_pix_col      — V4_MAX cap, OutOfRange above cap
//
// The default (lenient) encode path in write_pack enforces all caps, so
// both lenient and strict paths are covered — encode_strict_compliance
// calls encode_to_vec which calls write_pack. The test below also has an
// explicit smoke-call through the strict entry point to confirm this.
//
// VmtiLs::precision_time_stamp (u64) is trivially lossless (8-byte
// big-endian raw bytes); see `precision_time_stamp_u64_max_round_trips`
// in st0903/tests.rs for the companion encode round-trip probe.

/// Pins the invariant: every u64-typed VTargetPack field either encodes
/// losslessly (target_id via BER-OID) or returns a structured OutOfRange error
/// when the value exceeds its wire cap — no field silently truncates at
/// u64::MAX. The caps are verified complete for all u64 fields.
#[test]
fn u64_typed_fields_never_silently_truncate_on_encode() {
    use super::decode::read_pack;
    use super::encode::write_pack;

    // ── target_id: V9 BER-OID (Table 10), 63 bits ────────────────────
    // 2^63 - 1 takes exactly nine BER-OID bytes and round-trips; u64::MAX
    // has no V9 form and is refused, never truncated.
    {
        let p = VTargetPack {
            target_id: i64::MAX as u64,
            centroid_pixel: Some(1), // ≥1 TLV item required beyond targetId
            ..Default::default()
        };
        let mut buf = Vec::new();
        write_pack(&p, &mut buf).unwrap();
        let (decoded, n) = read_pack(&buf).unwrap();
        assert_eq!(n, buf.len());
        assert_eq!(
            decoded.target_id,
            i64::MAX as u64,
            "target_id 2^63 - 1 must round-trip losslessly via BER-OID"
        );
        let too_wide = VTargetPack {
            target_id: u64::MAX,
            ..p
        };
        let err = write_pack(&too_wide, &mut Vec::new()).unwrap_err();
        assert!(
            matches!(err, KlvEncodeError::OutOfRange { tag: 0, .. }),
            "target_id u64::MAX: expected OutOfRange, got {err:?}"
        );
    }

    // ── V6 cap fields (tags 1, 2, 3): OutOfRange at u64::MAX ─────────
    let v6_cases: &[(&str, VTargetPack)] = &[
        (
            "centroid_pixel (tag 1)",
            VTargetPack {
                target_id: 1,
                centroid_pixel: Some(u64::MAX),
                ..Default::default()
            },
        ),
        (
            "bbox_top_left_pixel (tag 2)",
            VTargetPack {
                target_id: 1,
                bbox_top_left_pixel: Some(u64::MAX),
                ..Default::default()
            },
        ),
        (
            "bbox_bottom_right_pixel (tag 3)",
            VTargetPack {
                target_id: 1,
                bbox_bottom_right_pixel: Some(u64::MAX),
                ..Default::default()
            },
        ),
    ];
    for (name, pack) in v6_cases {
        let err = write_pack(pack, &mut Vec::new()).unwrap_err();
        assert!(
            matches!(err, KlvEncodeError::OutOfRange { .. }),
            "{name} at u64::MAX: expected OutOfRange, got {err:?}"
        );
    }

    // ── V4 cap fields (tags 19, 20): OutOfRange at u64::MAX ──────────
    let v4_cases: &[(&str, VTargetPack)] = &[
        (
            "centroid_pix_row (tag 19)",
            VTargetPack {
                target_id: 1,
                centroid_pix_row: Some(u64::MAX),
                ..Default::default()
            },
        ),
        (
            "centroid_pix_col (tag 20)",
            VTargetPack {
                target_id: 1,
                centroid_pix_col: Some(u64::MAX),
                ..Default::default()
            },
        ),
    ];
    for (name, pack) in v4_cases {
        let err = write_pack(pack, &mut Vec::new()).unwrap_err();
        assert!(
            matches!(err, KlvEncodeError::OutOfRange { .. }),
            "{name} at u64::MAX: expected OutOfRange, got {err:?}"
        );
    }

    // ── Strict path smoke-call: encode_strict_compliance delegates to
    // encode_to_vec → write_pack, so the same OutOfRange fires through it. ──
    {
        use crate::klv::st0903::{VmtiLs, encode_strict_compliance};
        let ls = VmtiLs {
            version_number: Some(6),
            num_targets_reported: Some(1),
            targets: vec![VTargetPack {
                target_id: 1,
                centroid_pixel: Some(V6_MAX + 1),
                ..Default::default()
            }],
            ..Default::default()
        };
        let err = encode_strict_compliance(&ls).unwrap_err();
        assert!(
            matches!(err, KlvEncodeError::OutOfRange { tag: 1, .. }),
            "strict path: expected OutOfRange tag 1 for over-cap centroid_pixel, got {err:?}"
        );
    }
}

// ST 0107.4-17 inside the pack, as at the top level of the VMTI LS.

#[test]
fn a_zero_length_pack_item_is_unknown() {
    // Every defined item, of every encoding: its field stays unset, its tag
    // is listed in `zero_length_tags`, and no field error is recorded. No
    // pack item is mandatory (ST 0903.6 §10.2: the "other TLV items are
    // optional"), so the strict reader accepts it.
    for spec in PACK_TAGS {
        let bytes = [0x01, spec.id, 0x00];
        for read in [read_pack, read_pack_strict] {
            let (pack, consumed) =
                read(&bytes).unwrap_or_else(|e| panic!("item {}: {e:?}", spec.id));
            assert_eq!(consumed, 3);
            assert_eq!(
                pack,
                VTargetPack {
                    target_id: 1,
                    zero_length_tags: vec![u32::from(spec.id)],
                    ..Default::default()
                },
                "item {}",
                spec.id
            );
            assert!(pack.field_errors.is_empty(), "item {}", spec.id);
        }
    }
    // An unknown item of no bytes is kept as it is, and not listed.
    let (pack, _) = read_pack(&[0x01, 21, 0x00]).unwrap();
    assert_eq!(pack.unknown.len(), 1);
    assert!(pack.zero_length_tags.is_empty());
}

#[test]
fn a_zero_length_pack_item_after_a_value_unsets_it() {
    // It is an occurrence of its tag: the value before it does not stay.
    // Item 5 (one byte), Item 1 (variable), Item 17 (raw bytes).
    let bytes = [
        0x01, 0x05, 0x01, 50, 0x01, 0x01, 0x09, 0x11, 0x02, 0xAA, 0xBB, 0x05, 0x00, 0x01, 0x00,
        0x11, 0x00, 0x04, 0x01, 0x07,
    ];
    let (pack, _) = read_pack(&bytes).unwrap();
    assert_eq!(pack.confidence_level, None);
    assert_eq!(pack.centroid_pixel, None);
    assert_eq!(pack.target_location, None);
    assert_eq!(pack.priority, Some(7));
    assert!(pack.field_errors.is_empty(), "{:?}", pack.field_errors);
}

#[test]
fn a_duplicate_pack_item_that_does_not_decode_unsets_the_earlier_value() {
    // The last occurrence of a tag decides, as in ST 0601: when it does
    // not decode, the field is unset and its field error recorded. One
    // item of each encoding that can fail: Item 5 (one byte) then two
    // bytes; Item 1 (V6) then seven; Item 8 (colour) then two; Item 12
    // (IMAPB) then a reserved pattern.
    let bytes = [
        0x01, 0x05, 0x01, 50, 0x01, 0x01, 0x09, 0x08, 0x03, 1, 2, 3, 0x0C, 0x02, 0x10, 0x00, 0x05,
        0x02, 0, 0, 0x01, 0x07, 1, 1, 1, 1, 1, 1, 1, 0x08, 0x02, 1, 2, 0x0C, 0x02, 0xE7, 0x00,
        0x04, 0x01, 0x07,
    ];
    let (pack, _) = read_pack(&bytes).unwrap();
    assert_eq!(pack.confidence_level, None);
    assert_eq!(pack.centroid_pixel, None);
    assert_eq!(pack.target_color, None);
    assert_eq!(pack.centroid_hae, None);
    assert_eq!(pack.priority, Some(7));
    assert_eq!(
        pack.field_errors,
        [
            KlvFieldError::InvalidLength {
                tag: 5,
                expected: 1,
                got: 2
            },
            KlvFieldError::InvalidLength {
                tag: 1,
                expected: 6,
                got: 7
            },
            KlvFieldError::InvalidLength {
                tag: 8,
                expected: 3,
                got: 2
            },
            KlvFieldError::InvalidLength {
                tag: 12,
                expected: 2,
                got: 2
            },
        ]
    );
    // The other order: the good occurrence is the last, and decides.
    let (pack, _) = read_pack(&[0x01, 0x05, 0x02, 0, 0, 0x05, 0x01, 50]).unwrap();
    assert_eq!(pack.confidence_level, Some(50));
    assert_eq!(pack.field_errors.len(), 1);
}
