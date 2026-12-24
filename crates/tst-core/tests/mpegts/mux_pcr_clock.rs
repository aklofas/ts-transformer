//! The muxer's program clock, read off the wire.
//!
//! PCR = decode time − `pcr_lead_ms` (default 100 ms), stepping back only
//! at a signalled restart. The reader below is written from H.222.0 §2.4.3.4
//! (adaptation field) and §2.4.3.6 (PES header), not from the crate's own
//! demuxer, so a mistake shared by the muxer and the demuxer cannot hide.

use crate::common::mux_demux::{demux_bytes_flushed, drain_mux as drain_all};
use proptest::prelude::*;
use tst_core::MuxError;
use tst_core::mpegts::common::Pts90khz;
use tst_core::mpegts::demux::{DemuxEvent, DiscontinuityKind, NonConformantIssue};
use tst_core::mpegts::mux::{
    AudioCodec, KlvStreamType, Muxer, MuxerConfig, MuxerProgramConfigBuilder, SubtitleCodec,
    VideoCodec,
};
use tst_test_helpers::synthetic_nal;

/// The default `pcr_lead_ms` (100) in 90 kHz ticks.
const LEAD: i64 = 9_000;
const MOD33: i64 = 1 << 33;

// ── A wire reader from the spec ─────────────────────────────────────────────

/// `a − b` on the 33-bit circle, in `-2^32 .. 2^32`.
fn diff33(a: u64, b: u64) -> i64 {
    let d = (a as i64 - b as i64).rem_euclid(MOD33);
    if d >= MOD33 / 2 { d - MOD33 } else { d }
}

fn m33(x: i64) -> u64 {
    x.rem_euclid(MOD33) as u64
}

fn pid(p: &[u8]) -> u16 {
    ((p[1] as u16 & 0x1F) << 8) | p[2] as u16
}

struct Pkt {
    pid: u16,
    cc: u8,
    /// Adaptation-field flags byte and 33-bit PCR base, when PCR_flag is set.
    pcr: Option<(u8, u64)>,
    /// DTS when the PES header has one, else PTS, when a PES starts here
    /// and carries a timestamp.
    decode_ts: Option<u64>,
    has_payload: bool,
}

fn ts33(b: &[u8]) -> u64 {
    ((b[0] as u64 >> 1) & 0x07) << 30
        | (b[1] as u64) << 22
        | (b[2] as u64 >> 1) << 15
        | (b[3] as u64) << 7
        | (b[4] as u64 >> 1)
}

fn parse(ts: &[u8]) -> Vec<Pkt> {
    assert_eq!(ts.len() % 188, 0);
    ts.chunks_exact(188)
        .map(|p| {
            assert_eq!(p[0], 0x47);
            let afc = (p[3] >> 4) & 0x3;
            let has_af = afc & 0b10 != 0;
            let has_payload = afc & 0b01 != 0;
            let mut off = 4;
            let mut pcr = None;
            if has_af {
                let len = p[4] as usize;
                if len > 0 && p[5] & 0x10 != 0 {
                    let base = (p[6] as u64) << 25
                        | (p[7] as u64) << 17
                        | (p[8] as u64) << 9
                        | (p[9] as u64) << 1
                        | (p[10] as u64) >> 7;
                    pcr = Some((p[5], base));
                }
                off += 1 + len;
            }
            let pusi = p[1] & 0x40 != 0;
            let mut decode_ts = None;
            if pusi && has_payload && p[off..].starts_with(&[0x00, 0x00, 0x01]) {
                let pes = &p[off..];
                match pes[7] >> 6 {
                    0b10 => decode_ts = Some(ts33(&pes[9..14])),
                    0b11 => decode_ts = Some(ts33(&pes[14..19])),
                    _ => {}
                }
            }
            Pkt {
                pid: pid(p),
                cc: p[3] & 0x0F,
                pcr,
                decode_ts,
                has_payload,
            }
        })
        .collect()
}

/// (PID, adaptation flags byte, 33-bit PCR base) of every PCR on the wire.
fn pcr_packets(ts: &[u8]) -> Vec<(u16, u8, u64)> {
    parse(ts)
        .iter()
        .filter_map(|p| p.pcr.map(|(flags, base)| (p.pid, flags, base)))
        .collect()
}

fn pcr_bases(ts: &[u8]) -> Vec<u64> {
    pcr_packets(ts).iter().map(|p| p.2).collect()
}

/// For every PES that starts with a timestamp: its PID and how far its
/// decode time (DTS, else PTS) is ahead of the latest PCR on `pcr_pid`. A
/// packet's own PCR counts for the PES it starts.
fn leads(ts: &[u8], pcr_pid: u16) -> Vec<(u16, i64)> {
    let mut last = None;
    let mut out = Vec::new();
    for p in parse(ts) {
        if p.pid == pcr_pid
            && let Some((_, base)) = p.pcr
        {
            last = Some(base);
        }
        if let (Some(d), Some(pcr)) = (p.decode_ts, last) {
            out.push((p.pid, diff33(d, pcr)));
        }
    }
    out
}

fn assert_monotonic(bases: &[u64]) {
    for w in bases.windows(2) {
        assert!(diff33(w[1], w[0]) >= 0, "PCR stepped back: {bases:?}");
    }
}

fn h264(idr: bool) -> Vec<u8> {
    synthetic_nal::h264_au(400, idr)
}

fn klv() -> Vec<u8> {
    synthetic_nal::klv_blob(32)
}

fn default_mux() -> Muxer {
    Muxer::new(MuxerConfig::default()).unwrap()
}

/// One program: H.264 0x100, AAC 0x101, synchronous KLV 0x102 (its PES
/// carries a PTS), data 0x103 with a PTS, WebVTT 0x104.
fn five_stream_config() -> MuxerConfig {
    let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
    prog.add_video(0x100, VideoCodec::H264);
    prog.add_audio(0x101, AudioCodec::Aac);
    prog.add_klv(0x102, KlvStreamType::SynchronousMetadata, true);
    prog.add_data(0x103, 0xF0, true);
    prog.add_subtitle(0x104, SubtitleCodec::WebVttInTs);
    let mut b = MuxerConfig::builder();
    b.add_program(prog.build());
    b.build().unwrap()
}

// ── The lead ────────────────────────────────────────────────────────────────

/// H.222.0 §2.4.2.3: every byte of an access unit arrives before its decode
/// time. With a DTS the PCR leads the DTS, not the PTS.
#[test]
fn pcr_leads_explicit_dts_by_pcr_lead() {
    let mut mux = default_mux();
    let h = mux.video_stream_handle(0).unwrap();
    mux.push_video_to_with_dts(
        h,
        &h264(true),
        Pts90khz::new(200_000),
        Pts90khz::new(100_000),
        true,
    )
    .unwrap();
    let ts = drain_all(&mut mux);
    assert_eq!(pcr_bases(&ts)[0], 91_000);
    let first = ts
        .chunks_exact(188)
        .find(|p| p[3] & 0x20 != 0 && p[5] & 0x10 != 0)
        .unwrap();
    assert_eq!(&first[6..12], &[0x00, 0x00, 0xB1, 0xBC, 0x7E, 0x00]);
}

#[test]
fn pcr_leads_pts_when_no_dts() {
    let mut mux = default_mux();
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    assert_eq!(pcr_bases(&drain_all(&mut mux))[0], 81_000);
}

/// A stream that starts at 0 keeps the full lead: the first PCR base is
/// 2^33 − 9 000, and the crate's own demuxer reads the wrap 100 ms later
/// as ordinary forward motion.
#[test]
fn pcr_wraps_below_zero_at_stream_start() {
    let mut mux = default_mux();
    for i in 0..5i64 {
        mux.push_video(&h264(i == 0), Pts90khz::new(i * 3_000), i == 0)
            .unwrap();
    }
    let ts = drain_all(&mut mux);
    let first = ts
        .chunks_exact(188)
        .find(|p| p[3] & 0x20 != 0 && p[5] & 0x10 != 0)
        .unwrap();
    assert_eq!(&first[6..12], &[0xFF, 0xFF, 0xEE, 0x6C, 0x7E, 0x00]); // base 8 589 925 592
    assert_monotonic(&pcr_bases(&ts));
    let events = demux_bytes_flushed(&ts);
    assert!(!events.iter().any(|e| matches!(
        e,
        DemuxEvent::NonConformant {
            issue: NonConformantIssue::PcrAnomaly { .. },
            ..
        }
    )));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, DemuxEvent::Sample { .. }))
            .count(),
        5
    );
}

/// `0` is PCR = decode time.
#[test]
fn pcr_lead_zero_is_pcr_equals_dts() {
    let mut cfg = MuxerConfig::default();
    cfg.pcr_lead_ms = 0;
    let mut mux = Muxer::new(cfg).unwrap();
    let h = mux.video_stream_handle(0).unwrap();
    mux.push_video_to_with_dts(
        h,
        &h264(true),
        Pts90khz::new(96_000),
        Pts90khz::new(90_000),
        true,
    )
    .unwrap();
    assert_eq!(pcr_bases(&drain_all(&mut mux)), vec![90_000]);
}

#[test]
fn a_lead_of_250ms() {
    let mut cfg = MuxerConfig::default();
    cfg.pcr_lead_ms = 250;
    let mut mux = Muxer::new(cfg).unwrap();
    for i in 0..30i64 {
        mux.push_video(&h264(i == 0), Pts90khz::new(90_000 + i * 3_000), i == 0)
            .unwrap();
    }
    let ts = drain_all(&mut mux);
    assert_eq!(pcr_bases(&ts)[0], 67_500);
    assert!(leads(&ts, 0x1011).iter().all(|(_, l)| *l >= 22_500));
}

#[test]
fn two_key_frames_10ms_apart_each_carry_their_own_pcr() {
    let mut mux = default_mux();
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    mux.push_video(&h264(true), Pts90khz::new(90_900), true)
        .unwrap();
    assert_eq!(pcr_bases(&drain_all(&mut mux)), vec![81_000, 81_900]);
}

