//! `send` subcommand: build a live transport from a URL, then push one
//! profile's synthetic MPEG-TS/KLV traffic through a [`MuxSender`],
//! paced to real (wall-clock) time.
//!
//! Unlike `gen::run` (this crate's OFFLINE producer — every event for
//! the whole window is computed and written with no sleeps, as fast as
//! the muxer/file allow), this is the LIVE producer: the same
//! per-profile event schedule (see `gen.rs`'s doc comment for the
//! shared shape), but each push waits until its target PTS offset has
//! actually elapsed on the wall clock before firing — matching how a
//! real sender paces traffic to the stream's own clock.

use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tst_core::codec::misp_time::MispTimestamp;
use tst_core::mpegts::common::Pts90khz;
use tst_core::transport::{BrokenCause, Transport, TransportError};
use tst_core::url::redact_url;
use tst_pipeline::{
    ManagedStatsHandle, ManagedTransport, MuxSender, OverflowPolicy, ReconnectMode, ReconnectPolicy,
};

use crate::cli::write_json;
use crate::corrupt::{CorruptConfig, Corrupter};
use crate::fixtures::{self, AuSizeMode, KlvSet};
use crate::mux_setup;
use crate::profiles::{KlvMode, Profile, VideoCodec};
use crate::report_types::{CellMetrics, ManagedSendStats};
use crate::schedule::{self, Event, PTS_HZ};
use crate::transport::{self, Teeing};
use crate::verify;

/// Build a transport from `url` for profile `p` and push `seconds` of
/// its synthetic traffic through it, paced to real time. Returns the
/// sent-side ground truth as a [`CellMetrics`] (video/KLV/audio counts,
/// `klv_set_sha256` over the records actually pushed, and
/// `bytes`/`stream_sha256` from the exact TS bytes handed to the
/// transport). Writes the same metrics as JSON to `json_out` (or
/// stdout for `"-"`) when given.
///
/// `no_klv_digest` skips accumulating the per-record digest list this
/// function would otherwise need to compute `klv_set_sha256` —
/// `CellMetrics::klv_set_sha256` comes back `None` instead. See that
/// field's own doc comment for why a multi-day soak run needs this.
///
/// `au_sizes` picks the video AU size regime — `Compact` (the
/// original tiny fixtures every interop-matrix cell uses) or
/// `Realistic { scale }` (GOP-structured multi-KB AUs, the soak's
/// true-bandwidth mode × `scale`); see [`AuSizeMode`].
///
/// `klv`/`klv_seed` pick the ST 0601 record factory — see `gen::run`'s
/// doc comment; `Compact` is the default and keeps every interop-matrix
/// cell's bytes exactly as they were.
///
/// `corrupt` turns on the seeded corruption tap (`crate::corrupt`),
/// writing its JSONL evidence log to the given path — see
/// [`send_over_transport`] for where the tap sits in the stack and why.
#[allow(clippy::too_many_arguments)]
pub fn run(
    p: &Profile,
    url: &str,
    seconds: f64,
    json_out: Option<&str>,
    no_klv_digest: bool,
    au_sizes: AuSizeMode,
    klv: KlvSet,
    klv_seed: u64,
    corrupt: Option<(CorruptConfig, PathBuf)>,
) -> Result<CellMetrics, String> {
    let transport = transport::make_send(url)?;
    let metrics = send_over_transport(
        p,
        transport,
        seconds,
        no_klv_digest,
        au_sizes,
        klv,
        klv_seed,
        corrupt,
        None,
    )?;
    if let Some(target) = json_out {
        write_json(target, &metrics)?;
    }
    Ok(metrics)
}

/// How [`run_push`] starts its publish.
#[derive(Debug, Clone, Copy, Default)]
pub struct PushStart {
    /// How long a refused connect is retried: see
    /// [`transport::rtsp_push_connect`].
    pub refused_for: Duration,
    /// Quiet time between the server's answer to RECORD and the first
    /// packet. A relay such as mediamtx only lets a reader attach once the
    /// publisher is recording, and forwards only what arrives after that,
    /// so a reader that must see the stream from its first packet attaches
    /// in this window (the `send: RTSP push recording` line on stderr marks
    /// its start). Keep it under the server's idle timeout (mediamtx closes
    /// a publisher that sends nothing for 10 s).
    pub start_delay: Duration,
    /// Time the session stays open after the last packet, before
    /// TEARDOWN (see [`transport::RtspPushClose`]): a relay's reader then
    /// has the tail before the relay ends it. Under the server's idle
    /// timeout too.
    pub hold: Duration,
}

