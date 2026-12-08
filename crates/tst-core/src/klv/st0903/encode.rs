//! ST 0903 encode entry points: `encode`, `encode_to_vec`,
//! `encode_standalone`, `encode_to_vec_standalone`, `encoded_len_standalone`,
//! `encoded_len`.

use crate::error::KlvEncodeError;
use crate::klv::pack::{emit_ber_oid_tlv, is_typed_tag};
use crate::klv::st0903::emit::UnsetItems;
use crate::klv::st0903::model::VmtiLs;
use crate::klv::st0903::tags::{STANDALONE_REQUIRED, TAGS};
use crate::klv::st0903::vtarget_pack::model::PACK_TAGS;
use crate::klv::st0903::{VMTI_LS_UL, rules, vtarget_pack};
use alloc::vec::Vec;

/// Encode a VMTI Local Set **body** (no UL prefix, no outer BER length,
/// no Tag 1 checksum).
///
/// This is the **embedded-VMTI** entry point per ST 0903.6 §10 — used
/// when the VMTI LS rides inside another KLV carrier (most commonly
/// ST 0601 Tag 74). The Tag 1 checkSum is **always omitted** per
/// ST 0903.6-120 ("where the VMTI LS is embedded-VMTI, the VMTI LS
/// checkSum (Item 1) shall be omitted"). Any value the caller stored in
/// [`VmtiLs::checksum`] is silently dropped — the field exists for
/// decode-side fidelity only.
///
/// For **standalone-VMTI** carriage (separate KLV PID, wrapped as
/// `[VMTI_LS_UL:16][outer BER length][body][Tag 1 checksum TLV]`), use
/// [`encode_standalone`] / [`encode_to_vec_standalone`], which compute
/// the running 16-bit checksum per §10.1.1 and append Tag 1 last.
///
/// Fields are emitted in ascending tag order (2, 3, 4, 5, 6, 8, 9, 10,
/// 11, 12, 13, 101, 102, 103); Tag 7 (`motionImageryFrameNumber`) is
/// deprecated in v6 and never emitted. An unset IMAPB item (Item 11 or 12,
/// Items 10 to 16 of a pack) with an entry in `imapb_specials` is written at
/// its place as the last entry's special, at the item's length (and so is a
/// field that holds the range end its last entry, an out-of-range signal,
/// stands for: what a decode of the signal leaves); else an
/// unset item listed in `zero_length_tags` is written at its place with a
/// zero length (every item but the checksum and the mandatory Items 4 and 6;
/// Item 101 only while `targets` is empty). Any other set field wins, and an entry for another tag writes nothing.
/// Preserved `unknown` tags are appended last, each with its BER-OID tag
/// (ST 0107.5 §6; ST 0903.6 §9.2).
///
/// Round-trip property: `decode(encode_to_vec(&ls)?)?` reproduces all
/// typed fields, the specials and zero-length items the encoders write and
/// the preserved unknowns of `ls` (modulo IMAPB quantization on `horizontal_fov` /
/// `vertical_fov`, the dropped `checksum` field, and one entry per tag in
/// tag order). `field_errors` is a decode-time diagnostic and is not
/// emitted on encode.
///
/// # Errors
/// - [`KlvEncodeError::OutOfRange`] if `horizontal_fov` /
///   `vertical_fov` (or any per-target IMAPB float field) falls
///   outside its declared range, or a special written for one carries a
///   payload its length does not hold (with that item's tag), or if Item 5, 6,
///   8 or 9 is above 16 777 215 (V3: three bytes), and with tag 0 for a
///   `target_id` of 2^63 or more (ST 0903.6 Table 10: V9).
/// - [`KlvEncodeError::RecordTooLarge`] if a TLV's declared length
///   would overflow BER encoding.
pub fn encode(ls: &VmtiLs, out: &mut Vec<u8>) -> Result<(), KlvEncodeError> {
    encode_body(ls, out, false)
}

