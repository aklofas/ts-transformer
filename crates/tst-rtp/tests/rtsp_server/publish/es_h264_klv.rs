//! Elementary H.264 + KLV publisher in GStreamer's shape: two tracks, the
//! RFC 6597 `SMPTE336M/90000` KLV track (`stream=1`, PT 96) announced and
//! SET UP before the H.264 track (`stream=0`, PT 99), each over
//! TCP-interleaved on its own channel pair. The server re-muxes video
//! on PID 0x100 and KLV on PID 0x101, placing each KLV unit on the video
//! PTS line from the two tracks' RTCP sender reports (spec §2 "Track
//! alignment"), or by first-packet coincidence when the reports never come.
//!
//! The last tests are about the one source a publish track takes at a
//! time (one SSRC per track per publisher session); the MPEG-TS shape's
//! twin sits with them.

use std::time::{Duration, Instant};

use tst_core::mpegts::demux::{DemuxEvent, SamplePayload};
use tst_pipeline::DemuxReceiver;
use tst_rtp::{
    ClockAlignment, PublishMountHandle, PublishMountStats, RtspServer, RtspServerBuilder,
    RtspServerError,
};

use crate::fixtures::publish_mount::{VIDEO_PID, klv_events};
use crate::fixtures::raw_rtsp::scaled;
use crate::fixtures::raw_rtsp_publisher::*;

const VIDEO_PT: u8 = 99;
const KLV_PT: u8 = 96;
const VIDEO_SSRC: u32 = 0x1111_0001;
const KLV_SSRC: u32 = 0x2222_0002;
/// Video RTP timestamp of AU 0 — the depacketizer's PTS zero.
const VIDEO_TS0: u32 = 1_000_000;
/// KLV RTP timestamp of unit 0 (an unrelated random origin).
const KLV_TS0: u32 = 500_000;
/// KLV units every 100 ms on their own 90 kHz clock.
const KLV_STEP: u32 = 9_000;
/// Video AUs the first two tests send: 100 at 3 003 ticks reach PTS
/// 297 297 (3.3 s), past every KLV unit those tests place. The server
/// releases a placed KLV unit only once the video has reached its PTS, so
/// a unit placed beyond the last AU would wait for the end of the stream.
const AUS: usize = 100;
const NTP_SECS: u32 = 3_900_000_000;

/// Video SR: NTP `NTP_SECS.0` ↔ video RTP `VIDEO_TS0 + 1000`.
const VIDEO_SR: (u64, u32) = ((NTP_SECS as u64) << 32, VIDEO_TS0 + 1_000);
/// KLV SR: NTP `NTP_SECS.5` ↔ KLV RTP `KLV_TS0`.
const KLV_SR: (u64, u32) = (((NTP_SECS as u64) << 32) | (1 << 31), KLV_TS0);

/// Spec §2's formula, computed independently of the server:
///
/// ```text
/// ntp_k     = ntp_klv_sr + (t_k - rtp_klv_sr) / 90000
/// video_rtp = rtp_video_sr + (ntp_k - ntp_video_sr) * 90000
/// pts_k     = video_rtp - video_rtp_origin
/// ```
///
/// computed exactly and rounded down to a whole tick once, at the end. Both
/// reports here name an NTP time that falls on a whole tick of both clocks,
/// the way this library's own sender writes them, so the server must place
/// each unit at exactly this value: never early (the rounding of each
/// report's NTP time that the server's guard makes up for), never late.
fn spec_klv_pts(t_k: u32) -> i64 {
    let (ntp_v, rtp_v) = (VIDEO_SR.0 as i128, VIDEO_SR.1 as i128);
    let (ntp_k_sr, rtp_k_sr) = (KLV_SR.0 as i128, KLV_SR.1 as i128);
    // (ntp_k - ntp_v) * 90000 in 32.32 fixed point, with ntp_k taken
    // exactly from the KLV report rather than cut to an NTP unit first.
    let ticks_x2_32 = (ntp_k_sr - ntp_v) * 90_000 + ((t_k as i128 - rtp_k_sr) << 32);
    let video_rtp = rtp_v + (ticks_x2_32 >> 32);
    (video_rtp - VIDEO_TS0 as i128) as i64
}

fn video_pts(events: &[DemuxEvent]) -> Vec<i64> {
    events
        .iter()
        .filter_map(|ev| match ev {
            DemuxEvent::Sample {
                stream,
                pts,
                payload: SamplePayload::Video { .. },
                ..
            } if stream.pid == VIDEO_PID => Some(pts.as_ticks()),
            _ => None,
        })
        .collect()
}

