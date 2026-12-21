//! Per-shape adapters: RTP in, TS frames out to the mount's two sinks.
//!
//! Each wire shape a publisher may announce (§1 classification table in
//! [`super::PublishShape`]) gets its own [`PublishAdapter`] impl, fed
//! RTP/RTCP packets by the session's track dispatch (interleaved `$`
//! frames and UDP ingest). This module ships the one shape in scope
//! today: MP2T passthrough.

use std::sync::Arc;
use std::time::Instant;

use bytes::{BufMut, Bytes, BytesMut};

use crate::klv::align::ClockAlignment;
use crate::packet::{RTP_HEADER_LEN, RTP_PT_MP2T, RtpHeader};
use crate::rtsp::server::mount::RTP_PAYLOAD_SIZE;
use crate::transport::SsrcLatch;

use super::mount::PublishMountState;

/// Adapts incoming RTP/RTCP packets on a published mount into demuxed
/// events.
///
/// Implementations never fail outward — a malformed or unexpected packet
/// is dropped and counted (via the mount's `malformed_packets` stat),
/// mirroring how [`crate::transport::RtpRecvTransport::recv_bytes`]
/// treats a bad payload on the receive side.
///
/// Constructed by `handle_announce`; `on_rtp`/`on_rtcp` are driven from
/// live RTSP traffic by the session's track dispatch (interleaved `$`
/// frames and UDP ingest).
pub(crate) trait PublishAdapter: Send {
    /// One RTP packet from `track` (index into the announce's track table).
    /// Never fails; drops count.
    fn on_rtp(&mut self, track: usize, packet: &[u8]);
    /// One RTCP packet from `track`'s RTCP channel/socket.
    fn on_rtcp(&mut self, track: usize, packet: &[u8]);
    /// The publisher's RECORD was answered 200. A publisher may start a
    /// new source at a RECORD, so each one lets every track take one
    /// switch to another SSRC at once (see [`TrackSource`]). An adapter
    /// that takes every source has nothing to do.
    fn on_record(&mut self) {}
    /// Publisher ended: push out whatever is pending. Called by
    /// `PublishSession::end`.
    fn flush(&mut self);
}

/// The application-side packet for one TS bundle: a plain 12-byte RTP
/// header (V=2, no padding, extension or CSRCs, marker 0, PT 33, the given
/// sequence number, timestamp and SSRC) followed by `payload`. PT 33 is
/// what [`crate::transport::RtpRecvTransport`] pins, whatever PT the
/// publisher announced.
pub(crate) fn synth_rtp_packet(seq: u16, timestamp: u32, ssrc: u32, payload: &[u8]) -> Bytes {
    let mut header = RtpHeader::new(seq, timestamp, ssrc);
    header.payload_type = RTP_PT_MP2T;
    let mut app = BytesMut::with_capacity(RTP_HEADER_LEN + payload.len());
    app.put_bytes(0, RTP_HEADER_LEN);
    header.encode_into(&mut app[..RTP_HEADER_LEN]);
    app.put_slice(payload);
    app.freeze()
}

/// What a track's [`TrackSource`] made of a valid RTP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Admit {
    /// Another SSRC while the track's own is live: the packet is not the
    /// track's.
    Refused,
    /// The track's SSRC, or the first one it takes.
    Same,
    /// A new SSRC taken in place of the one the track was known by: a
    /// source restart.
    Switched,
    /// The first SSRC the track takes, other than the one a sender report
    /// made it known by: no source change, but that report described
    /// another sender's clock.
    FirstUnlikeReport,
}

