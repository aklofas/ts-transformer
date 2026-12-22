//! End-to-end: MuxPublisher<HlsPublisher> writes segments and a playlist and serves them;
//! when ffmpeg is on $PATH it pulls /playlist.m3u8, must exit cleanly, and its copy must
//! hold every access unit that was pushed. Without ffmpeg that one test is skipped.

#![cfg(feature = "serve")]

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use tst_core::mpegts::common::Pts90khz;
use tst_core::mpegts::demux::{DemuxEvent, Demuxer, SamplePayload};
use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
use tst_core::publisher::Publisher;
use tst_hls::{HlsMode, HlsPublisherBuilder};
use tst_pipeline::MuxPublisher;

/// Every test here owns an HTTP server for its whole body; holding this lock
/// keeps the thread probe's before/after snapshots free of sibling servers
/// under plain `cargo test`, where tests share one process.
static SERVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn ffmpeg_available() -> bool {
    Command::new("ffmpeg").arg("-version").output().is_ok()
}

fn tmpdir(label: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "hls-e2e-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn synthetic_h264_au() -> Vec<u8> {
    let mut v = vec![0x00, 0x00, 0x00, 0x01, 0x09, 0x10];
    v.extend([0x00, 0x00, 0x00, 0x01, 0x65]);
    v.extend(std::iter::repeat_n(0xab, 200));
    v
}

/// Three GOPs of 2 s give three segments, each cut at its keyframe with the
/// duration the timestamps say, listed in order and served.
#[test]
fn hls_pipeline_event_mode_writes_three_segments_locally() {
    use std::io::{Read, Write};
    let _serial = SERVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tmpdir("event-3");
    let publisher = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(Duration::from_secs(2))
        .playlist_window(6)
        .mode(HlsMode::Event)
        .build()
        .unwrap();
    let addr = publisher.local_addr().unwrap();

    let mux_cfg = {
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x100, VideoCodec::H264);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        b.psi_interval_ms(10);
        b.build().unwrap()
    };

    let pub_shell = MuxPublisher::with_config(publisher, mux_cfg).unwrap();
    let au = synthetic_h264_au();
    for idr in [0i64, 180_000, 360_000] {
        pub_shell.push_video(&au, Pts90khz::new(idr), true).unwrap();
        pub_shell
            .push_video(&au, Pts90khz::new(idr + 60_000), false)
            .unwrap();
    }

    let publisher = pub_shell.finish().unwrap();
    let server = publisher.finish_serving().unwrap();

    let pl = std::fs::read_to_string(dir.join("playlist.m3u8")).unwrap();
    let segments: Vec<&str> = pl
        .lines()
        .filter(|l| l.starts_with("#EXTINF:") || !l.starts_with('#'))
        .collect();
    assert_eq!(
        segments,
        [
            "#EXTINF:2.000,",
            "segment_00000.ts",
            "#EXTINF:2.000,",
            "segment_00001.ts",
            // The last one ends at its last frame: 60 000 ticks.
            "#EXTINF:0.667,",
            "segment_00002.ts",
        ],
        "{pl}"
    );
    assert!(pl.contains("#EXT-X-PLAYLIST-TYPE:EVENT\n"), "{pl}");
    assert!(pl.contains("#EXT-X-ENDLIST"), "{pl}");
    for name in segments.iter().filter(|l| !l.starts_with('#')) {
        let mut c = std::net::TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            c,
            "GET /{name} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut resp = Vec::new();
        c.read_to_end(&mut resp).unwrap();
        assert!(resp.starts_with(b"HTTP/1.1 200 "), "{name}");
        let body = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        // Sync byte, then PID 0: each segment opens with its own PAT.
        assert_eq!(resp[body], 0x47, "{name}");
        assert_eq!((resp[body + 1] & 0x1f, resp[body + 2]), (0, 0), "{name}");
    }
    server.shutdown();
}