/// Poll `mount.stats()` until `pred` holds or `within` passes; returns the
/// last snapshot either way (the caller asserts on it).
fn stats_when(
    mount: &PublishMountHandle,
    within: Duration,
    pred: impl Fn(&PublishMountStats) -> bool,
) -> PublishMountStats {
    let deadline = Instant::now() + within;
    loop {
        let s = mount.stats();
        if pred(&s) || Instant::now() >= deadline {
            return s;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A publisher on `/pub` that has announced [`SDP_H264_KLV`], SETUP both
/// tracks over interleaved in GStreamer's order (KLV first), and
/// RECORDed. Returns it with the video and KLV `(rtp, rtcp)` channel
/// pairs the server allocated.
fn two_track_publisher(port: u16) -> (RawPublisher, (u8, u8), (u8, u8)) {
    let mut p = RawPublisher::connect(port);
    assert_eq!(p.announce("/pub", SDP_H264_KLV), 200);
    let (status, klv) = p.setup_interleaved_pair("/pub", "stream=1");
    assert_eq!(status, 200);
    let (status, video) = p.setup_interleaved_pair("/pub", "stream=0");
    assert_eq!(status, 200);
    let (video, klv) = (video.expect("video pair"), klv.expect("klv pair"));
    let used = [video.0, video.1, klv.0, klv.1];
    for (i, c) in used.iter().enumerate() {
        assert!(!used[i + 1..].contains(c), "channels overlap: {used:?}");
    }
    assert_eq!(p.record("/pub"), 200);
    (p, video, klv)
}

/// Sender reports for both tracks before any media → every KLV unit
/// lands at the spec-formula PTS relative to the first video sample
/// (±1 tick), byte-identical, and the mount reports `SenderReport`.
#[test]
fn klv_is_aligned_to_video_by_sender_reports() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let mut app_t = mount.clone().into_recv_transport().unwrap();
    // Quiet detector: ends the read loop once the already-sent data has drained.
    // Deliberately not scaled (scaling it ran this test past the nextest limit under scale 5).
    app_t.set_recv_timeout(Some(Duration::from_secs(2)));
    let mut app = DemuxReceiver::new(app_t);

    let (mut p, (v_rtp, v_rtcp), (k_rtp, k_rtcp)) = two_track_publisher(port);
    p.send_frame(v_rtcp, &sr_packet(VIDEO_SSRC, NTP_SECS, 0, VIDEO_SR.1));
    p.send_frame(k_rtcp, &sr_packet(KLV_SSRC, NTP_SECS, 1 << 31, KLV_SR.1));

    // Interleave the two tracks in presentation order, as a live sender
    // would: video packets keyed by their RTP offset from AU 0, KLV units
    // by the PTS the formula puts them at.
    let units: Vec<Vec<u8>> = (0..10).map(klv_unit).collect();
    let mut wire: Vec<(i64, u8, Vec<u8>)> =
        h264_rtp_packets(AUS, VIDEO_PT, 7, VIDEO_SSRC, VIDEO_TS0)
            .into_iter()
            .map(|pkt| {
                let ts = u32::from_be_bytes(pkt[4..8].try_into().unwrap());
                (i64::from(ts - VIDEO_TS0), v_rtp, pkt)
            })
            .collect();
    for (j, unit) in units.iter().enumerate() {
        let t_k = KLV_TS0 + j as u32 * KLV_STEP;
        wire.push((
            spec_klv_pts(t_k),
            k_rtp,
            klv_rtp_packet(900 + j as u16, t_k, KLV_SSRC, KLV_PT, unit),
        ));
    }
    wire.sort_by_key(|(at, _, _)| *at); // stable: video before KLV on a tie
    for (_, ch, pkt) in &wire {
        p.send_frame(*ch, pkt);
    }

    let events = demux_until_quiet(
        &mut app,
        Instant::now() + scaled(Duration::from_secs(20)),
        "app",
    );
    let video = video_pts(&events);
    assert!(video.len() >= 10, "only {} video samples", video.len());
    let klv = klv_events(&events);
    assert_eq!(klv.len(), 10, "KLV units demuxed on PID 0x101");
    for (j, (pts, payload)) in klv.iter().enumerate() {
        let t_k = KLV_TS0 + j as u32 * KLV_STEP;
        let want = spec_klv_pts(t_k);
        let got = pts - video[0];
        assert_eq!(
            got, want,
            "KLV unit {j}: PTS past the first video sample against the spec formula"
        );
        assert_eq!(payload, &units[j], "KLV unit {j} bytes");
    }

    let stats = mount.stats();
    assert_eq!(stats.alignment, ClockAlignment::SenderReport);
    assert_eq!(stats.klv_units_emitted, 10);
    assert_eq!(stats.klv_units_dropped, 0);
    assert_eq!(stats.alignment_steps, 0);
    assert_eq!(stats.aus_emitted, AUS as u64);
    assert_eq!(stats.malformed_packets, 0);
    assert_eq!(p.teardown("/pub"), 200);
    server.stop().ok();
}

/// Each track's sender report arrives behind a receiver report in one
/// compound packet (RFC 3550 §6.1 lets a compound start with either): the
/// tracks are aligned by the reports all the same, and the unit sent after
/// them lands at the spec-formula PTS without a step.
#[test]
fn sender_reports_behind_receiver_reports_align_the_tracks() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let mut app_t = mount.clone().into_recv_transport().unwrap();
    // Quiet detector, deliberately unscaled (same as above).
    app_t.set_recv_timeout(Some(Duration::from_secs(2)));
    let mut app = DemuxReceiver::new(app_t);

    let (mut p, (v_rtp, v_rtcp), (k_rtp, k_rtcp)) = two_track_publisher(port);
    // An empty receiver report from `ssrc`, then the sender report.
    let behind_rr = |ssrc: u32, sr: Vec<u8>| {
        let mut compound = vec![0x80, 201, 0, 1];
        compound.extend_from_slice(&ssrc.to_be_bytes());
        compound.extend_from_slice(&sr);
        compound
    };
    p.send_frame(
        v_rtcp,
        &behind_rr(VIDEO_SSRC, sr_packet(VIDEO_SSRC, NTP_SECS, 0, VIDEO_SR.1)),
    );
    p.send_frame(
        k_rtcp,
        &behind_rr(KLV_SSRC, sr_packet(KLV_SSRC, NTP_SECS, 1 << 31, KLV_SR.1)),
    );
    for pkt in h264_rtp_packets(AUS, VIDEO_PT, 7, VIDEO_SSRC, VIDEO_TS0) {
        p.send_frame(v_rtp, &pkt);
    }
    let unit = klv_unit(0);
    p.send_frame(
        k_rtp,
        &klv_rtp_packet(900, KLV_TS0, KLV_SSRC, KLV_PT, &unit),
    );

    let s = stats_when(&mount, scaled(Duration::from_secs(5)), |s| {
        s.klv_units_emitted == 1
    });
    assert_eq!(s.alignment, ClockAlignment::SenderReport);
    assert_eq!((s.klv_units_emitted, s.klv_units_dropped), (1, 0));
    assert_eq!(s.alignment_steps, 0);
    let events = demux_until_quiet(
        &mut app,
        Instant::now() + scaled(Duration::from_secs(20)),
        "app",
    );
    let video = video_pts(&events);
    let klv = klv_events(&events);
    assert_eq!(klv.len(), 1);
    assert_eq!(klv[0].0 - video[0], spec_klv_pts(KLV_TS0));
    assert_eq!(klv[0].1, unit);
    assert_eq!(p.teardown("/pub"), 200);
    server.stop().ok();
}

/// No sender reports: KLV units are held, then — once a unit arrives two
/// seconds after the first held one — placed by first-packet coincidence
/// (the first unit at the first video sample's PTS), and the mount
/// reports `Provisional`. The publisher keeps sending a unit every 250 ms
/// the way a live KLV source would, which is what drives the fallback.
/// Then the reports arrive after all: the next unit lands on the report
/// mapping, the mode becomes `SenderReport`, and the switch is one step
/// (GStreamer's first RTCP interval is randomized, so this can happen).
///
/// The first phase assumes the server handles the first five units
/// within two seconds of each other; a runner stalled longer than that
/// would engage the fallback early and fail the "held" assertion.
#[test]
fn klv_falls_back_to_provisional_alignment_without_sender_reports() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let mut app_t = mount.clone().into_recv_transport().unwrap();
    // Quiet detector, deliberately unscaled (same as above).
    app_t.set_recv_timeout(Some(Duration::from_secs(2)));
    let mut app = DemuxReceiver::new(app_t);

    let (mut p, (v_rtp, v_rtcp), (k_rtp, k_rtcp)) = two_track_publisher(port);
    let video_packets = h264_rtp_packets(AUS, VIDEO_PT, 7, VIDEO_SSRC, VIDEO_TS0);
    for pkt in &video_packets {
        p.send_frame(v_rtp, pkt);
    }
    let mut units = Vec::new();
    let send_klv = |p: &mut RawPublisher, units: &mut Vec<Vec<u8>>| {
        let j = units.len() as u32;
        let unit = klv_unit(j);
        p.send_frame(
            k_rtp,
            &klv_rtp_packet(
                900 + j as u16,
                KLV_TS0 + j * KLV_STEP,
                KLV_SSRC,
                KLV_PT,
                &unit,
            ),
        );
        units.push(unit);
    };
    for _ in 0..5 {
        send_klv(&mut p, &mut units);
    }

    // Everything sent so far has been processed, and the KLV is held.
    let s = stats_when(&mount, scaled(Duration::from_secs(5)), |s| {
        s.rtp_packets_received == video_packets.len() as u64 + 5
    });
    assert_eq!(s.rtp_packets_received, video_packets.len() as u64 + 5);
    assert_eq!(s.klv_units_emitted, 0, "KLV must be held without reports");
    assert_eq!(s.alignment, ClockAlignment::Pending);

    // Keep the KLV source live until the two-second fallback engages.
    let deadline = Instant::now() + scaled(Duration::from_secs(5));
    while mount.stats().alignment != ClockAlignment::Provisional {
        assert!(
            Instant::now() < deadline,
            "alignment never fell back to Provisional ({} units sent)",
            units.len()
        );
        std::thread::sleep(Duration::from_millis(250));
        send_klv(&mut p, &mut units);
    }
    let sent = units.len() as u64;
    let s = stats_when(&mount, scaled(Duration::from_secs(5)), |s| {
        s.klv_units_emitted == sent
    });
    assert_eq!(s.klv_units_emitted, sent, "every held unit is released");
    assert_eq!(s.klv_units_dropped, 0);
    assert_eq!(s.alignment, ClockAlignment::Provisional);

    let events = demux_until_quiet(
        &mut app,
        Instant::now() + scaled(Duration::from_secs(20)),
        "app",
    );
    let video = video_pts(&events);
    assert!(video.len() >= 10, "only {} video samples", video.len());
    let klv = klv_events(&events);
    assert_eq!(
        klv.len(),
        sent as usize,
        "every released KLV unit is demuxed on PID 0x101"
    );
    for (j, (pts, payload)) in klv.iter().enumerate() {
        // First-packet coincidence: unit 0 ↔ the video origin.
        assert_eq!(
            pts - video[0],
            i64::from(j as u32 * KLV_STEP),
            "KLV unit {j} PTS past the first video sample"
        );
        assert_eq!(payload, &units[j], "KLV unit {j} bytes");
    }

    // The reports arrive late; the next unit follows them.
    p.send_frame(v_rtcp, &sr_packet(VIDEO_SSRC, NTP_SECS, 0, VIDEO_SR.1));
    p.send_frame(k_rtcp, &sr_packet(KLV_SSRC, NTP_SECS, 1 << 31, KLV_SR.1));
    let j = units.len() as u32;
    send_klv(&mut p, &mut units);
    let s = stats_when(&mount, scaled(Duration::from_secs(5)), |s| {
        s.klv_units_emitted == sent + 1
    });
    assert_eq!(s.klv_units_emitted, sent + 1);
    assert_eq!(s.alignment, ClockAlignment::SenderReport);
    assert_eq!(s.alignment_steps, 1);
    let events = demux_until_quiet(
        &mut app,
        Instant::now() + scaled(Duration::from_secs(20)),
        "app",
    );
    let klv = klv_events(&events);
    assert_eq!(klv.len(), 1);
    let want = spec_klv_pts(KLV_TS0 + j * KLV_STEP);
    assert_eq!(
        klv[0].0 - video[0],
        want,
        "late-report KLV PTS past the first video sample against the spec formula"
    );
    assert_eq!(klv[0].1, units[j as usize]);
    assert_eq!(p.teardown("/pub"), 200);
    server.stop().ok();
}

