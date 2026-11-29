//! RTCP reports from an interleaved RTSP session into a receiver's
//! statistics.

use std::sync::Mutex;
use std::time::SystemTime;

use crate::rtcp::ingest::{ingest_rr, ingest_sr};
use crate::rtcp::stats::RtcpStats;
use crate::rtcp::{ReceiverReport, SenderReport, compound_packets};

/// Count one frame from the interleaved RTCP channel into `stats`, member
/// by member (RFC 3550 §6.1: a compound packet; the members' order is not
/// checked): a sender report (PT=200) or a receiver report (PT=201), or a
/// parse error for either, after which the walk goes on. Other packet
/// types (SDES/BYE/APP) do not affect the projected `SocketStats` fields
/// and are ignored. A member the walk cannot frame ends it, and counts as
/// a parse error when its PT byte names a report. A poisoned `stats` is
/// skipped. A report that decodes is stamped with the system clock, read
/// here. `sr_source` is the sender whose reports anchor `stats` (see
/// `ingest_sr`): the caller keeps it beyond the frame, and moves it when
/// the stream `stats` describes moves to another source.
pub(crate) fn ingest_rtcp_packet(
    stats: &Mutex<RtcpStats>,
    our_ssrc: u32,
    sr_source: &mut Option<u32>,
    frame: &[u8],
) {
    let mut members = compound_packets(frame);
    for bytes in members.by_ref() {
        // RFC 3550 §6.4 — the PT byte lives at offset 1 of every RTCP
        // packet, and a framed member has its whole 4-byte header.
        match bytes[1] {
            200 => match SenderReport::decode(bytes) {
                Ok((sr, _)) => {
                    if let Ok(mut g) = stats.lock() {
                        ingest_sr(&mut g, our_ssrc, sr_source, &sr, SystemTime::now());
                    }
                }
                Err(_) => count_parse_error(stats, 200),
            },
            201 => match ReceiverReport::decode(bytes) {
                Ok((rr, _)) => {
                    if let Ok(mut g) = stats.lock() {
                        ingest_rr(&mut g, our_ssrc, &rr, SystemTime::now());
                    }
                }
                Err(_) => count_parse_error(stats, 201),
            },
            _ => {} // SDES/BYE/APP/etc. — ignored for stats.
        }
    }
    // Shorter than 2 bytes, the rest names no type and is dropped silently.
    if let Some(&pt) = members.rest().get(1) {
        count_parse_error(stats, pt);
    }
}