/// The one source a publish track takes its packets from, per publisher
/// session (a new ANNOUNCE builds a new adapter, and so a new one of
/// these).
///
/// The rule is the one an RTSP client applies to its server's MPEG-TS
/// stream over TCP-interleaved, through the same [`SsrcLatch`] (see "One
/// source at a time" on [`crate::transport::RtpRecvTransport`]): the first
/// valid packet's SSRC is the track's; a packet of another SSRC is refused
/// until the track's own has been quiet for one second, and is then taken
/// as the new source; each RECORD answered 200 while an SSRC is held arms
/// one switch for one second, in which the first valid packet of another
/// SSRC is taken at once. The server's ingest reads all the time, so every
/// second is reading time, and a publisher's RECORD reply names no
/// sequence number to wait for: the latch's other parts stay at their
/// defaults. The rule is the library's own, stricter than RFC 3550 and
/// allowed by it (§6.2.1 lets a receiver hold a new SSRC back).
///
/// One difference from the client: a packet of the held SSRC after the
/// RECORD spends the switch that RECORD armed. On the client only the
/// server can send; a publish track can be sent to by any host that can
/// send from the publisher's address, and a source that goes on sending
/// after a RECORD started no new one, so once it has sent after the RECORD
/// a second sender cannot take the track from it there (a packet of another
/// SSRC that arrives first still does, on any transport). Over UDP a packet of the old source still in
/// flight when the RECORD is handled spends the switch too: the new source
/// then waits for the quiet second, as without a RECORD.
///
/// A track slower than one packet a second is quiet between any two of its
/// packets, so the latch protects only faster ones.
#[derive(Debug, Default)]
pub(super) struct TrackSource {
    latch: SsrcLatch,
    /// RECORDs answered 200: what the latch counts as PLAYs.
    records: u64,
    /// The SSRC the track is known by: the latch's once it holds one, and
    /// until then the first sender report's (ffmpeg and this library's
    /// push client send a report before their first packet). A report
    /// never touches the latch: reports alone must neither hold a track
    /// against a new source nor make the first packets wait.
    ssrc: Option<u32>,
    /// The latch has taken an RTP source.
    took_rtp: bool,
}

impl TrackSource {
    /// A RECORD was answered 200 at `now`.
    pub(super) fn on_record(&mut self, now: Instant) {
        self.records += 1;
        self.latch.note_play_generation(self.records, now);
    }

    /// Whether a valid RTP packet of `ssrc`, routed at `now`, is the
    /// track's. Call it only for a packet that passed every other check:
    /// garbage must not take a track or keep one live.
    pub(super) fn admit(&mut self, ssrc: u32, now: Instant) -> Admit {
        if !self.latch.admit_packet(ssrc, 0, now, || true) {
            return Admit::Refused;
        }
        let took_rtp = std::mem::replace(&mut self.took_rtp, true);
        if self.ssrc.replace(ssrc).is_some_and(|old| old != ssrc) {
            if took_rtp {
                Admit::Switched
            } else {
                Admit::FirstUnlikeReport
            }
        } else {
            // The held source sent after the RECORD: it started no new
            // source there, so the switch that RECORD armed is spent.
            self.latch.disarm_switch();
            Admit::Same
        }
    }

    /// Whether a sender report of `ssrc` describes the track's source. A
    /// report describes its sender's clock, so one from any other SSRC (a
    /// second sender, or a restarted source whose first RTP packet has
    /// not been taken yet) is not the track's.
    pub(super) fn takes_report_of(&mut self, ssrc: u32) -> bool {
        *self.ssrc.get_or_insert(ssrc) == ssrc
    }

    /// The SSRC the track is known by.
    pub(super) fn ssrc(&self) -> Option<u32> {
        self.ssrc
    }
}

/// RFC 2250 passthrough: the single announced track carries whole TS
/// packets as the RTP payload.
///
/// A publisher may bundle up to 348 TS packets per RTP packet, but the
/// mount's two sinks are bounded in frames, and a UDP PLAY reader's
/// datagram should stay unfragmented. So the TS payload is re-chunked
/// into bundles of at most [`RTP_PAYLOAD_SIZE`] bytes (7 TS packets), the
/// framing a muxer-backed mount emits:
///
/// - PLAY readers get each bundle as a slice of one copy of the packet's
///   payload, so a bundle a lagging reader's queue holds keeps no header
///   extension, CSRC list or padding allocated.
/// - The application transport gets each bundle behind a synthesized
///   12-byte RTP header: V=2, no padding, extension or CSRCs, marker 0,
///   PT 33 (whatever PT the publisher's SDP declared, so
///   [`crate::transport::RtpRecvTransport`]'s PT pin holds), the source
///   packet's timestamp and SSRC, and a sequence number from this
///   adapter's own counter (one source packet may become several
///   bundles, so the source sequence number cannot be reused).
///
/// The state across calls is that counter and the track's one source
/// ([`TrackSource`]): there is nothing to reassemble.
pub(crate) struct Mp2tAdapter {
    mount: Arc<PublishMountState>,
    expected_pt: u8,
    next_seq: u16,
    source: TrackSource,
    /// Time source for the source latch: `Instant::now` outside tests.
    now: Box<dyn Fn() -> Instant + Send>,
}