/// [`encode`] of the body of a set in standalone carriage when
/// `standalone`, where Items 2, 11, 12 and 13 are mandatory too.
fn encode_body(ls: &VmtiLs, out: &mut Vec<u8>, standalone: bool) -> Result<(), KlvEncodeError> {
    use crate::klv::length::write_ber;
    use crate::klv::st0903::emit::{emit_imapb_n, emit_tlv, emit_var};

    let unset = unset_items(ls, standalone);
    // Embedded-VMTI body: Tag 1 (checkSum) is omitted per ST 0903.6-120.
    // Tag 2 (precisionTimeStamp) first per ST 0903.4-14 — since Tag 1
    // is now absent, ascending-tag-order naturally places Tag 2 first.
    // Tag 7 (deprecated) is intentionally skipped (no struct field).
    if let Some(v) = ls.precision_time_stamp {
        emit_tlv(out, 2, &v.to_be_bytes())?;
    } else {
        unset.emit(out, 2)?;
    }
    if let Some(ref s) = ls.vmti_system_name {
        emit_tlv(out, 3, string_value(s))?;
    } else {
        unset.emit(out, 3)?;
    }
    if let Some(v) = ls.version_number {
        emit_var(out, 4, v as u32)?;
    } else {
        unset.emit(out, 4)?;
    }
    if let Some(v) = ls.total_targets_in_frame {
        emit_v3(out, 5, v)?;
    } else {
        unset.emit(out, 5)?;
    }
    if let Some(v) = ls.num_targets_reported {
        emit_v3(out, 6, v)?;
    } else {
        unset.emit(out, 6)?;
    }
    if let Some(v) = ls.frame_width {
        emit_v3(out, 8, v)?;
    } else {
        unset.emit(out, 8)?;
    }
    if let Some(v) = ls.frame_height {
        emit_v3(out, 9, v)?;
    } else {
        unset.emit(out, 9)?;
    }
    if let Some(ref s) = ls.source_sensor {
        emit_tlv(out, 10, string_value(s))?;
    } else {
        unset.emit(out, 10)?;
    }
    // Top-level FOV tags use IMAPB(0, 180, 2) per §10.1.11 + §10.1.12.
    if let Some(v) = ls.horizontal_fov
        && !unset.signals_end(11, v, 0.0, 180.0)
    {
        emit_imapb_n(out, 11, v, 0.0, 180.0, 2)?;
    } else {
        unset.emit_imapb(out, 11, 2)?;
    }
    if let Some(v) = ls.vertical_fov
        && !unset.signals_end(12, v, 0.0, 180.0)
    {
        emit_imapb_n(out, 12, v, 0.0, 180.0, 2)?;
    } else {
        unset.emit_imapb(out, 12, 2)?;
    }
    if let Some(ref bytes) = ls.miis_id {
        emit_tlv(out, 13, bytes)?;
    } else {
        unset.emit(out, 13)?;
    }

    // VTargetSeries (Tag 101). Each pack is BER-length-prefixed inside
    // the series payload (matches `decode_vtarget_series` framing).
    if !ls.targets.is_empty() {
        let mut series = Vec::new();
        for pack in &ls.targets {
            let mut pack_bytes = Vec::new();
            vtarget_pack::write_pack(pack, &mut pack_bytes)?;
            let mut len_buf = [0u8; 9];
            let len_n = write_ber(pack_bytes.len(), &mut len_buf)?;
            series.extend_from_slice(&len_buf[..len_n]);
            series.extend_from_slice(&pack_bytes);
        }
        emit_tlv(out, 101, &series)?;
    } else {
        unset.emit(out, 101)?;
    }

    if let Some(ref bytes) = ls.algorithm_series {
        emit_tlv(out, 102, bytes)?;
    } else {
        unset.emit(out, 102)?;
    }
    if let Some(ref bytes) = ls.ontology_series {
        emit_tlv(out, 103, bytes)?;
    } else {
        unset.emit(out, 103)?;
    }

    // Unknown tags last (preserves them per ST 0107.5 §6). Tag IDs use
    // multi-byte BER-OID encoding per ST 0107.5 §6.3.1 for values ≥ 128,
    // so a future ST 0903.7+ tag in the unknown bucket round-trips
    // losslessly. Tags 1..=103 (the §10.1 typed universe) are all ≤ 127
    // and encode as a single byte, byte-identical to a raw single-byte tag.
    // `encoded_len` mirrors this via `ber_oid_len(field.tag)`.
    for field in &ls.unknown {
        // Reject reserved/typed tags before emitting. Without this guard,
        // a caller-constructed typed tag (e.g. Tag 4 = Version Number)
        // in `unknown` would produce a duplicate that ST 0903 decode_strict
        // rejects as DuplicateTag. The `unknown` vec is for forward-compat
        // pass-through only. Mirrors st0601::encode::write_unknown_fields.
        if is_typed_tag(field.tag, super::tags::lookup) {
            return Err(KlvEncodeError::ReservedTagInUnknown { tag: field.tag });
        }
        emit_ber_oid_tlv(field.tag, &field.value, out)?;
    }

    Ok(())
}