#[test]
fn hls_extinf_is_media_derived_and_target_is_immutable() {
    let _serial = SERVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tmpdir("media-extinf");
    let publisher = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(Duration::from_secs(4)) // configured target → ceil(4) = 4
        .playlist_window(6)
        .mode(HlsMode::Event)
        .build()
        .unwrap();

    let mux_cfg = {
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x100, VideoCodec::H264);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        b.psi_interval_ms(10);
        b.build().unwrap()
    };

    let pub_shell = MuxPublisher::with_config(publisher, mux_cfg).unwrap();
    let au = synthetic_h264_au();
    // 2 s GOPs (IDR every 180000 ticks, P frames 60000 ticks apart) under a
    // 4 s target. A segment closes on the first keyframe at or after 4 s of
    // media time, so each holds two GOPs:
    //   IDR@0:       stream head — opens seg0 at start 0, NO cut.
    //   IDR@180000:  span 2 s < 4 s — no cut, seg0 continues.
    //   IDR@360000:  span 4 s — cut seg0 = 360000 ticks = 4.000 s; opens seg1.
    //   IDR@540000:  span 2 s — no cut.
    //   IDR@720000:  span 4 s — cut seg1 = 4.000 s; opens seg2.
    //   seg2 (IDR@720000 + two P) is still open when the playlist renders.
    for idr in (0..=4).map(|g| g * 180_000i64) {
        pub_shell.push_video(&au, Pts90khz::new(idr), true).unwrap();
        pub_shell
            .push_video(&au, Pts90khz::new(idr + 60_000), false)
            .unwrap();
        pub_shell
            .push_video(&au, Pts90khz::new(idr + 120_000), false)
            .unwrap();
    }

    let _ = pub_shell.publisher_stats(); // touch stats path

    let publisher = pub_shell.finish().unwrap();
    let rendered = publisher.render_playlist(true);
    publisher.finish().unwrap();

    // Target duration is the immutable ceiling (4 s), not the actual segment
    // duration; it must not change across reloads.
    assert!(
        rendered.contains("#EXT-X-TARGETDURATION:4"),
        "playlist:\n{rendered}"
    );
    // Every #EXTINF, rounded to the nearest integer, is at most
    // #EXT-X-TARGETDURATION (RFC 8216 §4.3.3.1).
    let target: f64 = rendered
        .lines()
        .find_map(|l| l.strip_prefix("#EXT-X-TARGETDURATION:"))
        .expect("TARGETDURATION")
        .parse()
        .unwrap();
    let extinfs: Vec<f64> = rendered
        .lines()
        .filter_map(|l| l.strip_prefix("#EXTINF:"))
        .map(|v| v.trim_end_matches(',').parse().unwrap())
        .collect();
    // Two cut segments plus the one `finish` closes (IDR@720000 + two P
    // frames = 120000 ticks).
    assert_eq!(extinfs.len(), 3, "playlist:\n{rendered}");
    for d in &extinfs {
        assert!(
            d.round() <= target,
            "EXTINF {d} > target {target}:\n{rendered}"
        );
    }
    // The two closed segments carry a media-derived EXTINF of 4.000 s (two
    // 2 s GOPs each, keyframe to keyframe). A wall-clock EXTINF would read
    // ~0.000 for fast ingestion, and a cut on every keyframe 2.000.
    assert_eq!(
        rendered.matches("#EXTINF:4.000,").count(),
        2,
        "expected two media-derived 4.000 s EXTINFs, got:\n{rendered}"
    );
}

