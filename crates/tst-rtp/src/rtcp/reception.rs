//! Reception statistics for the one RTP source a receiver hands out, as a
//! receiver report block states them (RFC 3550 §6.4.1): the sequence
//! number tracking and the probation of a new source of A.1, the loss of
//! A.3 and the interarrival jitter of A.8, and the compound packet a
//! receiver sends them in.
//!
//! The receiver updates its [`Reception`] for each packet it hands out,
//! with no lock, and publishes the figures a report needs; the RTSP
//! client's thread reads them through a [`Reporter`] at each report and
//! keeps A.3's interval figures itself.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
use std::time::{Duration, Instant};

use crate::rtcp::{ReceiverReport, ReportBlock, SdesPacket};
use crate::transport::random_u32;

/// RFC 3550 A.1: the largest forward jump still taken as in order.
const MAX_DROPOUT: u16 = 3000;
/// RFC 3550 A.1: how far behind the highest a packet is still a late one.
const MAX_MISORDER: u16 = 100;
/// RFC 3550 A.1: packets in sequence before a new source is valid.
const MIN_SEQUENTIAL: u8 = 2;
const RTP_SEQ_MOD: u32 = 1 << 16;
/// The limits of the 24-bit signed cumulative-lost field (RFC 3550 §6.4.1).
const LOST_MAX: i64 = 0x7F_FFFF;
const LOST_MIN: i64 = -0x80_0000;

/// RFC 3550 §6.2: the recommended minimum interval between two compound
/// RTCP packets. With one receiver and one sender it is the interval
/// (§6.3.1: the bandwidth share gives a far shorter one at any media
/// rate).
const REPORT_INTERVAL: Duration = Duration::from_secs(5);

/// The interval before the first report: half the minimum, which
/// RFC 3550 §6.2 allows for a quicker first notice.
const FIRST_REPORT_INTERVAL: Duration = Duration::from_millis(2_500);

/// How many times a report reads the published figures while the receiver
/// is writing them before it gives up for this interval.
const READ_TRIES: usize = 8;

/// The time to the next report: the interval, the first one's when
/// `first`, times a random factor in [0.5, 1.5) (RFC 3550 §6.3.1 step 4),
/// so that receivers that started together do not report together.
pub(crate) fn next_report_in(first: bool) -> Duration {
    let interval = if first {
        FIRST_REPORT_INTERVAL
    } else {
        REPORT_INTERVAL
    };
    let factor = 0.5 + f64::from(random_u32()) / (f64::from(u32::MAX) + 1.0);
    interval.mul_f64(factor)
}

/// What one report block says about a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReceptionReport {
    pub ssrc: u32,
    pub fraction_lost: u8,
    /// Clamped to the 24-bit signed field.
    pub cumulative_lost: i32,
    pub extended_highest_seq: u32,
    /// In timestamp units.
    pub jitter: u32,
}

/// The reception statistics of the source whose packets a receiver hands
/// out, kept by the receiver. A packet of another SSRC starts them over for
/// that SSRC, as a new source: the next report is about it, once it is
/// valid.
#[derive(Debug)]
pub(crate) struct Reception {
    /// The payload's RTP clock rate, which arrival times are counted in.
    clock_rate: u32,
    /// Arrival times are counted from here.
    origin: Instant,
    source: Option<Source>,
    published: Arc<PublishedReception>,
}

impl Reception {
    /// Statistics of a payload of `clock_rate` ticks a second, arrival
    /// times counted from `origin`.
    pub(crate) fn new(clock_rate: u32, origin: Instant) -> Self {
        Self {
            clock_rate,
            origin,
            source: None,
            published: Arc::default(),
        }
    }

    /// Where the figures are published, for a [`Reporter`].
    pub(crate) fn published(&self) -> Arc<PublishedReception> {
        Arc::clone(&self.published)
    }

    /// The receiver hands out a packet of `ssrc`, sequence number `seq` and
    /// RTP timestamp `timestamp`, which arrived at `now`. `true`: the
    /// packet is the first of a source, which the reports are about from
    /// here on.
    pub(crate) fn on_packet(&mut self, ssrc: u32, seq: u16, timestamp: u32, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.origin);
        // The arrival time in timestamp units, modulo 2^32 like a timestamp,
        // in 64-bit arithmetic: the receive loop pays it for every packet.
        let rate = u64::from(self.clock_rate);
        let arrival = elapsed
            .as_secs()
            .wrapping_mul(rate)
            .wrapping_add(u64::from(elapsed.subsec_nanos()) * rate / 1_000_000_000)
            as u32;
        let (source, new) = match &mut self.source {
            Some(source) if source.ssrc == ssrc => (source, false),
            slot => (slot.insert(Source::new(ssrc, seq)), true),
        };
        if source.update_seq(seq) {
            source.update_jitter(arrival, timestamp);
        }
        self.published.write(source);
        new
    }
}

