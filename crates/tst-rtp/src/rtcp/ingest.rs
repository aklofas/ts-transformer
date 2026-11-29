//! Ingest path for incoming RTCP on the interleaved RTSP client path —
//! the report blocks of an RR or an SR → fraction-lost / jitter /
//! cumulative-lost into `RtcpStats`; SR → counters plus the NTP anchor
//! stored in `RtcpStats::last_sr_anchor`.
//!
//! `rtt_us` is always reported as 0: a round-trip time needs the peer to
//! echo one of our own sender reports (LSR/DLSR, RFC 3550 §6.4.1). The RTSP
//! push client sends sender reports; nothing computes a round-trip time
//! from a receiver report's LSR / DLSR. See
//! `docs/project/deferred-features.md` (RTCP statistics reporting).

use std::time::SystemTime;

use crate::rtcp::stats::RtcpStats;
use crate::rtcp::{ReceiverReport, ReportBlock, SenderReport};

/// Anchor from the peer's last sender report: the peer's clock, not a
/// report of ours, so it gives no round-trip time (`rtt_us` stays 0; see
/// the module doc).
#[derive(Debug, Clone, Copy)]
pub struct SrAnchor {
    /// Middle 32 bits of NTP timestamp from the SR (RFC 3550 §6.4.1).
    pub last_sr_ntp_mid: u32,
    /// Local time when the SR was received.
    pub received_at: SystemTime,
}

/// Ingest one RR — counts it, stamps `last_rr_ts` with `received_at`, the
/// caller's clock reading for the report, and takes the figures of its
/// report blocks about our SSRC (see `ingest_report_blocks`). `rtt_us` is
/// never updated by this function; it stays at its prior value (0 by
/// default). Returns true if the RR was applicable.
pub(crate) fn ingest_rr(
    stats: &mut RtcpStats,
    our_ssrc: u32,
    rr: &ReceiverReport,
    received_at: SystemTime,
) -> bool {
    stats.rr_packets_received += 1;
    stats.last_rr_ts = Some(received_at);
    ingest_report_blocks(stats, our_ssrc, &rr.report_blocks)
}

/// Updates `RtcpStats` fraction_lost + jitter + cumulative_lost_send from
/// the report blocks about `our_ssrc` in a receiver or a sender report
/// (RFC 3550 §6.4.1). When several name it, the last one's figures stay.
/// Returns true if one did.
fn ingest_report_blocks(stats: &mut RtcpStats, our_ssrc: u32, blocks: &[ReportBlock]) -> bool {
    let mut matched = false;
    for rb in blocks {
        if rb.ssrc == our_ssrc {
            stats.fraction_lost_q8 = rb.fraction_lost;
            // Convert jitter from 1/90000 sec units (RTP timestamp clock)
            // to microseconds: (jitter * 1_000_000) / 90_000, saturating
            // past u32::MAX.
            stats.interarrival_jitter_us =
                u32::try_from(u64::from(rb.jitter) * 1_000_000 / 90_000).unwrap_or(u32::MAX);
            // RFC 3550 §6.4.1: cumulative_lost is a 24-bit signed field.
            // Clamp negatives to 0 — peer reporting a negative cumulative
            // loss (duplicates exceeded losses) projects to "0 lost" on
            // SocketStats.packets_lost_send.
            stats.cumulative_lost_send = rb.cumulative_lost.max(0) as u32;
            // rtt_us: not computed here — see module doc for the reason.
            matched = true;
        }
    }
    matched
}

