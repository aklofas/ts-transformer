//! Shared TLV emit helpers used by `klv::st0903::encode` and
//! `klv::st0903::vtarget_pack::write_pack`.
//!
//! Centralizing keeps the wire-format conventions (1-byte tag, BER
//! length, raw value bytes) in one place. Future nested-LS typed
//! layers (VMask, VObject, VFeature, VTracker, VChip) will reuse the
//! same helpers when they land.

use crate::error::KlvEncodeError;
use crate::klv::imapb::{ImapbParams, ImapbSpecial, encode_imapb, encode_imapb_special};
use crate::klv::length::{write_ber, write_var_uint_min_into};
use alloc::vec::Vec;

/// What a record's `imapb_specials` and `zero_length_tags` make an encoder
/// write for an item whose field is unset (or, for an IMAPB item, holds the
/// range end its out-of-range signal stands for), read once per record: the
/// lists are caller input, so no item scans them. Holds the last special for each
/// of the `N` IMAPB items `first..first + N`, and the listed zero-length
/// tags as one bit per tag (a tag above 255 names no item). The encoder asks
/// only for the items it writes, so an entry for any other tag writes
/// nothing.
pub(crate) struct UnsetItems<const N: usize> {
    first: u32,
    specials: [Option<ImapbSpecial>; N],
    zero_length: [u64; 4],
}

impl<const N: usize> UnsetItems<N> {
    /// One pass over `specials` from its end (the last entry for a tag
    /// decides) and one over `zero_length_tags`.
    pub(super) fn new(
        first: u32,
        specials: &[(u32, ImapbSpecial)],
        zero_length_tags: &[u32],
    ) -> Self {
        let mut unset = Self {
            first,
            specials: [None; N],
            zero_length: [0; 4],
        };
        let mut open = N;
        for &(tag, special) in specials.iter().rev() {
            if open == 0 {
                break;
            }
            if let Some(slot) = tag
                .checked_sub(first)
                .and_then(|i| unset.specials.get_mut(i as usize))
                && slot.is_none()
            {
                *slot = Some(special);
                open -= 1;
            }
        }
        for &tag in zero_length_tags {
            if let Ok(tag) = u8::try_from(tag) {
                unset.zero_length[usize::from(tag / 64)] |= 1 << (tag % 64);
            }
        }
        unset
    }

    /// The special written for the IMAPB item `tag` when its field is unset.
    pub(super) fn special(&self, tag: u32) -> Option<ImapbSpecial> {
        let i = tag.checked_sub(self.first)?;
        self.specials.get(i as usize).copied().flatten()
    }

    /// Whether the IMAPB item `tag`, whose field holds `v` in the range `min`
    /// to `max`, is written as the out-of-range signal its last entry is: the
    /// field holds that end of the range (what a decode of the signal
    /// leaves). Any other value is written as the value.
    pub(super) fn signals_end(&self, tag: u8, v: f64, min: f64, max: f64) -> bool {
        match self.special(u32::from(tag)) {
            Some(ImapbSpecial::BelowMin) => v == min,
            Some(ImapbSpecial::AboveMax) => v == max,
            _ => false,
        }
    }

    /// Whether a special is written for any of the IMAPB items whose field is
    /// unset (a set field is written either way).
    pub(super) fn any_special(&self) -> bool {
        self.specials.iter().any(Option::is_some)
    }

    /// Write nothing for an entry naming `tag`: the item is mandatory in
    /// the carriage being written.
    pub(super) fn never_zero_length(&mut self, tag: u8) {
        self.zero_length[usize::from(tag / 64)] &= !(1 << (tag % 64));
    }

    /// Whether `tag` is listed zero-length.
    pub(super) fn zero_length(&self, tag: u8) -> bool {
        self.zero_length[usize::from(tag / 64)] & (1 << (tag % 64)) != 0
    }