#[test]
fn the_last_segment_duration_is_media_time() {
    let _serial = SERVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tmpdir("last-extinf");
    let publisher = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(Duration::from_secs(4))
        .playlist_window(6)
        .mode(HlsMode::Event)
        .build()
        .unwrap();
    let mux_cfg = {
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x100, VideoCodec::H264);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        b.psi_interval_ms(10);
        b.build().unwrap()
    };
    let pub_shell = MuxPublisher::with_config(publisher, mux_cfg).unwrap();
    let au = synthetic_h264_au();
    // IDR@0, IDR@4 s (cuts a 4 s segment), then frames up to 7 s pushed
    // instantly: the open segment spans 3 s of media time.
    pub_shell.push_video(&au, Pts90khz::new(0), true).unwrap();
    pub_shell
        .push_video(&au, Pts90khz::new(360_000), true)
        .unwrap();
    for t in [450_000i64, 540_000, 630_000] {
        pub_shell.push_video(&au, Pts90khz::new(t), false).unwrap();
    }
    let publisher = pub_shell.finish().unwrap();
    publisher.finish().unwrap();

    let playlist = std::fs::read_to_string(dir.join("playlist.m3u8")).unwrap();
    let last = playlist
        .lines()
        .rev()
        .find(|l| l.starts_with("#EXTINF:"))
        .expect("EXTINF");
    assert_eq!(last, "#EXTINF:3.000,", "playlist:\n{playlist}");
}

#[test]
fn hls_pipeline_via_ffmpeg_validates_playlist() {
    let _serial = SERVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !ffmpeg_available() {
        eprintln!("ffmpeg not on PATH — skipping HLS e2e validation");
        return;
    }

    let dir = tmpdir("ffmpeg");
    let publisher = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .segment_duration(Duration::from_secs(10))
        .playlist_window(6)
        .mode(HlsMode::Event)
        .build()
        .unwrap();
    let addr = publisher.local_addr().unwrap();

    let mux_cfg = {
        let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
        prog.add_video(0x100, VideoCodec::H264);
        let mut b = MuxerConfig::builder();
        b.add_program(prog.build());
        b.psi_interval_ms(10);
        b.build().unwrap()
    };

    let pub_shell = MuxPublisher::with_config(publisher, mux_cfg).unwrap();
    let au = synthetic_h264_au();
    for i in 0i64..3 {
        let pts = Pts90khz::new(i * 9001);
        pub_shell.push_video(&au, pts, true).unwrap();
    }

    // Finish the stream BEFORE pointing ffmpeg at it, keeping the server up
    // via finish_serving(): on an un-ended playlist ffmpeg polls for more
    // segments and never exits.
    let publisher = pub_shell.finish().unwrap();
    let server = publisher.finish_serving().unwrap();

    let url = format!("http://{addr}/playlist.m3u8");
    let copy = dir.join("ffmpeg_out.ts");
    let log = dir.join("ffmpeg.log");
    let mut child = Command::new("ffmpeg")
        .args(["-nostdin", "-y", "-i", &url, "-c", "copy", "-f", "mpegts"])
        .arg(&copy)
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .expect("ffmpeg failed to spawn");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(
        status.is_some_and(|s| s.success()),
        "ffmpeg ended with {status:?} (None: killed at the deadline):\n{log}"
    );

    let mut demux = Demuxer::new();
    demux.feed(&std::fs::read(&copy).unwrap()).unwrap();
    demux.flush();
    let slice = [0xab; 200];
    let mut units = 0;
    while let Some(event) = demux.next_event() {
        if let DemuxEvent::Sample {
            payload: SamplePayload::Video { raw, .. },
            ..
        } = event
        {
            assert!(
                raw.windows(200).any(|w| w == slice),
                "a unit lost its slice"
            );
            units += 1;
        }
    }
    assert_eq!(units, 3, "ffmpeg's copy holds every unit pushed:\n{log}");

    server.shutdown();
}

