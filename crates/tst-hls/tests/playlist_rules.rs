//! What RFC 8216 asks of a media playlist, checked on the `playlist.m3u8` a
//! files-only `MuxPublisher<HlsPublisher>` writes, version after version.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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

/// A source that plays the same two seconds again and again under a 4 s
/// target restarts after each segment's start: every lap is published as a
/// segment of its own, marked from the second on.
#[test]
fn a_source_that_repeats_a_timeline_shorter_than_the_target_is_published_lap_by_lap() {
    let dir = tmpdir("laps");
    let shell = shell(&dir, HlsMode::Event, Duration::from_secs(4), 6);
    let mut versions = Vec::new();
    for _ in 0..3 {
        push_video(&shell, &dir, 0, 2 * SECOND, &mut versions);
    }
    assert_eq!(
        sequence_numbers(&on_disk(&dir)),
        [(0, 0), (1, 1)],
        "before the end:\n{}",
        on_disk(&dir)
    );
    finish(shell);

    let playlist = on_disk(&dir);
    assert_eq!(
        sequence_numbers(&playlist),
        [(0, 0), (1, 1), (2, 2)],
        "{playlist}"
    );
    assert!(extinf(&playlist).iter().all(|d| *d < 2.0), "{playlist}");
}

/// §4.3.2.3 behind a cut of the caller's: the timeline that restarts after
/// it is marked on the segment the cut began.
#[test]
fn an_encoder_reset_behind_a_callers_cut_is_marked() {
    let dir = tmpdir("reset-behind-cut");
    let shell = shell(&dir, HlsMode::Event, Duration::from_secs(4), 6);
    let mut versions = Vec::new();
    push_video(&shell, &dir, 120 * SECOND, 122 * SECOND, &mut versions);
    shell.cut_segment().unwrap();
    push_video(&shell, &dir, 0, 2 * SECOND, &mut versions);
    finish(shell);

    let playlist = on_disk(&dir);
    assert_eq!(sequence_numbers(&playlist), [(0, 0), (1, 1)], "{playlist}");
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

/// A cut whose playlist cannot be written has closed its segment all the
/// same: the segment after it is listed with its own length, not with the
/// media time of the one before it as well.
#[test]
fn the_segment_after_a_failed_playlist_write_is_listed_with_its_own_length() {
    let dir = tmpdir("failed-write-length");
    let shell = shell(&dir, HlsMode::Event, Duration::from_secs(4), 6);
    let video = |pts: i64| {
        shell
            .push_video(&ACCESS_UNIT, Pts90khz::new(pts), pts == 0)
            .unwrap();
    };
    (0..=30).for_each(|frame| video(frame * FRAME));
    let in_the_way = dir.join("playlist.m3u8.tmp");
    std::fs::create_dir(&in_the_way).unwrap();
    shell.cut_segment().unwrap_err();
    std::fs::remove_dir(&in_the_way).unwrap();
    (31..=43).for_each(|frame| video(frame * FRAME));
    shell.cut_segment().unwrap();

    let playlist = on_disk(&dir);
    assert_eq!(extinf(&playlist), [1.0, 0.4], "{playlist}");
    finish(shell);
}

/// The `#EXTINF` values, each checked to round to at most the target
/// (§4.3.3.1).
fn extinf(playlist: &str) -> Vec<f64> {
    let target = tag(playlist, "#EXT-X-TARGETDURATION").unwrap();
    playlist
        .lines()
        .filter_map(|l| l.strip_prefix("#EXTINF:"))
        .map(|v| v.trim_end_matches(',').parse().unwrap())
        .inspect(|d: &f64| assert!(d.round() <= target as f64, "{playlist}"))
        .collect()
}

const KLV: [u8; 18] = [
    0x06, 0x0E, 0x2B, 0x34, 0x02, 0x0B, 0x01, 0x01, 0x0E, 0x01, 0x03, 0x01, 0x01, 0x00, 0x00, 0x00,
    0x01, 0x00,
];

const KLV_EVERY: Duration = Duration::from_millis(50);

/// Video stops while KLV goes on at 20 Hz in real time, for as long as the
/// clock needs for three cuts, then returns: the playlist gains a segment about
/// every target, and no segment holds more KLV than one target brings.
#[test]
fn the_playlist_goes_on_while_only_klv_arrives() {
    let dir = tmpdir("klv-only");
    let shell = shell(&dir, HlsMode::Live, Duration::from_secs(1), 6);
    let mut versions = Vec::new();
    push_video(&shell, &dir, 0, SECOND, &mut versions);
    let start = Instant::now();
    let mut pts = SECOND;
    // Every new version is one cut on the clock; when each was seen.
    let (mut klv_only, mut cut_at) = (Vec::new(), Vec::new());
    while klv_only.len() < 3 {
        assert!(start.elapsed() < Duration::from_secs(60), "{klv_only:?}");
        std::thread::sleep(KLV_EVERY);
        pts = SECOND + (start.elapsed().as_millis() as i64) * 90;
        shell.push_klv(&KLV, Pts90khz::new(pts), 0).unwrap();
        if let Ok(text) = std::fs::read_to_string(dir.join("playlist.m3u8"))
            && klv_only.last() != Some(&text)
        {
            klv_only.push(text);
            cut_at.push(Instant::now());
        }
    }
    versions.append(&mut klv_only);
    // Not a keyframe first: the segment starts there all the same.
    shell
        .push_video(&ACCESS_UNIT, Pts90khz::new(pts + FRAME), false)
        .unwrap();
    let back = pts + 2 * FRAME;
    push_video(&shell, &dir, back, back + 2 * SECOND, &mut versions);
    let publisher = shell.finish().unwrap();
    let forced = publisher.hls_stats().forced_cuts;
    publisher.finish().unwrap();
    versions.push(on_disk(&dir));

    let mut numbers = HashMap::new();
    for playlist in &versions {
        extinf(playlist);
        for (seq, discontinuity) in sequence_numbers(playlist) {
            assert_eq!(
                *numbers.entry(seq).or_insert(discontinuity),
                discontinuity,
                "segment {seq} changed its number: {playlist}"
            );
        }
    }
    let last = versions.last().unwrap();
    assert!(forced >= 3, "one cut per target without video: {last}");
    // The access unit that ended the pause opened a segment of its own.
    let unmarked = numbers.values().filter(|d| **d == 0).count() as u64;
    assert_eq!(unmarked, forced + 1, "{last}");

    // Every KLV push is one packet and at most a table refresh (two packets)
    // comes with it. A sleep is never short, so the time a segment was open
    // bounds its pushes, and one target of time bounds them too.
    for (seq, cuts) in (1..).zip(cut_at.windows(2)) {
        let open_for = (cuts[1] - cuts[0]).min(Duration::from_millis(1_500));
        let pushes = open_for.as_millis() as u64 / KLV_EVERY.as_millis() as u64 + 2;
        let size = std::fs::metadata(dir.join(format!("segment_{seq:05}.ts")))
            .unwrap()
            .len();
        assert!(size <= 188 * 3 * pushes, "segment {seq}: {size} bytes");
    }
    if ffmpeg_missing() {
        return;
    }
    let units = units_read_by_ffmpeg(&dir.join("playlist.m3u8"));
    let listed_video = if last.contains("segment_00000.ts") {
        91
    } else {
        61
    };
    assert_eq!(units, listed_video, "{last}");
}

/// Metadata without video, cut once by the caller: the segments after that cut
/// are listed with the time they were open, like those of an uncut stream.
#[test]
fn a_callers_cut_without_video_leaves_the_listed_lengths_true() {
    let dir = tmpdir("caller-cut");
    let shell = shell(&dir, HlsMode::Event, Duration::from_secs(1), 6);
    let start = Instant::now();
    let push = || {
        let before = Instant::now();
        let pts = Pts90khz::from_millis(start.elapsed().as_millis() as i64);
        shell.push_klv(&KLV, pts, 0).unwrap();
        (before, Instant::now())
    };
    push();
    shell.cut_segment().unwrap();
    // The pushes since the open segment's first, that one included.
    let mut pushes = vec![push()];
    let mut closed = 0;
    while closed < 3 {
        assert!(start.elapsed() < Duration::from_secs(60), "no cut comes");
        std::thread::sleep(Duration::from_millis(50));
        pushes.push(push());
        let playlist = on_disk(&dir);
        let lengths = extinf(&playlist);
        if lengths.len() == closed + 1 {
            continue;
        }
        let (first, last) = (pushes[0], pushes[pushes.len() - 1]);
        let previous = pushes[pushes.len() - 2];
        let (least, most) = apart(first, last);
        let listed = lengths[closed + 1];
        // Held only when one sleep ran far past what the clock can expect.
        let late = apart(previous, last).1 > Duration::from_millis(400) && listed == 1.0;
        assert!(
            is_within(listed, least, most) || late,
            "segment {} lists {listed} s, open for {least:?} to {most:?}: {playlist}",
            closed + 1
        );
        closed += 1;
        pushes = vec![last];
    }
    let publisher = shell.finish().unwrap();
    assert_eq!(publisher.hls_stats().forced_cuts, 0);
    publisher.finish().unwrap();
}

/// The shortest and the longest time from one push to another can be, each
/// push given as the moments before and after it.
fn apart(a: (Instant, Instant), b: (Instant, Instant)) -> (Duration, Duration) {
    (b.0 - a.1, b.1 - a.0)
}

/// `listed` is written in milliseconds.
fn is_within(listed: f64, least: Duration, most: Duration) -> bool {
    (least.as_secs_f64() - 0.001..=most.as_secs_f64() + 0.001).contains(&listed)
}

/// KLV every 2.5 s under a 4 s target, no video ever, beside a raw relay
/// pushed at the same moments: each muxed segment is cut before the next push
/// would overrun the target and lists the time between the two pushes; the
/// relay's is cut at the first push past the segment duration, and held.
///
/// A sleep may overshoot by a lot on a busy machine, so every length is judged
/// against the time measured around the pushes.
#[test]
fn metadata_that_never_has_video_lists_true_lengths() {
    let target = Duration::from_secs(4);
    let (dir, relay_dir) = (tmpdir("never-video"), tmpdir("relay"));
    let shell = shell(&dir, HlsMode::Event, target, 6);
    let mut relay = HlsPublisherBuilder::new()
        .no_server()
        .output_dir(&relay_dir)
        .segment_duration(target)
        .mode(HlsMode::Event)
        .build()
        .unwrap();
    // The moments before and after each push.
    let (mut muxed_at, mut relayed_at) = (Vec::new(), Vec::new());
    for i in 0..3 {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(2500));
        }
        let before = Instant::now();
        shell
            .push_klv(&KLV, Pts90khz::new(i * SECOND * 5 / 2), 0)
            .unwrap();
        let between = Instant::now();
        relay.push_ts(&[0x47; 188]).unwrap();
        muxed_at.push((before, between));
        relayed_at.push((between, Instant::now()));
    }
    finish(shell);
    relay.finish().unwrap();

    let (muxed, relayed) = (on_disk(&dir), on_disk(&relay_dir));
    let lengths = extinf(&muxed);
    assert_eq!(lengths.len(), 3, "{muxed}");
    for (i, listed) in lengths[..2].iter().enumerate() {
        let (least, most) = apart(muxed_at[i], muxed_at[i + 1]);
        let exact = is_within(*listed, least, most);
        let held = most >= Duration::from_millis(4499) && *listed == 4.0;
        assert!(
            exact || held,
            "segment {i} lists {listed} s, the pushes were {least:?} to {most:?} apart: {muxed}"
        );
    }
    let lengths = extinf(&relayed);
    let (_, most) = apart(relayed_at[0], relayed_at[1]);
    if most < target {
        assert_eq!(
            (lengths.len(), lengths[0]),
            (2, 4.0),
            "the second push came at most {most:?} after the first: {relayed}"
        );
    } else {
        eprintln!("relay not judged: the second push came {most:?} after the first");
    }
}