/// What `ls`'s `imapb_specials` and `zero_length_tags` make the encoders
/// write for an item whose field is unset (or holds the range end its
/// out-of-range signal stands for). A mandatory item always has a
/// positive length (ST 0107.4-16): an entry for Item 4 or 6, and in
/// standalone carriage for Item 2, 11, 12 or 13, writes nothing.
fn unset_items(ls: &VmtiLs, standalone: bool) -> UnsetItems<2> {
    let mut unset = UnsetItems::new(11, &ls.imapb_specials, &ls.zero_length_tags);
    for spec in TAGS.iter().filter(|spec| spec.required) {
        unset.never_zero_length(spec.id);
    }
    if standalone {
        for tag in STANDALONE_REQUIRED {
            unset.never_zero_length(tag);
        }
    }
    unset
}

/// The value bytes of a string item. The empty string is one NUL (ST
/// 0107.5 §6.3.3.2): a zero-length item means "unknown" (ST 0107.4-17).
fn string_value(s: &str) -> &[u8] {
    if s.is_empty() { &[0] } else { s.as_bytes() }
}

/// Items 5, 6, 8 and 9 are V3 (ST 0903.6 §10.1): a value above 2^24 − 1
/// would need a fourth byte, which no decoder of the set reads.
fn emit_v3(out: &mut Vec<u8>, tag: u8, v: u32) -> Result<(), KlvEncodeError> {
    const V3_MAX: u32 = (1 << 24) - 1;
    if v > V3_MAX {
        return Err(KlvEncodeError::OutOfRange {
            tag: u32::from(tag),
            value: f64::from(v),
            min: 0.0,
            max: f64::from(V3_MAX),
            hint: None,
        });
    }
    crate::klv::st0903::emit::emit_var(out, tag, v)
}

/// Encode a VMTI Local Set into a fresh `Vec<u8>`. Convenience over
/// [`encode`] when the caller has no pre-sized buffer.
///
/// # Errors
/// Returns the same [`KlvEncodeError`] variants as [`encode`].
pub fn encode_to_vec(ls: &VmtiLs) -> Result<Vec<u8>, KlvEncodeError> {
    let mut out = Vec::new();
    encode(ls, &mut out)?;
    Ok(out)
}

/// Encode a VMTI Local Set as a **standalone-VMTI** wire record:
/// `[VMTI_LS_UL:16][outer BER length][body][Tag 1 checkSum TLV]`.
///
/// Per ST 0903.4-17 / ST 0903.6-119, standalone-VMTI MUST place
/// Tag 1 last. Per ST 0903.6 §10.1.1, the Tag 1 value is the running
/// 16-bit unsigned summation of all bytes from the first byte of the
/// VMTI LS's UL through the last byte of the Tag 1 length (i.e. up to
/// but not including the 2-byte Tag 1 value itself). This function
/// computes the checksum from the assembled framing; any value the
/// caller stored in [`VmtiLs::checksum`] is ignored.
///
/// In this carriage Items 2, 11, 12 and 13 are mandatory too, so an entry
/// in `zero_length_tags` naming them writes nothing (ST 0107.4-16); a
/// special for Item 11 or 12 is still written.
///
/// The function writes directly into `out`, returning the number of
/// bytes written. Use [`encode_to_vec_standalone`] when the caller
/// has no pre-sized buffer.
///
/// # Errors
/// - [`KlvEncodeError::BufferTooSmall`] if `out` is shorter than
///   [`encoded_len_standalone`].
/// - [`KlvEncodeError::OutOfRange`] / [`KlvEncodeError::RecordTooLarge`]
///   per [`encode`].
pub fn encode_standalone(ls: &VmtiLs, out: &mut [u8]) -> Result<usize, KlvEncodeError> {
    use crate::klv::checksum::checksum_running_sum_16;
    use crate::klv::length::{ber_len, write_ber};

    // Build the body (no Tag 1, no UL) into a temporary Vec — exactly
    // what `encode` produces today.
    let mut body: Vec<u8> = Vec::with_capacity(256);
    encode_body(ls, &mut body, true)?;

    // Tag 1 TLV is 4 bytes: tag (0x01) + length (0x02) + 2-byte value.
    const TAG1_TLV_LEN: usize = 4;
    let body_len_with_checksum = body.len() + TAG1_TLV_LEN;
    let outer_len_bytes = ber_len(body_len_with_checksum);
    let total = 16 + outer_len_bytes + body_len_with_checksum;

    if out.len() < total {
        return Err(KlvEncodeError::BufferTooSmall {
            needed: total,
            got: out.len(),
        });
    }

    // 1) UL
    out[..16].copy_from_slice(&VMTI_LS_UL);
    // 2) Outer BER length (covers body + Tag 1 TLV)
    let written = write_ber(body_len_with_checksum, &mut out[16..])?;
    let body_offset = 16 + written;
    // 3) Body bytes (Tag 2 onward in ascending order)
    out[body_offset..body_offset + body.len()].copy_from_slice(&body);
    // 4) Tag 1 (checksum) tag + length
    let cksum_tag_offset = body_offset + body.len();
    out[cksum_tag_offset] = 0x01; // tag 1
    out[cksum_tag_offset + 1] = 0x02; // length 2
    // 5) Compute checksum across [UL .. start of checksum value] per
    //    ST 0903.6 §10.1.1. Same running-sum algorithm as ST 0601 §6.3.
    let cksum_value_offset = cksum_tag_offset + 2;
    let cksum = checksum_running_sum_16(&out[..cksum_value_offset]);
    out[cksum_value_offset] = (cksum >> 8) as u8;
    out[cksum_value_offset + 1] = cksum as u8;
    Ok(total)
}