/// [`run`] for an `rtsp://` / `rtsps://` server that takes a publish:
/// connect, ANNOUNCE an MPEG-TS stream, SETUP and RECORD, then push the
/// profile's traffic over the TCP-interleaved session (the `send`
/// subcommand's `--push`). Plain `send` treats those schemes as a serve
/// (bind) instead.
///
/// Fails unless the push's `close` reports a finished push
/// ([`transport::push_close_finished`]): TEARDOWN accepted, or refused with
/// a status after every frame was written.
#[allow(clippy::too_many_arguments)]
pub fn run_push(
    p: &Profile,
    url: &str,
    seconds: f64,
    json_out: Option<&str>,
    no_klv_digest: bool,
    au_sizes: AuSizeMode,
    klv: KlvSet,
    klv_seed: u64,
    corrupt: Option<(CorruptConfig, PathBuf)>,
    start: PushStart,
) -> Result<CellMetrics, String> {
    let push =
        transport::rtsp_push_connect(url, &tst_rtp::PushDescription::Mp2t, start.refused_for)?;
    eprintln!("{}", transport::recording_line("send", url));
    thread::sleep(start.start_delay);
    let outcome = transport::PushCloseSlot::default();
    let transport = Box::new(transport::RtspPushClose::new(
        push,
        outcome.clone(),
        start.hold,
    ));
    let metrics = send_over_transport(
        p,
        transport,
        seconds,
        no_klv_digest,
        au_sizes,
        klv,
        klv_seed,
        corrupt,
        None,
    )?;
    let closed = outcome.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(result) = closed else {
        return Err(format!("RTSP push to {} was never closed", redact_url(url)));
    };
    if !transport::push_close_finished(&result) {
        let why = result.err().map_or_else(String::new, |e| e.to_string());
        return Err(format!("RTSP push to {}: close: {why}", redact_url(url)));
    }
    if let Some(target) = json_out {
        write_json(target, &metrics)?;
    }
    Ok(metrics)
}

/// One progress heartbeat line (stderr → the soak/stress per-process
/// log). The six legacy counters are always present; a managed sender
/// appends its live `reconnects=` (successes) and `gap_len=` so the
/// stress harness's `queue_depth_p99` and `peer_restart_recovery`
/// verdicts can be read from the log without a new stats channel. The
/// shape is parsed by `report::stress::parse_send_heartbeats` — change
/// both together.
pub fn heartbeat_line(
    elapsed_s: u64,
    video_aus: u64,
    keyframes: u64,
    klv_records: u64,
    audio_frames: u64,
    wire_bytes: u64,
    managed: Option<&ManagedStatsHandle>,
) -> String {
    let mut line = format!(
        "send: heartbeat elapsed_s={elapsed_s} video_aus={video_aus} keyframes={keyframes} \
         klv_records={klv_records} audio_frames={audio_frames} wire_bytes={wire_bytes}"
    );
    if let Some(stats) = managed.and_then(|h| h.stats()) {
        line.push_str(&format!(
            " reconnects={} gap_len={}",
            stats.reconnect_successes, stats.gap_len
        ));
    }
    line
}

/// Core of [`run`], split out so a caller that already holds a
/// constructed transport (e.g. this crate's `tests/net_loopback.rs`) can
/// drive the same push loop without going through `--url` parsing
/// twice.
///
/// With `corrupt` set, the stack is
/// `MuxSender -> Corrupter -> Teeing -> transport`: the tap sits ABOVE
/// the tee on purpose, so `bytes`/`stream_sha256` describe the corrupted
/// bytes that actually went on the wire rather than the clean ones the
/// muxer produced. A receiver's own tee hashes the same thing, so the
/// two sides stay comparable — and the sent-side digest stops being a
/// claim about what was sent and becomes one about what was transmitted,
/// which is the only claim the receiver can check.
#[allow(clippy::too_many_arguments)]
pub fn send_over_transport(
    p: &Profile,
    transport: Box<dyn Transport>,
    seconds: f64,
    no_klv_digest: bool,
    au_sizes: AuSizeMode,
    klv: KlvSet,
    klv_seed: u64,
    corrupt: Option<(CorruptConfig, PathBuf)>,
    managed_stats: Option<&ManagedStatsHandle>,
) -> Result<CellMetrics, String> {
    send_over_transport_until(
        p,
        transport,
        seconds,
        no_klv_digest,
        au_sizes,
        klv,
        klv_seed,
        corrupt,
        managed_stats,
        &|| false,
    )
}