/// Ingest one SR — counts it in `sr_packets_received`, takes the figures
/// of its report blocks about `our_ssrc` as an RR's are taken, and, when it
/// comes from the sender `sr_source` names, stores its NTP anchor on
/// `stats` and stamps `last_sr_ts`, both with `received_at`, the caller's
/// clock reading for the report. An empty `sr_source` takes this report's
/// SSRC: the anchor stays with that sender (an NTP timestamp is its
/// sender's own clock) until the caller names another; the RTSP client's
/// thread names the source the route's receiver takes. The returned
/// anchor is a snapshot of what was
/// written into `stats.last_sr_anchor`, `None` for another sender's
/// report; callers that want the value without re-reading the struct can
/// use the return.
pub(crate) fn ingest_sr(
    stats: &mut RtcpStats,
    our_ssrc: u32,
    sr_source: &mut Option<u32>,
    sr: &SenderReport,
    received_at: SystemTime,
) -> Option<SrAnchor> {
    stats.sr_packets_received += 1;
    ingest_report_blocks(stats, our_ssrc, &sr.report_blocks);
    if *sr_source.get_or_insert(sr.ssrc) != sr.ssrc {
        return None;
    }
    stats.last_sr_ts = Some(received_at);
    let ntp_mid = ((sr.ntp_timestamp >> 16) & 0xFFFFFFFF) as u32;
    let anchor = SrAnchor {
        last_sr_ntp_mid: ntp_mid,
        received_at,
    };
    stats.last_sr_anchor = Some(anchor);
    Some(anchor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtcp::ReportBlock;
    use std::time::Duration;

    #[test]
    fn ingest_rr_updates_fraction_lost() {
        let mut stats = RtcpStats::default();
        let rb = ReportBlock {
            ssrc: 0xCAFEBABE,
            fraction_lost: 42,
            cumulative_lost: 1000,
            extended_highest_seq: 5000,
            jitter: 9000, // 100 ms at 90 kHz
            last_sr: 0,
            delay_since_last_sr: 0,
        };
        let rr = ReceiverReport {
            ssrc: 0x11223344,
            report_blocks: vec![rb],
        };
        assert!(ingest_rr(
            &mut stats,
            0xCAFEBABE,
            &rr,
            SystemTime::UNIX_EPOCH
        ));
        assert_eq!(stats.fraction_lost_q8, 42);
        assert_eq!(stats.interarrival_jitter_us, 100_000); // 100 ms in us
        assert_eq!(stats.rr_packets_received, 1);
        assert_eq!(stats.cumulative_lost_send, 1000);
        // No SR anchor stored → rtt_us stays at default 0.
        assert_eq!(stats.rtt_us, 0);
    }

    /// The largest jitter a block can carry projects past `u32::MAX`
    /// microseconds; the figure saturates instead of wrapping.
    #[test]
    fn the_jitter_projection_saturates() {
        let mut stats = RtcpStats::default();
        let rr = ReceiverReport {
            ssrc: 0x11223344,
            report_blocks: vec![ReportBlock {
                ssrc: 7,
                fraction_lost: 0,
                cumulative_lost: 0,
                extended_highest_seq: 0,
                jitter: u32::MAX,
                last_sr: 0,
                delay_since_last_sr: 0,
            }],
        };
        assert!(ingest_rr(&mut stats, 7, &rr, SystemTime::UNIX_EPOCH));
        assert_eq!(stats.interarrival_jitter_us, u32::MAX);
    }

    #[test]
    fn ingest_rr_after_sr_leaves_rtt_us_zero() {
        let mut stats = RtcpStats::default();
        // Stage an SR anchor by ingesting an SR first.
        let sr = SenderReport {
            ssrc: 0xCAFEBABE,
            ntp_timestamp: 0x83AA7E80_DEADBEEFu64,
            rtp_timestamp: 0,
            sender_packet_count: 0,
            sender_octet_count: 0,
            report_blocks: vec![],
        };
        ingest_sr(&mut stats, 0, &mut None, &sr, SystemTime::UNIX_EPOCH);
        // Now ingest an RR whose RB's last_sr matches the SR's NTP mid. The
        // anchor is the peer's own report, not one of ours that an RR's LSR
        // echoes, so a match must not produce a round-trip time.
        let rb = ReportBlock {
            ssrc: 0xCAFEBABE,
            fraction_lost: 0,
            cumulative_lost: 0,
            extended_highest_seq: 0,
            jitter: 0,
            last_sr: 0x7E80_DEAD, // matches SrAnchor.last_sr_ntp_mid above
            delay_since_last_sr: 0,
        };
        let rr = ReceiverReport {
            ssrc: 0,
            report_blocks: vec![rb],
        };
        assert!(ingest_rr(
            &mut stats,
            0xCAFEBABE,
            &rr,
            SystemTime::UNIX_EPOCH
        ));
        // RTT is not computed by ingest_rr (see module doc); stays 0.
        assert_eq!(stats.rtt_us, 0, "rtt_us must stay 0: got {}", stats.rtt_us);
    }

    #[test]
    fn ingest_rr_clamps_negative_cumulative_lost() {
        let mut stats = RtcpStats::default();
        let rb = ReportBlock {
            ssrc: 0xCAFEBABE,
            fraction_lost: 0,
            cumulative_lost: -5, // negative = receiver saw duplicates
            extended_highest_seq: 0,
            jitter: 0,
            last_sr: 0,
            delay_since_last_sr: 0,
        };
        let rr = ReceiverReport {
            ssrc: 0,
            report_blocks: vec![rb],
        };
        assert!(ingest_rr(
            &mut stats,
            0xCAFEBABE,
            &rr,
            SystemTime::UNIX_EPOCH
        ));
        assert_eq!(stats.cumulative_lost_send, 0);
    }

    #[test]
    fn ingest_rr_skips_unmatched_ssrc() {
        let mut stats = RtcpStats::default();
        let rb = ReportBlock {
            ssrc: 0xDEADBEEF, // not our ssrc
            fraction_lost: 100,
            cumulative_lost: 0,
            extended_highest_seq: 0,
            jitter: 0,
            last_sr: 0,
            delay_since_last_sr: 0,
        };
        let rr = ReceiverReport {
            ssrc: 0,
            report_blocks: vec![rb],
        };
        assert!(!ingest_rr(
            &mut stats,
            0xCAFEBABE,
            &rr,
            SystemTime::UNIX_EPOCH
        ));
        assert_eq!(stats.fraction_lost_q8, 0);
    }

    #[test]
    fn ingest_sr_stores_anchor() {
        let mut stats = RtcpStats::default();
        let sr = SenderReport {
            ssrc: 0xCAFEBABE,
            ntp_timestamp: 0x83AA7E80_DEADBEEFu64,
            rtp_timestamp: 0,
            sender_packet_count: 0,
            sender_octet_count: 0,
            report_blocks: vec![],
        };
        let anchor = ingest_sr(&mut stats, 0, &mut None, &sr, SystemTime::UNIX_EPOCH)
            .expect("the first sender report anchors");
        // Middle 32 bits of 0x83AA7E80_DEADBEEF = 0x7E80_DEAD
        assert_eq!(anchor.last_sr_ntp_mid, 0x7E80_DEAD);
        assert_eq!(stats.sr_packets_received, 1);
        // The anchor is stored on stats; no round-trip time is computed from it.
        assert!(stats.last_sr_anchor.is_some());
        assert_eq!(stats.last_sr_anchor.unwrap().last_sr_ntp_mid, 0x7E80_DEAD);
    }

    /// Two instants a real clock would not give at the moment the test
    /// runs, in whole 100 ns steps so every platform's clock holds them.
    fn instants() -> [SystemTime; 2] {
        [
            SystemTime::UNIX_EPOCH + Duration::from_nanos(1_234_567_890_123_456_700),
            SystemTime::UNIX_EPOCH + Duration::from_nanos(987_654_321_000_000_100),
        ]
    }

    #[test]
    fn ingest_sr_stores_the_supplied_time() {
        let mut stats = RtcpStats::default();
        let sr = SenderReport {
            ssrc: 0xCAFEBABE,
            ntp_timestamp: 0x83AA7E80_DEADBEEFu64,
            rtp_timestamp: 0,
            sender_packet_count: 0,
            sender_octet_count: 0,
            report_blocks: vec![],
        };
        // The second is the earlier one: the last report's time is kept,
        // not the latest time.
        let mut source = None;
        for at in instants() {
            let anchor =
                ingest_sr(&mut stats, 0, &mut source, &sr, at).expect("one sender anchors");
            assert_eq!(anchor.received_at, at);
            assert_eq!(stats.last_sr_ts, Some(at));
            assert_eq!(stats.last_sr_anchor.map(|a| a.received_at), Some(at));
        }
        assert_eq!(stats.last_rr_ts, None);
    }

    /// RFC 3550 §6.4.1: an SR's NTP timestamp is its sender's clock; a
    /// second sender's report does not move the first one's anchor.
    #[test]
    fn the_sr_anchor_stays_with_the_first_sender() {
        let sr = |ssrc, ntp_timestamp| SenderReport {
            ssrc,
            ntp_timestamp,
            rtp_timestamp: 0,
            sender_packet_count: 0,
            sender_octet_count: 0,
            report_blocks: vec![],
        };
        let [first, second] = instants();
        let mut stats = RtcpStats::default();
        let mut source = None;
        let a = ingest_sr(
            &mut stats,
            0,
            &mut source,
            &sr(0xA, 0x0000_1111_2222_0000),
            first,
        );
        let b = ingest_sr(
            &mut stats,
            0,
            &mut source,
            &sr(0xB, 0x0000_3333_4444_0000),
            second,
        );
        assert_eq!(a.map(|a| a.last_sr_ntp_mid), Some(0x1111_2222));
        assert!(b.is_none(), "another sender's report anchors nothing");
        let anchor = stats.last_sr_anchor.unwrap();
        assert_eq!(
            (anchor.last_sr_ntp_mid, anchor.received_at),
            (0x1111_2222, first)
        );
        assert_eq!(
            (stats.last_sr_ts, stats.sr_packets_received, source),
            (Some(first), 2, Some(0xA))
        );
        // The two alternating: the first sender's next report moves its
        // anchor, the other's still does not.
        let a = ingest_sr(
            &mut stats,
            0,
            &mut source,
            &sr(0xA, 0x0000_5555_6666_0000),
            second,
        );
        let b = ingest_sr(
            &mut stats,
            0,
            &mut source,
            &sr(0xB, 0x0000_7777_8888_0000),
            first,
        );
        assert_eq!(
            (a.map(|a| a.last_sr_ntp_mid), b.is_none()),
            (Some(0x5555_6666), true)
        );
        let anchor = stats.last_sr_anchor.unwrap();
        assert_eq!(
            (anchor.last_sr_ntp_mid, anchor.received_at, stats.last_sr_ts),
            (0x5555_6666, second, Some(second))
        );
        assert_eq!(stats.sr_packets_received, 4);
    }

    #[test]
    fn ingest_rr_stores_the_supplied_time() {
        let mut stats = RtcpStats::default();
        // Applicable or not, a report that arrived is stamped.
        for (at, ssrc) in instants().into_iter().zip([0xCAFEBABE, 0xDEADBEEF]) {
            let rr = ReceiverReport {
                ssrc: 0,
                report_blocks: vec![ReportBlock {
                    ssrc,
                    fraction_lost: 0,
                    cumulative_lost: 0,
                    extended_highest_seq: 0,
                    jitter: 0,
                    last_sr: 0,
                    delay_since_last_sr: 0,
                }],
            };
            ingest_rr(&mut stats, 0xCAFEBABE, &rr, at);
            assert_eq!(stats.last_rr_ts, Some(at));
        }
        assert_eq!(stats.last_sr_ts, None);
    }
}