/// Encode a VMTI Local Set as a standalone-VMTI wire record into a
/// fresh `Vec<u8>`. Convenience over [`encode_standalone`] when the
/// caller has no pre-sized buffer.
///
/// # Errors
/// Returns the same [`KlvEncodeError`] variants as [`encode_standalone`].
/// (`KlvEncodeError::BufferTooSmall` cannot fire on this path — the
/// buffer is pre-sized via [`encoded_len_standalone`].)
pub fn encode_to_vec_standalone(ls: &VmtiLs) -> Result<Vec<u8>, KlvEncodeError> {
    let n = encoded_len_standalone(ls);
    let mut buf = vec![0u8; n];
    let written = encode_standalone(ls, &mut buf)?;
    buf.truncate(written);
    Ok(buf)
}

/// Number of wire bytes that [`encode_standalone`] would produce for
/// `ls` — body + 16 (UL) + outer BER length + 4 (Tag 1 TLV).
pub fn encoded_len_standalone(ls: &VmtiLs) -> usize {
    use crate::klv::length::ber_len;
    let body_len = body_len(ls, true);
    // Tag 1 TLV is always exactly 4 bytes (tag + len + 2-byte value).
    let body_len_with_checksum = body_len + 4;
    16 + ber_len(body_len_with_checksum) + body_len_with_checksum
}

/// Number of wire bytes that [`encode`] would produce for `ls`. Mirrors
/// `encode`'s field-by-field structure so the two cannot drift.
pub fn encoded_len(ls: &VmtiLs) -> usize {
    body_len(ls, false)
}