/// A publisher whose KLV fills the server's hold (4 MiB) in less than the
/// two-second fallback window, with video and no sender reports: the units
/// at the front of the hold are dropped for room all the time, and the
/// fallback still engages two seconds after the first unit. 60 000-byte
/// units 60 times a second are 3.6 MB a second; a runner too slow to send
/// that fast reaches `Provisional` the ordinary way.
#[test]
fn klv_faster_than_the_hold_still_falls_back_to_provisional_alignment() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();

    let (mut p, (v_rtp, _), (k_rtp, _)) = two_track_publisher(port);
    for pkt in h264_rtp_packets(AUS, VIDEO_PT, 7, VIDEO_SSRC, VIDEO_TS0) {
        p.send_frame(v_rtp, &pkt);
    }
    // One KLV triplet: a 16-byte key, a three-byte BER length, the value.
    let mut unit = klv_unit(0)[..16].to_vec();
    unit.extend_from_slice(&[0x82, 0xEA, 0x4D]);
    unit.resize(60_000, 0x5A);
    let deadline = Instant::now() + scaled(Duration::from_secs(8));
    let mut sent = 0u32;
    while mount.stats().alignment != ClockAlignment::Provisional {
        assert!(
            Instant::now() < deadline,
            "alignment never fell back to Provisional ({sent} units sent, stats {:?})",
            mount.stats()
        );
        p.send_frame(
            k_rtp,
            &klv_rtp_packet(
                900 + sent as u16,
                KLV_TS0 + sent * 1_500,
                KLV_SSRC,
                KLV_PT,
                &unit,
            ),
        );
        sent += 1;
        std::thread::sleep(Duration::from_micros(16_667));
    }
    // The first frames have been muxed, so the oldest units placed leave.
    let s = stats_when(&mount, scaled(Duration::from_secs(5)), |s| {
        s.klv_units_emitted > 0
    });
    assert!(s.klv_units_emitted > 0, "{s:?}");
    assert_eq!(s.alignment, ClockAlignment::Provisional);
    assert_eq!(p.teardown("/pub"), 200);
    server.stop().ok();
}