/// The lead does not change how often a PCR is sent: 30 fps against the
/// default 40 ms interval puts one on every second frame.
#[test]
fn plain_30fps_keeps_the_pcr_interval() {
    let mut mux = default_mux();
    for i in 0..30i64 {
        mux.push_video(&h264(i == 0), Pts90khz::new(90_000 + i * 3_000), i == 0)
            .unwrap();
    }
    let bases = pcr_bases(&drain_all(&mut mux));
    assert_eq!(bases[0], 81_000);
    assert_eq!(bases.len(), 15);
    assert!(bases.windows(2).all(|w| diff33(w[1], w[0]) == 6_000));
}

#[test]
fn pcr_interval_setting_does_not_change_the_lead() {
    for (interval_ms, expected_pcrs, gap) in [(1u32, 30usize, 3_000i64), (100, 10, 9_000)] {
        let mut cfg = MuxerConfig::default();
        cfg.pcr_interval_ms = interval_ms;
        let mut mux = Muxer::new(cfg).unwrap();
        for i in 0..30i64 {
            mux.push_video(&h264(i == 0), Pts90khz::new(90_000 + i * 3_000), i == 0)
                .unwrap();
        }
        let ts = drain_all(&mut mux);
        let bases = pcr_bases(&ts);
        assert_eq!(bases.len(), expected_pcrs, "interval {interval_ms}");
        assert!(bases.windows(2).all(|w| diff33(w[1], w[0]) == gap));
        // Each PCR rides the first packet of an AU and is that AU's time − lead.
        for p in parse(&ts).iter().filter(|p| p.pcr.is_some()) {
            assert_eq!(diff33(p.decode_ts.unwrap(), p.pcr.unwrap().1), LEAD);
        }
        assert!(leads(&ts, 0x1011).iter().all(|(_, l)| *l >= LEAD));
    }
}

// ── One clock per program ───────────────────────────────────────────────────

/// A key frame after another PID's push may not step the PCR back.
#[test]
fn keyframe_pcr_never_steps_back_after_klv_push() {
    let mut mux = default_mux();
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    mux.push_klv(&klv(), Pts90khz::new(99_000), 0).unwrap();
    mux.push_video(&h264(true), Pts90khz::new(93_600), true)
        .unwrap();
    assert_eq!(pcr_bases(&drain_all(&mut mux)), vec![81_000, 84_600]);
}

/// Capture-stamped KLV 150 ms ahead of encoder-delayed video: the PCR
/// neither steps back nor passes the video's decode time.
#[test]
fn leading_klv_does_not_pull_pcr_past_video_dts() {
    let mut mux = default_mux();
    for i in 0..10i64 {
        let v = 90_000 + i * 3_000;
        mux.push_video(&h264(i == 0), Pts90khz::new(v), i == 0)
            .unwrap();
        mux.push_klv(&klv(), Pts90khz::new(v + 13_500), 0).unwrap();
    }
    let bases = pcr_bases(&drain_all(&mut mux));
    assert_monotonic(&bases);
    // Every PCR is a video AU's time − 9 000; a KLV-driven one would be off
    // this grid (94 500 + k·3 000).
    assert!(
        bases
            .iter()
            .all(|b| *b >= 81_000 && (*b - 81_000) % 3_000 == 0),
        "{bases:?}"
    );
}

/// A PCR PID that never receives payload still gets PCR-only packets from
/// the other PIDs' pushes, leading their timestamps.
#[test]
fn klv_only_pushes_inject_leading_pcr_on_silent_video_pid() {
    let mut mux = default_mux();
    for i in 0..4i64 {
        mux.push_klv(&klv(), Pts90khz::new(90_000 + i * 3_600), 0)
            .unwrap();
    }
    let ts = drain_all(&mut mux);
    assert_eq!(pcr_bases(&ts), vec![81_000, 84_600, 88_200, 91_800]);
    assert!(
        parse(&ts)
            .iter()
            .filter(|p| p.pcr.is_some())
            .all(|p| p.pid == 0x1011 && !p.has_payload)
    );
}

/// Every PCR on the wire rides the first packet of a video access unit and
/// is that unit's decode time minus the lead: no other PID has moved the
/// clock and nothing held it.
fn assert_every_pcr_is_its_own_video_frames(ts: &[u8], video_pid: u16) {
    for p in parse(ts).iter().filter(|p| p.pcr.is_some()) {
        assert_eq!(p.pid, video_pid);
        assert!(
            p.has_payload,
            "a PCR-only packet at base {}",
            p.pcr.unwrap().1
        );
        assert_eq!(diff33(p.decode_ts.unwrap(), p.pcr.unwrap().1), LEAD);
    }
}

/// One wrong timestamp on another PID must not cost the stream its clock:
/// the muxer cannot tell a stream that stopped from a unit stamped far
/// ahead by looking at one timestamp, so one is never enough.
#[test]
fn a_stray_stamp_on_another_pid_does_not_take_the_clock() {
    let mut mux = default_mux();
    for i in 0..30i64 {
        let v = 90_000 + i * 3_000;
        mux.push_video(&h264(i == 0), Pts90khz::new(v), i == 0)
            .unwrap();
        let stray = if i == 5 { 900_000 } else { 0 }; // ten seconds ahead, once
        mux.push_klv(&klv(), Pts90khz::new(v + stray), 0).unwrap();
    }
    let ts = drain_all(&mut mux);
    assert_every_pcr_is_its_own_video_frames(&ts, 0x1011);
    assert_eq!(pcr_bases(&ts).len(), 15);
    assert_eq!(psi_count(&ts), 10, "PSI keeps its 100 ms cadence");
}

/// A producer restarts its timeline and one metadata unit stamped on the
/// old timeline arrives late. The clock stays with the video.
#[test]
fn a_stale_unit_after_a_restart_does_not_take_the_clock() {
    let mut mux = default_mux();
    for i in 0..4i64 {
        mux.push_video(&h264(true), Pts90khz::new(3_240_000 + i * 3_600), true)
            .unwrap();
    }
    let _ = drain_all(&mut mux);
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    mux.push_video(&h264(false), Pts90khz::new(93_000), false)
        .unwrap();
    mux.push_klv(&klv(), Pts90khz::new(3_513_000), 0).unwrap();
    for i in 2..30i64 {
        mux.push_video(&h264(false), Pts90khz::new(90_000 + i * 3_000), false)
            .unwrap();
    }
    let ts = drain_all(&mut mux);
    let pcrs = pcr_packets(&ts);
    assert_eq!(pcrs[0], (0x1011, 0x80 | 0x40 | 0x10, 81_000));
    assert!(pcrs[1..].iter().all(|p| p.1 & 0x80 == 0));
    assert_every_pcr_is_its_own_video_frames(&ts, 0x1011);
    assert_eq!(pcrs.len(), 15);
}

/// Metadata stamped at capture can lead video by more than a second when
/// the encoder is slow. While the video keeps arriving, it keeps the clock,
/// and every frame keeps its full lead.
#[test]
fn metadata_more_than_a_second_ahead_never_takes_the_clock_from_live_video() {
    let mut mux = default_mux();
    for i in 0..60i64 {
        let v = 90_000 + i * 3_000;
        mux.push_video(&h264(i % 30 == 0), Pts90khz::new(v), i % 30 == 0)
            .unwrap();
        if i % 3 == 0 {
            mux.push_klv(&klv(), Pts90khz::new(v + 135_000), 0).unwrap();
        }
    }
    let ts = drain_all(&mut mux);
    assert_every_pcr_is_its_own_video_frames(&ts, 0x1011);
    assert!(leads(&ts, 0x1011).iter().all(|(_, l)| *l >= LEAD));
}

/// The same with two other streams that are a second and a half apart from
/// each other: comparing one with the other must not read as silence.
#[test]
fn two_other_streams_apart_from_each_other_do_not_take_the_clock() {
    let mut mux = Muxer::new(five_stream_config()).unwrap();
    let (v, a, k) = (
        mux.video_handles()[0],
        mux.audio_handles()[0],
        mux.klv_handles()[0],
    );
    for i in 0..60i64 {
        let t = 90_000 + i * 3_000;
        mux.push_video_to(v, &h264(i % 30 == 0), Pts90khz::new(t), i % 30 == 0)
            .unwrap();
        mux.push_audio_to(a, Pts90khz::new(t), &[0xA5; 200])
            .unwrap();
        mux.push_klv_to(k, &klv(), Pts90khz::new(t + 135_000), 0)
            .unwrap();
    }
    let ts = drain_all(&mut mux);
    assert_every_pcr_is_its_own_video_frames(&ts, 0x100);
}

/// A push on another PID takes the clock only when that PID has run on for
/// more than a second of its own time with no push on the PCR PID: then
/// the PCR stream has stopped, and something has to keep PCR and PSI going.
#[test]
fn another_pid_takes_the_clock_after_a_second_of_its_own_time() {
    let mut mux = default_mux();
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    mux.push_klv(&klv(), Pts90khz::new(99_000), 0).unwrap(); // the first since the video
    mux.push_klv(&klv(), Pts90khz::new(189_000), 0).unwrap(); // exactly one second on
    assert_eq!(pcr_bases(&drain_all(&mut mux)), vec![81_000]);

    mux.push_klv(&klv(), Pts90khz::new(189_001), 0).unwrap(); // one tick more
    mux.push_klv(&klv(), Pts90khz::new(192_601), 0).unwrap();
    let ts = drain_all(&mut mux);
    assert_eq!(pcr_bases(&ts), vec![180_001, 183_601]);
    assert!(
        parse(&ts)
            .iter()
            .filter(|p| p.pcr.is_some())
            .all(|p| p.pid == 0x1011 && !p.has_payload && p.pcr.unwrap().0 == 0x10)
    );
}

