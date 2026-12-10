//! RTCP RR / SR / SDES packet encoding, decoding per RFC 3550 §6.
//!
//! **Stability: Stable** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
//!
//! Supports the minimum compound packet needed for the receiver-side
//! reports (RR + SDES with CNAME, RFC 3550 §6.5.1) and sender-side
//! reports (SR + SDES with CNAME). NACK / REMB / PLI / RTPFB are out of
//! scope.

pub mod ingest;
pub(crate) mod reception;
pub(crate) mod sender;
pub mod stats;

use bytes::{Buf, BufMut};

/// Errors returned by the fallible RTCP encoders (RFC 3550 §6).
///
/// The encoders validate that each wire field can faithfully represent the
/// value being encoded — they reject out-of-range input rather than silently
/// truncating (e.g. masking the 5-bit RC field) or panicking. A failure here
/// for a locally-built packet indicates an internal construction bug.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RtcpError {
    /// More report blocks than the 5-bit RC/SC count field can express
    /// (max 31, RFC 3550 §6.4.1). Carries the offending block count.
    TooManyReportBlocks(usize),
    /// The packet's length in 32-bit words exceeds the 16-bit RTCP length
    /// field (max 65535 words, RFC 3550 §6.4.1). Carries the offending
    /// word count.
    LengthOverflow(usize),
    /// The CNAME (or another SDES item value) is longer than its 1-byte
    /// length field can express (max 255 bytes, RFC 3550 §6.5). Carries the
    /// offending byte length.
    CnameTooLong(usize),
}

impl core::fmt::Display for RtcpError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooManyReportBlocks(n) => {
                write!(
                    f,
                    "RTCP report has {n} blocks; the 5-bit RC field allows at most 31"
                )
            }
            Self::LengthOverflow(n) => {
                write!(
                    f,
                    "RTCP packet is {n} 32-bit words; the 16-bit length field allows at most {}",
                    u16::MAX
                )
            }
            Self::CnameTooLong(n) => {
                write!(
                    f,
                    "RTCP SDES CNAME is {n} bytes; the 1-byte length field allows at most 255"
                )
            }
        }
    }
}

impl std::error::Error for RtcpError {}

/// Maximum report blocks the 5-bit RC/SC count field can express
/// (RFC 3550 §6.4.1).
const MAX_REPORT_BLOCKS: usize = 31;

/// The members of a compound RTCP packet (RFC 3550 §6.1), each a whole
/// `(length + 1) * 4`-byte packet, header included. The walk stops at the
/// frame's end or at a member it cannot frame: one shorter than its 4-byte
/// header, with a version other than 2, or whose length runs past the
/// frame. [`CompoundPackets::rest`] is then what was not walked.
pub(crate) fn compound_packets(frame: &[u8]) -> CompoundPackets<'_> {
    CompoundPackets { rest: frame }
}

pub(crate) struct CompoundPackets<'a> {
    rest: &'a [u8],
}

impl<'a> CompoundPackets<'a> {
    /// The bytes not walked: empty once every member has framed.
    pub(crate) fn rest(&self) -> &'a [u8] {
        self.rest
    }
}

impl<'a> Iterator for CompoundPackets<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let &[first, _, hi, lo, ..] = self.rest else {
            return None;
        };
        let len = (usize::from(u16::from_be_bytes([hi, lo])) + 1) * 4;
        if first >> 6 != 2 || len > self.rest.len() {
            return None;
        }
        let (member, rest) = self.rest.split_at(len);
        self.rest = rest;
        Some(member)
    }
}

/// Whether `datagram` is one whole RTCP compound that opens with a sender
/// or a receiver report: the members add up to the datagram's length (every
/// byte walks as a member of version 2, [`compound_packets`] leaves
/// nothing), and the first member decodes as an SR or an RR. Nothing else
/// is checked (not the padding bit of the first member). An empty datagram
/// has no first member.
#[cfg(any(test, feature = "rtsp-server"))]
pub(crate) fn is_report_compound(datagram: &[u8]) -> bool {
    let mut members = compound_packets(datagram);
    let opens_with_a_report = members.next().and_then(report_blocks).is_some();
    members.by_ref().for_each(drop);
    opens_with_a_report && members.rest().is_empty()
}

/// Whether `datagram` is a report compound ([`is_report_compound`]) in
/// which the sender or receiver is reporting on the source `ssrc`: a report
/// block of one of its SR or RR members names `ssrc`. A receiver that has
/// received nothing sends a report without blocks (RFC 3550 section 6.4.2),
/// which reports on no source; a member that does not decode names nothing.
#[cfg(any(test, feature = "rtsp-server"))]
pub(crate) fn reports_on(datagram: &[u8], ssrc: u32) -> bool {
    is_report_compound(datagram)
        && compound_packets(datagram)
            .filter_map(report_blocks)
            .any(|blocks| blocks.iter().any(|b| b.ssrc == ssrc))
}

/// The report blocks of `member` when it decodes as a sender or a receiver
/// report; `None` for any other member.
#[cfg(any(test, feature = "rtsp-server"))]
fn report_blocks(member: &[u8]) -> Option<Vec<ReportBlock>> {
    match member.get(1) {
        Some(200) => SenderReport::decode(member)
            .ok()
            .map(|(r, _)| r.report_blocks),
        Some(201) => ReceiverReport::decode(member)
            .ok()
            .map(|(r, _)| r.report_blocks),
        _ => None,
    }
}

/// Where a report's content ends: its declared `total` bytes, less the
/// padding when P is set (RFC 3550 §6.4.1: the last octet counts the
/// padding octets, itself included). `None` when that count is 0 or eats
/// into the `min` bytes the report's fixed part and blocks take.
fn content_end(input: &[u8], total: usize, min: usize) -> Option<usize> {
    if input[0] & 0x20 == 0 {
        return Some(total);
    }
    let pad = usize::from(input[total - 1]);
    (pad != 0 && pad <= total - min).then(|| total - pad)
}