/// One source's state: RFC 3550 A.1's `source` without the interval
/// figures (a [`Reporter`] keeps those), and A.8's two fields.
#[derive(Debug)]
struct Source {
    ssrc: u32,
    max_seq: u16,
    /// Sequence number cycles, counted in units of 2^16 (A.1's shifted
    /// count).
    cycles: u32,
    base_seq: u32,
    bad_seq: u32,
    probation: u8,
    received: u32,
    /// How many times A.1's `init_seq` ran: a report starts its interval
    /// figures over when it moves, as `init_seq` does.
    restarts: u32,
    /// The last counted packet's relative transit time; `None` before it.
    transit: Option<u32>,
    /// The interarrival jitter estimate, times 16 (A.8's integer form).
    jitter: u32,
}

impl Source {
    /// A.1: a source seen for the first time, on probation.
    fn new(ssrc: u32, seq: u16) -> Self {
        let mut source = Self {
            ssrc,
            max_seq: seq,
            cycles: 0,
            base_seq: 0,
            bad_seq: 0,
            probation: MIN_SEQUENTIAL,
            received: 0,
            restarts: 0,
            transit: None,
            jitter: 0,
        };
        source.init_seq(seq);
        source.max_seq = seq.wrapping_sub(1);
        source
    }

    /// A.1 `init_seq`.
    fn init_seq(&mut self, seq: u16) {
        self.base_seq = u32::from(seq);
        self.max_seq = seq;
        self.bad_seq = RTP_SEQ_MOD + 1;
        self.cycles = 0;
        self.received = 0;
        self.restarts = self.restarts.wrapping_add(1);
    }

    /// A.1 `update_seq`: whether the packet counts as received.
    fn update_seq(&mut self, seq: u16) -> bool {
        let udelta = seq.wrapping_sub(self.max_seq);
        if self.probation > 0 {
            if seq == self.max_seq.wrapping_add(1) {
                self.probation -= 1;
                self.max_seq = seq;
                if self.probation == 0 {
                    self.init_seq(seq);
                    self.received = 1;
                    return true;
                }
            } else {
                self.probation = MIN_SEQUENTIAL - 1;
                self.max_seq = seq;
            }
            return false;
        } else if udelta < MAX_DROPOUT {
            // In order, with a gap the source may have left.
            if seq < self.max_seq {
                self.cycles = self.cycles.wrapping_add(RTP_SEQ_MOD);
            }
            self.max_seq = seq;
        } else if u32::from(udelta) <= RTP_SEQ_MOD - u32::from(MAX_MISORDER) {
            // A very large jump: taken only as the second of two packets in
            // sequence, as a source that restarted.
            if u32::from(seq) == self.bad_seq {
                self.init_seq(seq);
            } else {
                self.bad_seq = (u32::from(seq) + 1) & (RTP_SEQ_MOD - 1);
                return false;
            }
        }
        // Else a late or a duplicate packet: received, and nothing moves.
        self.received = self.received.saturating_add(1);
        true
    }

    /// A.8: the transit time's change from the last packet's, into the
    /// estimate.
    fn update_jitter(&mut self, arrival: u32, timestamp: u32) {
        let transit = arrival.wrapping_sub(timestamp);
        if let Some(last) = self.transit.replace(transit) {
            let d = (transit.wrapping_sub(last) as i32).unsigned_abs();
            self.jitter = (self.jitter - (self.jitter.saturating_add(8) >> 4)).saturating_add(d);
        }
    }
}

/// The figures a receiver last published: written by the one receiver
/// after each packet, read by a [`Reporter`] (a sequence lock: the version
/// is odd while a write is under way).
#[derive(Debug, Default)]
pub(crate) struct PublishedReception {
    version: AtomicU32,
    /// SSRC (high 32 bits), the source's `init_seq` count (31 bits), and
    /// whether the source is valid (the low bit).
    ident: AtomicU64,
    /// Extended highest sequence number (high), packets received (low).
    counts: AtomicU64,
    /// A.1's base sequence number (high), the jitter estimate times 16
    /// (low).
    base_jitter: AtomicU64,
}