/// A report of type `pt` that could not be read; other types count
/// nothing.
fn count_parse_error(stats: &Mutex<RtcpStats>, pt: u8) {
    if let Ok(mut g) = stats.lock() {
        match pt {
            200 => g.sr_parse_errors = g.sr_parse_errors.saturating_add(1),
            201 => g.rr_parse_errors = g.rr_parse_errors.saturating_add(1),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtcp::{ReportBlock, SdesPacket};
    use proptest::prelude::*;
    use proptest::test_runner::RngSeed;

    const US: u32 = 0xCAFE;

    fn block(ssrc: u32, cumulative_lost: i32) -> ReportBlock {
        ReportBlock {
            ssrc,
            fraction_lost: 0,
            cumulative_lost,
            extended_highest_seq: 9,
            jitter: 0,
            last_sr: 0,
            delay_since_last_sr: 0,
        }
    }

    fn sr(report_blocks: Vec<ReportBlock>) -> Vec<u8> {
        SenderReport {
            ssrc: 0x1111,
            ntp_timestamp: 0x83AA_7E80_DEAD_BEEF,
            rtp_timestamp: 1,
            sender_packet_count: 1,
            sender_octet_count: 188,
            report_blocks,
        }
        .encode()
        .unwrap()
    }

    fn rr(report_blocks: Vec<ReportBlock>) -> Vec<u8> {
        ReceiverReport {
            ssrc: 0x1111,
            report_blocks,
        }
        .encode()
        .unwrap()
    }

    fn sdes() -> Vec<u8> {
        SdesPacket {
            ssrc: 0x1111,
            cname: "cam".into(),
        }
        .encode()
        .unwrap()
    }

    fn ingest(frame: &[u8]) -> RtcpStats {
        let stats = Mutex::new(RtcpStats::default());
        ingest_rtcp_packet(&stats, US, &mut None, frame);
        stats.into_inner().unwrap()
    }

    /// RFC 3550 §6.1: RTCP packets go as compound packets, each member
    /// framed by its own length field.
    #[test]
    fn every_member_of_a_compound_frame_is_ingested() {
        let s = ingest(&[sr(vec![]), sdes(), rr(vec![block(US, 7)])].concat());
        assert_eq!(
            (
                s.sr_packets_received,
                s.rr_packets_received,
                s.cumulative_lost_send
            ),
            (1, 1, 7)
        );
    }

    /// The members' order is not checked: a compound that does not open
    /// with a report is read too.
    #[test]
    fn a_compound_frame_in_another_order_is_read() {
        let s = ingest(&[sdes(), rr(vec![block(US, 7)])].concat());
        assert_eq!((s.rr_packets_received, s.cumulative_lost_send), (1, 7));
    }

    /// RFC 3550 §6.4.1: a sender report carries report blocks as a
    /// receiver report does.
    #[test]
    fn a_sender_reports_blocks_about_us_are_read() {
        let s = ingest(&sr(vec![block(US ^ 1, 3), block(US, 9)]));
        assert_eq!(
            (
                s.sr_packets_received,
                s.rr_packets_received,
                s.cumulative_lost_send
            ),
            (1, 0, 9)
        );
    }

    #[test]
    fn a_member_that_runs_past_the_frame_ends_the_walk_and_counts_a_parse_error() {
        let mut frame = rr(vec![]);
        // Claims 24 bytes and has 8.
        frame.extend_from_slice(&[0x80, 201, 0x00, 0x05, 0, 0, 0, 1]);
        let s = ingest(&frame);
        assert_eq!(
            (s.rr_packets_received, s.rr_parse_errors, s.sr_parse_errors),
            (1, 1, 0)
        );
    }

    /// What cannot be framed and is neither report counts nothing: an SDES
    /// cut short behind a report and alone, an SDES whose version is not 2
    /// (the report behind it is not read), and a last byte with no PT.
    #[test]
    fn a_member_of_another_type_that_cannot_be_framed_is_dropped_uncounted() {
        let mut cut = sdes();
        cut.truncate(cut.len() - 4);
        let mut version_1 = sdes();
        version_1[0] = (version_1[0] & 0x3F) | 0x40;
        for (frame, rrs) in [
            ([rr(vec![]), cut.clone()].concat(), 1),
            (cut, 0),
            ([rr(vec![]), version_1, rr(vec![])].concat(), 1),
            ([rr(vec![]), vec![0x80]].concat(), 1),
        ] {
            let s = ingest(&frame);
            assert_eq!(
                (
                    s.rr_packets_received,
                    s.sr_packets_received,
                    s.rr_parse_errors,
                    s.sr_parse_errors
                ),
                (rrs, 0, 0, 0),
                "{frame:02x?}"
            );
        }
    }

    #[test]
    fn a_member_that_does_not_decode_is_counted_and_the_walk_goes_on() {
        let mut bad = rr(vec![]);
        // P set: the last octet (0x11) claims more padding than the
        // report has room for.
        bad[0] |= 0x20;
        let s = ingest(&[bad, rr(vec![block(US, 7)])].concat());
        assert_eq!(
            (
                s.rr_parse_errors,
                s.rr_packets_received,
                s.cumulative_lost_send
            ),
            (1, 1, 7)
        );
    }

    /// What one built member counts as when the walk reads it whole.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Counts {
        Sr,
        Rr,
        SrError,
        RrError,
        Nothing,
    }

    /// Adds `bytes` octets of padding to a report, its last octet the count.
    fn pad(member: &mut Vec<u8>, bytes: usize) {
        member.extend(std::iter::repeat_n(0, bytes - 1));
        member.push(bytes as u8);
        member[0] |= 0x20;
        let words = u16::from_be_bytes([member[2], member[3]]) + (bytes / 4) as u16;
        member[2..4].copy_from_slice(&words.to_be_bytes());
    }

    /// One SR, RR, SDES or BYE; a report sound, with sound padding, with a
    /// bad pad count, or with padding where its count says a block is.
    /// Beside the bytes: what it counts as, and for a report that decodes
    /// the loss of its last block about us.
    fn a_member() -> impl Strategy<Value = (Vec<u8>, Counts, Option<i32>)> {
        let blocks = prop::collection::vec((any::<bool>(), -0x80_0000..=0x7F_FFFFi32), 0..3);
        (0..4u8, blocks, 0..5u8, any::<bool>()).prop_map(|(kind, blocks, padding, flag)| {
            let blocks: Vec<ReportBlock> = blocks
                .into_iter()
                .map(|(about_us, lost)| block(if about_us { US } else { US ^ 1 }, lost))
                .collect();
            let lost = blocks
                .iter()
                .rev()
                .find(|b| b.ssrc == US)
                .map(|b| b.cumulative_lost.max(0));
            let rc = blocks.len() as u8;
            let (mut m, report, error) = match kind {
                0 => (sr(blocks), Counts::Sr, Counts::SrError),
                1 => (rr(blocks), Counts::Rr, Counts::RrError),
                2 => return (sdes(), Counts::Nothing, None),
                _ => {
                    return (
                        vec![0x81, 203, 0, 1, 0, 0, 0x11, 0x11],
                        Counts::Nothing,
                        None,
                    );
                }
            };
            match padding {
                0 | 1 => (m, report, lost),
                2 => {
                    pad(&mut m, if flag { 8 } else { 4 });
                    (m, report, lost)
                }
                3 => {
                    m[0] |= 0x20;
                    *m.last_mut().unwrap() = if flag { 200 } else { 0 };
                    (m, error, None)
                }
                _ => {
                    pad(&mut m, ReportBlock::WIRE_LEN);
                    m[0] = (m[0] & !0x1F) | (rc + 1);
                    (m, error, None)
                }
            }
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 4096,
            rng_seed: RngSeed::Fixed(0x5254_4350),
            ..ProptestConfig::default()
        })]

        /// A member is at least four bytes and counts at most once, as a
        /// report or as a parse error, and the unframed rest at most once
        /// more. A frame of whole members is read to its end.
        #[test]
        fn random_frames_never_panic_and_count_at_most_one_report_or_error_per_member(
            members in prop::collection::vec(a_member(), 1..=5),
            damage in 0..8u8,
            at in any::<prop::sample::Index>(),
            tail in (prop::sample::select(vec![200u8, 201, 202]), 1..8usize),
            raw in prop::collection::vec(any::<u8>(), 0..512),
        ) {
            let mut frame: Vec<u8> = members.iter().flat_map(|m| m.0.iter().copied()).collect();
            match damage {
                0 => frame.truncate(at.index(frame.len() + 1)),
                1 => {
                    let mut t = vec![0x80, tail.0, 0xFF, 0xFF, 0, 0, 0];
                    t.truncate(tail.1);
                    frame.extend(t);
                }
                2 => {
                    let start: usize = members[..at.index(members.len())].iter().map(|m| m.0.len()).sum();
                    frame[start] &= 0x3F;
                }
                3 => frame = raw,
                _ => {}
            }
            let s = ingest(&frame);
            let counted = s.sr_packets_received + s.rr_packets_received + s.sr_parse_errors + s.rr_parse_errors;
            prop_assert!(counted <= (frame.len() / 4 + 1) as u64, "{counted} counts in {} bytes", frame.len());
            if damage > 3 {
                let count = |c| members.iter().filter(|m| m.1 == c).count() as u64;
                prop_assert_eq!(
                    (s.sr_packets_received, s.rr_packets_received, s.sr_parse_errors, s.rr_parse_errors),
                    (count(Counts::Sr), count(Counts::Rr), count(Counts::SrError), count(Counts::RrError))
                );
                let lost = members.iter().rev().find_map(|m| m.2).unwrap_or(0);
                prop_assert_eq!(s.cumulative_lost_send, lost as u32);
            }
        }
    }
}