/// The video comes back more than a second behind a clock another PID
/// took: that is not reordering, so it takes the clock back as a new time
/// base, signalled, and is live again from that push.
#[test]
fn the_pcr_stream_takes_a_taken_clock_back_as_a_new_time_base() {
    let mut mux = default_mux();
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    for klv_pts in [99_000, 189_001, 192_601] {
        mux.push_klv(&klv(), Pts90khz::new(klv_pts), 0).unwrap();
    }
    let _ = drain_all(&mut mux); // the clock stands at 183 601
    mux.push_video(&h264(true), Pts90khz::new(93_000), true)
        .unwrap();
    let ts = drain_all(&mut mux);
    assert_eq!(pid(&ts[..188]), 0x0000, "PSI first");
    assert_eq!(pcr_packets(&ts), vec![(0x1011, 0x80 | 0x40 | 0x10, 84_000)]);

    mux.push_klv(&klv(), Pts90khz::new(196_201), 0).unwrap();
    mux.push_video(&h264(false), Pts90khz::new(96_600), false)
        .unwrap();
    assert_eq!(
        pcr_packets(&drain_all(&mut mux)),
        vec![(0x1011, 0x10, 87_600)]
    );
}

/// The video comes back less than a second behind a taken clock: the PCR
/// holds, unsignalled, and moves again when the video passes it.
#[test]
fn a_pcr_stream_within_a_second_of_a_taken_clock_holds_then_resumes() {
    let mut mux = default_mux();
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    for klv_pts in [99_000, 189_001] {
        mux.push_klv(&klv(), Pts90khz::new(klv_pts), 0).unwrap();
    }
    let _ = drain_all(&mut mux); // the clock stands at 180 001
    for i in 0..16i64 {
        mux.push_video(&h264(i == 0), Pts90khz::new(150_000 + i * 3_000), i == 0)
            .unwrap();
    }
    let pcrs = pcr_packets(&drain_all(&mut mux));
    // The key frame repeats the clock; the frame at 195 000 is the first
    // whose own time minus the lead is a PCR interval past it.
    assert_eq!(
        pcrs,
        vec![(0x1011, 0x40 | 0x10, 180_001), (0x1011, 0x10, 186_000)]
    );
}