impl PublishedReception {
    fn write(&self, source: &Source) {
        let ident = (u64::from(source.ssrc) << 32)
            | ((u64::from(source.restarts) << 1) & 0xFFFF_FFFE)
            | u64::from(source.probation == 0);
        let extended_max = source.cycles.wrapping_add(u32::from(source.max_seq));
        let v = self.version.load(Ordering::Relaxed);
        self.version.store(v.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        self.ident.store(ident, Ordering::Relaxed);
        self.counts.store(
            (u64::from(extended_max) << 32) | u64::from(source.received),
            Ordering::Relaxed,
        );
        self.base_jitter.store(
            (u64::from(source.base_seq) << 32) | u64::from(source.jitter),
            Ordering::Relaxed,
        );
        self.version.store(v.wrapping_add(2), Ordering::Release);
    }

    /// `(ident, counts, base_jitter)` of one write, or `None` while the
    /// receiver keeps writing.
    fn read(&self) -> Option<(u64, u64, u64)> {
        for _ in 0..READ_TRIES {
            let before = self.version.load(Ordering::Acquire);
            if before.is_multiple_of(2) {
                let ident = self.ident.load(Ordering::Relaxed);
                let counts = self.counts.load(Ordering::Relaxed);
                let base_jitter = self.base_jitter.load(Ordering::Relaxed);
                fence(Ordering::Acquire);
                if self.version.load(Ordering::Relaxed) == before {
                    return Some((ident, counts, base_jitter));
                }
            }
            std::hint::spin_loop();
        }
        None
    }
}

/// What the RTSP client's thread keeps of one receiver's statistics
/// between two reports: A.3's figures at the last one.
#[derive(Debug)]
pub(crate) struct Reporter {
    published: Arc<PublishedReception>,
    /// The source (and its `init_seq` count) the figures below are of.
    ident: Option<u64>,
    expected_prior: u32,
    received_prior: u32,
}

impl Reporter {
    pub(crate) fn new(published: Arc<PublishedReception>) -> Self {
        Self {
            published,
            ident: None,
            expected_prior: 0,
            received_prior: 0,
        }
    }