/// RTCP packet types we encode and decode. Per RFC 3550 §6.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RtcpPacketType {
    /// SR — Sender Report (PT=200)
    SenderReport,
    /// RR — Receiver Report (PT=201)
    ReceiverReport,
    /// SDES — Source Description (PT=202)
    SourceDescription,
}

impl RtcpPacketType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            200 => Some(Self::SenderReport),
            201 => Some(Self::ReceiverReport),
            202 => Some(Self::SourceDescription),
            _ => None,
        }
    }
    pub fn to_u8(self) -> u8 {
        match self {
            Self::SenderReport => 200,
            Self::ReceiverReport => 201,
            Self::SourceDescription => 202,
        }
    }
}

/// One report block per RFC 3550 §6.4.1 (in SR) or §6.4.2 (in RR).
///
/// 24 bytes wire-format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportBlock {
    pub ssrc: u32,
    /// Fraction lost since last RR/SR, Q8 fixed point (RFC 3550 §6.4.1).
    pub fraction_lost: u8,
    /// Cumulative packets lost — 24-bit signed (we store as i32 with
    /// top 8 bits zero for positive losses).
    pub cumulative_lost: i32,
    /// Extended highest sequence number received (RFC 3550 §A.1).
    pub extended_highest_seq: u32,
    /// Interarrival jitter (RFC 3550 §6.4.1).
    pub jitter: u32,
    /// Last SR timestamp (middle 32 bits of NTP from received SR).
    pub last_sr: u32,
    /// Delay since last SR, in units of 1/65536 seconds (RFC 3550 §6.4.1).
    pub delay_since_last_sr: u32,
}

impl ReportBlock {
    /// 24-byte wire length per RFC 3550 §6.4.1.
    pub const WIRE_LEN: usize = 24;

    /// Appends the block's 24 bytes. A `cumulative_lost` outside the 24-bit
    /// signed field is clamped to its limit, `0x7FFFFF` or `0x800000`
    /// (RFC 3550 A.3), never wrapped.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.put_u32(self.ssrc);
        let lost = (self.cumulative_lost.clamp(-0x80_0000, 0x7F_FFFF) & 0xFF_FFFF) as u32;
        out.put_u32(((self.fraction_lost as u32) << 24) | lost);
        out.put_u32(self.extended_highest_seq);
        out.put_u32(self.jitter);
        out.put_u32(self.last_sr);
        out.put_u32(self.delay_since_last_sr);
    }

    pub fn decode(mut input: &[u8]) -> Result<(Self, usize), &'static str> {
        if input.len() < Self::WIRE_LEN {
            return Err("RTCP ReportBlock truncated");
        }
        let ssrc = input.get_u32();
        let flx = input.get_u32();
        let fraction_lost = (flx >> 24) as u8;
        let cumulative_raw = flx & 0xFFFFFF;
        let cumulative_lost = if cumulative_raw & 0x800000 != 0 {
            // Sign-extend the 24-bit value to i32
            (cumulative_raw | 0xFF000000) as i32
        } else {
            cumulative_raw as i32
        };
        let extended_highest_seq = input.get_u32();
        let jitter = input.get_u32();
        let last_sr = input.get_u32();
        let delay_since_last_sr = input.get_u32();
        Ok((
            Self {
                ssrc,
                fraction_lost,
                cumulative_lost,
                extended_highest_seq,
                jitter,
                last_sr,
                delay_since_last_sr,
            },
            Self::WIRE_LEN,
        ))
    }
}

/// SR — Sender Report. RFC 3550 §6.4.1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderReport {
    pub ssrc: u32,
    /// NTP timestamp at moment of report — 64-bit fixed-point per RFC 3550 §4.
    pub ntp_timestamp: u64,
    /// RTP timestamp corresponding to the NTP timestamp above.
    pub rtp_timestamp: u32,
    pub sender_packet_count: u32,
    pub sender_octet_count: u32,
    pub report_blocks: Vec<ReportBlock>,
}

impl SenderReport {
    /// Validate the RTCP header length field (32-bit words minus 1, the value
    /// stored in the 16-bit `length` field) for a packet of `payload_len_words`
    /// payload words. Returns the `u16` length-field value or
    /// [`RtcpError::LengthOverflow`] if `length_field` would not fit in 16 bits.
    ///
    /// The wire `length` is the total packet length in 32-bit words minus 1;
    /// since the 4-byte header is one word, `length == payload_len_words`.
    fn encode_length_field(payload_len_words: usize) -> Result<u16, RtcpError> {
        u16::try_from(payload_len_words).map_err(|_| RtcpError::LengthOverflow(payload_len_words))
    }

    /// Encode as one RTCP packet — version=2, padding=0, PT=200, length
    /// in 32-bit words minus 1. A compound packet (this report and an SDES,
    /// RFC 3550 §6.1) is the caller's concatenation of encoded packets.
    ///
    /// Returns [`RtcpError::TooManyReportBlocks`] if there are more than 31
    /// report blocks (the 5-bit RC field cannot express the count) or
    /// [`RtcpError::LengthOverflow`] if the packet exceeds the 16-bit length
    /// field — rather than silently masking/truncating either field.
    pub fn encode(&self) -> Result<Vec<u8>, RtcpError> {
        if self.report_blocks.len() > MAX_REPORT_BLOCKS {
            return Err(RtcpError::TooManyReportBlocks(self.report_blocks.len()));
        }
        let block_count = self.report_blocks.len() as u8;
        let payload_len_words = 6 + (self.report_blocks.len() * 6);
        // 1 word for the header itself = total length in words minus 1
        let length_field = Self::encode_length_field(payload_len_words)?;
        let mut out = Vec::with_capacity((payload_len_words + 1) * 4);
        out.push(0x80 | (block_count & 0x1F));
        out.push(RtcpPacketType::SenderReport.to_u8());
        out.put_u16(length_field);
        out.put_u32(self.ssrc);
        out.put_u64(self.ntp_timestamp);
        out.put_u32(self.rtp_timestamp);
        out.put_u32(self.sender_packet_count);
        out.put_u32(self.sender_octet_count);
        for b in &self.report_blocks {
            b.encode(&mut out);
        }
        Ok(out)
    }