/// [`encoded_len`] of the body [`encode_body`] writes.
fn body_len(ls: &VmtiLs, standalone: bool) -> usize {
    use crate::klv::length::{ber_len, ber_oid_len, var_uint_min_len};

    fn tlv_len(value_len: usize) -> usize {
        1 /* tag */ + ber_len(value_len) + value_len
    }

    let unset = unset_items(ls, standalone);
    let mut total = 0usize;
    // Tag 1 (checkSum) is omitted by `encode` per ST 0903.6-120; no
    // size contribution.
    if ls.precision_time_stamp.is_some() {
        total += tlv_len(8);
    } else {
        total += unset.len(2);
    }
    if let Some(ref s) = ls.vmti_system_name {
        total += tlv_len(string_value(s).len());
    } else {
        total += unset.len(3);
    }
    if let Some(v) = ls.version_number {
        total += tlv_len(var_uint_min_len(v as u64));
    } else {
        total += unset.len(4);
    }
    if let Some(v) = ls.total_targets_in_frame {
        total += tlv_len(var_uint_min_len(v as u64));
    } else {
        total += unset.len(5);
    }
    if let Some(v) = ls.num_targets_reported {
        total += tlv_len(var_uint_min_len(v as u64));
    } else {
        total += unset.len(6);
    }
    if let Some(v) = ls.frame_width {
        total += tlv_len(var_uint_min_len(v as u64));
    } else {
        total += unset.len(8);
    }
    if let Some(v) = ls.frame_height {
        total += tlv_len(var_uint_min_len(v as u64));
    } else {
        total += unset.len(9);
    }
    if let Some(ref s) = ls.source_sensor {
        total += tlv_len(string_value(s).len());
    } else {
        total += unset.len(10);
    }
    if ls.horizontal_fov.is_some() {
        total += tlv_len(2);
    } else {
        total += unset.imapb_len(11, 2);
    }
    if ls.vertical_fov.is_some() {
        total += tlv_len(2);
    } else {
        total += unset.imapb_len(12, 2);
    }
    if let Some(ref bytes) = ls.miis_id {
        total += tlv_len(bytes.len());
    } else {
        total += unset.len(13);
    }
    if !ls.targets.is_empty() {
        let mut series_len = 0usize;
        for pack in &ls.targets {
            let pack_len = vtarget_pack::encoded_len(pack);
            series_len += ber_len(pack_len) + pack_len;
        }
        total += tlv_len(series_len);
    } else {
        total += unset.len(101);
    }
    if let Some(ref bytes) = ls.algorithm_series {
        total += tlv_len(bytes.len());
    } else {
        total += unset.len(102);
    }
    if let Some(ref bytes) = ls.ontology_series {
        total += tlv_len(bytes.len());
    } else {
        total += unset.len(103);
    }
    // Unknown tags use BER-OID tag + BER length + value (mirrors the
    // `write_ber_oid` emit in `encode`). For tags ≤ 127 (the §10.1
    // typed universe), `ber_oid_len(tag) == 1` so this collapses to
    // the same byte count as `tlv_len(value.len())`.
    for field in &ls.unknown {
        total += ber_oid_len(field.tag) + ber_len(field.value.len()) + field.value.len();
    }
    total
}

// ---------------------------------------------------------------------------
// Strict-compliance encoders
// ---------------------------------------------------------------------------

/// Encode a VMTI Local Set body (embedded mode) with strict conformance
/// validation per MISB ST 0903.
///
/// This is the strict variant of [`encode_to_vec`]. The default lenient
/// path stays unchanged — this function is opt-in.
///
/// # Validation applied (embedded mode)
///
/// **Required top-level items** (symmetric with [`super::decode_strict`];
/// a zero-length entry does not stand for one):
/// - Tag 4 `version_number` — "VMTI LS Version Number" (ST 0903.5-99, unconditionally required).
/// - Tag 6 `num_targets_reported` — "Number of Targets Reported" (ST 0903.4-19).
///
/// **Per VTargetPack:**
/// - Each pack must have ≥1 TLV item the encoder writes beyond `target_id`
///   (ST 0903.4-10): a field, an `unknown` entry, a special or a zero-length
///   item (`decode_strict` accepts a pack that holds only one); empty packs
///   → [`KlvEncodeError::VTargetPackEmpty`].
/// - `target_id` values must be unique across `ls.targets`
///   (ST 0903.6-126); duplicates → [`KlvEncodeError::DuplicateTargetId`].
/// - `priority`, `confidence_level`, `percentage_of_target_pixels` and
///   `detection_status` must hold a value ST 0903.6 allows (§10.2.2.5,
///   .6, .8, Table 5).
///
/// **Strings:** `vmti_system_name` at most 32 characters, `source_sensor`
/// at most 128 (§10.1.3, §10.1.10), as [`super::decode_strict`] reads them.
///
/// **Record rules** (after the checks above): no zero where an item's
/// range starts at one (version, frame width and height, pixel numbers,
/// row, column); a pixel number needs the frame width (ST 0903.6-121); a
/// row needs its column and the reverse (ST 0903.4-37, -38); an
/// Active-Moving or Active-Stopped target needs a centroid, a row and
/// column, or both bounding-box corners (ST 0903.6-127, -128).
///
/// **Repeats:** an unknown tag at most once at the top level and in each
/// pack (ST 0903.5-98), as `decode_strict` reads them.
///
/// [`super::decode_strict`] refuses the same records; for a record with
/// several defects the two may name different ones.
///
/// Parent-relative offset tags (10/11/13/14/15/16) are **allowed** in
/// embedded mode — they reference the parent ST 0601 telemetry frame. Use
/// [`encode_standalone_strict_compliance`] for standalone carriage which
/// forbids them.
///
/// # Errors
///
/// - [`KlvEncodeError::MissingMandatoryItem`] if `version_number` or
///   `num_targets_reported` is `None`.
/// - [`KlvEncodeError::VTargetPackEmpty`] if any pack has no TLV items.
/// - [`KlvEncodeError::DuplicateTargetId`] if any `target_id` repeats.
/// - [`KlvEncodeError::StringTooLong`] for a name over its cap.
/// - [`KlvEncodeError::OutOfRange`] for a one-byte pack item outside its
///   range, or a zero where the range starts at one.
/// - [`KlvEncodeError::InvalidFieldValue`] for a record rule's missing
///   companion item.
/// - All [`KlvEncodeError`] variants from [`encode_to_vec`] once the
///   precondition gate passes.
pub fn encode_strict_compliance(ls: &VmtiLs) -> Result<Vec<u8>, KlvEncodeError> {
    validate_vtargets(ls)?;
    // Every item's own checks (in the encoder too) before the record rules.
    let bytes = encode_to_vec(ls)?;
    refuse(rules::first_violation(ls))?;
    Ok(bytes)
}

