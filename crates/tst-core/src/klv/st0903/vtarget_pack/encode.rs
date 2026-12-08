//! ST 0903.6 VTargetPack encode: `write_pack` and `encoded_len`.

use super::model::VTargetPack;
use crate::error::KlvEncodeError;
use crate::klv::st0903::emit::UnsetItems;
use alloc::vec::Vec;

/// What `pack`'s `imapb_specials` and `zero_length_tags` make the encoders
/// write for an item whose field is unset (or holds the range end its
/// out-of-range signal stands for).
pub(crate) fn unset_items(pack: &VTargetPack) -> UnsetItems<7> {
    UnsetItems::new(10, &pack.imapb_specials, &pack.zero_length_tags)
}

/// Encode a single VTargetPack into `out`. Returns bytes written.
///
/// Fields are emitted in ascending tag order (1, 2, 3, ..., 23, 101,
/// 104, 105, 106, 107), then any preserved `unknown` tags last per
/// ST 0107.5 §6. An unset Item 10 to 16 with an entry in `imapb_specials`
/// is written at its place as the last entry's special, and so is one whose
/// field holds the range end its last entry, an out-of-range signal, stands
/// for; else an unset item
/// listed in `zero_length_tags` is written there with a zero length.
pub(crate) fn write_pack(pack: &VTargetPack, out: &mut Vec<u8>) -> Result<usize, KlvEncodeError> {
    use crate::klv::length::write_ber_oid_u64;
    use crate::klv::pack::{emit_one_byte_tlv, is_typed_tag};
    use crate::klv::st0903::emit::{emit_imapb_n, emit_tlv, emit_var, emit_var_u64};

    // Per-class wire-width caps. Encode must enforce these so the encoder
    // and decoder are a fixpoint — the decoder rejects the over-width
    // byte lengths these fields would otherwise produce.
    //   V3 max = 2^24−1 (Tags 9, 22)
    //   V4 max = 2^32−1 = u32::MAX (Tags 19, 20)
    //   V6 max = 2^48−1 (Tags 1, 2, 3)
    const V3_MAX: u64 = (1u64 << 24) - 1; // 16_777_215
    const V4_MAX: u64 = u32::MAX as u64; // 4_294_967_295
    const V6_MAX: u64 = (1u64 << 48) - 1; // 281_474_976_710_655

    let start = out.len();
    let unset = unset_items(pack);

    // 1. BER-OID Target ID. Table 10 makes it V9: 63 bits, so an id of
    //    2^63 or more has no wire form (and no JVM `long` carries it).
    const TARGET_ID_MAX: u64 = (1 << 63) - 1;
    if pack.target_id > TARGET_ID_MAX {
        return Err(KlvEncodeError::OutOfRange {
            tag: 0,
            value: pack.target_id as f64,
            min: 0.0,
            max: TARGET_ID_MAX as f64,
            hint: Some("the targetId (tag 0: it has no tag) is BER-OID V9, at most 2^63 - 1"),
        });
    }
    let mut buf = [0u8; 10];
    let n = write_ber_oid_u64(pack.target_id, &mut buf)?;
    out.extend_from_slice(&buf[..n]);

    if let Some(v) = pack.centroid_pixel {
        if v > V6_MAX {
            return Err(KlvEncodeError::OutOfRange {
                tag: 1,
                value: v as f64,
                min: 0.0,
                max: V6_MAX as f64,
                hint: None,
            });
        }
        emit_var_u64(out, 1, v)?;
    } else {
        unset.emit(out, 1)?;
    }
    if let Some(v) = pack.bbox_top_left_pixel {
        if v > V6_MAX {
            return Err(KlvEncodeError::OutOfRange {
                tag: 2,
                value: v as f64,
                min: 0.0,
                max: V6_MAX as f64,
                hint: None,
            });
        }
        emit_var_u64(out, 2, v)?;
    } else {
        unset.emit(out, 2)?;
    }
    if let Some(v) = pack.bbox_bottom_right_pixel {
        if v > V6_MAX {
            return Err(KlvEncodeError::OutOfRange {
                tag: 3,
                value: v as f64,
                min: 0.0,
                max: V6_MAX as f64,
                hint: None,
            });
        }
        emit_var_u64(out, 3, v)?;
    } else {
        unset.emit(out, 3)?;
    }
    if let Some(v) = pack.priority {
        emit_tlv(out, 4, &[v])?;
    } else {
        unset.emit(out, 4)?;
    }
    if let Some(v) = pack.confidence_level {
        emit_tlv(out, 5, &[v])?;
    } else {
        unset.emit(out, 5)?;
    }
    if let Some(v) = pack.history {
        emit_var(out, 6, v as u32)?;
    } else {
        unset.emit(out, 6)?;
    }
    if let Some(v) = pack.percentage_of_target_pixels {
        emit_tlv(out, 7, &[v])?;
    } else {
        unset.emit(out, 7)?;
    }
    if let Some(v) = pack.target_color {
        emit_tlv(out, 8, &v)?;
    } else {
        unset.emit(out, 8)?;
    }
    if let Some(v) = pack.target_intensity {
        if v as u64 > V3_MAX {
            return Err(KlvEncodeError::OutOfRange {
                tag: 9,
                value: v as f64,
                min: 0.0,
                max: V3_MAX as f64,
                hint: None,
            });
        }
        emit_var(out, 9, v)?;
    } else {
        unset.emit(out, 9)?;
    }

    // IMAPB fields. Tags 10/11/13/14/15/16 use 3-byte IMAPB per
    // §10.2.2.11/.12/.14/.15/.16/.17 over [-19.2°, 19.2°]. Tag 12
    // uses 2-byte IMAPB per §10.2.2.13 over [-900 m, 19000 m].
    if let Some(v) = pack.centroid_lat_offset
        && !unset.signals_end(10, v, -19.2, 19.2)
    {
        emit_imapb_n(out, 10, v, -19.2, 19.2, 3)?;
    } else {
        unset.emit_imapb(out, 10, 3)?;
    }
    if let Some(v) = pack.centroid_lon_offset
        && !unset.signals_end(11, v, -19.2, 19.2)
    {
        emit_imapb_n(out, 11, v, -19.2, 19.2, 3)?;
    } else {
        unset.emit_imapb(out, 11, 3)?;
    }
    if let Some(v) = pack.centroid_hae
        && !unset.signals_end(12, v, -900.0, 19000.0)
    {
        emit_imapb_n(out, 12, v, -900.0, 19000.0, 2)?;
    } else {
        unset.emit_imapb(out, 12, 2)?;
    }
    if let Some(v) = pack.bbox_top_left_lat_offset
        && !unset.signals_end(13, v, -19.2, 19.2)
    {
        emit_imapb_n(out, 13, v, -19.2, 19.2, 3)?;
    } else {
        unset.emit_imapb(out, 13, 3)?;
    }
    if let Some(v) = pack.bbox_top_left_lon_offset
        && !unset.signals_end(14, v, -19.2, 19.2)
    {
        emit_imapb_n(out, 14, v, -19.2, 19.2, 3)?;
    } else {
        unset.emit_imapb(out, 14, 3)?;
    }
    if let Some(v) = pack.bbox_bottom_right_lat_offset
        && !unset.signals_end(15, v, -19.2, 19.2)
    {
        emit_imapb_n(out, 15, v, -19.2, 19.2, 3)?;
    } else {
        unset.emit_imapb(out, 15, 3)?;
    }
    if let Some(v) = pack.bbox_bottom_right_lon_offset
        && !unset.signals_end(16, v, -19.2, 19.2)
    {
        emit_imapb_n(out, 16, v, -19.2, 19.2, 3)?;
    } else {
        unset.emit_imapb(out, 16, 3)?;
    }

    if let Some(ref bytes) = pack.target_location {
        emit_tlv(out, 17, bytes)?;
    } else {
        unset.emit(out, 17)?;
    }
    if let Some(ref bytes) = pack.geospatial_contour_series {
        emit_tlv(out, 18, bytes)?;
    } else {
        unset.emit(out, 18)?;
    }
    if let Some(v) = pack.centroid_pix_row {
        if v > V4_MAX {
            return Err(KlvEncodeError::OutOfRange {
                tag: 19,
                value: v as f64,
                min: 0.0,
                max: V4_MAX as f64,
                hint: None,
            });
        }
        emit_var_u64(out, 19, v)?;
    } else {
        unset.emit(out, 19)?;
    }
    if let Some(v) = pack.centroid_pix_col {
        if v > V4_MAX {
            return Err(KlvEncodeError::OutOfRange {
                tag: 20,
                value: v as f64,
                min: 0.0,
                max: V4_MAX as f64,
                hint: None,
            });
        }
        emit_var_u64(out, 20, v)?;
    } else {
        unset.emit(out, 20)?;
    }
    if let Some(v) = pack.algorithm_id {
        if v as u64 > V3_MAX {
            return Err(KlvEncodeError::OutOfRange {
                tag: 22,
                value: v as f64,
                min: 0.0,
                max: V3_MAX as f64,
                hint: None,
            });
        }
        emit_var(out, 22, v)?;
    } else {
        unset.emit(out, 22)?;
    }
    if let Some(v) = pack.detection_status {
        emit_tlv(out, 23, &[v])?;
    } else {
        unset.emit(out, 23)?;
    }
    if let Some(ref bytes) = pack.vmask {
        emit_tlv(out, 101, bytes)?;
    } else {
        unset.emit(out, 101)?;
    }
    if let Some(ref bytes) = pack.vtracker {
        emit_tlv(out, 104, bytes)?;
    } else {
        unset.emit(out, 104)?;
    }
    if let Some(ref bytes) = pack.vchip {
        emit_tlv(out, 105, bytes)?;
    } else {
        unset.emit(out, 105)?;
    }
    if let Some(ref bytes) = pack.vchip_series {
        emit_tlv(out, 106, bytes)?;
    } else {
        unset.emit(out, 106)?;
    }
    if let Some(ref bytes) = pack.vobject_series {
        emit_tlv(out, 107, bytes)?;
    } else {
        unset.emit(out, 107)?;
    }

    // Unknown tags preserved last (ST 0107.5 §6), each as the one tag
    // byte the pack's syntax has (ST 0903.6 §10.2 → §9.2: label byte 6 =
    // 0x03); a tag above 255 cannot be written in a pack.
    for field in &pack.unknown {
        // Reject reserved/typed pack tags before emitting. Without this
        // guard, a caller-constructed typed tag (e.g. Tag 5 = Confidence
        // Level) in `unknown` would produce a duplicate. The `unknown`
        // vec is for forward-compat pass-through only. Mirrors
        // st0601::encode::write_unknown_fields and st0102/st0903 guards.
        if is_typed_tag(field.tag, super::model::pack_lookup) {
            return Err(KlvEncodeError::ReservedTagInUnknown { tag: field.tag });
        }
        emit_one_byte_tlv(field.tag, &field.value, out)?;
    }

    Ok(out.len() - start)
}