    pub fn decode(input: &[u8]) -> Result<(Self, usize), &'static str> {
        if input.len() < 28 {
            return Err("RTCP SR truncated");
        }
        let v = (input[0] >> 6) & 0x3;
        if v != 2 {
            return Err("RTCP SR bad version");
        }
        let rc = (input[0] & 0x1F) as usize;
        let pt = input[1];
        if pt != RtcpPacketType::SenderReport.to_u8() {
            return Err("RTCP SR wrong PT");
        }
        let length_words = u16::from_be_bytes([input[2], input[3]]) as usize;
        let total_bytes = (length_words + 1) * 4;
        // Fixed SR payload: 4 (SSRC) + 8 (NTP) + 4 (RTP ts) + 4 (pkt count) + 4 (octet count) = 24
        // Plus 4-byte header = 28 minimum; plus rc * 24 for report blocks.
        let min_bytes = 28usize.saturating_add(rc.saturating_mul(ReportBlock::WIRE_LEN));
        if total_bytes < min_bytes {
            return Err("RTCP SR declared length too small for fixed fields");
        }
        if input.len() < total_bytes {
            return Err("RTCP SR truncated by length");
        }
        let end = content_end(input, total_bytes, min_bytes).ok_or("RTCP SR padding")?;
        let mut cursor = &input[4..end];
        let ssrc = cursor.get_u32();
        let ntp_timestamp = cursor.get_u64();
        let rtp_timestamp = cursor.get_u32();
        let sender_packet_count = cursor.get_u32();
        let sender_octet_count = cursor.get_u32();
        let mut report_blocks = Vec::with_capacity(rc);
        for _ in 0..rc {
            let (rb, _) = ReportBlock::decode(cursor)?;
            report_blocks.push(rb);
            cursor = &cursor[ReportBlock::WIRE_LEN..];
        }
        Ok((
            Self {
                ssrc,
                ntp_timestamp,
                rtp_timestamp,
                sender_packet_count,
                sender_octet_count,
                report_blocks,
            },
            total_bytes,
        ))
    }
}

/// RR — Receiver Report. RFC 3550 §6.4.2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverReport {
    pub ssrc: u32,
    pub report_blocks: Vec<ReportBlock>,
}

impl ReceiverReport {
    /// Encode as one RTCP packet — version=2, padding=0, PT=201, length
    /// in 32-bit words minus 1. A compound packet (this report and an SDES,
    /// RFC 3550 §6.1) is the caller's concatenation of encoded packets.
    ///
    /// Returns [`RtcpError::TooManyReportBlocks`] if there are more than 31
    /// report blocks or [`RtcpError::LengthOverflow`] if the packet exceeds
    /// the 16-bit length field — rather than silently masking/truncating.
    pub fn encode(&self) -> Result<Vec<u8>, RtcpError> {
        if self.report_blocks.len() > MAX_REPORT_BLOCKS {
            return Err(RtcpError::TooManyReportBlocks(self.report_blocks.len()));
        }
        let block_count = self.report_blocks.len() as u8;
        let payload_len_words = 1 + (self.report_blocks.len() * 6);
        let length_field = SenderReport::encode_length_field(payload_len_words)?;
        let mut out = Vec::with_capacity((payload_len_words + 1) * 4);
        out.push(0x80 | (block_count & 0x1F));
        out.push(RtcpPacketType::ReceiverReport.to_u8());
        out.put_u16(length_field);
        out.put_u32(self.ssrc);
        for b in &self.report_blocks {
            b.encode(&mut out);
        }
        Ok(out)
    }

    pub fn decode(input: &[u8]) -> Result<(Self, usize), &'static str> {
        if input.len() < 8 {
            return Err("RTCP RR truncated");
        }
        let v = (input[0] >> 6) & 0x3;
        if v != 2 {
            return Err("RTCP RR bad version");
        }
        let rc = (input[0] & 0x1F) as usize;
        let pt = input[1];
        if pt != RtcpPacketType::ReceiverReport.to_u8() {
            return Err("RTCP RR wrong PT");
        }
        let length_words = u16::from_be_bytes([input[2], input[3]]) as usize;
        let total_bytes = (length_words + 1) * 4;
        // Fixed RR payload: 4 (SSRC) → header + SSRC = 8 bytes minimum; plus rc * 24.
        let min_bytes = 8usize.saturating_add(rc.saturating_mul(ReportBlock::WIRE_LEN));
        if total_bytes < min_bytes {
            return Err("RTCP RR declared length too small for fixed fields");
        }
        if input.len() < total_bytes {
            return Err("RTCP RR truncated by length");
        }
        let end = content_end(input, total_bytes, min_bytes).ok_or("RTCP RR padding")?;
        let mut cursor = &input[4..end];
        let ssrc = cursor.get_u32();
        let mut report_blocks = Vec::with_capacity(rc);
        for _ in 0..rc {
            let (rb, _) = ReportBlock::decode(cursor)?;
            report_blocks.push(rb);
            cursor = &cursor[ReportBlock::WIRE_LEN..];
        }
        Ok((
            Self {
                ssrc,
                report_blocks,
            },
            total_bytes,
        ))
    }
}