/// [`send_over_transport`], ended early once `done` answers `true`. Asked
/// before each push, so the stream always ends between two of them.
#[allow(clippy::too_many_arguments)]
fn send_over_transport_until(
    p: &Profile,
    transport: Box<dyn Transport>,
    seconds: f64,
    no_klv_digest: bool,
    au_sizes: AuSizeMode,
    klv: KlvSet,
    klv_seed: u64,
    corrupt: Option<(CorruptConfig, PathBuf)>,
    managed_stats: Option<&ManagedStatsHandle>,
    done: &dyn Fn() -> bool,
) -> Result<CellMetrics, String> {
    let cfg = mux_setup::build_config(p, au_sizes);
    let (teeing, tap) = Teeing::new(transport);
    // Held past the `MuxSender` that owns the tap itself: the tap's
    // counters live behind an `Arc`, which is the only way to read them
    // back once the sender (and with it the `Corrupter`) has been
    // dropped. See `Corrupter::stats_handle`.
    let mut corruption_stats = None;
    let tapped: Box<dyn Transport> = match corrupt {
        Some((corrupt_cfg, log_path)) => {
            let log = std::fs::File::create(&log_path)
                .map_err(|e| format!("creating the corruption log {}: {e}", log_path.display()))?;
            let tap = Corrupter::new(teeing, corrupt_cfg, Box::new(std::io::BufWriter::new(log)))?;
            corruption_stats = Some(tap.stats_handle());
            Box::new(tap)
        }
        None => Box::new(teeing),
    };
    let sender = MuxSender::new(tapped, cfg).map_err(|e| format!("MuxSender::new: {e}"))?;

    // Handles must come from THIS sender's live muxer, not a throwaway
    // one — see mux_setup.rs's doc comment for why build_config doesn't
    // hand them back itself.
    let video_handles = sender.video_handles();
    let klv_handles = sender.klv_handles();
    let audio_handle = sender.audio_handles().into_iter().next();

    let (start, events) = schedule::build_schedule(p, seconds);

    let mut video_aus = 0u64;
    let mut keyframes = 0u64;
    let mut klv_records = 0u64;
    let mut audio_frames = 0u64;
    let mut misp_sei_seen = false;
    // One digest per WIRE occurrence (i.e. per handle push, not per
    // logical record) — a two-program profile duplicates each record
    // onto both programs' KLV PIDs, and a receiver demuxing that capture
    // sees (and digests) each occurrence separately, so the sent-side
    // fingerprint must count the same way for the two to compare equal.
    // Never pushed to when `no_klv_digest` — see `CellMetrics::
    // klv_set_sha256`'s doc comment for why this list is unbounded over
    // a multi-day run and needs an explicit opt-out.
    let mut klv_digests: Vec<String> = Vec::new();

    let wall_start = Instant::now();
    let mut last_heartbeat = Instant::now();
    for (pts_ticks, event) in events {
        if done() {
            break;
        }
        // Progress heartbeat → stderr → the soak's per-process log
        // file. See `crate::HEARTBEAT_INTERVAL`'s doc comment.
        if last_heartbeat.elapsed() >= crate::HEARTBEAT_INTERVAL {
            last_heartbeat = Instant::now();
            eprintln!(
                "{}",
                heartbeat_line(
                    wall_start.elapsed().as_secs(),
                    video_aus,
                    keyframes,
                    klv_records,
                    audio_frames,
                    transport::tee_bytes_so_far(&tap),
                    managed_stats,
                )
            );
        }
        // Wall-clock pacing: sleep until this event's target offset from
        // `wall_start` has actually elapsed. Recomputed from the target
        // offset each iteration (not a fixed per-event sleep) so pacing
        // doesn't drift as the pushes themselves take non-zero time.
        let target = Duration::from_secs_f64((pts_ticks - start) as f64 / PTS_HZ as f64);
        let elapsed = wall_start.elapsed();
        if target > elapsed {
            thread::sleep(target - elapsed);
        }

        let pts = Pts90khz::new(pts_ticks);
        match event {
            Event::Video { frame_idx } => {
                let (au, keyframe) = fixtures::video_au_sized(p.video, frame_idx, au_sizes);
                for &handle in &video_handles {
                    if p.klv == KlvMode::AsyncWithMisp {
                        // ST 0604 SEI carriage is H.264/H.265-only; the
                        // `misp` profile is always H.264 (see
                        // `profiles::PROFILES`), so this is unreachable
                        // for the other codecs today — mirrors gen.rs's
                        // own guard.
                        debug_assert!(matches!(p.video, VideoCodec::H264 | VideoCodec::H265));
                        let misp_us = (pts_ticks as u64).wrapping_mul(1_000_000) / PTS_HZ as u64;
                        let misp = MispTimestamp::micros(misp_us, 0x1F);
                        sender
                            .send_video_misp_to(handle, &au, pts, keyframe, &misp)
                            .map_err(|e| format!("send_video_misp_to: {e}"))?;
                        misp_sei_seen = true;
                    } else {
                        sender
                            .send_video_to(handle, &au, pts, keyframe)
                            .map_err(|e| format!("send_video_to: {e}"))?;
                    }
                    video_aus += 1;
                    if keyframe {
                        keyframes += 1;
                    }
                }
            }
            Event::Klv { seq } => {
                let record = fixtures::klv_record_for(klv, klv_seed, seq)?;
                for &handle in &klv_handles {
                    sender
                        .send_klv_to(handle, &record, pts, 0x00)
                        .map_err(|e| format!("send_klv_to: {e}"))?;
                    klv_records += 1;
                    if !no_klv_digest {
                        klv_digests.push(verify::to_hex(&Sha256::digest(&record)));
                    }
                }
            }
            Event::Audio { frame_idx } => {
                if let Some(handle) = audio_handle {
                    let frame = fixtures::aac_frame(frame_idx);
                    // As in `gen`: the audio profile ticks the program
                    // clock at every audio frame, which is what puts
                    // PCR-only packets on its wire.
                    sender
                        .tick(mux_setup::PROG1_NUMBER, pts)
                        .map_err(|e| format!("tick: {e}"))?;
                    sender
                        .send_audio_to(handle, &frame, pts)
                        .map_err(|e| format!("send_audio_to: {e}"))?;
                    audio_frames += 1;
                }
            }
        }
    }

    // Drop (not `sender.close()`) before reading the tee tally back.
    // `MuxSender::close()` cancels the transport's cancel handle FIRST
    // (needed so a `close()` racing another thread parked inside
    // `send_bytes` doesn't deadlock on the inner mutex) and only drains
    // `pending_bytes` afterward — for a transport with a real cancel
    // handle (SRT, RIST; a plain in-memory test mock has none) that
    // cancel already tears the connection down, so anything still
    // sitting in `pending_bytes` fails to send and is discarded.
    // `Drop`'s impl does the same drain but BEFORE closing the
    // transport, so nothing pending is lost — this crate's single
    // sender thread never needs `close()`'s cross-thread-safe ordering,
    // so plain `drop` is both correct and simpler here. (`tee_tally`
    // also requires the `Teeing` — owned by `sender`'s inner transport
    // state — to have no other owner, which `drop` satisfies too.)
    drop(sender);
    // The send side never feeds `Teeing`'s raw-TS reader (only the
    // `RecvTransport` impl does — see `transport::TeeState`'s doc
    // comment), so the wire summary/reader-error here are always
    // empty/`None`; nothing on this path needs them.
    let (bytes, stream_sha256, _wire, _reader_error) = transport::tee_tally(tap);

    Ok(CellMetrics {
        video_aus,
        keyframes,
        klv_records,
        klv_set_sha256: (!no_klv_digest).then(|| verify::klv_set_hash(&klv_digests)),
        audio_frames,
        programs_seen: p.programs,
        // We generate every event in strictly ascending PTS order (the
        // same schedule gen.rs sorts before writing), so the sent
        // stream is monotonic by construction.
        pts_monotonic: true,
        misp_sei_seen,
        bytes,
        stream_sha256,
        // The send side never runs anything through a `Demuxer` — these
        // are demux-event tallies, meaningless (always zero) here.
        discontinuities: 0,
        nonconformant: 0,
        damaged_pes: 0,
        pcr_lead_min_ms: None,
        // Attribution is a RECEIVER-side judgement of the corruption log
        // this side writes; the sender has no events to judge.
        corruption_attribution: None,
        // Read AFTER `drop(sender)` above, so the numbers are final: the
        // tap updates them as packets flow and has no flush step.
        corruption: corruption_stats.map(|h| h.lock().expect("corruption stats mutex").clone()),
        // The rich-KLV oracles are a RECEIVER-side judgement of decoded
        // records; the sender builds the records and has nothing to
        // judge.
        klv_rich: None,
        klv_placement: None,
        // A receiver-side bucketing of demux events against reconnect
        // markers — the sender feeds no demuxer and sees no markers.
        since_reconnect: None,
        // This function is handed an already-built `dyn Transport` and
        // cannot tell a managed one from a plain one; `run_managed`,
        // which built it, fills this in.
        managed_send: None,
        // Cell-record declarations; `run-matrix.sh` adds them.
        judged_profile: None,
        skipped_oracles: None,
    })
}

