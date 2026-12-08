//! Byte-faithful tag-level patching for ST 0601 UAS Datalink local sets.
//!
//! [`patch`] rewrites ONLY the TLVs named by the edits record; every
//! other TLV — unknown/vendor tags and non-canonical BER length forms
//! included — is copied byte-for-byte in original order, and the tag-1
//! checksum is recomputed. This is the surgical primitive for
//! "fix the corner points, touch nothing else" metadata correction;
//! decode→modify→re-encode normalizes TLV order and re-encodes every
//! IMAPB float, which this avoids.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use crate::error::{KlvDecodeError, KlvEncodeError, KlvPatchError};
use crate::klv::checksum::checksum_running_sum_16;
use crate::klv::length::{read_ber, read_ber_oid, rebase_offset, skip_ber_oid, write_ber};
use crate::klv::pack::emit_ber_oid_tlv;

use super::encode::{
    ItemSource, ZeroLengthItems, encode_tag_value, imapb_special_value_bytes, resolve,
    sentinel_value_bytes,
};
use super::model::{OutOfRangePolicy, UasDatalinkLs};
use super::tags::{TAGS, TagSpec, lookup};

/// By-value adapter over [`rebase_offset`](crate::klv::length::rebase_offset)
/// for the `map_err` chains below:
/// rebase a slice-relative decode-error offset to an absolute `raw` offset.
fn rebase_decode_error_offset(mut e: KlvDecodeError, base: usize) -> KlvDecodeError {
    rebase_offset(&mut e, base);
    e
}

#[cfg(test)]
std::thread_local! {
    /// The steps [`patch`] took on this thread.
    static STEPS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// Count one step of work (tests bound the total); nothing outside tests.
#[inline(always)]
fn step() {
    #[cfg(test)]
    STEPS.with(|s| s.set(s.get() + 1));
}

/// The steps [`patch`] takes for `raw` and `edits`.
#[cfg(test)]
pub(super) fn patch_steps(raw: &[u8], edits: &UasDatalinkLs) -> usize {
    STEPS.with(|s| s.set(0));
    patch(raw, edits).expect("patches");
    STEPS.with(|s| s.get())
}

/// The tags met in the input: a bitmap for the one-byte tags, a set for
/// the rest, so the walk stays linear in the number of distinct tags (a
/// list scanned per item made it quadratic for a peer's set).
struct SeenTags {
    low: [bool; 256],
    high: BTreeSet<u32>,
}

impl SeenTags {
    fn new() -> Self {
        Self {
            low: [false; 256],
            high: BTreeSet::new(),
        }
    }

    fn insert(&mut self, tag: u32) {
        step();
        match usize::try_from(tag) {
            Ok(i) if i < 256 => self.low[i] = true,
            _ => {
                self.high.insert(tag);
            }
        }
    }

    fn contains(&self, tag: u32) -> bool {
        step();
        match usize::try_from(tag) {
            Ok(i) if i < 256 => self.low[i],
            _ => self.high.contains(&tag),
        }
    }
}

/// The bytes the edit record gives the typed item `spec`, as the encoder
/// writes them: its value, the sentinel or IMAP special it replays, or no
/// bytes for an item it writes zero-length (`zero_length`, the edit's
/// [`ZeroLengthItems`]); `None` when the edit leaves the item alone.
fn edit_value(
    edits: &UasDatalinkLs,
    zero_length: &ZeroLengthItems,
    spec: &TagSpec,
) -> Result<Option<Vec<u8>>, KlvEncodeError> {
    step();
    // patch keeps strict range behavior; policy is an encode-entry option
    if let Some(value) = encode_tag_value(edits, spec, None, OutOfRangePolicy::Error)? {
        return Ok(Some(value));
    }
    match resolve(edits, spec) {
        Some(ItemSource::Sentinel) => Ok(Some(sentinel_value_bytes(spec))),
        Some(ItemSource::Special(special)) => imapb_special_value_bytes(spec, special).map(Some),
        _ if zero_length.contains(spec.id) => Ok(Some(Vec::new())),
        _ => Ok(None),
    }
}

/// The edit's value for the unknown tag `tag`, if it has one.
fn unknown_edit<'a>(unknown_edits: &BTreeMap<u32, &'a [u8]>, tag: u32) -> Option<&'a [u8]> {
    step();
    unknown_edits.get(&tag).copied()
}