/// The KLV payloader restarts mid-session under `Provisional` alignment
/// (a new SSRC with a new random RTP origin) while video keeps flowing. A
/// track takes one source at a time, so the publisher announces the
/// restart the way the rule admits: a RECORD, which lets each track take
/// one new source at once (without it the new source's units would be
/// refused until the old one had been quiet for a second).
/// The publisher sends one video AU and then one KLV unit every 100 ms,
/// both tracks advancing [`H264_AU_STEP`] ticks per send, so first-packet
/// coincidence puts every unit exactly on the PTS of the AU sent with it.
/// The server counts one SSRC change, reads `Pending` until the fallback
/// re-engages from the new source's first unit, and anchors that unit
/// where the video line is at the restart: before and after, every unit
/// lands on its AU's PTS, and none is dropped.
///
/// The `Pending` check after the restart cannot be overtaken by the
/// fallback: it engages only when a packet arrives, and none is sent
/// before the check. A stalled runner can only miss the 5 s stats
/// deadline.
#[test]
fn a_klv_source_restart_under_provisional_alignment_stays_on_the_video_line() {
    const NEW_KLV_SSRC: u32 = 0x3333_0003;
    const NEW_KLV_TS0: u32 = 3_000_000_000;
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let mut app_t = mount.clone().into_recv_transport().unwrap();
    // Quiet detector, deliberately unscaled (same as above).
    app_t.set_recv_timeout(Some(Duration::from_secs(2)));
    let mut app = DemuxReceiver::new(app_t);

    let (mut p, (v_rtp, _), (k_rtp, _)) = two_track_publisher(port);
    // Whole AUs, in order: the payloader's packets grouped by timestamp.
    let mut aus: Vec<Vec<Vec<u8>>> = Vec::new();
    for pkt in h264_rtp_packets(200, VIDEO_PT, 7, VIDEO_SSRC, VIDEO_TS0) {
        let au = ((u32::from_be_bytes(pkt[4..8].try_into().unwrap()) - VIDEO_TS0) / H264_AU_STEP)
            as usize;
        if aus.len() == au {
            aus.push(Vec::new());
        }
        aus[au].push(pkt);
    }
    let mut aus = aus.into_iter().enumerate();
    // `(AU index, unit bytes)` for every KLV unit sent.
    let mut sent: Vec<(usize, Vec<u8>)> = Vec::new();
    // One AU, then one KLV unit from `(ssrc, origin AU, origin ts)`.
    let mut tick =
        |p: &mut RawPublisher, sent: &mut Vec<(usize, Vec<u8>)>, src: (u32, usize, u32)| {
            let (i, packets) = aus.next().expect("enough AUs for both phases");
            for pkt in &packets {
                p.send_frame(v_rtp, pkt);
            }
            let (ssrc, first_au, ts0) = src;
            let unit = klv_unit(i as u32);
            let ts = ts0.wrapping_add((i - first_au) as u32 * H264_AU_STEP);
            p.send_frame(
                k_rtp,
                &klv_rtp_packet(900 + i as u16, ts, ssrc, KLV_PT, &unit),
            );
            sent.push((i, unit));
            std::thread::sleep(Duration::from_millis(100));
        };

    // The first KLV source, until the fallback engages.
    let deadline = Instant::now() + scaled(Duration::from_secs(10));
    while mount.stats().alignment != ClockAlignment::Provisional {
        assert!(Instant::now() < deadline, "never Provisional");
        tick(&mut p, &mut sent, (KLV_SSRC, 0, KLV_TS0));
    }
    // The KLV payloader restarts, behind a RECORD.
    assert_eq!(p.record("/pub"), 200);
    let restart_au = sent.len();
    tick(&mut p, &mut sent, (NEW_KLV_SSRC, restart_au, NEW_KLV_TS0));
    let s = stats_when(&mount, scaled(Duration::from_secs(5)), |s| {
        s.ssrc_changes == 1 && s.alignment == ClockAlignment::Pending
    });
    assert_eq!(s.ssrc_changes, 1);
    assert_eq!(s.alignment, ClockAlignment::Pending);
    let deadline = Instant::now() + scaled(Duration::from_secs(10));
    while mount.stats().alignment != ClockAlignment::Provisional {
        assert!(
            Instant::now() < deadline,
            "never Provisional after the restart"
        );
        tick(&mut p, &mut sent, (NEW_KLV_SSRC, restart_au, NEW_KLV_TS0));
    }
    let total = sent.len() as u64;
    let s = stats_when(&mount, scaled(Duration::from_secs(5)), |s| {
        s.klv_units_emitted == total
    });
    assert_eq!(s.klv_units_emitted, total, "every unit is released");
    assert_eq!(s.klv_units_dropped, 0);
    assert_eq!((s.ssrc_changes, s.source_rejected), (1, 0));
    assert_eq!(s.alignment, ClockAlignment::Provisional);

    let events = demux_until_quiet(
        &mut app,
        Instant::now() + scaled(Duration::from_secs(20)),
        "app",
    );
    let video = video_pts(&events);
    let klv = klv_events(&events);
    assert_eq!(klv.len(), sent.len(), "KLV units demuxed on PID 0x101");
    for ((pts, payload), (au, unit)) in klv.iter().zip(&sent) {
        assert_eq!(
            pts - video[0],
            *au as i64 * i64::from(H264_AU_STEP),
            "KLV unit sent with AU {au} (restart at AU {restart_au})"
        );
        assert_eq!(payload, unit, "KLV unit sent with AU {au}");
    }
    assert_eq!(p.teardown("/pub"), 200);
    server.stop().ok();
}