/// Like [`run`], but wraps the transport in a [`ManagedTransport`] that
/// reconnects by re-dialing `url` on transport breakage, instead of
/// failing the whole push loop the moment the underlying transport goes
/// `Broken`. `soak.sh`'s SRT leg uses this: a scheduled proxy outage
/// window (every packet dropped for its duration) eventually surfaces
/// to libsrt as a dead connection, and the reconnect factory here just
/// re-dials the same `url` — the proxy itself never goes away, it just
/// resumes forwarding once the outage window closes.
///
/// Uses `max_attempts: None` (retry forever) rather than
/// `ReconnectPolicy::default()`'s `Some(10)`: the default's exponential
/// backoff caps at 10s/attempt, so exhausting 10 attempts takes at most
/// ~100s of waiting alone — uncomfortably close to (and, with any
/// scheduling jitter, sometimes less than) a 90s outage window this
/// arc's soak topology configures. Giving up mid-outage would strand
/// the sender for the rest of a multi-day run, which is a strictly
/// worse failure mode than retrying indefinitely against a proxy
/// address that's known to still be alive (it's discarding packets, not
/// gone).
///
/// `mode` picks how the producer spends an outage. `Blocking` (the
/// default and the soak's shape) stalls the producer for the outage and
/// replays it as a burst afterwards; `Background` keeps the producer
/// moving and drains the gap buffer beside live traffic.
#[allow(clippy::too_many_arguments)]
pub fn run_managed(
    p: &Profile,
    url: &str,
    seconds: f64,
    json_out: Option<&str>,
    no_klv_digest: bool,
    au_sizes: AuSizeMode,
    klv: KlvSet,
    klv_seed: u64,
    corrupt: Option<(CorruptConfig, PathBuf)>,
    mode: ReconnectMode,
) -> Result<CellMetrics, String> {
    run_managed_until(
        p,
        url,
        seconds,
        json_out,
        no_klv_digest,
        au_sizes,
        klv,
        klv_seed,
        corrupt,
        mode,
        &|_| false,
    )
}