/// Patch named tags in a raw ST 0601 local set; every other TLV is
/// copied verbatim. The edits carrier is a partial [`UasDatalinkLs`]
/// (`UasDatalinkLs::default()` + the fields to change): `Some` fields
/// are re-encoded, `None` fields leave the input untouched.
///
/// Semantics:
/// - An edit is what the encoder writes for the item: a set field's value,
///   the sentinel or IMAP special an entry of `edits.sentinel_tags` /
///   `edits.imapb_specials` replays for an unset field, or a zero-length
///   item for an entry of `edits.zero_length_tags` (an entry for a tag that
///   cannot be sent with a zero length, or for an item the edit gives bytes,
///   writes nothing).
/// - An edited tag PRESENT in the input is re-encoded in place (every
///   occurrence, if the input carries non-compliant duplicates); an
///   existing item is never moved.
/// - A new Item 2 (Precision Time Stamp) is written first (ST 0601.8-09);
///   the other new items are appended in tag order before the trailing
///   checksum (typed tags in table order, then `edits.unknown` in given
///   order) — at the end if there is none.
/// - Re-encoding an edited tag emits a CANONICAL tag/length encoding
///   for that TLV — editing a tag whose input encoding was
///   non-canonical is not a byte-level no-op, even when the new value
///   bytes match the old.
/// - The tag-1 checksum is recomputed iff the input has one
///   (mirror-input). Only the LAST tag-1 occurrence is recomputed;
///   earlier (non-compliant duplicate) occurrences are copied
///   verbatim. The input checksum is NOT verified — `patch` is
///   an editor, not a validator; run [`super::decode`] first if you
///   need validation.
/// - The outer BER length bytes are preserved verbatim when the body
///   size is unchanged; re-encoded canonically otherwise.
/// - Bytes after the declared outer length (e.g. capture padding) are
///   copied to the output verbatim — patch accepts everything lenient
///   decode accepts and copies what it does not understand.
/// - The 16-byte UL is copied verbatim; `edits.universal_label` and
///   `edits.declared_version` are ignored.
/// - `edits.unknown` re-encodes those tags with the given value bytes
///   (the escape hatch for tags outside the typed model); naming a
///   typed/reserved tag there is rejected with
///   [`KlvEncodeError::ReservedTagInUnknown`]. A tag named there more than
///   once is edited with its FIRST entry, which is written into every
///   occurrence of the tag in the input. So for an input that repeats an
///   unknown tag with different values, `patch(raw, &decode(raw)?)` is not
///   the identity: the later occurrences take the first one's value. Remove
///   the tag from `edits.unknown` to keep them.
/// - Tag 65 is NOT auto-injected (unlike `encode_with`); deleting a
///   tag is not supported.
/// - **Exception:** Tag 115 (Control Command,
///   `UasDatalinkLs::control_commands: Vec<..>`), Tag 102 (SDCC-FLP,
///   `UasDatalinkLs::sdcc_flps: Vec<..>`) and Tags 100 and 101 (the
///   Segment and Amend Local Sets, `UasDatalinkLs::segment_local_sets` /
///   `amend_local_sets: Vec<..>`) are MULTI-INSTANCE and are not
///   patchable — `encode_tag_value` cannot represent a multi-value field
///   as a single TLV, so `edits.control_commands` / `edits.sdcc_flps` /
///   `edits.segment_local_sets` / `edits.amend_local_sets` are ignored and
///   any existing occurrences of those tags are copied verbatim.
///
/// # Errors
/// [`KlvPatchError::Decode`] when the input cannot be walked
/// (truncated / malformed tag / malformed length), or holds a checksum
/// that is not two bytes wide ([`KlvDecodeError::MalformedChecksum`], as
/// the decoders report it);
/// [`KlvPatchError::Encode`] when an edited value cannot be encoded
/// (out of range, string too long, reserved tag in `unknown`).
pub fn patch(raw: &[u8], edits: &UasDatalinkLs) -> Result<Vec<u8>, KlvPatchError> {
    // Reject typed/reserved tags smuggled through `edits.unknown` up
    // front — same contract as `write_unknown_fields` in encode.
    for f in &edits.unknown {
        if TAGS.iter().any(|s| u32::from(s.id) == f.tag) {
            return Err(KlvPatchError::Encode(
                KlvEncodeError::ReservedTagInUnknown { tag: f.tag },
            ));
        }
    }

    // ---- outer envelope: UL + BER length ----
    if raw.len() < 16 {
        return Err(KlvPatchError::Decode(KlvDecodeError::Truncated {
            offset: 0,
            needed: 16,
            have: raw.len(),
        }));
    }
    let ul = &raw[..16];
    let (declared_len, after_len) =
        read_ber(&raw[16..]).map_err(|e| rebase_decode_error_offset(e, 16))?;
    let len_bytes = &raw[16..raw.len() - after_len.len()];
    let body_offset = raw.len() - after_len.len();
    if after_len.len() < declared_len {
        return Err(KlvPatchError::Decode(KlvDecodeError::Truncated {
            offset: body_offset,
            needed: declared_len,
            have: after_len.len(),
        }));
    }
    let body = &after_len[..declared_len];

    // ---- single offset-tracked pass over the body TLVs ----
    // Manual walk (not `pack::Iter`): verbatim copy needs the original
    // byte spans, non-canonical length encodings included.
    let mut new_body: Vec<u8> = Vec::with_capacity(body.len() + 64);
    let mut seen = SeenTags::new();
    // The items the edit writes zero-length, found once, so that the walk
    // does not read the edit's list per input item.
    let zero_length = if edits.zero_length_tags.is_empty() {
        ZeroLengthItems::default()
    } else {
        ZeroLengthItems::of(edits)
    };
    // The edit's unknown items by tag, the FIRST per tag, built once: one
    // entry per unknown item of the edit. A decoded set used as the edit
    // carries every unknown item of the input, and a list scanned per
    // input item made that walk quadratic.
    let mut unknown_edits: BTreeMap<u32, &[u8]> = BTreeMap::new();
    for f in &edits.unknown {
        step();
        unknown_edits.entry(f.tag).or_insert(&f.value);
    }
    // (offset in new_body, header byte count) of the LAST tag-1 TLV;
    // its 2-byte value is recomputed after assembly.
    let mut checksum_slot: Option<(usize, usize)> = None;
    // Original header bytes of a checksum that is the FINAL body TLV —
    // held out so inserted tags land before it.
    let mut trailing_checksum: Option<&[u8]> = None;

    let mut pos = 0usize;
    while pos < body.len() {
        step();
        let rest = &body[pos..];
        // A tag wider than 32 bits (`None`) is an unknown item lenient
        // decode steps over; it is copied verbatim below.
        let (tag, after_tag) = match read_ber_oid(rest) {
            Ok((tag, after_tag)) => (Some(tag), after_tag),
            Err(KlvDecodeError::LengthOverflow { .. }) => (
                None,
                skip_ber_oid(rest).map_err(|e| rebase_decode_error_offset(e, body_offset + pos))?,
            ),
            Err(e) => return Err(rebase_decode_error_offset(e, body_offset + pos).into()),
        };
        let consumed_tag = rest.len() - after_tag.len();
        let (vlen, after_vlen) = read_ber(after_tag)
            .map_err(|e| rebase_decode_error_offset(e, body_offset + pos + consumed_tag))?;
        let header_len = rest.len() - after_vlen.len();
        if after_vlen.len() < vlen {
            return Err(KlvPatchError::Decode(KlvDecodeError::Truncated {
                offset: body_offset + pos + header_len,
                needed: vlen,
                have: after_vlen.len(),
            }));
        }
        let tlv = &rest[..header_len + vlen];
        let Some(tag) = tag else {
            new_body.extend_from_slice(tlv);
            pos += header_len + vlen;
            continue;
        };
        seen.insert(tag);

        if tag == 1 {
            // As every decode reports it: a checksum value must be 2 bytes.
            if vlen != 2 {
                return Err(KlvPatchError::Decode(KlvDecodeError::MalformedChecksum {
                    offset: body_offset + pos + header_len,
                    got: vlen,
                }));
            }
            if pos + header_len + vlen == body.len() {
                trailing_checksum = Some(&tlv[..header_len]);
            } else {
                // Mid-body checksum: non-compliant but tolerated (like
                // lenient decode) — copied verbatim for now; if this
                // turns out to be the LAST tag-1, the recompute below
                // overwrites its value in place. Net contract: every
                // non-last tag-1 is verbatim, only the last recomputed.
                checksum_slot = Some((new_body.len(), header_len));
                new_body.extend_from_slice(&tlv[..header_len]);
                new_body.extend_from_slice(&tlv[header_len..]);
            }
        } else if let Some(spec) = u8::try_from(tag).ok().and_then(lookup) {
            match edit_value(edits, &zero_length, spec)? {
                Some(value) => emit_ber_oid_tlv(tag, &value, &mut new_body)?,
                None => new_body.extend_from_slice(tlv),
            }
        } else if let Some(value) = unknown_edit(&unknown_edits, tag) {
            emit_ber_oid_tlv(tag, value, &mut new_body)?;
        } else {
            new_body.extend_from_slice(tlv);
        }
        pos += header_len + vlen;
    }

    // ---- insert edited-but-absent tags ----
    // A new Item 2 goes first (ST 0601.8-09): a checksum already copied
    // moves with the bytes after it.
    if !seen.contains(2)
        && let Some(spec) = lookup(2)
        && let Some(value) = edit_value(edits, &zero_length, spec)?
    {
        let mut first = Vec::new();
        emit_ber_oid_tlv(2, &value, &mut first)?;
        if let Some((slot, _)) = checksum_slot.as_mut() {
            *slot += first.len();
        }
        new_body.splice(0..0, first);
    }
    for spec in TAGS {
        step();
        if spec.id == 1 || spec.id == 2 || seen.contains(u32::from(spec.id)) {
            continue;
        }
        if let Some(value) = edit_value(edits, &zero_length, spec)? {
            emit_ber_oid_tlv(u32::from(spec.id), &value, &mut new_body)?;
        }
    }
    for f in &edits.unknown {
        step();
        if !seen.contains(f.tag) {
            emit_ber_oid_tlv(f.tag, &f.value, &mut new_body)?;
        }
    }
    if let Some(header) = trailing_checksum {
        checksum_slot = Some((new_body.len(), header.len()));
        new_body.extend_from_slice(header);
        new_body.extend_from_slice(&[0, 0]);
    }

    // ---- assemble: UL + outer length + body + trailing bytes ----
    let trailing = &after_len[declared_len..];
    let mut out: Vec<u8> =
        Vec::with_capacity(16 + len_bytes.len() + new_body.len() + trailing.len());
    out.extend_from_slice(ul);
    if new_body.len() == declared_len {
        // Body size unchanged: preserve the original outer length
        // bytes verbatim (non-canonical forms included).
        out.extend_from_slice(len_bytes);
    } else {
        let mut len_buf = [0u8; 16];
        let n = write_ber(new_body.len(), &mut len_buf)?;
        out.extend_from_slice(&len_buf[..n]);
    }
    let body_start = out.len();
    out.extend_from_slice(&new_body);
    // Bytes after the declared outer length (capture padding etc.) are
    // preserved verbatim — they sit after the body, outside checksum
    // coverage (the sum only runs through the checksum value offset).
    out.extend_from_slice(trailing);

    // ---- recompute the (last) checksum, if the input had one ----
    if let Some((slot, header_len)) = checksum_slot {
        let value_off = body_start + slot + header_len;
        let sum = checksum_running_sum_16(&out[..value_off]);
        out[value_off] = (sum >> 8) as u8;
        out[value_off + 1] = sum as u8;
    }
    Ok(out)
}