/// The video stops; audio and metadata on its timeline carry on. After a
/// second of their time the PCR resumes, in PCR-only packets, at the PCR
/// interval, from whichever of them pushes.
#[test]
fn other_streams_on_one_timeline_share_the_clock_after_the_pcr_stream_stops() {
    let mut mux = Muxer::new(five_stream_config()).unwrap();
    let (v, a, k) = (
        mux.video_handles()[0],
        mux.audio_handles()[0],
        mux.klv_handles()[0],
    );
    mux.push_video_to(v, &h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    let _ = drain_all(&mut mux);
    for i in 1..=100i64 {
        let t = 90_000 + i * 1_800; // two seconds, a push every 20 ms
        if i % 5 == 0 {
            mux.push_klv_to(k, &klv(), Pts90khz::new(t), 0).unwrap();
        } else {
            mux.push_audio_to(a, Pts90khz::new(t), &[0xA5; 200])
                .unwrap();
        }
    }
    let bases = pcr_bases(&drain_all(&mut mux));
    // Silent from one second on: a PCR every second push (3 600 ticks).
    assert!(bases.len() >= 24, "{}", bases.len());
    assert!(bases.windows(2).all(|w| diff33(w[1], w[0]) == 3_600));
}

/// The video stops; metadata at 10 Hz carries on, and a sparse stream
/// stamped three seconds ahead pushes now and then. Each stream is measured
/// against its own first push, so the sparse one cannot keep the muxer from
/// seeing that the video has stopped.
#[test]
fn a_sparse_stream_ahead_does_not_hide_that_the_pcr_stream_stopped() {
    let mut mux = Muxer::new(five_stream_config()).unwrap();
    let (v, k, sub) = (
        mux.video_handles()[0],
        mux.klv_handles()[0],
        mux.subtitle_handles()[0],
    );
    mux.push_video_to(v, &h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    let _ = drain_all(&mut mux);
    for i in 1..=120i64 {
        let t = 90_000 + i * 9_000; // twelve seconds of metadata
        if i % 45 == 1 {
            // every 4.5 s, the first right after the video's last frame
            mux.push_subtitle_to(sub, Pts90khz::new(t + 270_000), b"WEBVTT\n")
                .unwrap();
        }
        mux.push_klv_to(k, &klv(), Pts90khz::new(t), 0).unwrap();
    }
    let ts = drain_all(&mut mux);
    let pcrs = pcr_packets(&ts);
    // Seen at the metadata unit one second past its first: the PCR resumes
    // there. (After that the clock follows whichever stream is furthest
    // ahead, so each sparse unit, three seconds on, holds it for a while.)
    assert_eq!(pcrs.first().map(|p| p.2), Some(90_000 + 12 * 9_000 - 9_000));
    assert!(pcrs.len() >= 40, "{} PCRs in 12 s", pcrs.len());
    assert_monotonic(&pcrs.iter().map(|p| p.2).collect::<Vec<_>>());
    assert!(psi_count(&ts) >= 40, "{} PAT packets", psi_count(&ts));
}

/// The first push after the video stops carries a stray stamp a minute
/// ahead. The stream it belongs to is measured from its lowest stamp since
/// the video's last push, so its ordinary units still show, a second on,
/// that the video has stopped.
#[test]
fn a_stray_first_stamp_does_not_hide_that_the_pcr_stream_stopped() {
    let mut mux = default_mux();
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    let _ = drain_all(&mut mux);
    mux.push_klv(&klv(), Pts90khz::new(5_490_000), 0).unwrap();
    for i in 1..=30i64 {
        mux.push_klv(&klv(), Pts90khz::new(90_000 + i * 9_000), 0)
            .unwrap();
    }
    let bases = pcr_bases(&drain_all(&mut mux));
    // Stopped is seen at the unit one second past the first ordinary one;
    // from there every unit carries the clock on.
    assert_eq!(bases.first(), Some(&(90_000 + 12 * 9_000 - 9_000)));
    assert_eq!(bases.len(), 19);
    assert_monotonic(&bases);
}

/// The video stops; audio and metadata that are a second and a half apart
/// from each other carry on. PCRs resume within a few seconds and stay
/// monotonic.
#[test]
fn other_streams_keep_the_pcr_going_after_the_pcr_stream_stops() {
    let mut mux = Muxer::new(five_stream_config()).unwrap();
    let (v, a, k) = (
        mux.video_handles()[0],
        mux.audio_handles()[0],
        mux.klv_handles()[0],
    );
    for i in 0..10i64 {
        mux.push_video_to(v, &h264(i == 0), Pts90khz::new(90_000 + i * 3_000), i == 0)
            .unwrap();
    }
    let _ = drain_all(&mut mux);
    for i in 0..150i64 {
        let t = 120_000 + i * 3_000; // five seconds
        mux.push_audio_to(a, Pts90khz::new(t), &[0xA5; 200])
            .unwrap();
        if i % 3 == 0 {
            mux.push_klv_to(k, &klv(), Pts90khz::new(t + 135_000), 0)
                .unwrap();
        }
    }
    let ts = drain_all(&mut mux);
    let pcrs = pcr_packets(&ts);
    // The metadata is the stream that is ahead, so once the video is known
    // to have stopped (the metadata ran a second past its first unit) the
    // PCR follows it: one PCR-only packet per unit, ten a second.
    assert!(pcrs.len() >= 35, "{} PCR-only packets in 5 s", pcrs.len());
    assert!(pcrs.iter().all(|p| p.0 == 0x100 && p.1 == 0x10));
    assert_monotonic(&pcrs.iter().map(|p| p.2).collect::<Vec<_>>());
    assert!(psi_count(&ts) >= 35, "PSI resumed too: {}", psi_count(&ts));
}

#[test]
fn video_audio_klv_share_one_monotonic_clock() {
    let mut mux = Muxer::new(five_stream_config()).unwrap();
    let (v, a, k) = (
        mux.video_handles()[0],
        mux.audio_handles()[0],
        mux.klv_handles()[0],
    );
    for i in 0..60i64 {
        let pts = Pts90khz::new(90_000 + i * 3_000);
        mux.push_video_to(v, &h264(i % 30 == 0), pts, i % 30 == 0)
            .unwrap();
        mux.push_audio_to(a, pts, &[0xA5; 200]).unwrap();
        mux.push_klv_to(k, &klv(), pts, 0).unwrap();
    }
    let ts = drain_all(&mut mux);
    let pkts = parse(&ts);
    assert_monotonic(&pcr_bases(&ts));
    assert!(
        pkts.iter()
            .filter(|p| p.pcr.is_some())
            .all(|p| p.pid == 0x100 && p.has_payload),
        "every PCR rides a video packet"
    );
    let leads = leads(&ts, 0x100);
    assert_eq!(leads.len(), 180);
    for (pid, lead) in leads {
        let floor = if pid == 0x100 { LEAD } else { 0 };
        assert!(lead >= floor, "PID {pid:#x} lead {lead}");
    }
}

/// Audio carries the PCR; a video stream beside it is judged against the
/// audio-driven clock and injects no PCR of its own.
#[test]
fn audio_pcr_pid_with_video_beside_it() {
    let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
    prog.add_video(0x100, VideoCodec::H264);
    prog.add_audio(0x101, AudioCodec::Aac);
    prog.pcr_pid(0x101);
    let mut b = MuxerConfig::builder();
    b.add_program(prog.build());
    let mut mux = Muxer::new(b.build().unwrap()).unwrap();
    let (v, a) = (mux.video_handles()[0], mux.audio_handles()[0]);

    // One second in decode order: audio every 1 920 ticks, video every 3 000
    // with a one-frame reorder delay; audio first on a tie.
    let mut events: Vec<(i64, bool)> = (0..47).map(|j| (90_000 + j * 1_920, true)).collect();
    events.extend((0..30).map(|i| (90_000 + i * 3_000, false)));
    events.sort_by_key(|(t, is_audio)| (*t, !*is_audio));
    for (t, is_audio) in events {
        if is_audio {
            mux.push_audio_to(a, Pts90khz::new(t), &[0xA5; 200])
                .unwrap();
        } else {
            let key = t == 90_000;
            mux.push_video_to_with_dts(
                v,
                &h264(key),
                Pts90khz::new(t + 3_000),
                Pts90khz::new(t),
                key,
            )
            .unwrap();
        }
    }
    let ts = drain_all(&mut mux);
    let pkts = parse(&ts);
    let pcrs: Vec<&Pkt> = pkts.iter().filter(|p| p.pcr.is_some()).collect();
    assert!(pcrs.len() >= 20);
    for p in &pcrs {
        assert_eq!(p.pid, 0x101);
        assert!(p.has_payload, "no PCR-only packet while audio is live");
        assert_eq!(diff33(p.decode_ts.unwrap(), p.pcr.unwrap().1), LEAD);
    }
    assert_monotonic(&pcr_bases(&ts));
    let video: Vec<i64> = leads(&ts, 0x101)
        .into_iter()
        .filter(|(pid, _)| *pid == 0x100)
        .map(|(_, l)| l)
        .collect();
    assert_eq!(video.len(), 30);
    assert!(video.iter().all(|l| *l >= 0), "{video:?}");
}

// ── Reordered video ─────────────────────────────────────────────────────────

/// Twelve AUs in decode order, I P B B P B B …: (DTS, PTS). DTS is
/// monotonic; PTS zigzags.
fn b_frame_sequence() -> Vec<(i64, i64)> {
    (0..12i64)
        .map(|k| {
            let slot = match k {
                0 => 0,
                _ if (k - 1) % 3 == 0 => k + 2,
                _ => k - 1,
            };
            (90_000 + k * 3_000, 90_000 + (slot + 1) * 3_000)
        })
        .collect()
}

#[test]
fn b_frames_with_dts_keep_the_full_lead() {
    let mut mux = default_mux();
    let h = mux.video_stream_handle(0).unwrap();
    for (k, (dts, pts)) in b_frame_sequence().into_iter().enumerate() {
        mux.push_video_to_with_dts(
            h,
            &h264(k == 0),
            Pts90khz::new(pts),
            Pts90khz::new(dts),
            k == 0,
        )
        .unwrap();
    }
    let ts = drain_all(&mut mux);
    for p in parse(&ts).iter().filter(|p| p.pcr.is_some()) {
        assert_eq!(diff33(p.decode_ts.unwrap(), p.pcr.unwrap().1), LEAD);
    }
    assert_monotonic(&pcr_bases(&ts));
    assert!(leads(&ts, 0x1011).iter().all(|(_, l)| *l >= LEAD));
}

/// The same frames pushed without a DTS. The muxer cannot know the decode
/// order, so the clamp keeps the PCR from stepping back and a reordered
/// frame arrives with less than the configured lead: here 3 000 ticks, the
/// lead minus the two-frame reorder depth.
#[test]
fn b_frames_pts_only_are_clamped_and_lose_lead() {
    let mut mux = default_mux();
    for (k, (_, pts)) in b_frame_sequence().into_iter().enumerate() {
        mux.push_video(&h264(k == 0), Pts90khz::new(pts), k == 0)
            .unwrap();
    }
    let ts = drain_all(&mut mux);
    let pcrs = pcr_packets(&ts);
    assert_monotonic(&pcrs.iter().map(|p| p.2).collect::<Vec<_>>());
    assert!(pcrs.iter().all(|p| p.1 & 0x80 == 0));
    let min = leads(&ts, 0x1011)
        .into_iter()
        .map(|(_, l)| l)
        .min()
        .unwrap();
    assert_eq!(min, 3_000);
}

// ── 33-bit wrap ─────────────────────────────────────────────────────────────

fn psi_count(ts: &[u8]) -> usize {
    ts.chunks_exact(188).filter(|p| pid(p) == 0).count()
}

/// An ordinary 33-bit wrap is forward motion: no discontinuity, and PSI
/// keeps its cadence (pushes span 15 000 ticks, so PSI at 0 and 9 000).
#[test]
fn dts_wrap_is_not_a_restart() {
    let mut mux = default_mux();
    let start = MOD33 - 6_000;
    for i in 0..6i64 {
        mux.push_video(&h264(i == 0), Pts90khz::new(start + i * 3_000), i == 0)
            .unwrap();
    }
    let ts = drain_all(&mut mux);
    assert!(pcr_packets(&ts).iter().all(|p| p.1 & 0x80 == 0));
    assert_eq!(psi_count(&ts), 2);
}

#[test]
fn lead_holds_across_a_wrap_with_dts_and_pts_on_opposite_sides() {
    let mut mux = default_mux();
    let h = mux.video_stream_handle(0).unwrap();
    for i in 0..6i64 {
        let dts = MOD33 - 1_500 + i * 3_000;
        mux.push_video_to_with_dts(
            h,
            &h264(i == 0),
            Pts90khz::new(dts + 3_000),
            Pts90khz::new(dts),
            i == 0,
        )
        .unwrap();
    }
    let ts = drain_all(&mut mux);
    let pcrs = pcr_packets(&ts);
    assert_eq!(pcrs[0].2, m33(-1_500 - LEAD));
    assert!(pcrs.iter().all(|p| p.1 & 0x80 == 0));
    assert_monotonic(&pcrs.iter().map(|p| p.2).collect::<Vec<_>>());
    let leads = leads(&ts, 0x1011);
    assert_eq!(leads.len(), 6);
    assert!(leads.iter().all(|(_, l)| *l >= LEAD), "{leads:?}");
}

// ── Timeline restarts ───────────────────────────────────────────────────────

/// H.222.0 §2.4.3.5: the packet with the first PCR of a new time base has
/// discontinuity_indicator = 1. PSI is re-sent on that push so a receiver
/// acquires the restarted stream at once.
#[test]
fn restart_sets_discontinuity_once_and_reemits_psi() {
    let mut mux = default_mux();
    for i in 0..10i64 {
        mux.push_video(&h264(i == 0), Pts90khz::new(5_400_000 + i * 3_000), i == 0)
            .unwrap();
    }
    let _ = drain_all(&mut mux);
    mux.push_video(&h264(true), Pts90khz::new(0), true).unwrap();
    let ts = drain_all(&mut mux);
    let pkts: Vec<&[u8]> = ts.chunks_exact(188).collect();
    assert_eq!(pid(pkts[0]), 0x0000, "PAT first");
    assert_eq!(pid(pkts[1]), 0x1000, "PMT second");
    let pcrs = pcr_packets(&ts);
    assert_eq!(pcrs.len(), 1);
    assert_eq!(pcrs[0].1, 0x80 | 0x40 | 0x10);
    assert_eq!(pcrs[0].2, m33(-LEAD));
    mux.push_video(&h264(false), Pts90khz::new(3_000), false)
        .unwrap();
    mux.push_video(&h264(false), Pts90khz::new(6_000), false)
        .unwrap();
    assert!(
        pcr_packets(&drain_all(&mut mux))
            .iter()
            .all(|p| p.1 & 0x80 == 0)
    );
}

fn restart_twice_quickly(mux: &mut Muxer) {
    for i in 0..5i64 {
        mux.push_video(&h264(true), Pts90khz::new(900_000 + i * 3_600), true)
            .unwrap();
    }
    mux.push_video(&h264(true), Pts90khz::new(0), true).unwrap(); // restart
    mux.push_video(&h264(true), Pts90khz::new(-200_000), true)
        .unwrap(); // and again, with one PCR on the new time base
}

/// Asserts that the first access unit stamped `restart_at` on `pcr_pid`
/// opens a new time base, and that the one it leaves had a single PCR of its
/// own. `ts` is everything the muxer wrote; `before` lists the decode times
/// of the units on `pcr_pid` ahead of the restart. For a stream of one
/// program: the PCRs of every PID count as one time base, since the PCR may
/// have moved from another PID.
fn assert_restarts_after_one_pcr(ts: &[u8], pcr_pid: u16, before: &[i64], restart_at: i64) {
    let pkts = parse(ts);
    let at = pkts
        .iter()
        .position(|p| p.pid == pcr_pid && p.decode_ts == Some(m33(restart_at)))
        .expect("the unit is on the wire");
    assert_eq!(
        pkts[at].pcr.map(|(flags, base)| (flags & 0x90, base)),
        Some((0x90, m33(restart_at - LEAD))),
        "the unit's own first packet carries the flagged PCR"
    );

    // H.222.0 §2.4.3.5: no timestamp of the new time base ahead of it.
    let earlier: Vec<u64> = pkts[..at]
        .iter()
        .filter(|p| p.pid == pcr_pid)
        .filter_map(|p| p.decode_ts)
        .collect();
    assert_eq!(earlier, before.iter().map(|t| m33(*t)).collect::<Vec<_>>());

    // PAT, PMT, then the old clock once more in a packet of its own.
    let order: Vec<u16> = pkts[at - 3..at].iter().map(|p| p.pid).collect();
    assert_eq!(order, [0x0000, 0x1000, pcr_pid]);
    assert!(!pkts[at - 1].has_payload);

    // Two PCRs on the time base it leaves, the second a repeat of the first.
    let old: Vec<(u8, u64)> = pkts[..at].iter().filter_map(|p| p.pcr).collect();
    let since = old.iter().rposition(|p| p.0 & 0x80 != 0).unwrap_or(0);
    assert_eq!(old[since..].len(), 2, "{old:?}");
    assert_eq!(old[since + 1], (0x10, old[since].1));

    assert_continuity(&pkts, pcr_pid);
}

/// H.222.0 §2.4.3.3: the counter steps on every packet with a payload and
/// stands still on one without.
fn assert_continuity(pkts: &[Pkt], pid: u16) {
    let mut last = None;
    for (i, p) in pkts.iter().enumerate().filter(|(_, p)| p.pid == pid) {
        if let Some(last) = last {
            let step = u8::from(p.has_payload);
            assert_eq!(p.cc, (last + step) & 0x0F, "packet {i}");
        }
        last = Some(p.cc);
    }
}

/// H.222.0 §2.7.2: at least two PCRs between time-base discontinuities. A
/// second restart right after the first finds one, so the clock is repeated
/// in a PCR-only packet before the new time base opens on that same push.
#[test]
fn second_restart_after_one_pcr_repeats_the_clock_first() {
    let mut mux = default_mux();
    restart_twice_quickly(&mut mux);
    let ts = drain_all(&mut mux);
    assert_restarts_after_one_pcr(
        &ts,
        0x1011,
        &[900_000, 903_600, 907_200, 910_800, 914_400, 0],
        -200_000,
    );
    assert_eq!(discontinuities(&ts), 2);
}

/// The push after a second restart carries on the time base that restart
/// opened: nothing is signalled and no PSI is forced.
#[test]
fn push_after_a_second_restart_carries_its_time_base_on() {
    let mut mux = default_mux();
    restart_twice_quickly(&mut mux);
    let _ = drain_all(&mut mux);
    mux.push_video(&h264(false), Pts90khz::new(-196_400), false)
        .unwrap();
    let ts = drain_all(&mut mux);
    assert_eq!(psi_count(&ts), 0);
    assert_eq!(pcr_packets(&ts), vec![(0x1011, 0x10, m33(-196_400 - LEAD))]);
}

/// Video whose second frame is stamped more than a second behind its first.
#[test]
fn video_that_steps_back_on_its_second_push_restarts_on_it() {
    let ts = mux_video_and_klv(
        [(true, 900_000)]
            .into_iter()
            .chain((0..30i64).map(|i| (true, 90_000 + i * 3_000))),
    );
    assert_restarts_after_one_pcr(&ts, 0x1011, &[900_000], 90_000);
    let leads = leads(&ts, 0x1011);
    assert_eq!(leads.len(), 31);
    assert!(leads.iter().all(|(_, l)| *l >= LEAD), "{leads:?}");
}

/// One metadata unit sets the clock, and the first frame is stamped a second
/// and a half behind it.
#[test]
fn first_video_over_a_second_behind_one_metadata_unit_restarts_on_it() {
    let ts = mux_video_and_klv(
        [(false, 225_000)]
            .into_iter()
            .chain((0..30i64).map(|i| (true, 90_000 + i * 3_000))),
    );
    assert_restarts_after_one_pcr(&ts, 0x1011, &[], 90_000);
    let leads = leads(&ts, 0x1011);
    assert_eq!(leads.len(), 30);
    assert!(leads.iter().all(|(_, l)| *l >= LEAD), "{leads:?}");
}

/// The wire of a program whose PCR moves, after one PCR, to a stream stamped
/// more than a second behind it: one access unit, then ten on the new PID.
fn move_the_pcr_after_one_pcr() -> Vec<u8> {
    let mut mux = Muxer::new(one_video_program(1, 0x1000, &[0x100, 0x101])).unwrap();
    let a = mux.video_handles()[0];
    mux.push_video_to(a, &h264(true), Pts90khz::new(900_000), true)
        .unwrap();
    mux.reconfigure(one_video_program(1, 0x1000, &[0x101]))
        .unwrap();
    let b = mux.video_handles()[0];
    for i in 0..10i64 {
        mux.push_video_to(b, &h264(i == 0), Pts90khz::new(450_000 + i * 3_000), i == 0)
            .unwrap();
    }
    drain_all(&mut mux)
}

/// A program that stays through `reconfigure` keeps its clock, so the stream
/// the PCR moves to restarts it.
#[test]
fn pcr_moved_after_one_pcr_to_a_stream_far_behind_restarts_on_its_first_push() {
    let ts = move_the_pcr_after_one_pcr();
    assert_restarts_after_one_pcr(&ts, 0x101, &[], 450_000);
    let leads = leads(&ts, 0x101);
    assert_eq!(leads.len(), 10);
    assert!(leads.iter().all(|(_, l)| *l >= LEAD), "{leads:?}");
}

/// The wire of ten one-packet access units, each stamped two seconds behind
/// the one before it, push by push.
fn step_back_on_every_push() -> Vec<Vec<u8>> {
    let mut mux = default_mux();
    (0..10i64)
        .map(|i| {
            let pts = Pts90khz::new(9_000_000 - i * 180_000);
            mux.push_video(&h264(false)[..40], pts, false).unwrap();
            drain_all(&mut mux)
        })
        .collect()
}

/// A producer that steps back over a second on every push gets a new time
/// base on every push. Each costs three packets beside the access unit: the
/// PAT, the PMT and the repeated PCR.
#[test]
fn stepping_back_on_every_push_costs_three_packets_a_push() {
    let pushes = step_back_on_every_push();
    let base = |i: usize| m33(9_000_000 - i as i64 * 180_000 - LEAD);
    for (i, ts) in pushes.iter().enumerate().skip(1) {
        assert_eq!(
            ts.chunks_exact(188).map(pid).collect::<Vec<_>>(),
            vec![0x0000, 0x1000, 0x1011, 0x1011],
            "push {i}"
        );
        assert_eq!(
            pcr_packets(ts),
            vec![(0x1011, 0x10, base(i - 1)), (0x1011, 0x90, base(i))],
            "push {i}"
        );
    }
    assert_continuity(&parse(&pushes.concat()), 0x1011);
}

/// The crate's own demuxer takes a repeated PCR and the flagged one after it
/// as a signalled new time base: one event for each flag, no anomaly, no
/// continuity jump, and every access unit comes out with its own timestamp.
#[test]
fn a_repeated_pcr_before_a_restart_demuxes_as_a_signalled_restart() {
    let stepping: Vec<i64> = (0..10).map(|i| 9_000_000 - i * 180_000).collect();
    let moved: Vec<i64> = [900_000]
        .into_iter()
        .chain((0..10).map(|i| 450_000 + i * 3_000))
        .collect();
    for (ts, stamps, restarts) in [
        (step_back_on_every_push().concat(), stepping, 9),
        (move_the_pcr_after_one_pcr(), moved, 1),
    ] {
        let events = demux_bytes_flushed(&ts);
        let (mut signalled, mut out) = (0, Vec::new());
        for e in events {
            match e {
                DemuxEvent::ProgramMap(_) => {}
                DemuxEvent::Sample { pts, .. } => out.push(pts),
                DemuxEvent::Discontinuity {
                    kind: DiscontinuityKind::AdaptationFieldFlag,
                    ..
                } => signalled += 1,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(signalled, restarts);
        let stamps: Vec<_> = stamps.into_iter().map(Pts90khz::new).collect();
        assert_eq!(out, stamps);
    }
}

/// Two programs restart in turn. Each repeats its own clock, on its own PCR
/// PID and after the PMTs of both, and only when its own time base has had
/// one PCR: what the other program does changes neither clock nor count.
#[test]
fn each_program_repeats_its_own_clock_after_every_pmt() {
    let mut mux = Muxer::new(two_program_config()).unwrap();
    let video = mux.video_handles();
    let mut push = |program: usize, pts: i64| {
        mux.push_video_to(
            video[program],
            &h264(false)[..40],
            Pts90khz::new(pts),
            false,
        )
        .unwrap();
        let ts = drain_all(&mut mux);
        let pids: Vec<u16> = ts.chunks_exact(188).map(pid).collect();
        (pids, pcr_packets(&ts))
    };
    let base = |pts: i64| m33(pts - LEAD);

    // One PCR for the first program, two for the second.
    assert_eq!(push(0, 900_000).1, [(0x100, 0x10, base(900_000))]);
    assert_eq!(push(1, 5_000_000).1, [(0x200, 0x10, base(5_000_000))]);
    assert_eq!(push(1, 5_009_000).1, [(0x200, 0x10, base(5_009_000))]);

    let (pids, pcrs) = push(0, 700_000);
    assert_eq!(pids, [0x0000, 0x1000, 0x1100, 0x100, 0x100]);
    assert_eq!(
        pcrs,
        [(0x100, 0x10, base(900_000)), (0x100, 0x90, base(700_000))]
    );
    // The second still has its two.
    let (pids, pcrs) = push(1, 4_800_000);
    assert_eq!(pids, [0x0000, 0x1000, 0x1100, 0x200]);
    assert_eq!(pcrs, [(0x200, 0x90, base(4_800_000))]);
    // Now each has one.
    let (pids, pcrs) = push(0, 500_000);
    assert_eq!(pids, [0x0000, 0x1000, 0x1100, 0x100, 0x100]);
    assert_eq!(
        pcrs,
        [(0x100, 0x10, base(700_000)), (0x100, 0x90, base(500_000))]
    );
    let (pids, pcrs) = push(1, 4_600_000);
    assert_eq!(pids, [0x0000, 0x1000, 0x1100, 0x200, 0x200]);
    assert_eq!(
        pcrs,
        [
            (0x200, 0x10, base(4_800_000)),
            (0x200, 0x90, base(4_600_000))
        ]
    );
}

/// A restart that does not fit, with the repeated PCR as the packet too many,
/// is refused whole: the retry gives the bytes of a muxer that never saw the
/// refused push.
#[test]
fn buffer_full_at_a_restart_changes_nothing() {
    let one_packet = &h264(false)[..40];
    let twin = || {
        let mut cfg = MuxerConfig::default();
        cfg.buffer_packets = 10;
        let mut mux = Muxer::new(cfg).unwrap();
        // PAT + PMT + four access units with one PCR between them: room for
        // four packets. The restart asks for five: PAT, PMT, the repeat, and
        // two for the access unit (one of them spare, as for every push).
        for i in 0..4i64 {
            mux.push_video(one_packet, Pts90khz::new(900_000 + i * 300), false)
                .unwrap();
        }
        assert_eq!(mux.pending_packets(), 6);
        mux
    };
    let restart = |mux: &mut Muxer| mux.push_video(one_packet, Pts90khz::new(90_000), false);
    let (mut refused, mut never_pushed) = (twin(), twin());
    assert!(matches!(
        restart(&mut refused),
        Err(MuxError::BufferFull { .. })
    ));
    assert_eq!(refused.pending_packets(), 6);
    let before = drain_all(&mut refused);
    assert_eq!(before, drain_all(&mut never_pushed));
    restart(&mut refused).unwrap();
    restart(&mut never_pushed).unwrap();
    let ts = drain_all(&mut refused);
    assert_eq!(ts, drain_all(&mut never_pushed));
    let units: Vec<i64> = (0..4).map(|i| 900_000 + i * 300).collect();
    assert_restarts_after_one_pcr(&[before, ts].concat(), 0x1011, &units, 90_000);
}

/// A backward step of under a second is a reorder, not a restart: the PCR
/// holds its value and nothing is signalled.
#[test]
fn small_backward_step_is_clamped_not_flagged() {
    let mut mux = default_mux();
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    mux.push_video(&h264(true), Pts90khz::new(60_000), true)
        .unwrap();
    let pcrs = pcr_packets(&drain_all(&mut mux));
    assert_eq!(
        pcrs.iter().map(|p| p.2).collect::<Vec<_>>(),
        vec![81_000, 81_000]
    );
    assert!(pcrs.iter().all(|p| p.1 & 0x80 == 0));
}

// ── tick ────────────────────────────────────────────────────────────────────

/// H.222.0 §2.7.2: PCRs on the PCR PID at most 0.1 s apart. A 5 fps source
/// alone leaves 200 ms gaps; a tick every 40 ms closes them.
#[test]
fn tick_keeps_pcr_within_100ms_for_5fps_video() {
    let mut mux = default_mux();
    for ms in (0..=1_000i64).step_by(40) {
        let now = Pts90khz::new(90_000 + ms * 90);
        if ms % 200 == 0 {
            mux.push_video(&h264(ms == 0), now, ms == 0).unwrap();
        } else {
            mux.tick(1, now).unwrap();
        }
    }
    let bases = pcr_bases(&drain_all(&mut mux));
    assert_eq!(bases.len(), 26, "one PCR per 40 ms step, none doubled");
    for w in bases.windows(2) {
        assert_eq!(diff33(w[1], w[0]), 3_600);
    }
}

/// What the caller is asked to prevent: without ticks the PCR interval is
/// the frame interval.
#[test]
fn without_tick_5fps_video_exceeds_the_ceiling() {
    let mut mux = default_mux();
    for i in 0..3i64 {
        mux.push_video(&h264(i == 0), Pts90khz::new(90_000 + i * 18_000), i == 0)
            .unwrap();
    }
    let bases = pcr_bases(&drain_all(&mut mux));
    assert_eq!(diff33(bases[1], bases[0]), 18_000);
}

#[test]
fn tick_emits_psi_when_due_and_rejects_unknown_program() {
    let mut mux = default_mux();
    mux.tick(1, Pts90khz::new(90_000)).unwrap();
    let ts = drain_all(&mut mux);
    assert_eq!(
        ts.chunks_exact(188).map(pid).collect::<Vec<_>>(),
        vec![0x0000, 0x1000, 0x1011]
    );
    assert_eq!(ts[188 * 2 + 3] & 0x30, 0x20, "adaptation field only");
    assert_eq!(pcr_packets(&ts), vec![(0x1011, 0x10, 81_000)]);
    assert!(matches!(
        mux.tick(9, Pts90khz::new(90_000)),
        Err(MuxError::ProgramNotFound { program_number: 9 })
    ));
    // A tick that finds nothing due writes nothing.
    mux.tick(1, Pts90khz::new(90_900)).unwrap();
    assert!(drain_all(&mut mux).is_empty());
}

/// A tick stands in for the PCR stream, so the stream is not silent and a
/// KLV push does not move the clock or add a PCR of its own.
#[test]
fn ticks_keep_the_pcr_stream_live_for_other_pids() {
    let mut mux = default_mux();
    mux.tick(1, Pts90khz::new(90_000)).unwrap();
    mux.push_klv(&klv(), Pts90khz::new(99_000), 0).unwrap();
    mux.tick(1, Pts90khz::new(93_600)).unwrap();
    assert_eq!(pcr_bases(&drain_all(&mut mux)), vec![81_000, 84_600]);
}

#[test]
fn tick_on_a_restart_carries_the_discontinuity_bit() {
    let mut mux = default_mux();
    mux.push_video(&h264(true), Pts90khz::new(900_000), true)
        .unwrap();
    mux.push_video(&h264(true), Pts90khz::new(903_600), true)
        .unwrap();
    let _ = drain_all(&mut mux);
    mux.tick(1, Pts90khz::new(720_000)).unwrap();
    let ts = drain_all(&mut mux);
    assert_eq!(
        ts.chunks_exact(188).map(pid).collect::<Vec<_>>(),
        vec![0x0000, 0x1000, 0x1011]
    );
    assert_eq!(pcr_packets(&ts), vec![(0x1011, 0x90, 711_000)]);
}

/// A tick that restarts after one PCR writes that clock again first, then
/// the flagged PCR in a packet of its own. The next push carries that time
/// base on.
#[test]
fn tick_that_restarts_after_one_pcr_repeats_the_clock_first() {
    let mut mux = default_mux();
    mux.push_video(&h264(true), Pts90khz::new(900_000), true)
        .unwrap();
    let mut all = drain_all(&mut mux);
    mux.tick(1, Pts90khz::new(720_000)).unwrap();
    let ts = drain_all(&mut mux);
    assert_eq!(
        ts.chunks_exact(188).map(pid).collect::<Vec<_>>(),
        vec![0x0000, 0x1000, 0x1011, 0x1011]
    );
    assert_eq!(
        pcr_packets(&ts),
        vec![(0x1011, 0x10, 891_000), (0x1011, 0x90, 711_000)]
    );
    all.extend(ts);
    mux.push_video(&h264(true), Pts90khz::new(723_600), true)
        .unwrap();
    let ts = drain_all(&mut mux);
    assert_eq!(pcr_packets(&ts), vec![(0x1011, 0x40 | 0x10, 714_600)]);
    all.extend(ts);
    assert_continuity(&parse(&all), 0x1011);
}

#[test]
fn tick_buffer_full_changes_nothing() {
    let twin = || {
        let mut cfg = MuxerConfig::default();
        cfg.buffer_packets = 10;
        let mut mux = Muxer::new(cfg).unwrap();
        // PAT + PMT + seven one-packet access units: one packet of room
        // left, and the tick below needs three (PAT, PMT, PCR-only).
        for i in 0..7i64 {
            mux.push_video(&h264(false)[..40], Pts90khz::new(90_000 + i * 300), false)
                .unwrap();
        }
        assert_eq!(mux.pending_packets(), 9);
        mux
    };
    let (mut a, mut b) = (twin(), twin());
    assert!(matches!(
        a.tick(1, Pts90khz::new(135_000)),
        Err(MuxError::BufferFull { .. })
    ));
    for mux in [&mut a, &mut b] {
        let _ = drain_all(mux);
        mux.push_video(&h264(true), Pts90khz::new(93_600), true)
            .unwrap();
    }
    assert_eq!(drain_all(&mut a), drain_all(&mut b));
}

// ── Slow, late and interrupted video ────────────────────────────────────────

/// Pushes `events` in order, draining as it goes, and returns the wire.
/// `(true, pts)` is a video access unit (the first one a key frame),
/// `(false, pts)` a metadata unit.
fn mux_video_and_klv(events: impl IntoIterator<Item = (bool, i64)>) -> Vec<u8> {
    let mut mux = default_mux();
    let mut key = true;
    let mut ts = Vec::new();
    for (video, pts) in events {
        let pts = Pts90khz::new(pts);
        if video {
            mux.push_video(&h264(key), pts, key).unwrap();
            key = false;
        } else {
            mux.push_klv(&klv(), pts, 0).unwrap();
        }
        ts.extend(drain_all(&mut mux));
    }
    ts
}

fn pcr_gaps(ts: &[u8]) -> Vec<i64> {
    pcr_bases(ts)
        .windows(2)
        .map(|w| diff33(w[1], w[0]))
        .collect()
}

fn discontinuities(ts: &[u8]) -> usize {
    pcr_packets(ts).iter().filter(|p| p.1 & 0x80 != 0).count()
}

/// A frame every two seconds and metadata at 10 Hz on the same timeline.
/// Between two frames the PCR pauses until the metadata has run on for more
/// than a second, then follows the metadata; the next frame finds the clock
/// behind it and gets its full lead, with nothing signalled.
#[test]
fn metadata_carries_the_pcr_between_frames_two_seconds_apart() {
    let ts = mux_video_and_klv((0..=80i64).flat_map(|i| {
        let t = 90_000 + i * 9_000; // eight seconds
        (i % 20 == 0)
            .then_some((true, t))
            .into_iter()
            .chain([(false, t)])
    }));
    assert_eq!(discontinuities(&ts), 0);
    assert_eq!(leads(&ts, 0x1011), vec![(0x1011, LEAD); 5]);
    // After each frame: 1.1 s to the first metadata unit that is more than a
    // second on, then a PCR with every unit up to and including the frame.
    let one_frame: Vec<i64> = [99_000].into_iter().chain([9_000; 9]).collect();
    assert_eq!(pcr_gaps(&ts), one_frame.repeat(4));
}

/// The same video with metadata stamped a second and a half ahead of it.
/// The metadata leaves the clock too far ahead to be reordering, so every
/// frame after the first opens a new time base, signalled, at its full lead.
#[test]
fn metadata_over_a_second_ahead_makes_each_slow_frame_a_new_time_base() {
    let ts = mux_video_and_klv((0..=80i64).flat_map(|i| {
        let t = 90_000 + i * 9_000;
        (i % 20 == 0)
            .then_some((true, t))
            .into_iter()
            .chain([(false, t + 135_000)])
    }));
    assert_eq!(leads(&ts, 0x1011), vec![(0x1011, LEAD); 5]);
    let on_frames: Vec<bool> = parse(&ts)
        .iter()
        .filter(|p| p.decode_ts.is_some())
        .map(|p| p.pcr.unwrap().0 & 0x80 != 0)
        .collect();
    assert_eq!(on_frames, vec![false, true, true, true, true]);
    assert_eq!(discontinuities(&ts), 4, "and on no other packet");
}

/// Ticks between frames two seconds apart keep the PCR at its interval and
/// keep the metadata off the clock, however far ahead it is stamped.
#[test]
fn ticks_hold_the_pcr_interval_between_frames_two_seconds_apart() {
    for ahead in [0, 135_000] {
        let mut mux = default_mux();
        for i in 0..=200i64 {
            let t = 90_000 + i * 3_600; // eight seconds, a step every 40 ms
            if i % 50 == 0 {
                mux.push_video(&h264(i == 0), Pts90khz::new(t), i == 0)
                    .unwrap();
            } else {
                mux.tick(1, Pts90khz::new(t)).unwrap();
            }
            if i % 5 == 0 {
                mux.push_klv(&klv(), Pts90khz::new(t + ahead), 0).unwrap();
            }
        }
        let ts = drain_all(&mut mux);
        assert_eq!(discontinuities(&ts), 0, "metadata {ahead} ahead");
        assert_eq!(
            leads(&ts, 0x1011),
            vec![(0x1011, LEAD); 5],
            "metadata {ahead} ahead"
        );
        assert_eq!(pcr_gaps(&ts), vec![3_600; 200], "metadata {ahead} ahead");
    }
}

/// Metadata runs for half a second before the first frame of video on the
/// same timeline. The PCR it started carries on into the video: no step
/// back, nothing signalled, the full lead from the first frame on.
#[test]
fn first_video_after_metadata_continues_the_clock_at_the_full_lead() {
    let ts = mux_video_and_klv((0..5i64).map(|i| (false, 90_000 + i * 9_000)).chain(
        (0..30i64).flat_map(|i| {
            let t = 135_000 + i * 3_000;
            [(true, t), (false, t)]
        }),
    ));
    let bases = pcr_bases(&ts);
    assert_eq!(
        bases[..6],
        [81_000, 90_000, 99_000, 108_000, 117_000, 126_000]
    );
    assert_eq!(pcr_gaps(&ts)[5..], [6_000; 14], "the video moves it on");
    assert_monotonic(&bases);
    assert_eq!(discontinuities(&ts), 0);
    let leads = leads(&ts, 0x1011);
    assert_eq!(leads.len(), 30);
    assert!(leads.iter().all(|(_, l)| *l >= LEAD), "{leads:?}");
}

/// The first frame is stamped half a second behind the metadata pushed
/// before it. The PCR holds, unsignalled, until a frame's own time minus the
/// lead reaches it; the frames before that one have less than the lead, that
/// one and the frames after it all of it.
#[test]
fn first_video_within_a_second_behind_metadata_holds_the_pcr() {
    let ts = mux_video_and_klv(
        [(false, 126_000), (false, 135_000)]
            .into_iter()
            .chain((0..30i64).map(|i| (true, 90_000 + i * 3_000))),
    );
    let pcrs = pcr_packets(&ts);
    // The key frame repeats the clock; the frame at 141 000 is the first
    // whose own time minus the lead is a PCR interval past it.
    assert_eq!(
        pcrs[..4].iter().map(|p| p.2).collect::<Vec<_>>(),
        vec![117_000, 126_000, 126_000, 132_000]
    );
    assert_eq!(pcr_gaps(&ts)[3..], [6_000; 6], "the video moves it on");
    assert_eq!(discontinuities(&ts), 0);
    assert_monotonic(&pcr_bases(&ts));
    let leads = leads(&ts, 0x1011);
    assert_eq!(leads.len(), 30);
    assert!(leads[0].1 < 0, "the first frame is late against the PCR");
    for (i, (_, lead)) in leads.into_iter().enumerate() {
        assert_eq!(lead >= LEAD, i >= 15, "frame {i} lead {lead}");
    }
}

/// The first frame is stamped a second and a half behind the metadata
/// pushed before it: it opens a new time base, signalled once, and has its
/// full lead, as has every frame after it.
#[test]
fn first_video_over_a_second_behind_metadata_opens_a_new_time_base() {
    let ts = mux_video_and_klv(
        [(false, 216_000), (false, 225_000)]
            .into_iter()
            .chain((0..30i64).map(|i| (true, 90_000 + i * 3_000))),
    );
    let pcrs = pcr_packets(&ts);
    assert_eq!(
        pcrs[..4],
        [
            (0x1011, 0x10, 207_000),
            (0x1011, 0x10, 216_000),
            (0x1011, 0x80 | 0x40 | 0x10, 81_000),
            (0x1011, 0x10, 87_000),
        ]
    );
    assert_eq!(pcr_gaps(&ts)[3..], [6_000; 13], "the video moves it on");
    assert_eq!(discontinuities(&ts), 1);
    let leads = leads(&ts, 0x1011);
    assert_eq!(leads.len(), 30);
    assert!(leads.iter().all(|(_, l)| *l >= LEAD), "{leads:?}");
}

/// Nothing is pushed for five seconds, then for five minutes. A forward
/// step of any such length is the same timeline: the PCR moves on with the
/// video, nothing is signalled and every frame keeps its full lead.
#[test]
fn a_gap_with_every_stream_silent_is_not_a_restart() {
    for gap in [5 * 90_000i64, 300 * 90_000] {
        let resume = 117_000 + gap;
        let ts = mux_video_and_klv(
            (0..10i64)
                .map(|i| (true, 90_000 + i * 3_000))
                .chain((0..10i64).map(|i| (true, resume + i * 3_000))),
        );
        assert_eq!(discontinuities(&ts), 0, "gap {gap}");
        let bases = pcr_bases(&ts);
        assert_eq!(bases.len(), 10, "gap {gap}: {bases:?}");
        assert_eq!(bases[5], m33(resume - LEAD), "gap {gap}");
        assert_monotonic(&bases);
        let leads = leads(&ts, 0x1011);
        assert_eq!(leads.len(), 20);
        assert!(
            leads.iter().all(|(_, l)| *l >= LEAD),
            "gap {gap}: {leads:?}"
        );
    }
}

/// The video pauses for five seconds, then for five minutes, and metadata at
/// 10 Hz goes on. The metadata carries the PCR from a second into the gap to
/// its end; the video then takes the clock over where it stands: nothing is
/// signalled and every frame keeps its full lead.
#[test]
fn a_video_gap_bridged_by_metadata_keeps_one_time_base() {
    for seconds in [5i64, 300] {
        let resume = 90_000 + seconds * 90_000;
        let ts = mux_video_and_klv(
            [(true, 90_000)]
                .into_iter()
                .chain((1..seconds * 10).map(|i| (false, 90_000 + i * 9_000)))
                .chain((0..30i64).flat_map(|i| {
                    let t = resume + i * 3_000;
                    [(true, t), (false, t)]
                })),
        );
        assert_eq!(discontinuities(&ts), 0, "{seconds} s");
        let leads = leads(&ts, 0x1011);
        assert_eq!(leads.len(), 31);
        assert!(
            leads.iter().all(|(_, l)| *l >= LEAD),
            "{seconds} s: {leads:?}"
        );
        // The first metadata unit in the gap is 100 ms after the last frame,
        // the first one more than a second past that is 1.2 s after it.
        let gaps = pcr_gaps(&ts);
        assert_eq!(gaps[0], 108_000, "{seconds} s");
        let to_the_first_frame = (seconds * 10 - 12) as usize;
        assert_eq!(
            gaps[1..=to_the_first_frame],
            vec![9_000; to_the_first_frame],
            "{seconds} s"
        );
        assert_eq!(
            gaps[to_the_first_frame + 1..],
            [6_000; 14],
            "{seconds} s: the video moves it on"
        );
    }
}

// ── reconfigure ─────────────────────────────────────────────────────────────

fn one_video_program(number: u16, pmt_pid: u16, video_pids: &[u16]) -> MuxerConfig {
    let mut prog = MuxerProgramConfigBuilder::new(number, pmt_pid);
    for &pid in video_pids {
        prog.add_video(pid, VideoCodec::H264);
    }
    let mut b = MuxerConfig::builder();
    b.add_program(prog.build());
    b.build().unwrap()
}

/// A program placed on a slot another program left starts its own clock:
/// its first PCR is its own time minus the lead, and nothing is signalled,
/// however far that is from where the old program's clock stood.
#[test]
fn reused_slot_starts_a_fresh_clock() {
    let mut mux = Muxer::new(one_video_program(1, 0x1000, &[0x100])).unwrap();
    for i in 0..3i64 {
        mux.push_video(&h264(true), Pts90khz::new(5_400_000 + i * 3_600), true)
            .unwrap();
    }
    let _ = drain_all(&mut mux);
    mux.reconfigure(one_video_program(2, 0x1100, &[0x200]))
        .unwrap();
    let h = mux.video_handles()[0];
    mux.push_video_to(h, &h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    mux.push_video_to(h, &h264(false), Pts90khz::new(93_600), false)
        .unwrap();
    assert_eq!(
        pcr_packets(&drain_all(&mut mux)),
        vec![(0x200, 0x40 | 0x10, 81_000), (0x200, 0x10, 84_600)]
    );
}

/// The PCR moves to another stream of the same program when its stream is
/// removed. The program's time base did not change, so the clock carries
/// on and no discontinuity is signalled. Only a new PCR stream stamped more
/// than a second behind the clock is a different timeline, and that is
/// signalled as the new time base it is.
#[test]
fn pcr_pid_change_in_a_matched_program_keeps_the_clock() {
    for (first_on_new_pid, flags, base) in [
        (907_200i64, 0x40 | 0x10, 898_200u64),
        (870_000, 0x40 | 0x10, 894_600),
        (450_000, 0x80 | 0x40 | 0x10, 441_000),
    ] {
        let mut mux = Muxer::new(one_video_program(1, 0x1000, &[0x100, 0x101])).unwrap();
        let a = mux.video_handles()[0];
        for pts in [900_000, 903_600] {
            mux.push_video_to(a, &h264(true), Pts90khz::new(pts), true)
                .unwrap();
        }
        assert_eq!(pcr_bases(&drain_all(&mut mux)), vec![891_000, 894_600]);

        mux.reconfigure(one_video_program(1, 0x1000, &[0x101]))
            .unwrap();
        let b = mux.video_handles()[0];
        mux.push_video_to(b, &h264(true), Pts90khz::new(first_on_new_pid), true)
            .unwrap();
        let ts = drain_all(&mut mux);
        assert_eq!(pid(&ts[..188]), 0x0000, "the new PMT goes out first");
        assert_eq!(pcr_packets(&ts), vec![(0x101, flags, base)]);
    }
}

#[test]
fn reconfigure_refuses_a_lead_change() {
    let mut mux = default_mux();
    let mut cfg = MuxerConfig::default();
    cfg.pcr_lead_ms = 0;
    match mux.reconfigure(cfg) {
        Err(MuxError::ConfigInvalid { reason }) => {
            assert!(reason.contains("pcr_lead_ms"), "{reason}")
        }
        other => panic!("{other:?}"),
    }
    // Refused: the running lead still applies.
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    assert_eq!(pcr_bases(&drain_all(&mut mux)), vec![81_000]);
}

// ── Late metadata ───────────────────────────────────────────────────────────

/// Metadata should reach a receiver before its PTS. A unit pushed after the
/// PCR has passed its PTS is not dropped: it is muxed and counted.
#[test]
fn late_klv_is_sent_and_counted() {
    let mut mux = Muxer::new(five_stream_config()).unwrap();
    let k = mux.klv_handles()[0];
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap(); // PCR 81 000
    let _ = drain_all(&mut mux);
    mux.push_klv_to(k, &klv(), Pts90khz::new(36_000), 0)
        .unwrap();
    let ts = drain_all(&mut mux);
    assert!(ts.chunks_exact(188).any(|p| pid(p) == 0x102), "still sent");
    assert_eq!(mux.stats().late_metadata_pushes, 1);
    mux.push_klv_to(k, &klv(), Pts90khz::new(81_000), 0)
        .unwrap();
    assert_eq!(
        mux.stats().late_metadata_pushes,
        1,
        "a unit at the PCR is on time"
    );
}

/// The default KLV stream's PES carries no PTS, so nothing is stamped for a
/// time that could have passed.
#[test]
fn pts_less_klv_is_never_late() {
    let mut mux = default_mux();
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    mux.push_klv(&klv(), Pts90khz::new(36_000), 0).unwrap();
    assert_eq!(mux.stats().late_metadata_pushes, 0);
}

#[test]
fn late_audio_data_and_subtitle_are_counted_and_reset_clears_it() {
    let mut mux = Muxer::new(five_stream_config()).unwrap();
    let (a, d, s) = (
        mux.audio_handles()[0],
        mux.data_handles()[0],
        mux.subtitle_handles()[0],
    );
    mux.push_video(&h264(true), Pts90khz::new(90_000), true)
        .unwrap();
    let late = Pts90khz::new(80_999);
    mux.push_audio_to(a, late, &[0xA5; 64]).unwrap();
    mux.push_data_to(d, &[0xA5; 64], late).unwrap();
    mux.push_subtitle_to(s, late, b"WEBVTT\n").unwrap();
    assert_eq!(mux.stats().late_metadata_pushes, 3);
    // The PCR PID's own pushes are never counted, however far back.
    mux.push_video(&h264(false), Pts90khz::new(60_000), false)
        .unwrap();
    assert_eq!(mux.stats().late_metadata_pushes, 3);
    mux.reset_stats();
    assert_eq!(mux.stats().late_metadata_pushes, 0);
}

// ── A failed push ───────────────────────────────────────────────────────────

/// `BufferFull` on any push kind leaves the clock where it was: the next
/// pushes produce the bytes of a muxer that never saw the failed one.
///
/// Each refused push is one that changes clock state when it is accepted,
/// and a third muxer with room for it shows that in the same follow-up: a
/// video push two seconds on moves the clock; a push on another PID becomes
/// the mark from which the PCR stream's silence is measured, so the next
/// push on that PID a second later takes the clock.
#[test]
fn failed_push_leaves_the_clock_unchanged() {
    for kind in 0..5 {
        let muxer_with = |buffer_packets| {
            let mut cfg = five_stream_config();
            cfg.buffer_packets = buffer_packets;
            let mut mux = Muxer::new(cfg).unwrap();
            mux.push_video(&h264(true), Pts90khz::new(90_000), true)
                .unwrap();
            let _ = drain_all(&mut mux);
            mux
        };
        let push = |mux: &mut Muxer, pts: i64, len: usize| {
            let (pts, body) = (Pts90khz::new(pts), vec![0xA5u8; len]);
            match kind {
                0 => mux.push_video(&synthetic_nal::h264_au(len, false), pts, false),
                1 => mux.push_audio_to(mux.audio_handles()[0], pts, &body),
                2 => mux.push_klv_to(mux.klv_handles()[0], &body, pts, 0),
                3 => mux.push_data_to(mux.data_handles()[0], &body, pts),
                _ => mux.push_subtitle_to(mux.subtitle_handles()[0], pts, &body),
            }
        };
        let (refused_at, follow_up_at) = if kind == 0 {
            (270_000, 93_600)
        } else {
            (99_000, 189_001)
        };
        let follow_up = |mux: &mut Muxer| {
            push(mux, follow_up_at, 64).unwrap();
            drain_all(mux)
        };

        let (mut refused, mut never_pushed, mut accepted) =
            (muxer_with(10), muxer_with(10), muxer_with(1_000));
        let err = push(&mut refused, refused_at, 4_000);
        assert!(
            matches!(err, Err(MuxError::BufferFull { .. })),
            "kind {kind}: {err:?}"
        );
        push(&mut accepted, refused_at, 4_000).unwrap();
        let _ = drain_all(&mut accepted);

        let expected = follow_up(&mut never_pushed);
        assert_eq!(follow_up(&mut refused), expected, "kind {kind}");
        // Compared as PCRs: the accepted push also moved a continuity
        // counter, which would make the bytes differ whatever the clock did.
        assert_ne!(
            pcr_packets(&follow_up(&mut accepted)),
            pcr_packets(&expected),
            "kind {kind}: the accepted push must show in the follow-up's PCRs, or the check above proves nothing"
        );
    }
}

// ── Property: the PCR never steps back ──────────────────────────────────────

/// Two programs: 1 = video 0x100 (PCR), audio 0x101, KLV 0x102, data 0x103;
/// 2 = video 0x200 (PCR), KLV 0x202.
fn two_program_config() -> MuxerConfig {
    let mut p1 = MuxerProgramConfigBuilder::new(1, 0x1000);
    p1.add_video(0x100, VideoCodec::H264);
    p1.add_audio(0x101, AudioCodec::Aac);
    p1.add_klv(0x102, KlvStreamType::PrivateData, true);
    p1.add_data(0x103, 0xF0, true);
    let mut p2 = MuxerProgramConfigBuilder::new(2, 0x1100);
    p2.add_video(0x200, VideoCodec::H264);
    p2.add_klv(0x202, KlvStreamType::PrivateData, true);
    let mut b = MuxerConfig::builder();
    b.add_program(p1.build()).add_program(p2.build());
    b.buffer_packets(50_000);
    b.build().unwrap()
}

#[derive(Debug, Clone)]
struct Step {
    stream: usize,
    forward: i64,
    /// A backward step of under one second instead of the forward one.
    back: Option<i64>,
    key: bool,
}

fn step_strategy() -> impl Strategy<Value = Step> {
    (
        0usize..6,
        0i64..=6_000,
        prop_oneof![9 => Just(None), 1 => (1i64..80_000).prop_map(Some)],
        any::<bool>(),
    )
        .prop_map(|(stream, forward, back, key)| Step {
            stream,
            forward,
            back,
            key,
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Whatever order the streams push in and however their timelines drift
    /// (each stream stepping forward, now and then back by under a second),
    /// each program's PCR never steps back without a discontinuity flag.
    #[test]
    fn pcr_is_monotonic_for_interleaved_pushes(
        steps in proptest::collection::vec(step_strategy(), 1..200)
    ) {
        let mut mux = Muxer::new(two_program_config()).unwrap();
        let (v, a, k, d) = (mux.video_handles(), mux.audio_handles(), mux.klv_handles(), mux.data_handles());
        let mut now = [90_000i64; 6];
        let body = [0xA5u8; 64];
        for s in &steps {
            now[s.stream] += s.forward;
            if let Some(back) = s.back {
                now[s.stream] -= back + s.forward;
            }
            let t = Pts90khz::new(now[s.stream]);
            let r = match s.stream {
                0 => mux.push_video_to(v[0], &h264(s.key), t, s.key),
                1 => mux.push_audio_to(a[0], t, &body),
                2 => mux.push_klv_to(k[0], &body, t, 0),
                3 => mux.push_data_to(d[0], &body, t),
                4 => mux.push_video_to(v[1], &h264(s.key), t, s.key),
                _ => mux.push_klv_to(k[1], &body, t, 0),
            };
            prop_assert!(r.is_ok(), "{r:?}");
        }
        let pcrs = pcr_packets(&drain_all(&mut mux));
        for pcr_pid in [0x100u16, 0x200] {
            let on_pid: Vec<_> = pcrs.iter().filter(|p| p.0 == pcr_pid).collect();
            for w in on_pid.windows(2) {
                // A step back is legal only on a packet that says so.
                prop_assert!(
                    diff33(w[1].2, w[0].2) >= 0 || w[1].1 & 0x80 != 0,
                    "PID {pcr_pid:#x}: {} -> {} unsignalled", w[0].2, w[1].2
                );
            }
        }
        prop_assert!(pcrs.iter().all(|p| p.0 == 0x100 || p.0 == 0x200));
    }
}