/// Encode a VMTI Local Set as a standalone wire record with strict
/// conformance validation per MISB ST 0903.
///
/// This is the strict variant of [`encode_to_vec_standalone`]. The
/// default lenient path stays unchanged — this function is opt-in.
///
/// # Validation applied
///
/// All checks from [`encode_strict_compliance`] (embedded mode), plus:
///
/// **Additional standalone-required top-level items:**
/// - Tag 2 `precision_time_stamp` — "Precision Time Stamp" (ST 0903.6-117).
/// - Tag 11 `horizontal_fov` — "VMTI Horizontal FOV" (ST 0903.6-122).
/// - Tag 12 `vertical_fov` — "VMTI Vertical FOV" (ST 0903.6-123).
/// - Tag 13 `miis_id` — "MIIS Core Identifier" (ST 0903.6-125).
///
/// A special in `imapb_specials` is the value of Item 11 or 12, as
/// [`super::decode_standalone_strict`] reads it.
///
/// **Forbidden per-pack offset tags** (ST 0903.6-116): offset tags
/// 10/11/13/14/15/16 (parent-relative; meaningless without an ST 0601
/// parent) must be absent from every [`VTargetPack`](vtarget_pack::VTargetPack) in `ls.targets`:
/// neither set nor written as a special or a zero-length item. Tag 12
/// (`centroid_hae`) is absolute height — not forbidden.
///
/// **Then:** an Active-Moving, Active-Stopped or Active-Coasting target
/// needs a `target_location` (ST 0903.6-130), and `miis_id` must be an
/// identifier [`crate::klv::st1204::decode`] accepts (§10.1.13).
///
/// # Errors
///
/// All errors from [`encode_strict_compliance`], plus:
/// - [`KlvEncodeError::MissingMandatoryItem`] for missing standalone
///   required items (tags 2/11/12/13).
/// - [`KlvEncodeError::ForbiddenStandaloneOffset`] if any pack carries
///   an offset tag.
/// - [`KlvEncodeError::InvalidFieldValue`] for a target without its
///   location, or an identifier ST 1204 does not accept.
pub fn encode_standalone_strict_compliance(ls: &VmtiLs) -> Result<Vec<u8>, KlvEncodeError> {
    validate_vtargets(ls)?;
    validate_standalone(ls)?;
    let bytes = encode_to_vec_standalone(ls)?;
    refuse(rules::first_violation(ls))?;
    refuse(rules::first_standalone_violation(ls))?;
    Ok(bytes)
}

/// The encoder's error for a record rule: a zero where the range starts at
/// one is out of range, a missing companion item an invalid value.
fn refuse(violation: Option<rules::Violation>) -> Result<(), KlvEncodeError> {
    let Some(v) = violation else {
        return Ok(());
    };
    Err(match v.rule {
        rules::Rule::Zero { max } => KlvEncodeError::OutOfRange {
            tag: v.tag,
            value: 0.0,
            min: 1.0,
            max,
            hint: None,
        },
        rules::Rule::Relation(reason) => KlvEncodeError::InvalidFieldValue { tag: v.tag, reason },
    })
}