/// A graceful `stop()` while the adapter still holds KLV units (no sender
/// reports, publisher still inside the fallback window) and an open H.264
/// access unit (its packet carries no marker): the publisher session's
/// flush emits both, and they reach the application transport before it
/// reads `Closed`, not just the mount's counters. The drain is scaled so a
/// slow runner's session still ends inside it.
#[test]
fn held_klv_reaches_the_app_on_graceful_stop() {
    let mut b = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
    b.graceful_shutdown_drain(scaled(Duration::from_secs(5)));
    let server = b.build().unwrap();
    let mount = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    held_klv_and_open_au_reach_the_app_on_stop(&server, &mount);
}

/// The same flush after a first `start()` failed to bind and a retry
/// succeeded: the failed attempt must not leave the server reporting its
/// sessions as already ended, or `stop()` skips the drain and closes the
/// application transport before the publisher session flushes.
#[test]
fn held_klv_reaches_the_app_on_graceful_stop_after_a_failed_start() {
    let blocker = std::net::TcpListener::bind("127.0.0.1:0").expect("blocker bind");
    let port = blocker.local_addr().expect("blocker addr").port();
    let mut b = RtspServerBuilder::new(&format!("rtsp://127.0.0.1:{port}")).unwrap();
    b.graceful_shutdown_drain(scaled(Duration::from_secs(5)));
    let server = b.build().unwrap();
    let mount = server.add_publish_mount("/pub").unwrap();
    let err = server.start().expect_err("the port is taken");
    assert!(
        matches!(err, RtspServerError::BindAddrInUse),
        "expected BindAddrInUse, got {err:?}"
    );
    drop(blocker);
    server.start().expect("the retry binds the freed port");
    held_klv_and_open_au_reach_the_app_on_stop(&server, &mount);
}