/// SDES — Source Description, with the single CNAME item required by
/// RFC 3550 §6.5.1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdesPacket {
    pub ssrc: u32,
    pub cname: String,
}

impl SdesPacket {
    /// Encode as one RTCP SDES packet containing one chunk with a CNAME
    /// item. RFC 3550 §6.5. A compound packet puts it after a sender or
    /// receiver report; the caller concatenates them.
    ///
    /// Returns [`RtcpError::CnameTooLong`] if the CNAME exceeds 255 bytes (the
    /// 1-byte SDES item-length field cannot express it) — rather than the old
    /// panicking `len as u8` conversion. A length overflow of the 16-bit RTCP
    /// length field is impossible here (the chunk is bounded by the 255-byte
    /// CNAME) but is checked for completeness.
    pub fn encode(&self) -> Result<Vec<u8>, RtcpError> {
        // SDES item: type=1 (CNAME), length=len(cname), bytes=cname
        // Chunk: SSRC (4) + items + null terminator + padding to 4-byte boundary
        let cname_bytes = self.cname.as_bytes();
        if cname_bytes.len() > 255 {
            return Err(RtcpError::CnameTooLong(cname_bytes.len()));
        }
        let item_size = 2 + cname_bytes.len(); // type + length + value
        let chunk_size = 4 + item_size + 1; // SSRC + item + null
        let padded_chunk_size = (chunk_size + 3) & !3;
        let length_field = SenderReport::encode_length_field((4 + padded_chunk_size) / 4 - 1)?;
        let mut out = Vec::with_capacity(4 + padded_chunk_size);
        out.push(0x81); // V=2, P=0, SC=1
        out.push(RtcpPacketType::SourceDescription.to_u8());
        out.put_u16(length_field);
        out.put_u32(self.ssrc);
        out.push(1); // CNAME
        out.push(cname_bytes.len() as u8);
        out.extend_from_slice(cname_bytes);
        out.push(0); // null terminator
        while out.len() < 4 + padded_chunk_size {
            out.push(0);
        }
        Ok(out)
    }