/// Validate per-target constraints required in BOTH embedded and standalone
/// VMTI carriage:
/// - Required top-level items {4, 6} present (symmetric with
///   `decode_strict`'s required-tag gate).
/// - Every VTargetPack has ≥1 TLV item (ST 0903.4-10).
/// - All `target_id` values are unique (ST 0903.6-126).
fn validate_vtargets(ls: &VmtiLs) -> Result<(), KlvEncodeError> {
    use crate::klv::st0903::vtarget_pack::{vtarget_u8_in_range, vtarget_u8_range};

    // ST 0903.5-98: an item once per Local Set instance; `decode_strict`
    // refuses a repeated unknown tag too.
    let mut top = alloc::collections::BTreeSet::new();
    if let Some(f) = ls.unknown.iter().find(|f| !top.insert(f.tag)) {
        return Err(repeated(f.tag));
    }

    // The two name caps count characters (V32, V128), as `decode_strict`
    // does.
    if ls
        .vmti_system_name
        .as_ref()
        .is_some_and(|s| s.chars().count() > 32)
    {
        return Err(KlvEncodeError::StringTooLong { tag: 3, max: 32 });
    }
    if ls
        .source_sensor
        .as_ref()
        .is_some_and(|s| s.chars().count() > 128)
    {
        return Err(KlvEncodeError::StringTooLong { tag: 10, max: 128 });
    }

    // Required top-level items: {4, 6} — matches the `required: true`
    // flags in `tags.rs` (confirmed by `required_tags_match_spec` test).
    if ls.version_number.is_none() {
        return Err(KlvEncodeError::MissingMandatoryItem {
            tag: 4,
            name: "VMTI LS Version Number",
        });
    }
    if ls.num_targets_reported.is_none() {
        return Err(KlvEncodeError::MissingMandatoryItem {
            tag: 6,
            name: "Number of Targets Reported",
        });
    }

    // Per-pack checks: ≥1 TLV + unique target_id.
    let mut seen_ids = alloc::collections::BTreeSet::new();
    for pack in &ls.targets {
        if !has_any_tlv(pack, &vtarget_pack::unset_items(pack)) {
            return Err(KlvEncodeError::VTargetPackEmpty {
                target_id: pack.target_id,
            });
        }
        // A pack's tags are one byte; one above 255 is the encoder's
        // `TagNotOneByte`.
        let mut seen = [false; 256];
        if let Some(f) = pack.unknown.iter().find(|f| {
            usize::try_from(f.tag)
                .ok()
                .and_then(|i| seen.get_mut(i))
                .is_some_and(|s| core::mem::replace(s, true))
        }) {
            return Err(repeated(f.tag));
        }
        for (tag, v) in [
            (4, pack.priority),
            (5, pack.confidence_level),
            (7, pack.percentage_of_target_pixels),
            (23, pack.detection_status),
        ] {
            if let Some(v) = v
                && !vtarget_u8_in_range(tag, v)
            {
                let range = vtarget_u8_range(tag);
                return Err(KlvEncodeError::OutOfRange {
                    tag,
                    value: f64::from(v),
                    min: f64::from(*range.start()),
                    max: f64::from(*range.end()),
                    hint: None,
                });
            }
        }
        if !seen_ids.insert(pack.target_id) {
            return Err(KlvEncodeError::DuplicateTargetId {
                target_id: pack.target_id,
            });
        }
    }
    Ok(())
}

/// The strict encoders' refusal of a repeated item (ST 0903.5-98).
fn repeated(tag: u32) -> KlvEncodeError {
    KlvEncodeError::InvalidFieldValue {
        tag,
        reason: "an item appears twice in one Local Set (ST 0903.5-98)",
    }
}