    /// Write the item `tag`, whose field is unset and which is not an IMAPB
    /// item: with a zero length when it is listed.
    pub(super) fn emit(&self, out: &mut Vec<u8>, tag: u8) -> Result<(), KlvEncodeError> {
        if self.zero_length(tag) {
            emit_tlv(out, tag, &[])?;
        }
        Ok(())
    }

    /// The bytes [`Self::emit`] writes.
    pub(super) fn len(&self, tag: u8) -> usize {
        if self.zero_length(tag) { 2 } else { 0 }
    }

    /// Write the IMAPB item `tag`, whose field is unset or holds the range end
    /// its out-of-range signal stands for: its special at `length`, else a
    /// zero length when it is listed.
    pub(super) fn emit_imapb(
        &self,
        out: &mut Vec<u8>,
        tag: u8,
        length: usize,
    ) -> Result<(), KlvEncodeError> {
        let Some(special) = self.special(u32::from(tag)) else {
            return self.emit(out, tag);
        };
        let mut buf = [0u8; 8];
        encode_imapb_special(special, length, &mut buf).map_err(|e| name_item(e, tag))?;
        emit_tlv(out, tag, &buf[..length])
    }

    /// The bytes [`Self::emit_imapb`] writes; a special the length does not
    /// hold is sized at the length, and fails when written.
    pub(super) fn imapb_len(&self, tag: u8, length: usize) -> usize {
        if self.special(u32::from(tag)).is_some() {
            2 + length
        } else {
            self.len(tag)
        }
    }
}

/// `e` from the shared IMAPB encoder, which knows no tag, naming the item.
fn name_item(e: KlvEncodeError, tag: u8) -> KlvEncodeError {
    match e {
        KlvEncodeError::OutOfRange {
            value,
            min,
            max,
            hint,
            ..
        } => KlvEncodeError::OutOfRange {
            tag: u32::from(tag),
            value,
            min,
            max,
            hint,
        },
        e => e,
    }
}

/// Emit a `[tag][BER length][value]` TLV to `out`.
pub(super) fn emit_tlv(out: &mut Vec<u8>, tag: u8, value: &[u8]) -> Result<(), KlvEncodeError> {
    out.push(tag);
    let mut len_buf = [0u8; 9];
    let len_n = write_ber(value.len(), &mut len_buf)?;
    out.extend_from_slice(&len_buf[..len_n]);
    out.extend_from_slice(value);
    Ok(())
}

/// Emit a VarUint-encoded value as a TLV.
pub(super) fn emit_var(out: &mut Vec<u8>, tag: u8, value: u32) -> Result<(), KlvEncodeError> {
    let mut tmp = Vec::with_capacity(4);
    write_var_uint_min_into(value as u64, &mut tmp);
    emit_tlv(out, tag, &tmp)
}

/// Emit a VarUint-encoded `u64` value as a TLV (ST 0903.6 V6 pixel numbers).
pub(super) fn emit_var_u64(out: &mut Vec<u8>, tag: u8, value: u64) -> Result<(), KlvEncodeError> {
    let mut tmp = Vec::with_capacity(8);
    write_var_uint_min_into(value, &mut tmp);
    emit_tlv(out, tag, &tmp)
}

/// Emit an IMAPB-encoded value as a TLV with caller-specified wire
/// length (per ST 0903.6 — Tag 12 uses length 2; Tags 10/11/13/14/15/
/// 16 in pack and Tags 11/12 top-level use length 2 or 3 per spec).
pub(super) fn emit_imapb_n(
    out: &mut Vec<u8>,
    tag: u8,
    value: f64,
    min: f64,
    max: f64,
    length: usize,
) -> Result<(), KlvEncodeError> {
    let mut buf = vec![0u8; length];
    // `encode_imapb` knows no tag: a value out of range names this item.
    encode_imapb(&ImapbParams { min, max, length }, value, &mut buf)
        .map_err(|e| name_item(e, tag))?;
    emit_tlv(out, tag, &buf)
}