impl Mp2tAdapter {
    pub(crate) fn new(mount: Arc<PublishMountState>, expected_pt: u8) -> Self {
        // A previous elementary publisher's alignment must not linger in
        // the mount stats: MPEG-TS carries its own timing.
        mount.tick(|s| s.alignment = ClockAlignment::NotApplicable);
        Self {
            mount,
            expected_pt,
            next_seq: 0,
            source: TrackSource::default(),
            now: Box::new(Instant::now),
        }
    }

    /// Test-only: replace the time source, so a test can move a fake
    /// clock through the source latch's quiet second.
    #[cfg(test)]
    fn set_clock(&mut self, now: impl Fn() -> Instant + Send + 'static) {
        self.now = Box::new(now);
    }
}

impl PublishAdapter for Mp2tAdapter {
    fn on_rtp(&mut self, _track: usize, packet: &[u8]) {
        self.mount.count_received(packet.len());
        let parsed = match RtpHeader::decode(packet) {
            Ok(p) if p.header.payload_type == self.expected_pt => p,
            Ok(p) => {
                tracing::debug!(
                    target: "tst_rtp::server::publish",
                    pt = p.header.payload_type,
                    expected = self.expected_pt,
                    "MP2T publisher packet with unexpected PT; dropped"
                );
                self.mount.tick(|s| s.malformed_packets += 1);
                return;
            }
            Err(e) => {
                tracing::debug!(
                    target: "tst_rtp::server::publish",
                    error = ?e,
                    "unparseable RTP from publisher; dropped"
                );
                self.mount.tick(|s| s.malformed_packets += 1);
                return;
            }
        };
        let (start, end) = (parsed.payload_offset, parsed.payload_end);
        if !crate::transport::is_valid_mp2t_payload(&packet[start..end]) {
            self.mount.tick(|s| s.malformed_packets += 1);
            return;
        }
        match self.source.admit(parsed.header.ssrc, (self.now)()) {
            Admit::Refused => {
                tracing::debug!(
                    target: "tst_rtp::server::publish",
                    ssrc = parsed.header.ssrc,
                    current = ?self.source.ssrc(),
                    "MP2T publisher packet from a second SSRC while the first is live; dropped"
                );
                self.mount.tick(|s| s.source_rejected += 1);
                return;
            }
            Admit::Same | Admit::FirstUnlikeReport => {}
            Admit::Switched => self.mount.tick(|s| s.ssrc_changes += 1),
        }
        // One copy of the payload; readers get slices of it.
        let payload = Bytes::copy_from_slice(&packet[start..end]);
        let mut at = 0;
        while at < payload.len() {
            let chunk_end = (at + RTP_PAYLOAD_SIZE).min(payload.len());
            let ts = payload.slice(at..chunk_end);
            let app = synth_rtp_packet(
                self.next_seq,
                parsed.header.timestamp,
                parsed.header.ssrc,
                &ts,
            );
            self.next_seq = self.next_seq.wrapping_add(1);
            self.mount.emit(ts, app);
            at = chunk_end;
        }
    }

    fn on_rtcp(&mut self, _track: usize, _packet: &[u8]) {
        // RFC 2250 carries no KLV/AU timing that needs an RTCP anchor;
        // the MP2T shape has no clock alignment to feed.
    }

    fn on_record(&mut self) {
        self.source.on_record((self.now)());
    }