/// Validate constraints that apply only to STANDALONE VMTI carriage.
/// Called after [`validate_vtargets`] by [`encode_standalone_strict_compliance`].
fn validate_standalone(ls: &VmtiLs) -> Result<(), KlvEncodeError> {
    // Standalone-required top-level items: {2, 11, 12, 13}. A special is
    // the value of Item 11 or 12, as `decode_standalone_strict` reads it.
    let unset = unset_items(ls, true);
    if ls.precision_time_stamp.is_none() {
        return Err(KlvEncodeError::MissingMandatoryItem {
            tag: 2,
            name: "Precision Time Stamp",
        });
    }
    if ls.horizontal_fov.is_none() && unset.special(11).is_none() {
        return Err(KlvEncodeError::MissingMandatoryItem {
            tag: 11,
            name: "VMTI Horizontal FOV",
        });
    }
    if ls.vertical_fov.is_none() && unset.special(12).is_none() {
        return Err(KlvEncodeError::MissingMandatoryItem {
            tag: 12,
            name: "VMTI Vertical FOV",
        });
    }
    if ls.miis_id.is_none() {
        return Err(KlvEncodeError::MissingMandatoryItem {
            tag: 13,
            name: "MIIS Core Identifier",
        });
    }

    // Forbidden per-pack offset tags (ST 0903.6-116): parent-relative
    // offsets require a parent ST 0601 telemetry frame, which standalone
    // VMTI lacks. Tag 12 (centroid_hae) is ABSOLUTE height — not forbidden.
    for pack in &ls.targets {
        if let Some(tag) = first_forbidden_offset(pack, &vtarget_pack::unset_items(pack)) {
            return Err(KlvEncodeError::ForbiddenStandaloneOffset { tag });
        }
    }
    Ok(())
}

/// Returns `true` if the encoder writes at least one TLV item beyond the
/// leading `target_id` BER-OID: a typed field, an `unknown` entry, or what
/// `unset` holds for an unset item (a special, a listed zero-length item;
/// `decode_strict` accepts a pack that holds only the latter).
///
/// # keep in sync with VTargetPack fields
/// Every Option field in VTargetPack (excluding `target_id` and
/// `field_errors`) must appear in this OR-chain. When a new typed field
/// is added to VTargetPack, add it here.
fn has_any_tlv(
    pack: &crate::klv::st0903::vtarget_pack::VTargetPack,
    unset: &UnsetItems<7>,
) -> bool {
    pack.centroid_pixel.is_some()
        || pack.bbox_top_left_pixel.is_some()
        || pack.bbox_bottom_right_pixel.is_some()
        || pack.priority.is_some()
        || pack.confidence_level.is_some()
        || pack.history.is_some()
        || pack.percentage_of_target_pixels.is_some()
        || pack.target_color.is_some()
        || pack.target_intensity.is_some()
        || pack.centroid_lat_offset.is_some()
        || pack.centroid_lon_offset.is_some()
        || pack.centroid_hae.is_some()
        || pack.bbox_top_left_lat_offset.is_some()
        || pack.bbox_top_left_lon_offset.is_some()
        || pack.bbox_bottom_right_lat_offset.is_some()
        || pack.bbox_bottom_right_lon_offset.is_some()
        || pack.target_location.is_some()
        || pack.geospatial_contour_series.is_some()
        || pack.centroid_pix_row.is_some()
        || pack.centroid_pix_col.is_some()
        || pack.algorithm_id.is_some()
        || pack.detection_status.is_some()
        || pack.vmask.is_some()
        || pack.vtracker.is_some()
        || pack.vchip.is_some()
        || pack.vchip_series.is_some()
        || pack.vobject_series.is_some()
        || !pack.unknown.is_empty()
        || unset.any_special()
        || PACK_TAGS.iter().any(|spec| unset.zero_length(spec.id))
}

/// Returns the tag number of the first forbidden standalone offset tag
/// the encoder writes for the pack (its field, or what `unset` holds for
/// it: a special or a zero-length item), or `None` if the pack is clean.
///
/// Forbidden tags per ST 0903.6-116: 10/11/13/14/15/16
/// (parent-relative lat/lon offsets), whatever they hold, as
/// `decode_standalone_strict` reads them. Tag 12 (centroid_hae) is
/// absolute height — NOT forbidden.
fn first_forbidden_offset(
    pack: &crate::klv::st0903::vtarget_pack::VTargetPack,
    unset: &UnsetItems<7>,
) -> Option<u32> {
    [
        (10, pack.centroid_lat_offset),
        (11, pack.centroid_lon_offset),
        (13, pack.bbox_top_left_lat_offset),
        (14, pack.bbox_top_left_lon_offset),
        (15, pack.bbox_bottom_right_lat_offset),
        (16, pack.bbox_bottom_right_lon_offset),
    ]
    .into_iter()
    .find(|&(tag, field)| {
        field.is_some() || unset.special(tag).is_some() || unset.zero_length(tag as u8)
    })
    .map(|(tag, _)| tag)
}