/// [`run_managed`], ended early once `done` answers `true` for the
/// transport's live reconnect statistics; `seconds` is then the most the
/// stream lasts. For a caller that waits for a reconnect rather than for a
/// time by which one should have happened.
#[allow(clippy::too_many_arguments)]
pub fn run_managed_until(
    p: &Profile,
    url: &str,
    seconds: f64,
    json_out: Option<&str>,
    no_klv_digest: bool,
    au_sizes: AuSizeMode,
    klv: KlvSet,
    klv_seed: u64,
    corrupt: Option<(CorruptConfig, PathBuf)>,
    mode: ReconnectMode,
    done: &dyn Fn(&ManagedStatsHandle) -> bool,
) -> Result<CellMetrics, String> {
    let initial = transport::make_send(url)?;
    let dial_url = url.to_string();
    let factory = move || {
        transport::make_send(&dial_url).map_err(|e| TransportError::Broken {
            msg: e,
            errno_code: None,
            cause: BrokenCause::Unspecified,
        })
    };
    let policy = ReconnectPolicy::default()
        .with_max_attempts(None)
        .with_mode(mode);
    let gap_buffer_capacity = policy.gap_buffer_capacity as u64;
    // Named here, from the policy the transport is about to be built
    // with, because the stats handle read after the run reports counters
    // only. `ReconnectMode` is `#[non_exhaustive]`: a mode added after
    // this was written is recorded as absent, which fails `report soak`'s
    // declared-mode check instead of being reported under a wrong name.
    let reconnect_mode = match policy.mode {
        ReconnectMode::Blocking => Some("blocking".to_string()),
        ReconnectMode::Background => Some("background".to_string()),
        _ => None,
    };
    let overflow_policy = match policy.overflow_policy {
        OverflowPolicy::DropOldest => "drop_oldest",
        OverflowPolicy::Reject => "reject",
        _ => "unknown",
    }
    .to_string();
    let managed = ManagedTransport::new(initial, factory, policy).map_err(|e| e.to_string())?;
    // Taken BEFORE the transport moves into the sender shell, which is
    // the only moment it can be: the handle shares the transport's
    // counters and outlives it, so the snapshot below is read after the
    // push loop has dropped the transport and the numbers are final.
    let reconnect_stats = managed.stats_handle();
    let managed: Box<dyn Transport> = Box::new(managed);

    // The tap wraps the MANAGED transport, so one continuous corruption
    // stream (and one log) spans every reconnect — a fresh tap per
    // connection would restart its PRNG and re-emit a header line.
    let mut metrics = send_over_transport_until(
        p,
        managed,
        seconds,
        no_klv_digest,
        au_sizes,
        klv,
        klv_seed,
        corrupt,
        Some(&reconnect_stats),
        &|| done(&reconnect_stats),
    )?;
    // `None` only if the gap-buffer lock was poisoned, i.e. a send
    // panicked while holding it — which would have unwound out of the
    // push loop above rather than reach here. Left as `None` rather than
    // unwrapped: a telemetry read must not be what fails a finished run.
    metrics.managed_send = reconnect_stats.stats().map(|s| ManagedSendStats {
        reconnect_attempts: s.reconnect_attempts,
        reconnect_successes: s.reconnect_successes,
        gap_messages_dropped: s.gap_messages_dropped,
        gap_bytes_dropped: s.gap_bytes_dropped,
        gap_buffer_capacity,
        gap_len_at_exit: s.gap_len,
        reconnect_mode,
        overflow_policy: Some(overflow_policy),
    });
    if let Some(target) = json_out {
        write_json(target, &metrics)?;
    }
    Ok(metrics)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_line_without_managed_stats_is_the_legacy_shape() {
        let line = heartbeat_line(60, 1800, 60, 600, 0, 12_345_678, None);
        assert_eq!(
            line,
            "send: heartbeat elapsed_s=60 video_aus=1800 keyframes=60 klv_records=600 \
             audio_frames=0 wire_bytes=12345678"
        );
    }

    /// Discards everything; exists so a `ManagedTransport` can be
    /// built without a socket. (`corrupt/testing.rs` has a similar
    /// `VecTransport`, shared by the tap and verify tests.)
    struct NullTransport;
    impl Transport for NullTransport {
        fn send_bytes(&mut self, _msg: &[u8]) -> Result<(), TransportError> {
            Ok(())
        }
        fn max_payload(&self) -> usize {
            1316
        }
        fn is_alive(&self) -> bool {
            true
        }
        fn close(&mut self) {}
    }

    #[test]
    fn heartbeat_line_with_managed_stats_appends_reconnects_and_gap_len() {
        let managed = ManagedTransport::new(
            NullTransport,
            || {
                Err(TransportError::Broken {
                    msg: "no".into(),
                    errno_code: None,
                    cause: BrokenCause::Unspecified,
                })
            },
            ReconnectPolicy::default(),
        )
        .expect("the policy validates");
        let handle = managed.stats_handle();
        let line = heartbeat_line(120, 1, 1, 1, 0, 188, Some(&handle));
        assert!(line.ends_with(" reconnects=0 gap_len=0"), "{line}");
    }
}