    fn flush(&mut self) {
        // Nothing buffered to push out.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtsp::server::publish::mount::PublishMountState;

    fn mount() -> Arc<PublishMountState> {
        PublishMountState::new("/p", 8, Default::default())
    }
    fn ts(n: usize) -> Vec<u8> {
        let mut v = Vec::new();
        for i in 0..n {
            v.push(0x47);
            v.push(i as u8);
            v.extend(std::iter::repeat_n(0u8, 186));
        }
        v
    }
    fn rtp(pt: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0x80, pt, 0, 7, 0, 0, 0x10, 0, 0xDE, 0xAD, 0xBE, 0xEF];
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn an_mp2t_publisher_resets_a_previous_publishers_alignment() {
        use crate::klv::align::ClockAlignment;
        let m = mount();
        // A previous elementary publisher left the mount aligned.
        m.tick(|s| s.alignment = ClockAlignment::SenderReport);
        let _a = Mp2tAdapter::new(m.clone(), 33);
        assert_eq!(m.stats_snapshot().alignment, ClockAlignment::NotApplicable);
    }

    #[test]
    fn valid_packet_feeds_readers_with_payload_and_app_with_a_pt33_packet() {
        let m = mount();
        let mut reader = m.fanout.subscribe();
        let mut t = crate::rtsp::server::publish::mount::PublishMountHandle { state: m.clone() }
            .into_recv_transport()
            .unwrap();
        let mut a = Mp2tAdapter::new(m.clone(), 33);
        let pkt = rtp(33, &ts(3));
        a.on_rtp(0, &pkt);
        assert_eq!(reader.try_recv().unwrap().as_ref(), &pkt[12..]);
        let mut buf = vec![0u8; 2048];
        let n = tst_core::transport::RecvTransport::recv_bytes(&mut t, &mut buf).unwrap();
        assert_eq!(&buf[..n], &pkt[12..]);
        let s = m.stats_snapshot();
        assert_eq!(
            (s.rtp_packets_received, s.bytes_received, s.frames_emitted),
            (1, pkt.len() as u64, 1)
        );
    }

    #[test]
    fn a_large_packet_is_rechunked_into_payload_size_bundles() {
        let m = mount();
        let mut reader = m.fanout.subscribe();
        // Read the app side raw (headers included) through the mount's
        // own receiver, bypassing the transport's header strip.
        let app_rx = m.take_app_rx().unwrap();
        let mut a = Mp2tAdapter::new(m.clone(), 96);
        let payload = ts(20);
        let mut pkt = rtp(96, &payload);
        pkt[1] |= 0x80; // marker set on the source; never copied to a bundle
        a.on_rtp(0, &pkt);
        a.on_rtp(0, &rtp(96, &ts(1)));

        let readers: Vec<Bytes> = std::iter::from_fn(|| reader.try_recv().ok()).collect();
        let sizes: Vec<usize> = readers.iter().map(|b| b.len()).collect();
        assert_eq!(sizes, [1316, 1316, 1128, 188]);
        let joined: Vec<u8> = readers[..3]
            .iter()
            .flat_map(|b| b.iter().copied())
            .collect();
        assert_eq!(joined, payload);

        let app: Vec<Bytes> = app_rx.try_iter().collect();
        assert_eq!(app.len(), 4);
        for (i, (packet, ts)) in app.iter().zip(&readers).enumerate() {
            let h = RtpHeader::decode(packet).unwrap();
            assert_eq!(h.payload_offset, RTP_HEADER_LEN, "bundle {i}: plain header");
            assert_eq!(&packet[RTP_HEADER_LEN..], &ts[..], "bundle {i}");
            assert_eq!(h.header.payload_type, RTP_PT_MP2T, "bundle {i}");
            assert!(!h.header.marker, "bundle {i}");
            assert_eq!(h.header.seq, i as u16, "bundle {i}: adapter's own counter");
            assert_eq!(h.header.timestamp, 0x1000, "bundle {i}: source timestamp");
            assert_eq!(h.header.ssrc, 0xDEAD_BEEF, "bundle {i}: source ssrc");
        }
        let s = m.stats_snapshot();
        assert_eq!((s.rtp_packets_received, s.frames_emitted), (2, 4));
    }

    #[test]
    fn dynamic_pt_is_rewritten_to_33_for_the_app_side() {
        let m = mount();
        let mut t = crate::rtsp::server::publish::mount::PublishMountHandle { state: m.clone() }
            .into_recv_transport()
            .unwrap();
        let mut a = Mp2tAdapter::new(m.clone(), 96);
        a.on_rtp(0, &rtp(96, &ts(1)));
        let mut buf = vec![0u8; 2048];
        // RtpRecvTransport pins PT 33 — a forwarded PT 96 would have been dropped as malformed.
        let n = tst_core::transport::RecvTransport::recv_bytes(&mut t, &mut buf).unwrap();
        assert_eq!(n, 188);
    }

    #[test]
    fn csrc_extension_and_padding_are_stripped_for_readers() {
        let m = mount();
        let mut reader = m.fanout.subscribe();
        let mut a = Mp2tAdapter::new(m.clone(), 33);
        // V=2 P=1 X=1 CC=1 ; PT 33 ; 1 CSRC ; ext header (profile 0xBEDE, len 1 word) ; 1 ext word ; payload ; 3 pad bytes (last = 3)
        let mut pkt = vec![
            0xB1, 33, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0xCC, 0xCC, 0xCC, 0xCC, 0xBE, 0xDE, 0, 1, 1, 2,
            3, 4,
        ];
        pkt.extend_from_slice(&ts(1));
        pkt.extend_from_slice(&[0, 0, 3]);
        a.on_rtp(0, &pkt);
        assert_eq!(reader.try_recv().unwrap().len(), 188);
    }

    /// `payload` behind every header field a publisher may grow: fifteen
    /// CSRCs and a 62 000-byte header extension, followed by 255 bytes of
    /// padding. The packet still fits one interleaved frame.
    fn rtp_with_large_header(payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0xBF, 33, 0, 1, 0, 0, 0x10, 0, 0xDE, 0xAD, 0xBE, 0xEF];
        v.extend_from_slice(&[0xCC; 15 * 4]);
        let words: u16 = 15_500;
        v.extend_from_slice(&[0xBE, 0xDE]);
        v.extend_from_slice(&words.to_be_bytes());
        v.resize(v.len() + 4 * usize::from(words), 0xEE);
        v.extend_from_slice(payload);
        v.resize(v.len() + 254, 0);
        v.push(255);
        assert!(v.len() <= usize::from(u16::MAX));
        v
    }