/// Publish 100 complete AUs, one open AU (no marker) and three KLV units
/// held for lack of sender reports to `mount` on the started `server`,
/// `stop()` it, and assert the flushed AU and units reach the application
/// transport before it reads `Closed`.
fn held_klv_and_open_au_reach_the_app_on_stop(server: &RtspServer, mount: &PublishMountHandle) {
    let port = server.local_addr().unwrap().port();
    let mut app_t = mount.clone().into_recv_transport().unwrap();
    // Quiet detector, deliberately unscaled (same as above).
    app_t.set_recv_timeout(Some(Duration::from_secs(2)));
    let mut app = DemuxReceiver::new(app_t);

    let (mut p, (v_rtp, _), (k_rtp, _)) = two_track_publisher(port);
    let video_packets = h264_rtp_packets(AUS, VIDEO_PT, 7, VIDEO_SSRC, VIDEO_TS0);
    for pkt in &video_packets {
        p.send_frame(v_rtp, pkt);
    }
    // One more P slice in a single packet without the marker: the AU stays
    // open until the flush.
    let open_au = {
        let mut nalu = vec![0x41];
        nalu.extend(std::iter::repeat_n(0x5A, 299));
        nalu
    };
    p.send_frame(
        v_rtp,
        &rtp_wrap(
            7 + video_packets.len() as u16,
            VIDEO_TS0 + AUS as u32 * H264_AU_STEP,
            VIDEO_SSRC,
            VIDEO_PT,
            &open_au,
        ),
    );
    let units: Vec<Vec<u8>> = (0..3).map(klv_unit).collect();
    for (j, unit) in units.iter().enumerate() {
        let j = j as u32;
        p.send_frame(
            k_rtp,
            &klv_rtp_packet(
                900 + j as u16,
                KLV_TS0 + j * KLV_STEP,
                KLV_SSRC,
                KLV_PT,
                unit,
            ),
        );
    }
    let s = stats_when(mount, scaled(Duration::from_secs(5)), |s| {
        s.rtp_packets_received == video_packets.len() as u64 + 4
    });
    assert_eq!(s.rtp_packets_received, video_packets.len() as u64 + 4);
    assert_eq!(s.klv_units_emitted, 0, "KLV must be held without reports");
    assert_eq!(s.aus_emitted, AUS as u64, "the last AU must still be open");

    server.stop().unwrap();

    let events = demux_until_quiet(
        &mut app,
        Instant::now() + scaled(Duration::from_secs(20)),
        "app",
    );
    let s = mount.stats();
    assert_eq!(s.klv_units_emitted, 3, "the flush placed every held unit");
    assert_eq!(
        s.aus_emitted,
        AUS as u64 + 1,
        "the flush emitted the open AU"
    );
    let video = video_pts(&events);
    assert_eq!(
        video.last().map(|last| last - video[0]),
        Some(i64::from(AUS as u32 * H264_AU_STEP)),
        "the flushed AU reaches the application ({} video samples)",
        video.len()
    );
    assert_eq!(s.frames_dropped_app, 0);
    let klv = klv_events(&events);
    assert_eq!(
        klv.iter().map(|(_, b)| b.clone()).collect::<Vec<_>>(),
        units,
        "every flushed KLV unit reaches the application"
    );
}