    /// The report block about the source, `None` before one is valid (or
    /// while the receiver keeps writing); it starts the next interval of
    /// the fraction lost (RFC 3550 A.3).
    pub(crate) fn report(&mut self) -> Option<ReceptionReport> {
        let (ident, counts, base_jitter) = self.published.read()?;
        if ident & 1 == 0 {
            return None;
        }
        if self.ident != Some(ident) {
            self.ident = Some(ident);
            self.expected_prior = 0;
            self.received_prior = 0;
        }
        let extended_max = (counts >> 32) as u32;
        let received = counts as u32;
        let expected = extended_max
            .wrapping_sub((base_jitter >> 32) as u32)
            .wrapping_add(1);
        let lost = (i64::from(expected) - i64::from(received)).clamp(LOST_MIN, LOST_MAX);
        let expected_interval = expected.wrapping_sub(self.expected_prior);
        self.expected_prior = expected;
        let received_interval = received.wrapping_sub(self.received_prior);
        self.received_prior = received;
        let lost_interval = i64::from(expected_interval) - i64::from(received_interval);
        let fraction_lost = if expected_interval == 0 || lost_interval <= 0 {
            0
        } else {
            // 256 when every packet expected was lost: the 8-bit field
            // holds 255 at most.
            ((lost_interval << 8) / i64::from(expected_interval)).min(255) as u8
        };
        Some(ReceptionReport {
            ssrc: (ident >> 32) as u32,
            fraction_lost,
            cumulative_lost: lost as i32,
            extended_highest_seq: extended_max,
            jitter: base_jitter as u32 >> 4,
        })
    }
}

/// A compound RTCP packet from `our_ssrc` (RFC 3550 §6.1): a receiver
/// report with one block, `report` with `last_sr` and
/// `delay_since_last_sr`, then an SDES with `cname`.
///
/// # Panics
///
/// If `cname` is longer than 255 bytes.
pub(crate) fn receiver_report_compound(
    our_ssrc: u32,
    report: ReceptionReport,
    last_sr: u32,
    delay_since_last_sr: u32,
    cname: &str,
) -> Vec<u8> {
    let rr = ReceiverReport {
        ssrc: our_ssrc,
        report_blocks: vec![ReportBlock {
            ssrc: report.ssrc,
            fraction_lost: report.fraction_lost,
            cumulative_lost: report.cumulative_lost,
            extended_highest_seq: report.extended_highest_seq,
            jitter: report.jitter,
            last_sr,
            delay_since_last_sr,
        }],
    };
    let sdes = SdesPacket {
        ssrc: our_ssrc,
        cname: cname.to_owned(),
    };
    // One block and the client's own short CNAME: neither length field can
    // overflow.
    let mut out = rr.encode().expect("an RR with one block encodes");
    out.extend(sdes.encode().expect("the CNAME is at most 255 bytes"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SSRC: u32 = 0x5150_0001;

    /// Feeds `seqs` of `SSRC`, each 40 ms after the last with a timestamp
    /// 3 600 ticks on (25 a second at 90 kHz: no jitter), and a reporter of
    /// the result.
    fn fed(seqs: impl IntoIterator<Item = u16>) -> (Reception, Reporter) {
        let t0 = Instant::now();
        let mut reception = Reception::new(90_000, t0);
        for (i, seq) in seqs.into_iter().enumerate() {
            let i = i as u32;
            reception.on_packet(SSRC, seq, i * 3_600, t0 + Duration::from_millis(40) * i);
        }
        let reporter = Reporter::new(reception.published());
        (reception, reporter)
    }

    /// A.1: 65 534 puts the source on probation, 65 535 makes it valid
    /// (base 65 535), 0 wraps (one cycle, 65 536) and 1 follows: the
    /// extended highest sequence number is 65 536 + 1.
    #[test]
    fn sequence_numbers_wrap_into_cycles() {
        let (reception, mut reporter) = fed([65_534, 65_535, 0, 1]);
        let source = reception.source.as_ref().unwrap();
        assert_eq!(source.cycles, 1 << 16, "one cycle");
        let report = reporter.report().unwrap();
        assert_eq!(report.extended_highest_seq, 65_537);
        // Expected 65 537 − 65 535 + 1 = 3, received 3.
        assert_eq!(report.cumulative_lost, 0);
    }

    /// A.1 / A.3: 12 after 13 is late and counts as received, so nothing
    /// is lost (expected 14 − 11 + 1 = 4, received 4); a second 14 is a
    /// duplicate, also received, and the loss goes below zero as A.3 says.
    #[test]
    fn a_late_and_a_duplicate_packet_are_not_lost() {
        let (_reception, mut reporter) = fed([10, 11, 13, 12, 14]);
        let report = reporter.report().unwrap();
        assert_eq!(report.extended_highest_seq, 14);
        assert_eq!((report.cumulative_lost, report.fraction_lost), (0, 0));
        let (_reception, mut reporter) = fed([10, 11, 13, 12, 14, 14]);
        let report = reporter.report().unwrap();
        assert_eq!((report.cumulative_lost, report.fraction_lost), (-1, 0));
    }

    /// A.3: the fraction lost counts only the interval since the last
    /// report. First interval: 11 to 20 with 14 and 15 lost, expected 10,
    /// received 8: 2 · 256 / 10 = 51. Second: 21 to 30, none lost: 0,
    /// while the cumulative loss stays 2.
    #[test]
    fn the_fraction_lost_is_per_interval() {
        let first: Vec<u16> = [10]
            .into_iter()
            .chain((11..=20).filter(|s| !(14..=15).contains(s)))
            .collect();
        let t0 = Instant::now();
        let mut reception = Reception::new(90_000, t0);
        let mut reporter = Reporter::new(reception.published());
        for seq in first {
            reception.on_packet(SSRC, seq, 0, t0);
        }
        let report = reporter.report().unwrap();
        assert_eq!((report.fraction_lost, report.cumulative_lost), (51, 2));
        for seq in 21..=30 {
            reception.on_packet(SSRC, seq, 0, t0);
        }
        let report = reporter.report().unwrap();
        assert_eq!((report.fraction_lost, report.cumulative_lost), (0, 2));
        assert_eq!(report.extended_highest_seq, 30);
    }

    /// A.8 at 90 kHz, packets every 40 ms with timestamps 3 600 apart:
    /// packet 0 is on probation and not counted, packet 1 sets the transit
    /// (0), packet 2's transit is 0 (D = 0, J = 0); packet 3 arrives 10 ms
    /// (900 ticks) late: D = 900, J·16 = 0 − ((0 + 8) >> 4) + 900 = 900;
    /// packet 4 is on time again: D = 900, J·16 = 900 − 56 + 900 = 1 744;
    /// packet 5: D = 0, J·16 = 1 744 − 109 = 1 635, reported 1 635 >> 4 =
    /// 102 (the float form: 56.25, 108.98, 102.17).
    #[test]
    fn jitter_follows_the_rfc_estimator() {
        let t0 = Instant::now();
        let mut reception = Reception::new(90_000, t0);
        for i in 0..6u32 {
            let late = if i == 3 {
                Duration::from_millis(10)
            } else {
                Duration::ZERO
            };
            let arrival = t0 + Duration::from_millis(40) * i + late;
            reception.on_packet(SSRC, i as u16, i * 3_600, arrival);
        }
        let report = Reporter::new(reception.published()).report().unwrap();
        assert_eq!(report.jitter, 102);
    }

    /// Abuse: sequence numbers built to wrap and values built to overflow.
    /// After 0 and 1, 2 799 packets 2 999 apart (each a gap A.1 takes in
    /// order, wrapping 128 times) expect 2 799 · 2 999 + 1 = 8 394 202 and
    /// receive 2 800: a loss over 2^23 − 1, which the field clamps to
    /// 8 388 607. Timestamps that jump by 2^31 each packet saturate the
    /// jitter. A received count at its limit stays there, and an interval
    /// in which every packet expected was lost (256 / 256) reads 255.
    #[test]
    fn reception_statistics_clamp_and_never_wrap() {
        let (_reception, mut reporter) = fed([0u16]
            .into_iter()
            .chain((0..2_800u32).map(|k| (1 + k * 2_999) as u16)));
        let report = reporter.report().unwrap();
        assert_eq!(report.cumulative_lost, 0x7F_FFFF);

        let t0 = Instant::now();
        let mut reception = Reception::new(90_000, t0);
        for i in 0..200u32 {
            reception.on_packet(SSRC, i as u16, (i % 2) << 31, t0);
        }
        let report = Reporter::new(reception.published()).report().unwrap();
        assert_eq!(report.jitter, u32::MAX >> 4);

        let (mut reception, mut reporter) = fed([1, 2]);
        reporter.report().unwrap();
        reception.source.as_mut().unwrap().received = u32::MAX;
        reporter.received_prior = u32::MAX;
        reporter.expected_prior = 1;
        for seq in [3, 4, 2_000] {
            reception.on_packet(SSRC, seq, 0, Instant::now());
        }
        let report = reporter.report().unwrap();
        assert_eq!(reception.source.as_ref().unwrap().received, u32::MAX);
        // Expected 2 000 − 2 + 1 = 1 999, 1 998 of them since the last
        // report, none received in the interval (the count stays at its
        // limit): 1 998 · 256 / 1 998 = 256.
        assert_eq!(report.fraction_lost, 255);
        assert_eq!(report.cumulative_lost, -0x80_0000);
    }

    /// A.1: a new source is valid after two packets in sequence; one out of
    /// sequence starts the count again.
    #[test]
    fn a_source_is_on_probation_until_two_in_sequence() {
        let (_reception, mut reporter) = fed([100]);
        assert_eq!(reporter.report(), None);
        let (_reception, mut reporter) = fed([100, 102]);
        assert_eq!(reporter.report(), None);
        let (_reception, mut reporter) = fed([100, 102, 103]);
        let report = reporter.report().unwrap();
        assert_eq!(
            (report.extended_highest_seq, report.cumulative_lost),
            (103, 0)
        );
    }

    /// A packet of another SSRC starts the statistics over for it, as a
    /// new source: the next report is about it, with nothing of the first
    /// source's loss.
    #[test]
    fn another_ssrc_starts_the_statistics_over() {
        let (mut reception, mut reporter) = fed([1, 2, 5]);
        assert_eq!(reporter.report().unwrap().cumulative_lost, 2);
        let t0 = Instant::now();
        // Only the source's first packet says "a new source".
        let new = [700, 701, 702].map(|seq| reception.on_packet(0x5150_0002, seq, 0, t0));
        assert_eq!(new, [true, false, false]);
        assert!(
            reception.on_packet(SSRC, 6, 0, t0),
            "the first source again"
        );
        assert!(reception.on_packet(0x5150_0002, 703, 0, t0));
        let report = reporter.report();
        assert_eq!(report, None, "one packet of a source is not valid yet");
        for seq in [704, 705] {
            assert!(!reception.on_packet(0x5150_0002, seq, 0, t0));
        }
        let report = reporter.report().unwrap();
        assert_eq!(report.ssrc, 0x5150_0002);
        assert_eq!(
            (report.extended_highest_seq, report.cumulative_lost),
            (705, 0)
        );
    }

    /// The intervals of RFC 3550 §6.2 and §6.3.1, randomised by half.
    #[test]
    fn report_intervals_are_randomised_by_half() {
        for _ in 0..1_000 {
            let first = next_report_in(true);
            assert!((1_250..3_750).contains(&first.as_millis()), "{first:?}");
            let next = next_report_in(false);
            assert!((2_500..7_500).contains(&next.as_millis()), "{next:?}");
        }
    }
}