    /// The bytes a `Bytes` that nothing else refers to keeps allocated: made
    /// into a `Vec` it keeps its buffer, whose capacity is the whole buffer.
    fn bytes_kept(b: Bytes) -> usize {
        Vec::from(b).capacity()
    }

    #[test]
    fn a_queued_bundle_keeps_only_the_packets_payload_allocated() {
        let pkt = rtp_with_large_header(&ts(1));
        let start = RtpHeader::decode(&pkt).unwrap().payload_offset;
        // The measure sees a whole-packet buffer behind a slice of it.
        let slice_of_whole = Bytes::copy_from_slice(&pkt).slice(start..start + 188);
        assert_eq!(bytes_kept(slice_of_whole), pkt.len());

        let m = mount();
        let mut reader = m.fanout.subscribe();
        let mut a = Mp2tAdapter::new(m.clone(), 33);
        a.on_rtp(0, &pkt);
        let queued = reader.try_recv().unwrap();
        assert_eq!(queued.as_ref(), &ts(1)[..]);
        // Nothing else may refer to the buffer: drop the channel's slot.
        drop(reader);
        drop(a);
        drop(m);
        assert_eq!(bytes_kept(queued), 188);
    }

    #[test]
    fn the_bundles_of_one_packet_share_one_copy_of_its_payload() {
        let payload = ts(8);
        let pkt = rtp_with_large_header(&payload);
        let m = mount();
        let mut reader = m.fanout.subscribe();
        let mut a = Mp2tAdapter::new(m.clone(), 33);
        a.on_rtp(0, &pkt);
        let first = reader.try_recv().unwrap();
        let second = reader.try_recv().unwrap();
        assert_eq!((first.len(), second.len()), (1316, 188));
        assert_eq!(
            first.as_ptr_range().end,
            second.as_ptr(),
            "one buffer, not a copy per bundle"
        );
        drop(reader);
        drop(a);
        drop(m);
        drop(first);
        assert_eq!(bytes_kept(second), payload.len());
    }