    pub fn decode(input: &[u8]) -> Result<(Self, usize), &'static str> {
        if input.len() < 8 {
            return Err("RTCP SDES truncated");
        }
        let v = (input[0] >> 6) & 0x3;
        if v != 2 {
            return Err("RTCP SDES bad version");
        }
        let sc = (input[0] & 0x1F) as usize;
        if sc != 1 {
            return Err("RTCP SDES v1 expects exactly 1 chunk");
        }
        let pt = input[1];
        if pt != RtcpPacketType::SourceDescription.to_u8() {
            return Err("RTCP SDES wrong PT");
        }
        let length_words = u16::from_be_bytes([input[2], input[3]]) as usize;
        let total_bytes = (length_words + 1) * 4;
        // Minimum: 4-byte header + 4-byte SSRC + 1-byte item type + 1-byte item len = 10.
        if total_bytes < 10 {
            return Err("RTCP SDES declared length too small for SSRC and CNAME item");
        }
        if input.len() < total_bytes {
            return Err("RTCP SDES truncated by length");
        }
        let ssrc = u32::from_be_bytes([input[4], input[5], input[6], input[7]]);
        if input[8] != 1 {
            return Err("RTCP SDES first item must be CNAME (type=1)");
        }
        let cname_len = input[9] as usize;
        if 10 + cname_len > total_bytes {
            return Err("RTCP SDES CNAME length overflows packet");
        }
        let cname = std::str::from_utf8(&input[10..10 + cname_len])
            .map_err(|_| "RTCP SDES CNAME not UTF-8")?
            .to_string();
        Ok((Self { ssrc, cname }, total_bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- DoS / panic regression tests (Step 2) ---
    // Each buffer passes the initial slice-length gate but carries a declared
    // length (length_words field) that is too small to cover the fixed fields.
    // Before the fix these cause a panic (empty-cursor get_u32 / index OOB).
    // After the fix they must return Err.

    /// SR: V=2, PT=200, declared length=0 (total 4 bytes), but buffer is 32
    /// bytes — passes the `input.len() < 28` and the `input.len() < total_bytes`
    /// (4) gates, then hits `cursor.get_u32()` on a 0-byte slice.
    #[test]
    fn sr_rejects_declared_length_zero() {
        let mut buf = vec![0u8; 32];
        buf[0] = 0x80; // V=2, P=0, RC=0
        buf[1] = 200; // PT=SR
        buf[2] = 0x00; // length_words high byte = 0
        buf[3] = 0x00; // length_words low byte  = 0  → total_bytes = 4
        // bytes 4..31 are zeroes (SSRC etc.) — enough to pass the 28-byte gate
        assert!(
            SenderReport::decode(&buf).is_err(),
            "SR with declared length 0 must return Err, not panic"
        );
    }

    /// RR: V=2, PT=201, declared length=0 (total 4 bytes), buffer is 16 bytes —
    /// passes the `input.len() < 8` gate and the `input.len() < 4` gate, then
    /// hits `cursor.get_u32()` on a 0-byte slice.
    #[test]
    fn rr_rejects_declared_length_zero() {
        let mut buf = vec![0u8; 16];
        buf[0] = 0x80; // V=2, P=0, RC=0
        buf[1] = 201; // PT=RR
        buf[2] = 0x00; // length_words = 0 → total_bytes = 4
        buf[3] = 0x00;
        // bytes 4..15 are zeroes — passes the 8-byte initial check
        assert!(
            ReceiverReport::decode(&buf).is_err(),
            "RR with declared length 0 must return Err, not panic"
        );
    }

    /// SDES: V=2, SC=1, PT=202, declared length=1 (total 8 bytes), buffer is
    /// exactly 8 bytes — passes the `input.len() < 8` gate and the
    /// `input.len() < total_bytes (8)` gate, then hits `input[8]` (OOB: the
    /// slice is 8 bytes, indices 0..7 only).
    #[test]
    fn sdes_rejects_declared_length_one() {
        let mut buf = vec![0u8; 8]; // exactly total_bytes = 8
        buf[0] = 0x81; // V=2, P=0, SC=1
        buf[1] = 202; // PT=SDES
        buf[2] = 0x00; // length_words = 1 → total_bytes = 8
        buf[3] = 0x01;
        // bytes 4..7: SSRC = 0 (zeroes)
        // input[8] is out of bounds — the declared packet has no room for SDES items.
        assert!(
            SdesPacket::decode(&buf).is_err(),
            "SDES with declared length 1 (8 bytes, no room for items) must return Err, not panic"
        );
    }

    // --- Fallible/validated encoder tests ---
    // Adversarial encode inputs that an infallible encoder would silently
    // corrupt (5-bit RC mask, 16-bit length truncation) or PANIC on
    // (CNAME > 255). Every one must return Err.

    fn dummy_block() -> ReportBlock {
        ReportBlock {
            ssrc: 0,
            fraction_lost: 0,
            cumulative_lost: 0,
            extended_highest_seq: 0,
            jitter: 0,
            last_sr: 0,
            delay_since_last_sr: 0,
        }
    }

    /// SR with 32 report blocks: the RC field is 5 bits (max 31). The old
    /// `len() as u8` produced 0x80 | (32 & 0x1F) = 0x80 (RC=0) — a packet
    /// that lies about its block count. Must be Err.
    #[test]
    fn sr_rejects_more_than_31_blocks() {
        let sr = SenderReport {
            ssrc: 0,
            ntp_timestamp: 0,
            rtp_timestamp: 0,
            sender_packet_count: 0,
            sender_octet_count: 0,
            report_blocks: vec![dummy_block(); 32],
        };
        assert_eq!(sr.encode().unwrap_err(), RtcpError::TooManyReportBlocks(32));
    }

    /// 31 blocks is the RFC-3550 maximum — must still succeed.
    #[test]
    fn sr_accepts_31_blocks() {
        let sr = SenderReport {
            ssrc: 0,
            ntp_timestamp: 0,
            rtp_timestamp: 0,
            sender_packet_count: 0,
            sender_octet_count: 0,
            report_blocks: vec![dummy_block(); 31],
        };
        let bytes = sr.encode().expect("31 blocks must encode");
        assert_eq!(bytes[0] & 0x1F, 31, "RC field must be 31");
    }

    /// RR with 32 report blocks: same 5-bit RC mask bug. Must be Err.
    #[test]
    fn rr_rejects_more_than_31_blocks() {
        let rr = ReceiverReport {
            ssrc: 0,
            report_blocks: vec![dummy_block(); 32],
        };
        assert_eq!(rr.encode().unwrap_err(), RtcpError::TooManyReportBlocks(32));
    }

    /// SDES with a 256-byte CNAME: the item-length field is 1 byte (max 255).
    /// The old encoder `panic!`ed. Must be Err, never panic.
    #[test]
    fn sdes_rejects_cname_over_255() {
        let sdes = SdesPacket {
            ssrc: 0,
            cname: "a".repeat(256),
        };
        assert_eq!(sdes.encode().unwrap_err(), RtcpError::CnameTooLong(256));
    }

    /// A 255-byte CNAME is the maximum the 1-byte length field can express —
    /// must still encode.
    #[test]
    fn sdes_accepts_cname_255() {
        let sdes = SdesPacket {
            ssrc: 0,
            cname: "a".repeat(255),
        };
        sdes.encode().expect("255-byte CNAME must encode");
    }

    /// The largest sender report the encoder builds: 31 blocks (the 5-bit RC
    /// field's limit) give 6 + 31 x 6 = 192 words after the header, far
    /// inside the 16-bit length field; a 32nd block is refused first.
    #[test]
    fn the_largest_sender_report_encodes_its_length() {
        let sr = |blocks| SenderReport {
            ssrc: 0,
            ntp_timestamp: 0,
            rtp_timestamp: 0,
            sender_packet_count: 0,
            sender_octet_count: 0,
            report_blocks: vec![dummy_block(); blocks],
        };
        let bytes = sr(31).encode().unwrap();
        assert_eq!((&bytes[2..4], bytes.len()), (&[0x00, 0xC0][..], 193 * 4));
        assert_eq!(sr(32).encode(), Err(RtcpError::TooManyReportBlocks(32)));
    }

    /// RFC 3550 Appendix A.3: the 24-bit signed loss field clamps at
    /// 0x7FFFFF and 0x800000 rather than wrapping.
    #[test]
    fn cumulative_lost_clamps_at_the_24_bit_limits() {
        let enc = |cumulative_lost| {
            let mut v = Vec::new();
            ReportBlock {
                cumulative_lost,
                ..dummy_block()
            }
            .encode(&mut v);
            [v[5], v[6], v[7]]
        };
        assert_eq!(enc(0x0100_0000), [0x7F, 0xFF, 0xFF]);
        assert_eq!(enc(0x7F_FFFF), [0x7F, 0xFF, 0xFF]);
        assert_eq!(enc(-0x0100_0000), [0x80, 0x00, 0x00]);
        assert_eq!(enc(-0x80_0001), [0x80, 0x00, 0x00]);
        assert_eq!(enc(-0x80_0000), [0x80, 0x00, 0x00]);
        assert_eq!(enc(-1), [0xFF, 0xFF, 0xFF]);
        assert_eq!(enc(5), [0x00, 0x00, 0x05]);
    }

    // --- Existing tests below ---

    #[test]
    fn rr_roundtrip_no_blocks() {
        let rr = ReceiverReport {
            ssrc: 0xCAFEBABE,
            report_blocks: vec![],
        };
        let bytes = rr.encode().unwrap();
        assert_eq!(bytes.len(), 8); // 2 words: header + SSRC
        let (decoded, n) = ReceiverReport::decode(&bytes).unwrap();
        assert_eq!(decoded, rr);
        assert_eq!(n, 8);
    }

    #[test]
    fn rr_roundtrip_one_block() {
        let block = ReportBlock {
            ssrc: 0x11223344,
            fraction_lost: 42,
            cumulative_lost: 1000,
            extended_highest_seq: 5000,
            jitter: 250,
            last_sr: 0xDEADBEEF,
            delay_since_last_sr: 65536, // 1 second
        };
        let rr = ReceiverReport {
            ssrc: 0xCAFEBABE,
            report_blocks: vec![block],
        };
        let bytes = rr.encode().unwrap();
        assert_eq!(bytes.len(), 8 + 24);
        let (decoded, n) = ReceiverReport::decode(&bytes).unwrap();
        assert_eq!(decoded, rr);
        assert_eq!(n, bytes.len());
    }

    #[test]
    fn sr_roundtrip() {
        let sr = SenderReport {
            ssrc: 0x12345678,
            ntp_timestamp: 0x83AA7E80_DEADBEEFu64,
            rtp_timestamp: 90000 * 60,
            sender_packet_count: 1000,
            sender_octet_count: 1316 * 1000,
            report_blocks: vec![],
        };
        let bytes = sr.encode().unwrap();
        let (decoded, n) = SenderReport::decode(&bytes).unwrap();
        assert_eq!(decoded, sr);
        assert_eq!(n, bytes.len());
    }

    #[test]
    fn sdes_roundtrip_short_cname() {
        let sdes = SdesPacket {
            ssrc: 0xABCDEF01,
            cname: "cam1@10.0.0.1".to_string(),
        };
        let bytes = sdes.encode().unwrap();
        // Length should be multiple of 4
        assert_eq!(bytes.len() % 4, 0);
        let (decoded, n) = SdesPacket::decode(&bytes).unwrap();
        assert_eq!(decoded, sdes);
        assert_eq!(n, bytes.len());
    }

    #[test]
    fn rr_rejects_bad_version() {
        let mut bytes = ReceiverReport {
            ssrc: 0,
            report_blocks: vec![],
        }
        .encode()
        .unwrap();
        bytes[0] = 0x40; // V=1
        assert!(ReceiverReport::decode(&bytes).is_err());
    }

    #[test]
    fn signed_cumulative_lost_roundtrips() {
        // RFC 3550 §6.4.1: cumulative_lost is signed 24-bit.
        let block = ReportBlock {
            ssrc: 0x01020304,
            fraction_lost: 0,
            cumulative_lost: -10,
            extended_highest_seq: 0,
            jitter: 0,
            last_sr: 0,
            delay_since_last_sr: 0,
        };
        let rr = ReceiverReport {
            ssrc: 0,
            report_blocks: vec![block],
        };
        let bytes = rr.encode().unwrap();
        let (decoded, _) = ReceiverReport::decode(&bytes).unwrap();
        assert_eq!(decoded.report_blocks[0].cumulative_lost, -10);
    }

    /// Hand-built spec-byte vectors — round-trip tests alone cannot catch wire-format bugs.
    ///
    /// Roundtrip tests only confirm encode/decode are mutually consistent —
    /// they don't catch a case where both sides have the same bug. This test
    /// hand-builds the wire bytes per RFC 3550 §6.4.2 (and §6.4.1 for the
    /// report block) and verifies `encode()` produces exactly those bytes.
    #[test]
    fn rr_with_block_wire_format_matches_rfc3550_layout() {
        // No-block RR: V=2, P=0, RC=0, PT=201, length=1 (8 bytes / 4 - 1), SSRC.
        let rr_empty = ReceiverReport {
            ssrc: 0xCAFEBABE,
            report_blocks: vec![],
        };
        let bytes = rr_empty.encode().unwrap();
        assert_eq!(bytes[0], 0x80, "V=2 P=0 RC=0 byte");
        assert_eq!(bytes[1], 201, "PT=RR");
        assert_eq!(
            &bytes[2..4],
            &[0x00, 0x01],
            "length=1 (in 32-bit words minus 1)"
        );
        assert_eq!(&bytes[4..8], &[0xCA, 0xFE, 0xBA, 0xBE], "SSRC");
        assert_eq!(bytes.len(), 8);

        // RR with one report block carrying a -1 cumulative_lost (24-bit signed = 0xFFFFFF).
        let block = ReportBlock {
            ssrc: 0x01020304,
            fraction_lost: 0x80, // 128/256
            cumulative_lost: -1,
            extended_highest_seq: 0xAABBCCDD,
            jitter: 0x00112233,
            last_sr: 0x44556677,
            delay_since_last_sr: 0x8899AABB,
        };
        let rr = ReceiverReport {
            ssrc: 0xCAFEBABE,
            report_blocks: vec![block],
        };
        let bytes = rr.encode().unwrap();
        // Header: V=2 P=0 RC=1, PT=201, length = (8 + 24)/4 - 1 = 7
        assert_eq!(bytes[0], 0x81, "V=2 P=0 RC=1");
        assert_eq!(bytes[1], 201);
        assert_eq!(&bytes[2..4], &[0x00, 0x07], "length=7");
        assert_eq!(&bytes[4..8], &[0xCA, 0xFE, 0xBA, 0xBE], "sender SSRC");
        // Report block (24 bytes starting at offset 8):
        // bytes  8..12: source SSRC = 0x01020304
        assert_eq!(&bytes[8..12], &[0x01, 0x02, 0x03, 0x04]);
        // bytes 12..16: fraction_lost (0x80) << 24 | cumulative_lost (-1 → 0xFFFFFF)
        //            = 0x80FFFFFF
        assert_eq!(&bytes[12..16], &[0x80, 0xFF, 0xFF, 0xFF]);
        // bytes 16..20: extended_highest_seq = 0xAABBCCDD
        assert_eq!(&bytes[16..20], &[0xAA, 0xBB, 0xCC, 0xDD]);
        // bytes 20..24: jitter = 0x00112233
        assert_eq!(&bytes[20..24], &[0x00, 0x11, 0x22, 0x33]);
        // bytes 24..28: last_sr = 0x44556677
        assert_eq!(&bytes[24..28], &[0x44, 0x55, 0x66, 0x77]);
        // bytes 28..32: delay_since_last_sr = 0x8899AABB
        assert_eq!(&bytes[28..32], &[0x88, 0x99, 0xAA, 0xBB]);
        assert_eq!(bytes.len(), 32);
    }

    /// RFC 3550 §6.4.1: with P set, the last octet counts padding octets
    /// that are not part of the report.
    #[test]
    fn padding_is_not_read_as_report_content() {
        // V=2 P=1 RC=0, PT=201, length 2 words: SSRC + 4 padding octets.
        let ok = [0xA0, 201, 0x00, 0x02, 0, 0, 0, 1, 0, 0, 0, 4];
        let (rr, n) = ReceiverReport::decode(&ok).unwrap();
        assert_eq!((rr.ssrc, rr.report_blocks.len(), n), (1, 0, 12));
        // RC=1, and the only room for the block is padding.
        let mut bad = vec![0xA1, 201, 0x00, 0x07, 0, 0, 0, 1];
        bad.extend([0u8; 23]);
        bad.push(24);
        assert!(ReceiverReport::decode(&bad).is_err());
        // The same for a sender report.
        let mut bad = vec![0xA1, 200, 0x00, 0x0C];
        bad.extend([0u8; 24 + 23]);
        bad.push(24);
        assert!(SenderReport::decode(&bad).is_err());
    }

    #[test]
    fn a_pad_count_of_zero_or_past_the_packet_is_refused() {
        // An RR with 4 octets of padding, and an SR with 4.
        let rr = [0xA0, 201, 0x00, 0x02, 0, 0, 0, 1, 0, 0, 0, 4];
        let mut sr = vec![0xA0, 200, 0x00, 0x07];
        sr.extend([0u8; 24 + 3]);
        sr.push(4);
        assert!(ReceiverReport::decode(&rr).is_ok());
        assert!(SenderReport::decode(&sr).is_ok());
        for count in [0, 200] {
            let mut rr = rr;
            *rr.last_mut().unwrap() = count;
            assert!(ReceiverReport::decode(&rr).is_err(), "RR pad count {count}");
            let mut sr = sr.clone();
            *sr.last_mut().unwrap() = count;
            assert!(SenderReport::decode(&sr).is_err(), "SR pad count {count}");
        }
    }

    /// A pad count that leaves a report fewer bytes than its own fixed
    /// part and blocks is refused, and never read past.
    #[test]
    fn a_pad_that_eats_the_fixed_part_is_refused() {
        // SR, RC = 0: 28 bytes, all of them fixed fields.
        for pad in [4u8, 8, 20, 24] {
            let mut sr = vec![0xA0, 200, 0x00, 0x06];
            sr.extend([0u8; 23]);
            sr.push(pad);
            let refused = std::panic::catch_unwind(|| SenderReport::decode(&sr).is_err());
            assert_eq!(refused.ok(), Some(true), "SR pad {pad}");
        }
        // RR, RC = 1: 32 bytes, the SSRC and one block.
        for pad in [4u8, 8, 24] {
            let mut rr = vec![0xA1, 201, 0x00, 0x07, 0, 0, 0, 1];
            rr.extend([0u8; 23]);
            rr.push(pad);
            let refused = std::panic::catch_unwind(|| ReceiverReport::decode(&rr).is_err());
            assert_eq!(refused.ok(), Some(true), "RR pad {pad}");
        }
    }

    // --- Report compounds: what a reader's or a publisher's RTCP must be ---

    const OURS: u32 = 0x5EED_0001;

    /// An RR from `reporter` with one report block per SSRC in `on`.
    fn rr_on(reporter: u32, on: &[u32]) -> Vec<u8> {
        ReceiverReport {
            ssrc: reporter,
            report_blocks: on
                .iter()
                .map(|&ssrc| ReportBlock {
                    ssrc,
                    ..dummy_block()
                })
                .collect(),
        }
        .encode()
        .unwrap()
    }

    /// An SR from `sender` with one report block per SSRC in `on`.
    fn sr_on(sender: u32, on: &[u32]) -> Vec<u8> {
        SenderReport {
            ssrc: sender,
            ntp_timestamp: 1,
            rtp_timestamp: 2,
            sender_packet_count: 3,
            sender_octet_count: 4,
            report_blocks: on
                .iter()
                .map(|&ssrc| ReportBlock {
                    ssrc,
                    ..dummy_block()
                })
                .collect(),
        }
        .encode()
        .unwrap()
    }

    fn sdes(ssrc: u32) -> Vec<u8> {
        SdesPacket {
            ssrc,
            cname: "reader@host".into(),
        }
        .encode()
        .unwrap()
    }

    /// `(is_report_compound, reports_on(OURS))` of the concatenated parts.
    fn judged(parts: &[&[u8]]) -> (bool, bool) {
        let datagram = parts.concat();
        (is_report_compound(&datagram), reports_on(&datagram, OURS))
    }

    /// What real readers send: an RR or SR whose block names the source,
    /// then an SDES (and any other member, whose type is not checked).
    #[test]
    fn a_report_on_our_source_with_its_sdes_is_a_report_on_it() {
        let app = [0x80, 204, 0x00, 0x02, 0, 0, 0, 7, b'n', b'a', b'm', b'e'];
        let bye = [0x81, 203, 0x00, 0x01, 0, 0, 0, 7];
        assert_eq!(judged(&[&rr_on(7, &[OURS]), &sdes(7)]), (true, true));
        assert_eq!(judged(&[&sr_on(7, &[9, OURS]), &sdes(7)]), (true, true));
        assert_eq!(judged(&[&rr_on(7, &[OURS])]), (true, true));
        assert_eq!(
            judged(&[&rr_on(7, &[OURS]), &sdes(7), &app, &bye]),
            (true, true)
        );
        // The 31st block of the largest report.
        let mut many: Vec<u32> = (100..130).collect();
        many.push(OURS);
        assert_eq!(judged(&[&rr_on(7, &many)]), (true, true));
    }

    /// The block may be in any SR or RR member: a report without blocks,
    /// then a report on our source.
    #[test]
    fn a_report_on_our_source_behind_an_empty_one_is_a_report_on_it() {
        assert_eq!(judged(&[&rr_on(7, &[]), &rr_on(7, &[OURS])]), (true, true));
        assert_eq!(judged(&[&rr_on(7, &[]), &sr_on(7, &[OURS])]), (true, true));
    }

    /// A report without blocks (ffmpeg's right after SETUP, any receiver
    /// that has received nothing, a paused reader), a report on another
    /// source, and our SSRC as the REPORTER's are reports on no source of
    /// ours.
    #[test]
    fn a_report_that_names_no_block_of_ours_is_no_report_on_us() {
        assert_eq!(judged(&[&rr_on(0, &[])]), (true, false));
        assert_eq!(judged(&[&rr_on(7, &[]), &sdes(7)]), (true, false));
        assert_eq!(judged(&[&rr_on(7, &[OURS + 1])]), (true, false));
        assert_eq!(judged(&[&sr_on(OURS, &[])]), (true, false));
        assert_eq!(judged(&[&rr_on(OURS, &[7])]), (true, false));
        // Our SSRC in an SDES chunk names no report block.
        assert_eq!(judged(&[&rr_on(7, &[]), &sdes(OURS)]), (true, false));
    }

    /// The first member must decode as a report (RFC 3550 appendix A.2):
    /// none at all, an SDES or a BYE first, a header-only RR (which the
    /// walk frames and the decoder refuses), an RC its length cannot hold.
    #[test]
    fn a_compound_that_does_not_open_with_a_report_is_none() {
        let bye = [0x81, 203, 0x00, 0x01, 0, 0, 0, 7];
        let header_only_rr = [0x80, 201, 0x00, 0x00];
        let rc_past_length = [0x9F, 201, 0x00, 0x01, 0, 0, 0, 7];
        assert_eq!(judged(&[]), (false, false));
        assert_eq!(judged(&[&sdes(7), &rr_on(7, &[OURS])]), (false, false));
        assert_eq!(judged(&[&bye, &rr_on(7, &[OURS])]), (false, false));
        assert_eq!(
            judged(&[&header_only_rr, &rr_on(7, &[OURS])]),
            (false, false)
        );
        assert_eq!(
            judged(&[&rc_past_length, &rr_on(7, &[OURS])]),
            (false, false)
        );
    }

    /// Every byte must walk: junk behind a good member, a few bytes too
    /// short for a header, a member whose length runs past the datagram, a
    /// member of version 3, before or after the report on us.
    #[test]
    fn a_datagram_that_does_not_walk_whole_is_none() {
        let good = rr_on(7, &[OURS]);
        let junk = [0xFF_u8; 8];
        let mut cut = sdes(7);
        cut.truncate(cut.len() - 4);
        let mut v3 = rr_on(7, &[OURS]);
        v3[0] = (v3[0] & 0x3F) | 0xC0;
        assert_eq!(judged(&[&good, &junk]), (false, false));
        assert_eq!(judged(&[&good, &[0x80, 202, 0x00]]), (false, false));
        assert_eq!(judged(&[&good, &cut]), (false, false));
        assert_eq!(judged(&[&good[..good.len() - 4]]), (false, false));
        assert_eq!(judged(&[&v3]), (false, false));
        assert_eq!(judged(&[&good, &v3]), (false, false));
    }

    /// Padding is read by the decoders (RFC 3550 section 6.4.1): a padded
    /// member whose last octet counts its padding walks and decodes, one
    /// whose count is 0 or eats the report does not decode.
    #[test]
    fn padding_decides_by_the_decoders_rule() {
        // A padded last member behind the report on us.
        let mut padded_sdes = sdes(7);
        padded_sdes[0] |= 0x20;
        let words = u16::from_be_bytes([padded_sdes[2], padded_sdes[3]]) + 1;
        padded_sdes[2..4].copy_from_slice(&words.to_be_bytes());
        padded_sdes.extend([0, 0, 0, 4]);
        assert_eq!(judged(&[&rr_on(7, &[OURS]), &padded_sdes]), (true, true));
        // A padded first report: the decoder takes it.
        let mut padded_rr = rr_on(7, &[OURS]);
        padded_rr[0] |= 0x20;
        let words = u16::from_be_bytes([padded_rr[2], padded_rr[3]]) + 1;
        padded_rr[2..4].copy_from_slice(&words.to_be_bytes());
        padded_rr.extend([0, 0, 0, 4]);
        assert_eq!(judged(&[&padded_rr]), (true, true));
        // A pad count of 0, and one that eats the report block.
        for count in [0, 28] {
            let mut bad = padded_rr.clone();
            *bad.last_mut().unwrap() = count;
            assert_eq!(judged(&[&bad]), (false, false), "pad count {count}");
        }
    }
}