/// A raw publisher whose caller states each segment's duration.
#[test]
fn a_callers_duration_above_the_target_is_held_in_every_mode() {
    for mode in [HlsMode::Live, HlsMode::Event, HlsMode::Vod] {
        let dir = tmpdir("held");
        let mut p = HlsPublisherBuilder::new()
            .no_server()
            .output_dir(&dir)
            .segment_duration(Duration::from_secs(2))
            .mode(mode)
            .build()
            .unwrap();
        for ms in [2000, 2499, 2500, 60_000] {
            p.push_ts(&[0x47; 188]).unwrap();
            p.cut_segment_with_duration(Duration::from_millis(ms))
                .unwrap();
        }
        assert_eq!(p.hls_stats().held_durations, 2, "{mode:?}");
        p.finish().unwrap();
        assert_eq!(extinf(&on_disk(&dir)), [2.0, 2.499, 2.0, 2.0], "{mode:?}");
    }
}

/// The shell learns nothing of the setting: the publisher warns when the first
/// access unit shows that there is video, and names the setting, not the
/// output directory.
#[tracing_test::traced_test]
#[test]
fn a_maximum_segment_duration_on_a_stream_with_video_is_warned_of_once() {
    let dir = tmpdir("unused-maximum");
    let publisher = HlsPublisherBuilder::new()
        .no_server()
        .output_dir(&dir)
        .segment_duration(Duration::from_secs(2))
        .max_segment_duration(Duration::from_secs(3))
        .build()
        .unwrap();
    let mut program = MuxerProgramConfigBuilder::new(1, 0x1000);
    program.add_video(0x100, VideoCodec::H264);
    program.add_klv(0x101, KlvStreamType::PrivateData, true);
    let mut config = MuxerConfig::builder();
    config.add_program(program.build());
    let shell = MuxPublisher::with_config(publisher, config.build().unwrap()).unwrap();
    shell.push_klv(&KLV, Pts90khz::new(0), 0).unwrap();
    assert!(!logs_contain("max_segment_duration"), "no video yet");
    push_video(&shell, &dir, 0, 3 * SECOND, &mut Vec::new());
    finish(shell);
    logs_assert(|lines: &[&str]| {
        let warned: Vec<_> = lines
            .iter()
            .filter(|l| l.contains(" WARN ") && l.contains("max_segment_duration"))
            .collect();
        match warned[..] {
            [line] if !line.contains(dir.to_str().unwrap()) => Ok(()),
            _ => Err(format!("{warned:?}")),
        }
    });
}