    #[test]
    fn malformed_payloads_are_dropped_and_counted() {
        let m = mount();
        let mut reader = m.fanout.subscribe();
        let mut a = Mp2tAdapter::new(m.clone(), 33);
        a.on_rtp(0, &rtp(33, &ts(1)[..100])); // not a 188 multiple
        a.on_rtp(0, &rtp(33, &[0u8; 188])); // no sync byte
        a.on_rtp(0, &rtp(96, &ts(1))); // wrong PT
        a.on_rtp(0, &[0x80, 33, 0]); // truncated header
        a.on_rtp(0, &rtp(33, &[])); // empty payload
        assert!(reader.try_recv().is_err());
        assert_eq!(m.stats_snapshot().malformed_packets, 5);
        assert_eq!(
            m.stats_snapshot().rtp_packets_received,
            5,
            "counted at wire level before validation"
        );
    }

    const QUIET_MS: u64 = crate::transport::SSRC_RELATCH_IDLE.as_millis() as u64;
    const OTHER: u32 = 0x0BAD_CAFE;

    /// Put `a` on a fake clock; the returned closure moves it to that many
    /// milliseconds after its start.
    fn fake_clock(a: &mut Mp2tAdapter) -> impl Fn(u64) + use<> {
        let t0 = Instant::now();
        let now = Arc::new(std::sync::Mutex::new(t0));
        let c = now.clone();
        a.set_clock(move || *c.lock().unwrap());
        move |ms| *now.lock().unwrap() = t0 + std::time::Duration::from_millis(ms)
    }
    /// `rtp(33, payload)` as `ssrc`.
    fn rtp_from(ssrc: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = rtp(33, payload);
        v[8..12].copy_from_slice(&ssrc.to_be_bytes());
        v
    }
    /// `(frames_emitted, ssrc_changes, source_rejected)`.
    fn counts(m: &Arc<PublishMountState>) -> (u64, u64, u64) {
        let s = m.stats_snapshot();
        (s.frames_emitted, s.ssrc_changes, s.source_rejected)
    }

    #[test]
    fn a_second_ssrc_while_the_first_is_live_is_refused_and_counted() {
        let m = mount();
        let app_rx = m.take_app_rx().unwrap();
        let mut a = Mp2tAdapter::new(m.clone(), 33);
        let at = fake_clock(&mut a);
        a.on_rtp(0, &rtp(33, &ts(1)));
        // At once, and one millisecond short of the quiet second.
        a.on_rtp(0, &rtp_from(OTHER, &ts(1)));
        at(QUIET_MS - 1);
        a.on_rtp(0, &rtp_from(OTHER, &ts(1)));
        assert_eq!(counts(&m), (1, 0, 2));
        let s = m.stats_snapshot();
        assert_eq!(
            (s.rtp_packets_received, s.malformed_packets),
            (3, 0),
            "a refused packet is received, and is not malformed"
        );
        // Only a taken packet moves the latch's "last seen": the second
        // source is taken a second after the first one's last packet.
        a.on_rtp(0, &rtp(33, &ts(1)));
        at(2 * QUIET_MS - 2);
        a.on_rtp(0, &rtp_from(OTHER, &ts(1)));
        assert_eq!(counts(&m), (2, 0, 3));
        at(2 * QUIET_MS - 1);
        a.on_rtp(0, &rtp_from(OTHER, &ts(1)));
        assert_eq!(counts(&m), (3, 1, 3), "taken, and counted as a change");
        let ssrcs: Vec<u32> = app_rx
            .try_iter()
            .map(|pkt| RtpHeader::decode(&pkt).unwrap().header.ssrc)
            .collect();
        assert_eq!(ssrcs, [0xDEAD_BEEF, 0xDEAD_BEEF, OTHER]);
    }