/// `pkt` as another sender would stamp it.
fn as_ssrc(pkt: &[u8], ssrc: u32) -> Vec<u8> {
    let mut pkt = pkt.to_vec();
    pkt[8..12].copy_from_slice(&ssrc.to_be_bytes());
    pkt
}

/// A RECORD request for `/pub` on `p`'s session, to pipeline in front of
/// `$` frames in one write.
fn record_request(p: &RawPublisher) -> Vec<u8> {
    format!(
        "RECORD {} RTSP/1.0\r\nCSeq: 900\r\nSession: {}\r\n\r\n",
        p.uri("/pub"),
        p.session_id()
    )
    .into_bytes()
}

/// The mount's statistics once it has received `packets` RTP packets and
/// `settled` holds. A packet is counted as received before the track
/// decides what to do with it, so `settled` names what the LAST packet
/// sent leaves behind (the packets before it are done by then: one track
/// lock orders them).
fn stats_after(
    mount: &PublishMountHandle,
    packets: u64,
    settled: impl Fn(&PublishMountStats) -> bool,
) -> PublishMountStats {
    let s = stats_when(mount, scaled(Duration::from_secs(5)), |s| {
        s.rtp_packets_received == packets && settled(s)
    });
    assert_eq!(s.rtp_packets_received, packets);
    s
}

const SECOND_SSRC: u32 = 0x3333_0003;
const THIRD_SSRC: u32 = 0x4444_0004;

/// Each track takes ONE source at a time. A second sender's packets on a
/// track whose source is live are refused and counted, on both tracks, and
/// restart nothing; a RECORD lets a track take one new source at once, and
/// only one; a source that has been quiet for a second gives way to the
/// next valid packet's.
///
/// Every refusal here is decided between two frames of ONE write, so no
/// stall can stretch it into the quiet second; the quiet second itself is
/// slept through after the server has counted the old source's last packet.
#[test]
fn a_track_takes_one_source_at_a_time() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let (mut p, (v_rtp, _), (k_rtp, _)) = two_track_publisher(port);

    // Two senders interleaved, packet by packet, on both tracks.
    let video = h264_rtp_packets(20, VIDEO_PT, 7, VIDEO_SSRC, VIDEO_TS0);
    let klv = |seq: u16, ssrc: u32| {
        klv_rtp_packet(
            seq,
            KLV_TS0 + u32::from(seq) * KLV_STEP,
            ssrc,
            KLV_PT,
            &klv_unit(u32::from(seq)),
        )
    };
    let mut wire = Vec::new();
    for pkt in &video {
        wire.extend(frame(v_rtp, pkt));
        wire.extend(frame(v_rtp, &as_ssrc(pkt, SECOND_SSRC)));
    }
    for seq in 0..3u16 {
        wire.extend(frame(k_rtp, &klv(seq, KLV_SSRC)));
        wire.extend(frame(k_rtp, &klv(seq, SECOND_SSRC)));
    }
    p.write_raw(&wire);
    let received = 2 * (video.len() as u64 + 3);
    let s = stats_after(&mount, received, |s| s.source_rejected == received / 2);
    assert_eq!(s.source_rejected, received / 2, "every second packet");
    assert_eq!((s.ssrc_changes, s.malformed_packets), (0, 0));
    assert_eq!(
        (s.aus_emitted, s.aus_dropped),
        (20, 0),
        "the first source's video, whole"
    );
    assert_eq!(s.klv_units_dropped, 0, "the held units stay held");
    assert_eq!(s.alignment, ClockAlignment::Pending);

    // A RECORD, then on the KLV track the second sender, a third, and the
    // first again: the RECORD's one switch goes to the second.
    let mut wire = record_request(&p);
    for ssrc in [SECOND_SSRC, THIRD_SSRC, KLV_SSRC] {
        wire.extend(frame(k_rtp, &klv(3, ssrc)));
    }
    p.write_raw(&wire);
    assert!(p.read_responses(1).starts_with("RTSP/1.0 200"));
    let s = stats_after(&mount, received + 3, |s| {
        s.source_rejected == received / 2 + 2
    });
    assert_eq!(s.ssrc_changes, 1, "the switch the RECORD armed");
    assert_eq!(s.source_rejected, received / 2 + 2, "and only that one");
    assert_eq!(s.klv_units_dropped, 3, "the old KLV source's held units");

    // The video source has now been quiet for more than a second (the
    // server had counted its last packet before this sleep began): the
    // second sender's video is taken.
    std::thread::sleep(Duration::from_millis(1_100));
    p.send_frame(v_rtp, &as_ssrc(&video[0], SECOND_SSRC));
    let s = stats_after(&mount, received + 4, |s| s.ssrc_changes == 2);
    assert_eq!(s.ssrc_changes, 2);
    assert_eq!(s.source_rejected, received / 2 + 2);
    assert_eq!(p.teardown("/pub"), 200);
    server.stop().ok();
}