/// Number of bytes `pack` would occupy when encoded. Mirrors
/// `write_pack`'s field-by-field structure.
pub(crate) fn encoded_len(pack: &VTargetPack) -> usize {
    use crate::klv::length::{ber_len, ber_oid_len_u64, var_uint_min_len};

    fn tlv_len(value_len: usize) -> usize {
        1 /* tag */ + ber_len(value_len) + value_len
    }

    let unset = unset_items(pack);
    let mut total = ber_oid_len_u64(pack.target_id);
    if let Some(v) = pack.centroid_pixel {
        total += tlv_len(var_uint_min_len(v));
    } else {
        total += unset.len(1);
    }
    if let Some(v) = pack.bbox_top_left_pixel {
        total += tlv_len(var_uint_min_len(v));
    } else {
        total += unset.len(2);
    }
    if let Some(v) = pack.bbox_bottom_right_pixel {
        total += tlv_len(var_uint_min_len(v));
    } else {
        total += unset.len(3);
    }
    if pack.priority.is_some() {
        total += tlv_len(1);
    } else {
        total += unset.len(4);
    }
    if pack.confidence_level.is_some() {
        total += tlv_len(1);
    } else {
        total += unset.len(5);
    }
    if let Some(v) = pack.history {
        total += tlv_len(var_uint_min_len(v as u64));
    } else {
        total += unset.len(6);
    }
    if pack.percentage_of_target_pixels.is_some() {
        total += tlv_len(1);
    } else {
        total += unset.len(7);
    }
    if pack.target_color.is_some() {
        total += tlv_len(3);
    } else {
        total += unset.len(8);
    }
    if let Some(v) = pack.target_intensity {
        total += tlv_len(var_uint_min_len(v as u64));
    } else {
        total += unset.len(9);
    }
    if pack.centroid_lat_offset.is_some() {
        total += tlv_len(3);
    } else {
        total += unset.imapb_len(10, 3);
    }
    if pack.centroid_lon_offset.is_some() {
        total += tlv_len(3);
    } else {
        total += unset.imapb_len(11, 3);
    }
    if pack.centroid_hae.is_some() {
        total += tlv_len(2);
    } else {
        total += unset.imapb_len(12, 2);
    }
    if pack.bbox_top_left_lat_offset.is_some() {
        total += tlv_len(3);
    } else {
        total += unset.imapb_len(13, 3);
    }
    if pack.bbox_top_left_lon_offset.is_some() {
        total += tlv_len(3);
    } else {
        total += unset.imapb_len(14, 3);
    }
    if pack.bbox_bottom_right_lat_offset.is_some() {
        total += tlv_len(3);
    } else {
        total += unset.imapb_len(15, 3);
    }
    if pack.bbox_bottom_right_lon_offset.is_some() {
        total += tlv_len(3);
    } else {
        total += unset.imapb_len(16, 3);
    }
    if let Some(ref b) = pack.target_location {
        total += tlv_len(b.len());
    } else {
        total += unset.len(17);
    }
    if let Some(ref b) = pack.geospatial_contour_series {
        total += tlv_len(b.len());
    } else {
        total += unset.len(18);
    }
    if let Some(v) = pack.centroid_pix_row {
        total += tlv_len(var_uint_min_len(v));
    } else {
        total += unset.len(19);
    }
    if let Some(v) = pack.centroid_pix_col {
        total += tlv_len(var_uint_min_len(v));
    } else {
        total += unset.len(20);
    }
    if let Some(v) = pack.algorithm_id {
        total += tlv_len(var_uint_min_len(v as u64));
    } else {
        total += unset.len(22);
    }
    if pack.detection_status.is_some() {
        total += tlv_len(1);
    } else {
        total += unset.len(23);
    }
    if let Some(ref b) = pack.vmask {
        total += tlv_len(b.len());
    } else {
        total += unset.len(101);
    }
    if let Some(ref b) = pack.vtracker {
        total += tlv_len(b.len());
    } else {
        total += unset.len(104);
    }
    if let Some(ref b) = pack.vchip {
        total += tlv_len(b.len());
    } else {
        total += unset.len(105);
    }
    if let Some(ref b) = pack.vchip_series {
        total += tlv_len(b.len());
    } else {
        total += unset.len(106);
    }
    if let Some(ref b) = pack.vobject_series {
        total += tlv_len(b.len());
    } else {
        total += unset.len(107);
    }
    // Unknown tags: one tag byte + BER length + value (mirrors `write_pack`).
    for field in &pack.unknown {
        total += tlv_len(field.value.len());
    }
    total
}