/// A producer stalls for longer than the target and resumes with KLV, not with
/// video: the pause is not listed as media past the target.
#[test]
fn a_stall_that_ends_with_klv_keeps_every_extinf_within_the_target() {
    let dir = tmpdir("stall");
    let shell = shell(&dir, HlsMode::Event, Duration::from_secs(1), 6);

    let mut versions = Vec::new();
    push_video(&shell, &dir, 0, SECOND, &mut versions);
    std::thread::sleep(Duration::from_millis(2_300));
    shell.push_klv(&KLV, Pts90khz::new(3 * SECOND), 0).unwrap();
    push_video(&shell, &dir, 3 * SECOND, 4 * SECOND, &mut versions);
    let publisher = shell.finish().unwrap();
    let forced = publisher.hls_stats().forced_cuts;
    publisher.finish().unwrap();

    // The video, then the KLV alone for the moment until video returned.
    let playlist = on_disk(&dir);
    let extinf = extinf(&playlist);
    assert_eq!(extinf.len(), 3, "{playlist}");
    assert_eq!((extinf[0], extinf[2]), (1.0, 0.967), "{playlist}");
    assert!(extinf[1] > 0.0, "{playlist}");
    assert_eq!(forced, 1, "{playlist}");
}

fn ffmpeg_missing() -> bool {
    let missing = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_err();
    if missing {
        eprintln!("ffmpeg not on PATH: skipped");
    }
    missing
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
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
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
    if ffmpeg_missing() {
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