/// Only a RECORD the server accepts arms a switch. The KLV track is SET
/// UP and already has a source when a RECORD arrives that is refused (455:
/// the video track is not set up yet): the second sender's unit behind it
/// is refused like any other.
#[test]
fn a_refused_record_arms_no_switch() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let mut p = RawPublisher::connect(port);
    assert_eq!(p.announce("/pub", SDP_H264_KLV), 200);
    let (status, pair) = p.setup_interleaved_pair("/pub", "stream=1");
    assert_eq!(status, 200);
    let (k_rtp, _) = pair.expect("klv pair");

    let unit = klv_unit(0);
    let mut wire = frame(k_rtp, &klv_rtp_packet(1, KLV_TS0, KLV_SSRC, KLV_PT, &unit));
    wire.extend(record_request(&p));
    wire.extend(frame(
        k_rtp,
        &klv_rtp_packet(1, KLV_TS0, SECOND_SSRC, KLV_PT, &unit),
    ));
    p.write_raw(&wire);
    assert!(p.read_responses(1).starts_with("RTSP/1.0 455"));
    let s = stats_after(&mount, 2, |s| s.source_rejected == 1);
    assert_eq!((s.ssrc_changes, s.source_rejected), (0, 1));
    server.stop().ok();
}

/// The MPEG-TS shape's one track takes one source at a time too: a second
/// sender's packets are refused and counted while the first is live, and
/// reach neither the application nor a reader; a RECORD arms one switch.
#[test]
fn an_mpeg_ts_publisher_is_one_source_at_a_time() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let mut p = RawPublisher::connect(port);
    assert_eq!(p.announce("/pub", SDP_MP2T), 200);
    let (status, ch) = p.setup_interleaved("/pub", "streamid=0");
    assert_eq!(status, 200);
    let ch = ch.expect("interleaved channel");
    assert_eq!(p.record("/pub"), 200);

    let bundles = ts_fixture_packets(8);
    let rtp = |i: usize, ssrc: u32| rtp_wrap(i as u16, 3_003 * i as u32, ssrc, 33, &bundles[i]);
    let mut wire = Vec::new();
    for i in 0..bundles.len() {
        wire.extend(frame(ch, &rtp(i, VIDEO_SSRC)));
        wire.extend(frame(ch, &rtp(i, SECOND_SSRC)));
    }
    p.write_raw(&wire);
    let s = stats_after(&mount, 16, |s| s.source_rejected == 8);
    assert_eq!((s.source_rejected, s.ssrc_changes), (8, 0));
    assert_eq!((s.frames_emitted, s.malformed_packets), (8, 0));

    let mut wire = record_request(&p);
    for ssrc in [SECOND_SSRC, THIRD_SSRC, VIDEO_SSRC] {
        wire.extend(frame(ch, &rtp(0, ssrc)));
    }
    p.write_raw(&wire);
    assert!(p.read_responses(1).starts_with("RTSP/1.0 200"));
    let s = stats_after(&mount, 19, |s| s.source_rejected == 10);
    assert_eq!((s.source_rejected, s.ssrc_changes), (10, 1));
    assert_eq!(s.frames_emitted, 9);
    assert_eq!(p.teardown("/pub"), 200);
    server.stop().ok();
}

/// A RECORD while the publisher's source goes on sending arms no switch a
/// second sender can take: the source's first packet after the RECORD
/// shows it started no new source, so the second sender's packets
/// interleaved with it are refused as without a RECORD and the running
/// stream is not broken up.
#[test]
fn a_second_sender_does_not_break_up_a_running_stream_across_a_record() {
    let server = RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
    let mount = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let mut p = RawPublisher::connect(port);
    assert_eq!(p.announce("/pub", SDP_MP2T), 200);
    let (status, ch) = p.setup_interleaved("/pub", "streamid=0");
    assert_eq!(status, 200);
    let ch = ch.expect("interleaved channel");
    assert_eq!(p.record("/pub"), 200);

    let bundles = ts_fixture_packets(8);
    let rtp = |i: usize, ssrc: u32| rtp_wrap(i as u16, 3_003 * i as u32, ssrc, 33, &bundles[i]);
    let mut wire = frame(ch, &rtp(0, VIDEO_SSRC));
    wire.extend(record_request(&p));
    for i in 1..bundles.len() {
        wire.extend(frame(ch, &rtp(i, VIDEO_SSRC)));
        wire.extend(frame(ch, &rtp(i, SECOND_SSRC)));
    }
    p.write_raw(&wire);
    assert!(p.read_responses(1).starts_with("RTSP/1.0 200"));
    let s = stats_after(&mount, 15, |s| s.source_rejected == 7);
    assert_eq!((s.source_rejected, s.ssrc_changes), (7, 0));
    assert_eq!((s.frames_emitted, s.malformed_packets), (8, 0));
    assert_eq!(p.teardown("/pub"), 200);
    server.stop().ok();
}