    #[test]
    fn two_sources_interleaved_give_the_first_one_only() {
        let m = mount();
        let mut a = Mp2tAdapter::new(m.clone(), 33);
        let at = fake_clock(&mut a);
        for i in 0..30u64 {
            at(10 * i);
            a.on_rtp(0, &rtp(33, &ts(1)));
            at(10 * i + 5);
            a.on_rtp(0, &rtp_from(OTHER, &ts(1)));
        }
        assert_eq!(counts(&m), (30, 0, 30));
    }

    #[test]
    fn a_record_arms_one_switch_and_the_first_record_arms_none() {
        let m = mount();
        let mut a = Mp2tAdapter::new(m.clone(), 33);
        let at = fake_clock(&mut a);
        // The first RECORD: nothing is held, nothing is armed. The first
        // valid packet takes the track and no second sender can.
        a.on_record();
        at(10);
        a.on_rtp(0, &rtp(33, &ts(1)));
        at(20);
        a.on_rtp(0, &rtp_from(OTHER, &ts(1)));
        assert_eq!(counts(&m), (1, 0, 1));
        // A later RECORD: the next valid packet of another SSRC is taken
        // at once, and only that one.
        at(100);
        a.on_record();
        at(110);
        a.on_rtp(0, &rtp_from(OTHER, &ts(1)));
        assert_eq!(counts(&m), (2, 1, 1));
        at(120);
        a.on_rtp(0, &rtp(33, &ts(1)));
        a.on_rtp(0, &rtp_from(7, &ts(1)));
        assert_eq!(counts(&m), (2, 1, 3));
    }

    #[test]
    fn a_packet_of_the_held_source_after_a_record_spends_its_switch() {
        let m = mount();
        let mut a = Mp2tAdapter::new(m.clone(), 33);
        let at = fake_clock(&mut a);
        a.on_rtp(0, &rtp(33, &ts(1)));
        // A RECORD while the source sends, and the source goes on: it
        // started no new source, so a second sender's packet inside the
        // second the RECORD armed is refused as without a RECORD.
        at(10);
        a.on_record();
        at(20);
        a.on_rtp(0, &rtp(33, &ts(1)));
        at(30);
        a.on_rtp(0, &rtp_from(OTHER, &ts(1)));
        assert_eq!(counts(&m), (2, 0, 1));
        // The quiet second still hands the track over.
        at(20 + QUIET_MS);
        a.on_rtp(0, &rtp_from(OTHER, &ts(1)));
        assert_eq!(counts(&m), (3, 1, 1));
    }

    #[test]
    fn a_malformed_packet_neither_takes_the_track_nor_keeps_it_nor_counts_as_a_source_refusal() {
        let m = mount();
        let mut a = Mp2tAdapter::new(m.clone(), 33);
        let at = fake_clock(&mut a);
        // Before the track has a source: a payload without a sync byte
        // and a wrong payload type, both as another SSRC.
        a.on_rtp(0, &rtp_from(OTHER, &[0u8; 188]));
        let mut wrong_pt = rtp_from(OTHER, &ts(1));
        wrong_pt[1] = 96;
        a.on_rtp(0, &wrong_pt);
        a.on_rtp(0, &rtp(33, &ts(1)));
        assert_eq!(counts(&m), (1, 0, 0), "the first VALID packet's source");
        // While it has one: malformed, not a second source's packet.
        a.on_rtp(0, &rtp_from(OTHER, &[0u8; 188]));
        assert_eq!(counts(&m), (1, 0, 0));
        assert_eq!(m.stats_snapshot().malformed_packets, 3);
        // A malformed packet of the held SSRC does not keep it live.
        at(QUIET_MS - 1);
        a.on_rtp(0, &rtp(33, &[0u8; 188]));
        at(QUIET_MS);
        a.on_rtp(0, &rtp_from(OTHER, &ts(1)));
        assert_eq!(counts(&m), (2, 1, 0));
    }

    #[test]
    fn rtcp_is_ignored_by_the_mp2t_adapter() {
        let m = mount();
        let mut a = Mp2tAdapter::new(m.clone(), 33);
        a.on_rtcp(0, &[0x80, 200, 0, 6]);
        assert_eq!(m.stats_snapshot().malformed_packets, 0);
    }
}