/// The HTTP server adds exactly one OS thread, named `tst-hls`, and removes
/// it on `shutdown()`. The probe reads `/proc`, so it only runs where
/// `/proc/self/task` exists.
#[test]
fn http_server_runs_on_one_thread_named_tst_hls() {
    let _serial = SERVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !std::path::Path::new("/proc/self/task").is_dir() {
        eprintln!("skipped: /proc/self/task is not available on this platform");
        return;
    }
    fn thread_names() -> Vec<String> {
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|t| std::fs::read_to_string(t.unwrap().path().join("comm")).ok())
            .map(|c| c.trim_end().to_owned())
            .collect()
    }
    fn count(names: &[String], name: &str) -> usize {
        names.iter().filter(|n| *n == name).count()
    }
    let before = thread_names();

    let dir = tmpdir("thread-name");
    let mut publisher = HlsPublisherBuilder::new()
        .bind("127.0.0.1:0".parse().unwrap())
        .output_dir(&dir)
        .mode(HlsMode::Vod)
        .build()
        .unwrap();
    let addr = publisher.local_addr().unwrap();
    // A connection exercises the accept loop before the threads are counted.
    drop(std::net::TcpStream::connect(addr).unwrap());
    let during = thread_names();
    assert_eq!(
        count(&during, "tst-hls"),
        count(&before, "tst-hls") + 1,
        "before: {before:?} during: {during:?}"
    );
    assert_eq!(count(&during, "tst-hls-rt"), count(&before, "tst-hls-rt"));

    publisher.push_ts(&[0x47u8; 376]).unwrap();
    publisher.cut_segment().unwrap();
    publisher.finish_serving().unwrap().shutdown();
    // `shutdown()` joins the thread, but the kernel wakes the joiner a moment
    // before it removes the task's `/proc` entry (seen on linux-aarch64), so
    // the count is allowed a bounded settle, never a fixed sleep.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut after = thread_names();
    while count(&after, "tst-hls") != count(&before, "tst-hls")
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
        after = thread_names();
    }
    assert_eq!(
        count(&after, "tst-hls"),
        count(&before, "tst-hls"),
        "after: {after:?}"
    );
}

#[test]
fn no_server_builds_without_binding_and_finishes_to_files() {
    // Neither publisher binds, so the shared (default-port) address is never contended.
    let bind: std::net::SocketAddr = "127.0.0.1:8080".parse().unwrap();
    let dir_a = tmpdir("no-server-a");
    let dir_b = tmpdir("no-server-b");
    let build = |dir: &PathBuf| {
        HlsPublisherBuilder::new()
            .bind(bind)
            .no_server()
            .output_dir(dir)
            .mode(HlsMode::Event)
            .build()
            .unwrap()
    };
    let mut a = build(&dir_a);
    let b = build(&dir_b);
    assert!(a.local_addr().is_none());
    assert!(b.local_addr().is_none());

    a.push_ts(&[0x47u8; 376]).unwrap();
    a.cut_segment().unwrap();
    a.finish().unwrap();
    b.finish().unwrap();

    let playlist = std::fs::read_to_string(dir_a.join("playlist.m3u8")).unwrap();
    assert!(playlist.contains("#EXT-X-ENDLIST"), "playlist:\n{playlist}");
}

#[test]
fn finish_serving_is_refused_without_a_server() {
    let dir = tmpdir("no-server-refused");
    let mut publisher = HlsPublisherBuilder::new()
        .no_server()
        .output_dir(&dir)
        .mode(HlsMode::Event)
        .build()
        .unwrap();
    publisher.push_ts(&[0x47u8; 376]).unwrap();
    publisher.cut_segment().unwrap();
    let err = publisher.finish_serving().err().expect("refused");
    assert!(
        matches!(err, tst_hls::HlsError::InvalidConfig(_)),
        "got {err:?}"
    );
    // The terminal playlist is written before the refusal.
    let playlist = std::fs::read_to_string(dir.join("playlist.m3u8")).unwrap();
    assert!(playlist.contains("#EXT-X-ENDLIST"), "playlist:\n{playlist}");
}

#[test]
fn an_empty_push_ts_adds_no_segment_to_the_playlist() {
    let dir = tmpdir("empty-push");
    let mut publisher = HlsPublisherBuilder::new()
        .no_server()
        .output_dir(&dir)
        .mode(HlsMode::Event)
        .build()
        .unwrap();
    publisher.push_ts(&[]).unwrap();
    publisher.finish().unwrap();
    let playlist = std::fs::read_to_string(dir.join("playlist.m3u8")).unwrap();
    assert!(!playlist.contains("#EXTINF"), "playlist:\n{playlist}");
    assert!(!dir.join("segment_00000.ts").exists());
}
