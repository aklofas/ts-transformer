//! What RFC 8216 asks of a media playlist, checked on the `playlist.m3u8` a
//! files-only `MuxPublisher<HlsPublisher>` writes, version after version.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tst_core::mpegts::common::Pts90khz;
use tst_core::mpegts::mux::{KlvStreamType, MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
use tst_core::publisher::Publisher;
use tst_hls::{HlsMode, HlsPublisher, HlsPublisherBuilder};
use tst_pipeline::MuxPublisher;

const SECOND: i64 = 90_000;
/// 30 frames a second.
const FRAME: i64 = 3_000;

fn tmpdir(label: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "hls-rules-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// H.264 video and private-data KLV into a files-only publisher.
fn shell(
    dir: &Path,
    mode: HlsMode,
    segment: Duration,
    window: usize,
) -> MuxPublisher<HlsPublisher> {
    let publisher = HlsPublisherBuilder::new()
        .no_server()
        .output_dir(dir)
        .segment_duration(segment)
        .playlist_window(window)
        .mode(mode)
        .build()
        .unwrap();
    let mut program = MuxerProgramConfigBuilder::new(1, 0x1000);
    program.add_video(0x100, VideoCodec::H264);
    program.add_klv(0x101, KlvStreamType::PrivateData, true);
    let mut config = MuxerConfig::builder();
    config.add_program(program.build());
    MuxPublisher::with_config(publisher, config.build().unwrap()).unwrap()
}

/// One black 16x16 H.264 picture that a decoder accepts: AUD, SPS, PPS, IDR.
const ACCESS_UNIT: [u8; 54] = [
    0x00, 0x00, 0x00, 0x01, 0x09, 0x10, 0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x1e,
    0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xf0, 0x3c, 0x48, 0x99, 0x20,
    0x00, 0x00, 0x00, 0x01, 0x68, 0xcb, 0x83, 0xcb, 0x20, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x09,
    0xf2, 0x62, 0x80, 0x00, 0xa1, 0x6e,
];

fn on_disk(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("playlist.m3u8")).unwrap()
}

/// Push video from `from` to `to` (90 kHz), a keyframe every 2 s, and keep
/// every version of the playlist the pushes write.
fn push_video(
    shell: &MuxPublisher<HlsPublisher>,
    dir: &Path,
    from: i64,
    to: i64,
    versions: &mut Vec<String>,
) {
    for pts in (from..to).step_by(FRAME as usize) {
        let key = (pts - from) % (2 * SECOND) == 0;
        shell
            .push_video(&ACCESS_UNIT, Pts90khz::new(pts), key)
            .unwrap();
        if let Ok(text) = std::fs::read_to_string(dir.join("playlist.m3u8"))
            && versions.last() != Some(&text)
        {
            versions.push(text);
        }
    }
}

fn finish(shell: MuxPublisher<HlsPublisher>) {
    shell.finish().unwrap().finish().unwrap();
}

/// The value of a header tag, `None` when the playlist does not carry it.
fn tag(playlist: &str, name: &str) -> Option<u64> {
    playlist
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
        .map(|v| v.parse().unwrap())
}

/// Each segment's Media Sequence Number and Discontinuity Sequence Number
/// (RFC 8216 §6.2.1: the header's value plus the `#EXT-X-DISCONTINUITY` tags
/// before the segment's URI).
fn sequence_numbers(playlist: &str) -> Vec<(u64, u64)> {
    let mut seq = tag(playlist, "#EXT-X-MEDIA-SEQUENCE").unwrap();
    let mut discontinuity = tag(playlist, "#EXT-X-DISCONTINUITY-SEQUENCE").unwrap_or(0);
    let mut out = Vec::new();
    for line in playlist.lines() {
        if line == "#EXT-X-DISCONTINUITY" {
            discontinuity += 1;
        } else if !line.starts_with('#') {
            out.push((seq, discontinuity));
            seq += 1;
        }
    }
    out
}

/// §4.3.2.3: a changed timestamp sequence is marked, on the first segment of
/// the new one and nowhere else.
#[test]
fn an_encoder_reset_is_marked_on_the_first_segment_after_it() {
    let dir = tmpdir("reset");
    let shell = shell(&dir, HlsMode::Event, Duration::from_secs(2), 6);
    let mut versions = Vec::new();
    push_video(&shell, &dir, 20 * SECOND, 26 * SECOND, &mut versions);
    push_video(&shell, &dir, 0, 4 * SECOND, &mut versions);
    finish(shell);

    let playlist = on_disk(&dir);
    let numbers: Vec<u64> = sequence_numbers(&playlist).iter().map(|n| n.1).collect();
    assert_eq!(numbers, [0, 0, 0, 1, 1], "{playlist}");
    let lines: Vec<&str> = playlist.lines().collect();
    let mark = lines
        .iter()
        .position(|l| *l == "#EXT-X-DISCONTINUITY")
        .unwrap();
    assert!(lines[mark + 1].starts_with("#EXTINF:"), "{playlist}");
    assert_eq!(lines[mark + 2], "segment_00003.ts", "{playlist}");
    assert!(
        !playlist.contains("#EXT-X-DISCONTINUITY-SEQUENCE"),
        "an EVENT playlist removes no segment:\n{playlist}"
    );
}

/// §6.2.2: a segment keeps its Discontinuity Sequence Number in every version
/// of a LIVE playlist, whatever was removed before it; §6.2.1: the header tag
/// is there from the first version on and only counts up.
#[test]
fn a_live_segment_keeps_its_discontinuity_sequence_number_across_eviction() {
    let dir = tmpdir("live-discontinuities");
    let shell = shell(&dir, HlsMode::Live, Duration::from_secs(2), 3);
    let mut versions = Vec::new();
    push_video(&shell, &dir, 20 * SECOND, 26 * SECOND, &mut versions);
    push_video(&shell, &dir, 0, 10 * SECOND, &mut versions);
    push_video(&shell, &dir, 50 * SECOND, 62 * SECOND, &mut versions);
    finish(shell);
    versions.push(on_disk(&dir));

    let mut known = HashMap::new();
    let mut header = 0;
    for playlist in &versions {
        let value = tag(playlist, "#EXT-X-DISCONTINUITY-SEQUENCE");
        assert!(
            value >= Some(header),
            "{value:?} after {header}:\n{playlist}"
        );
        header = value.unwrap();
        // §6.2.1: only the finished playlist holds the final segment.
        assert_eq!(
            playlist.ends_with("#EXT-X-ENDLIST\n"),
            Some(playlist) == versions.last(),
            "{playlist}"
        );
        for (seq, number) in sequence_numbers(playlist) {
            assert_eq!(
                *known.entry(seq).or_insert(number),
                number,
                "segment {seq} changed its number:\n{playlist}"
            );
        }
    }
    // Two resets among fourteen segments: both marked, both evicted.
    let mut numbers: Vec<_> = known.into_iter().collect();
    numbers.sort_unstable();
    let numbers: Vec<u64> = numbers.iter().map(|n| n.1).collect();
    assert_eq!(numbers, [0, 0, 0, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2]);
    assert_eq!(header, 2, "{}", versions.last().unwrap());
    assert!(versions.len() >= 14, "{} versions", versions.len());
}

/// §4.3.3.1: every `#EXTINF` rounds to at most the target. A producer that
/// stalls for longer than the stall guard and resumes with KLV, not with
/// video, has the next video access unit close the segment at its media time.
#[test]
fn a_stall_that_ends_with_klv_keeps_every_extinf_within_the_target() {
    let dir = tmpdir("stall");
    let shell = shell(&dir, HlsMode::Event, Duration::from_secs(1), 6);
    let klv = [
        0x06u8, 0x0E, 0x2B, 0x34, 0x02, 0x0B, 0x01, 0x01, 0x0E, 0x01, 0x03, 0x01, 0x01, 0x00, 0x00,
        0x00, 0x01, 0x00,
    ];
    let mut versions = Vec::new();
    push_video(&shell, &dir, 0, SECOND, &mut versions);
    // Real time: the guard, twice the segment duration, runs on the clock.
    std::thread::sleep(Duration::from_millis(2_300));
    shell.push_klv(&klv, Pts90khz::new(3 * SECOND), 0).unwrap();
    push_video(&shell, &dir, 3 * SECOND, 4 * SECOND, &mut versions);
    let publisher = shell.finish().unwrap();
    let stalls = publisher.hls_stats().forced_cuts;
    publisher.finish().unwrap();

    let playlist = on_disk(&dir);
    let extinf: Vec<&str> = playlist
        .lines()
        .filter_map(|l| l.strip_prefix("#EXTINF:"))
        .collect();
    assert_eq!(extinf, ["1.000,", "0.967,"], "{playlist}");
    assert_eq!(tag(&playlist, "#EXT-X-TARGETDURATION"), Some(1));
    assert_eq!(stalls, 1, "the stall is counted once");
}

/// How many video access units ffmpeg reads off `playlist`, from its oldest
/// segment. An unfinished playlist is given up on after two reloads that bring
/// nothing new.
fn units_read_by_ffmpeg(playlist: &Path) -> usize {
    let mut child = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-live_start_index", "0"])
        .args(["-m3u8_hold_counters", "2", "-i"])
        .arg(playlist)
        // One line of text per packet on stdout.
        .args(["-map", "0:v", "-c", "copy", "-f", "framecrc", "-"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut stdout, &mut text).unwrap();
        text
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("ffmpeg still reads {playlist:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "ffmpeg: {status}");
    let text = reader.join().unwrap();
    text.lines().filter(|l| !l.starts_with('#')).count()
}

/// A player that is not ours reads a LIVE playlist with a restarted timeline to
/// its end, before the stream is finished and after.
#[test]
fn ffmpeg_reads_a_live_playlist_across_a_discontinuity() {
    if std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_err()
    {
        eprintln!("ffmpeg not on PATH: skipped");
        return;
    }
    let dir = tmpdir("ffmpeg");
    let shell = shell(&dir, HlsMode::Live, Duration::from_secs(2), 6);
    let mut versions = Vec::new();
    push_video(&shell, &dir, 20 * SECOND, 24 * SECOND, &mut versions);
    push_video(&shell, &dir, 0, 4 * SECOND, &mut versions);
    // The last segment is still open: three are listed, 60 units each.
    let playlist = dir.join("playlist.m3u8");
    let text = on_disk(&dir);
    assert!(text.contains("#EXT-X-DISCONTINUITY\n"), "{text}");
    assert_eq!(units_read_by_ffmpeg(&playlist), 180, "{text}");

    finish(shell);
    assert_eq!(units_read_by_ffmpeg(&playlist), 240, "{}", on_disk(&dir));
}
