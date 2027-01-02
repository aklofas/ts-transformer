//! Internal rolling segmenter — IDR-aligned cuts + duration-driven fallback.
//!
//! This module writes the files; [`SegmentPolicy`] decides. Neither reads the
//! clock: the publisher passes `now` in.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::config::{HlsConfig, HlsMode};
use crate::error::HlsError;
use crate::segment_policy::{Segment, SegmentPolicy};

/// The media playlist's on-disk name under `output_dir`.
pub(crate) const PLAYLIST_FILENAME: &str = "playlist.m3u8";
/// Staging name for the atomic playlist rewrite (see
/// [`Segmenter::write_playlist`]); never served, purged by
/// [`Segmenter::purge_stale`].
const PLAYLIST_TMP_FILENAME: &str = "playlist.m3u8.tmp";

/// Reads of the publisher's counters that need no lock: the segmenter and the
/// push path update them as they go, `stats()` only loads them.
pub(crate) struct LiveStats {
    segments_written: AtomicU64,
    bytes_pushed: AtomicU64,
    /// When the open segment was opened, in nanoseconds after `base`;
    /// `NONE` while none is open.
    open_since_nanos: AtomicU64,
    /// The last cut segment's duration in nanoseconds; `NONE` before the first.
    last_duration_nanos: AtomicU64,
    base: Instant,
}

impl LiveStats {
    const NONE: u64 = u64::MAX;

    fn new(base: Instant) -> Self {
        Self {
            segments_written: AtomicU64::new(0),
            bytes_pushed: AtomicU64::new(0),
            open_since_nanos: AtomicU64::new(Self::NONE),
            last_duration_nanos: AtomicU64::new(Self::NONE),
            base,
        }
    }

    fn nanos(d: Duration) -> u64 {
        u64::try_from(d.as_nanos()).map_or(Self::NONE - 1, |n| n.min(Self::NONE - 1))
    }

    pub(crate) fn add_bytes(&self, n: u64) {
        self.bytes_pushed.fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn bytes_pushed(&self) -> u64 {
        self.bytes_pushed.load(Ordering::Relaxed)
    }

    pub(crate) fn segments_written(&self) -> u64 {
        self.segments_written.load(Ordering::Relaxed)
    }

    pub(crate) fn current_segment_age(&self, now: Instant) -> Option<Duration> {
        match self.open_since_nanos.load(Ordering::Relaxed) {
            Self::NONE => None,
            n => Some(
                now.saturating_duration_since(self.base)
                    .saturating_sub(Duration::from_nanos(n)),
            ),
        }
    }

    pub(crate) fn last_segment_duration(&self) -> Option<Duration> {
        match self.last_duration_nanos.load(Ordering::Relaxed) {
            Self::NONE => None,
            n => Some(Duration::from_nanos(n)),
        }
    }
}

pub(crate) struct Segmenter {
    /// The validated output directory; every file operation goes through it.
    dir: std::sync::Arc<crate::secure_fs::OutputDir>,
    policy: SegmentPolicy,
    live: Arc<LiveStats>,
    /// The open segment's file: `Some` exactly while the policy has one open.
    open_file: Option<OpenFile>,
    /// The next append writes this many bytes, then fails.
    #[cfg(test)]
    fail_next_write_after: Option<usize>,
    /// Runs while a segment is cut.
    #[cfg(test)]
    pub(crate) during_cut: Option<Box<dyn FnMut() + Send>>,
}

struct OpenFile {
    file: File,
    bytes_written: u64,
}

impl Segmenter {
    /// Opens the output directory, creating it when it is missing, and leaves
    /// what is in it: see [`Self::purge_stale`].
    pub(crate) fn new_at(config: &HlsConfig, now: Instant) -> Result<Self, HlsError> {
        let dir = std::sync::Arc::new(crate::secure_fs::OutputDir::open(&config.output_dir)?);

        Ok(Self {
            dir,
            policy: SegmentPolicy::new(config),
            live: Arc::new(LiveStats::new(now)),
            open_file: None,
            #[cfg(test)]
            fail_next_write_after: None,
            #[cfg(test)]
            during_cut: None,
        })
    }

    /// Delete the segments and the playlist of an earlier publisher (best
    /// effort), before the first push. A step of its own because these may be
    /// the files of a running publisher, which a build that is then refused
    /// must not touch.
    pub(crate) fn purge_stale(&self) {
        self.dir.remove_matching(|name| {
            (name.starts_with("segment_") && name.ends_with(".ts"))
                || name == PLAYLIST_FILENAME
                || name == PLAYLIST_TMP_FILENAME
        });
    }

    /// Append TS bytes to the current segment (opens one at `now` if none).
    /// An empty slice is a no-op.
    pub(crate) fn push_ts_at(&mut self, ts_bytes: &[u8], now: Instant) -> Result<(), HlsError> {
        if !ts_bytes.len().is_multiple_of(188) {
            return Err(HlsError::UnalignedPushTs {
                len: ts_bytes.len(),
            });
        }
        // Nothing to write: opening a segment here would leave an empty
        // file that the next cut lists with a zero duration.
        if ts_bytes.is_empty() {
            return Ok(());
        }
        if self.open_file.is_none() {
            self.open_new(now)?;
        }
        if let Err(e) = self.append(ts_bytes) {
            self.roll_back();
            return Err(HlsError::Io(e));
        }
        let open = self.open_file.as_mut().expect("just opened");
        open.bytes_written = open.bytes_written.saturating_add(ts_bytes.len() as u64);
        self.policy.pushed(now);
        Ok(())
    }

    /// Undo a failed append, which may have written part of its bytes: a torn
    /// packet would misalign everything after it. The segment goes back to its
    /// last whole append, or is given up when it has none or its file cannot
    /// be cut back.
    fn roll_back(&mut self) {
        let Some(mut open) = self.open_file.take() else {
            return;
        };
        let kept = open.bytes_written;
        if kept > 0
            && open.file.set_len(kept).is_ok()
            && open.file.seek(SeekFrom::Start(kept)).is_ok()
        {
            self.open_file = Some(open);
            return;
        }
        // Closed before its removal, which Windows may refuse otherwise.
        drop(open);
        self.policy.abandoned(kept > 0);
        let _ = self.dir.remove(&self.next_filename());
        self.live
            .segments_written
            .store(self.policy.allocated(), Ordering::Relaxed);
        self.live
            .open_since_nanos
            .store(LiveStats::NONE, Ordering::Relaxed);
    }

    fn next_filename(&self) -> String {
        format!("segment_{:05}.ts", self.policy.allocated())
    }

    fn append(&mut self, ts_bytes: &[u8]) -> std::io::Result<()> {
        let open = self.open_file.as_mut().expect("just opened");
        #[cfg(test)]
        if let Some(n) = self.fail_next_write_after.take() {
            open.file.write_all(&ts_bytes[..n])?;
            return Err(std::io::Error::other("the disk is full"));
        }
        open.file.write_all(ts_bytes)
    }

    /// Cut the current segment at `now`, recording `media_duration` (from PTS)
    /// as the segment's duration. A zero media duration (a cut without one, or
    /// a degenerate single-AU segment), or `None` (a cut nobody asked for),
    /// falls back to wall-clock elapsed. No-op if no segment is open.
    pub(crate) fn cut_at(
        &mut self,
        media_duration: Option<Duration>,
        now: Instant,
    ) -> Result<(), HlsError> {
        let (Some(open), Some(mut open_file)) = (self.policy.begin_close(), self.open_file.take())
        else {
            return Ok(());
        };
        self.live
            .open_since_nanos
            .store(LiveStats::NONE, Ordering::Relaxed);
        open_file.file.flush().map_err(HlsError::Io)?;
        drop(open_file);
        let duration = self.policy.closed(open, media_duration, now);
        self.live
            .last_duration_nanos
            .store(LiveStats::nanos(duration), Ordering::Relaxed);
        self.purge_grace(now);
        #[cfg(test)]
        if let Some(during_cut) = &mut self.during_cut {
            during_cut();
        }
        // Every cut republishes the playlist on disk so an external static
        // server (nginx, a CDN origin) can serve the stream while it runs,
        // not only after `finish()`; the built-in server keeps rendering
        // from memory. Written after eviction so the file never references
        // a segment that is already in the grace queue.
        self.write_playlist(false)
    }

    /// Note that explicit (keyframe-driven) cuts drive segmentation.
    /// Flips `tick` from wall-clock cutting to standing in for a cut that does
    /// not come. Called by `HlsPublisher::cut_segment{,_with_duration}` before
    /// delegating to the segmenter.
    pub(crate) fn note_explicit_cut(&mut self) {
        self.policy.note_explicit_cut();
    }

    /// Whether the push being made comes from the shell's muxer.
    pub(crate) fn set_muxed(&mut self, muxed: bool) {
        self.policy.set_muxed(muxed);
    }

    /// A video access unit arrives at `now`.
    pub(crate) fn video_au(&mut self, now: Instant) {
        self.policy.video_au(now);
    }

    /// The next segment opened starts a new timestamp sequence.
    pub(crate) fn mark_discontinuity(&mut self) {
        self.policy.mark_discontinuity();
    }

    /// `#EXT-X-DISCONTINUITY-SEQUENCE` of a LIVE playlist.
    pub(crate) fn discontinuity_sequence(&self) -> u64 {
        self.policy.discontinuity_sequence()
    }

    /// Cut the open segment if the policy says so at `now`; whether it did.
    pub(crate) fn tick_at(&mut self, now: Instant) -> Result<bool, HlsError> {
        let due = self.policy.tick(now);
        if due {
            self.cut_at(None, now)?;
        }
        Ok(due)
    }

    /// See [`SegmentPolicy::no_cut_before`].
    pub(crate) fn no_cut_before(&self) -> Option<Instant> {
        self.policy.no_cut_before()
    }

    pub(crate) fn has_open_segment(&self) -> bool {
        self.open_file.is_some()
    }

    /// Visible segments for the playlist. Live history is already pruned by
    /// eviction (older segments live in the grace queue until their
    /// availability window elapses); Event/Vod retain everything — so all
    /// modes render the full history.
    pub(crate) fn visible_segments(&self) -> &VecDeque<Segment> {
        &self.policy.history
    }

    /// First sequence number in `visible_segments`.
    pub(crate) fn media_sequence(&self) -> u64 {
        self.policy.history.front().map(|s| s.seq).unwrap_or(0)
    }

    /// Bytes in the segment currently being written (zero between cuts).
    pub(crate) fn open_segment_bytes(&self) -> u64 {
        self.open_file.as_ref().map_or(0, |o| o.bytes_written)
    }

    /// The configured segment duration (immutable after construction).
    pub(crate) fn segment_duration(&self) -> Duration {
        self.policy.segment_duration()
    }

    /// Number of segment sequence numbers allocated in this run, including
    /// the segment that is still open.
    pub(crate) fn segments_written(&self) -> u64 {
        self.policy.allocated()
    }

    /// Segments cut on the clock in place of a missing cut.
    pub(crate) fn forced_cuts(&self) -> u64 {
        self.policy.forced_cuts
    }

    /// Segments that ended without the caller's doing.
    pub(crate) fn ended_unasked(&self) -> u64 {
        self.policy.ended_unasked()
    }

    /// Segments cut on request whose length was held to the target.
    pub(crate) fn held_durations(&self) -> u64 {
        self.policy.held_durations
    }

    /// The counters `stats()` reads without the publisher's lock.
    pub(crate) fn live_stats(&self) -> Arc<LiveStats> {
        Arc::clone(&self.live)
    }

    /// Cut any open segment (called on finish).
    pub(crate) fn finalize_at(&mut self, now: Instant) -> Result<(), HlsError> {
        self.cut_at(None, now)
    }

    /// Resolve a request name against the authoritative set of segments this
    /// segmenter created and still serves (live window ∪ grace queue). The
    /// request string is a LOOKUP KEY, never a path component — names not in
    /// the set resolve to `None`, which the server turns into a 404. This is
    /// what makes path traversal (CWE-22) structurally impossible: no attacker-
    /// controlled string is ever joined onto `output_dir` unless it was already
    /// emitted by `open_new()`.
    #[cfg(feature = "serve")]
    pub(crate) fn serve_lookup(
        &self,
        name: &str,
    ) -> Option<std::sync::Arc<crate::secure_fs::OutputDir>> {
        self.policy.is_available(name).then(|| self.dir.clone())
    }

    pub(crate) fn mode(&self) -> HlsMode {
        self.policy.mode()
    }

    /// Immutable target duration for `#EXT-X-TARGETDURATION` (seconds).
    ///
    /// Chosen once at construction (the ceiling of the configured segment
    /// duration) and never recomputed — RFC 8216 §6.2.1 forbids the value
    /// from changing once the playlist is published, and §4.3.3.1 requires
    /// every EXTINF, rounded to the nearest integer, to be ≤ this value.
    pub(crate) fn target_duration_secs(&self) -> u64 {
        self.policy.target_duration_secs()
    }

    fn open_new(&mut self, now: Instant) -> Result<(), HlsError> {
        let filename = self.next_filename();
        let file = self.dir.create_new(&filename).map_err(HlsError::Io)?;
        self.policy.opened(filename, now);
        self.live
            .segments_written
            .store(self.policy.allocated(), Ordering::Relaxed);
        self.live.open_since_nanos.store(
            LiveStats::nanos(now.saturating_duration_since(self.live.base)),
            Ordering::Relaxed,
        );
        self.open_file = Some(OpenFile {
            file,
            bytes_written: 0,
        });
        Ok(())
    }

    /// Render the playlist and replace `output_dir/playlist.m3u8` with it
    /// atomically: the text goes to a staging file first and is renamed
    /// into place, so a reader that opens the playlist mid-write (a static
    /// web server racing a cut) sees either the previous or the new
    /// complete playlist, never a truncated one (`rename(2)` replaces the
    /// target in one step on POSIX; `MoveFileEx` with replace on Windows).
    /// `is_final` appends `#EXT-X-ENDLIST` — the finish path.
    ///
    /// A VOD playlist is never written before the final write: it must not
    /// change once published (RFC 8216 section 4.3.3.5), so it exists only
    /// once complete.
    pub(crate) fn write_playlist(&self, is_final: bool) -> Result<(), HlsError> {
        if !is_final && self.policy.mode() == HlsMode::Vod {
            return Ok(());
        }
        let text = crate::playlist::render(self, is_final);
        self.dir
            .create_truncate(PLAYLIST_TMP_FILENAME)
            .and_then(|mut f| f.write_all(text.as_bytes()))
            .and_then(|()| self.dir.rename(PLAYLIST_TMP_FILENAME, PLAYLIST_FILENAME))
            .map_err(HlsError::Io)
    }

    /// Delete the files of removed segments whose availability window has
    /// elapsed at `now` (best-effort).
    pub(crate) fn purge_grace(&mut self, now: Instant) {
        while let Some(filename) = self.policy.next_expired(now) {
            let _ = self.dir.remove(&filename);
        }
    }
}

/// The calls without a time, for the tests that do not script one.
#[cfg(test)]
impl Segmenter {
    pub(crate) fn new(config: HlsConfig) -> Result<Self, HlsError> {
        Self::new_at(&config, Instant::now())
    }

    pub(crate) fn push_ts(&mut self, ts_bytes: &[u8]) -> Result<(), HlsError> {
        self.push_ts_at(ts_bytes, Instant::now())
    }

    pub(crate) fn cut(&mut self) -> Result<(), HlsError> {
        self.cut_at(None, Instant::now())
    }

    pub(crate) fn cut_with_duration(&mut self, media: Option<Duration>) -> Result<(), HlsError> {
        self.cut_at(media, Instant::now())
    }

    pub(crate) fn finalize(&mut self) -> Result<(), HlsError> {
        self.finalize_at(Instant::now())
    }

    /// The open segment's next append fails, and so does its truncation: a
    /// read-only handle takes neither.
    pub(crate) fn refuse_writes(&mut self) {
        let name = &self.policy.current.as_ref().unwrap().filename;
        self.open_file.as_mut().unwrap().file = self.dir.open_read(name).unwrap();
    }
}

/// Lets a test look at the policy's state through its segmenter.
#[cfg(test)]
impl std::ops::Deref for Segmenter {
    type Target = SegmentPolicy;

    fn deref(&self) -> &SegmentPolicy {
        &self.policy
    }
}

#[cfg(test)]
impl std::ops::DerefMut for Segmenter {
    fn deref_mut(&mut self) -> &mut SegmentPolicy {
        &mut self.policy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "hls-seg-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn unaligned_push_rejected() {
        let cfg = HlsConfig {
            output_dir: tmpdir(),
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        assert!(matches!(
            s.push_ts(&[0u8; 187]),
            Err(HlsError::UnalignedPushTs { len: 187 })
        ));
    }

    #[test]
    fn cut_creates_segment_file() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        s.push_ts(&[0x47u8; 376]).unwrap();
        s.cut().unwrap();
        assert!(dir.join("segment_00000.ts").exists());
        assert_eq!(s.segments_written(), 1);
    }

    #[test]
    fn a_failed_create_uses_up_no_sequence_number() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        s.mark_discontinuity();
        let in_the_way = dir.join("segment_00000.ts");
        std::fs::create_dir(&in_the_way).unwrap();
        s.push_ts(&[0x47u8; 188]).unwrap_err();
        assert_eq!(s.segments_written(), 0);
        assert_eq!(s.live.segments_written(), 0);
        std::fs::remove_dir(&in_the_way).unwrap();
        s.push_ts(&[0x47u8; 188]).unwrap();
        s.cut().unwrap();
        assert_eq!(s.segments_written(), 1);
        assert_eq!(s.live.segments_written(), 1);
        let seg = &s.history[0];
        assert_eq!((seg.seq, seg.filename.as_str()), (0, "segment_00000.ts"));
        assert!(seg.discontinuity, "the mark waits for a segment that opens");
    }

    fn event_segmenter(dir: &std::path::Path) -> Segmenter {
        Segmenter::new(HlsConfig {
            output_dir: dir.to_path_buf(),
            mode: HlsMode::Event,
            ..HlsConfig::default()
        })
        .unwrap()
    }

    #[test]
    fn a_failed_append_is_rolled_back_and_the_retry_appends_cleanly() {
        let dir = tmpdir();
        let mut s = event_segmenter(&dir);
        let (first, second) = ([0x47u8; 376], [0x48u8; 376]);
        s.push_ts(&first).unwrap();
        s.fail_next_write_after = Some(100);
        s.push_ts(&second).unwrap_err();
        assert_eq!(s.open_segment_bytes(), 376);
        let file = dir.join("segment_00000.ts");
        assert_eq!(std::fs::read(&file).unwrap(), first, "cut back at once");
        s.push_ts(&second).unwrap();
        s.cut().unwrap();
        assert!(!s.history[0].discontinuity);
        assert_eq!(std::fs::read(&file).unwrap(), [first, second].concat());
    }

    /// The first append of a segment fails: no segment of zero bytes is left
    /// for the next cut to list.
    #[test]
    fn a_segment_whose_first_append_fails_is_not_opened() {
        let dir = tmpdir();
        let mut s = event_segmenter(&dir);
        s.mark_discontinuity();
        s.fail_next_write_after = Some(100);
        s.push_ts(&[0x47u8; 376]).unwrap_err();
        assert!(!dir.join("segment_00000.ts").exists());
        assert_eq!(s.live.segments_written(), 0);
        assert_eq!(s.live.current_segment_age(Instant::now()), None);
        s.cut().unwrap();
        assert!(s.history.is_empty());

        s.push_ts(&[0x47u8; 188]).unwrap();
        s.cut().unwrap();
        assert_eq!(s.history[0].filename, "segment_00000.ts");
        assert!(s.history[0].discontinuity, "the mark was not used up");
    }

    /// A file that cannot be truncated back holds a torn packet: the segment
    /// is given up, its number goes to the next one, and that one is marked,
    /// because the bytes before it are gone.
    #[test]
    fn a_segment_that_cannot_be_rolled_back_is_given_up() {
        let dir = tmpdir();
        let mut s = event_segmenter(&dir);
        for _ in 0..2 {
            s.push_ts(&[0x47u8; 188]).unwrap();
            s.cut().unwrap();
        }
        s.push_ts(&[0x47u8; 188]).unwrap();
        s.refuse_writes();
        s.push_ts(&[0x47u8; 188]).unwrap_err();
        assert!(!dir.join("segment_00002.ts").exists());
        assert_eq!(s.segments_written(), 2);

        s.push_ts(&[0x48u8; 188]).unwrap();
        s.cut().unwrap();
        let last = s.history.back().unwrap();
        assert_eq!((last.seq, last.discontinuity), (2, true));
        assert_eq!(
            std::fs::read(dir.join("segment_00002.ts")).unwrap(),
            [0x48u8; 188]
        );
    }

    #[test]
    fn an_empty_push_opens_no_segment() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        s.push_ts(&[]).unwrap();
        assert_eq!(s.open_segment_bytes(), 0);
        s.finalize().unwrap();
        assert!(s.visible_segments().is_empty());
        assert_eq!(s.segments_written(), 0);
        assert!(!dir.join("segment_00000.ts").exists());
    }

    #[test]
    fn every_cut_rewrites_the_playlist_on_disk() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        assert!(
            !dir.join("playlist.m3u8").exists(),
            "no playlist before the first cut"
        );
        for seq in 0..2u64 {
            s.push_ts(&[0x47u8; 376]).unwrap();
            s.cut().unwrap();
            let on_disk = std::fs::read_to_string(dir.join("playlist.m3u8"))
                .unwrap_or_else(|e| panic!("playlist missing after cut {seq}: {e}"));
            assert_eq!(
                on_disk,
                crate::playlist::render(&s, false),
                "on-disk playlist must equal the in-memory render after cut {seq}"
            );
            assert!(on_disk.contains(&format!("segment_{seq:05}.ts")));
            assert!(!on_disk.contains("#EXT-X-ENDLIST"));
            assert!(
                !dir.join("playlist.m3u8.tmp").exists(),
                "the atomic-rename temp file must not linger after cut {seq}"
            );
        }
    }

    #[test]
    fn live_eviction_is_reflected_in_the_on_disk_playlist() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            mode: HlsMode::Live,
            segment_duration: Duration::from_secs(2),
            playlist_window: 3,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        for _ in 0..6 {
            s.push_ts(&[0x47u8; 188]).unwrap();
            s.cut_with_duration(Some(Duration::from_secs(2))).unwrap();
        }
        let on_disk = std::fs::read_to_string(dir.join("playlist.m3u8")).unwrap();
        assert_eq!(on_disk, crate::playlist::render(&s, false));
        assert!(on_disk.contains("#EXT-X-MEDIA-SEQUENCE:3"));
        assert!(!on_disk.contains("segment_00000.ts"));
        assert!(on_disk.contains("segment_00005.ts"));
    }

    #[test]
    fn a_stale_playlist_and_its_temp_file_are_purged() {
        let dir = tmpdir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("playlist.m3u8.tmp"), b"stale").unwrap();
        std::fs::write(dir.join("playlist.m3u8"), b"stale").unwrap();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            ..HlsConfig::default()
        };
        let s = Segmenter::new(cfg).unwrap();
        s.purge_stale();
        assert!(!dir.join("playlist.m3u8.tmp").exists());
        assert!(!dir.join("playlist.m3u8").exists());
    }

    #[test]
    fn live_evicts_beyond_window_into_grace_respecting_3x_target() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            mode: HlsMode::Live,
            segment_duration: Duration::from_secs(2), // target 2 → 3× = 6 s
            playlist_window: 3,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        for _ in 0..6 {
            s.push_ts(&[0x47u8; 188]).unwrap();
            s.cut_with_duration(Some(Duration::from_secs(2))).unwrap();
        }
        // 3 newest visible; 3 oldest moved to grace (files still on disk).
        assert_eq!(s.visible_segments().len(), 3);
        assert_eq!(s.media_sequence(), 3);
        for seq in 0..3u64 {
            assert!(
                dir.join(format!("segment_{seq:05}.ts")).exists(),
                "grace-retained file {seq} must still exist"
            );
        }
        // Advance past the availability window and purge — files deleted.
        let far_future = Instant::now() + Duration::from_secs(3600);
        s.purge_grace(far_future);
        for seq in 0..3u64 {
            assert!(
                !dir.join(format!("segment_{seq:05}.ts")).exists(),
                "file {seq} must be deleted after its availability window"
            );
        }
        assert!(dir.join("segment_00005.ts").exists());
    }

    #[test]
    fn grace_outlives_the_longest_playlist_that_referenced_a_segment() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            mode: HlsMode::Live,
            segment_duration: Duration::from_secs(4),
            playlist_window: 6,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        for _ in 0..7 {
            s.push_ts(&[0x47u8; 188]).unwrap();
            s.cut_with_duration(Some(Duration::from_millis(4400)))
                .unwrap();
        }
        let seg0 = dir.join("segment_00000.ts");
        let removed_at = s.grace.front().expect("segment 0 in grace").removed_at;
        // Six 4.4 s segments list for 26.4 s, past the 24 s window estimate.
        s.purge_grace(removed_at + Duration::from_millis(28_500));
        assert!(seg0.exists(), "must outlive its duration + 24 s estimate");
        s.purge_grace(removed_at + Duration::from_millis(30_800));
        assert!(!seg0.exists(), "removed once 4.4 s + 26.4 s elapsed");
    }

    #[test]
    fn live_keeps_more_than_window_to_satisfy_3x_target() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir,
            mode: HlsMode::Live,
            segment_duration: Duration::from_secs(4), // target 4 → 3× = 12 s
            playlist_window: 3,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        // Actual segments are 1 s each; 5 s total never reaches 12 s, so the
        // duration floor blocks all eviction even though count > window.
        for _ in 0..5 {
            s.push_ts(&[0x47u8; 188]).unwrap();
            s.cut_with_duration(Some(Duration::from_secs(1))).unwrap();
        }
        assert_eq!(s.visible_segments().len(), 5, "duration floor keeps all 5");
    }

    #[test]
    fn event_mode_keeps_all() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            mode: HlsMode::Event,
            playlist_window: 2,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        for _ in 0..4 {
            s.push_ts(&[0x47u8; 188]).unwrap();
            s.cut().unwrap();
        }
        assert_eq!(s.visible_segments().len(), 4);
        assert!(dir.join("segment_00000.ts").exists());
    }

    #[test]
    fn target_duration_is_ceiling_not_floor() {
        // A 4.6 s cap must advertise target 5 (a 4.6 s EXTINF rounds to 5),
        // never 4 — RFC 8216 §4.3.3.1.
        let cfg = HlsConfig {
            output_dir: tmpdir(),
            segment_duration: Duration::from_millis(4600),
            ..HlsConfig::default()
        };
        let s = Segmenter::new(cfg).unwrap();
        assert_eq!(s.target_duration_secs(), 5);
    }

    #[test]
    fn target_duration_ignores_long_history_segments() {
        // RFC 8216 §6.2.1: the target MUST NOT change once published. The old
        // code recomputed max(config, longest-observed); inject a 9 s segment
        // and prove the target stays at the ceiling of the config (4).
        let cfg = HlsConfig {
            output_dir: tmpdir(),
            segment_duration: Duration::from_secs(4),
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        s.history.push_back(Segment {
            seq: 0,
            filename: "segment_00000.ts".into(),
            duration: Duration::from_secs(9),
            length: Duration::from_secs(9),
            discontinuity: false,
        });
        assert_eq!(
            s.target_duration_secs(),
            4,
            "target must be immutable, not max-of-history"
        );
    }

    #[test]
    fn explicit_mode_tick_does_not_cut_at_segment_duration() {
        // After one note_explicit_cut(), the keyframe-driven flow owns cutting;
        // tick() must NOT wall-clock-cut at segment_duration.
        let cfg = HlsConfig {
            output_dir: tmpdir(),
            mode: HlsMode::Event,
            segment_duration: Duration::from_secs(2),
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        s.note_explicit_cut();
        s.push_ts(&[0x47u8; 188]).unwrap();
        let open_at = s.current.as_ref().unwrap().opened_at;
        // 3 s ≥ segment_duration (2 s) but < hard cap (2× = 4 s): no cut.
        s.tick_at(open_at + Duration::from_secs(3)).unwrap();
        assert!(
            s.current.is_some(),
            "explicit-mode tick must not cut at segment_duration"
        );
        assert_eq!(s.forced_cuts, 0);
    }

    #[test]
    fn explicit_mode_tick_force_cuts_at_the_maximum() {
        let cfg = HlsConfig {
            output_dir: tmpdir(),
            mode: HlsMode::Event,
            segment_duration: Duration::from_secs(2), // hard cap defaults to 4 s
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        s.note_explicit_cut();
        s.push_ts(&[0x47u8; 188]).unwrap();
        let open_at = s.current.as_ref().unwrap().opened_at;
        // 5 s ≥ hard cap (2× 2 s = 4 s): force-cut.
        s.tick_at(open_at + Duration::from_secs(5)).unwrap();
        assert!(s.current.is_none(), "the hard cap must force a cut");
        assert_eq!(s.forced_cuts, 1);
        assert_eq!(s.segments_written(), 1);
        assert_eq!(s.history[0].duration, Duration::from_secs(2), "held");
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Pushed {
        AfterVideo,
        MuxedWithoutVideo,
        Relayed,
    }

    /// Pushes at `times` (milliseconds after the push that opened a segment;
    /// [`Pushed::AfterVideo`]: after a cut on the clock) under a 2 s target:
    /// how long each segment closed since was open, and what it is listed
    /// with.
    fn segments_without_video(pushed: Pushed, times: &[u64]) -> Vec<(u64, u64)> {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            mode: HlsMode::Event,
            segment_duration: Duration::from_secs(2),
            ..HlsConfig::default()
        };
        let t0 = Instant::now();
        let mut s = Segmenter::new_at(&cfg, t0).unwrap();
        s.set_muxed(pushed != Pushed::Relayed);
        let after_video = pushed == Pushed::AfterVideo;
        if after_video {
            s.video_au(t0);
            s.push_ts_at(&[0x47; 188], t0).unwrap();
        }
        let start = t0 + Duration::from_secs(2);
        let mut opened = 0;
        let mut out = Vec::new();
        for (i, at) in std::iter::once(&0).chain(times).enumerate() {
            let now = start + Duration::from_millis(*at);
            let before = s.visible_segments().len();
            s.tick_at(now).unwrap();
            if s.visible_segments().len() > before && i > 0 {
                let listed = s.visible_segments().back().unwrap().duration;
                out.push((at - opened, u64::try_from(listed.as_millis()).unwrap()));
                opened = *at;
            }
            s.push_ts_at(&[0x47; 188], now).unwrap();
        }
        let forced = if after_video { out.len() + 1 } else { 0 };
        assert_eq!(s.forced_cuts(), forced as u64, "{pushed:?}");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    #[test]
    fn without_video_a_segment_is_cut_before_the_push_that_would_overrun_it() {
        let ten_hz = |from: u64, n: u64| (1..=n).map(move |i| from + 100 * i);
        let after = |first: &[u64], from, n| -> Vec<u64> {
            first.iter().copied().chain(ten_hz(from, n)).collect()
        };
        for (what, times, want) in [
            (
                "1 Hz with jitter",
                vec![999, 1999, 3001, 4000, 4999, 6000],
                vec![(1999, 1999), (2001, 2001), (2000, 2000)],
            ),
            ("10 Hz", after(&[], 0, 40), vec![(2000, 2000); 2]),
            ("every 1.5 s", vec![1500, 3000, 4500], vec![(1500, 1500); 3]),
            // Each push finds the segment past the target already.
            ("every 3 s", vec![3000, 6000, 9000], vec![(3000, 2000); 3]),
            (
                "a gap, then 10 Hz",
                after(&[100, 1500], 1500, 20),
                vec![(1500, 1500), (2000, 2000)],
            ),
            (
                "a gap past the target, then 10 Hz",
                after(&[100, 2700], 2700, 20),
                vec![(2700, 2000), (2000, 2000)],
            ),
            // The estimate is one interval: a push far later than it is missed.
            ("a push 600 ms late", vec![1000, 2600], vec![(2600, 2000)]),
        ] {
            for pushed in [Pushed::AfterVideo, Pushed::MuxedWithoutVideo] {
                assert_eq!(
                    segments_without_video(pushed, &times),
                    want,
                    "{what}, {pushed:?}"
                );
            }
        }
    }

    /// A relay is cut at the first push past the segment duration, never
    /// before.
    #[test]
    fn a_relay_is_not_cut_early() {
        for (what, times, want) in [
            (
                "1 Hz with jitter",
                vec![999, 1999, 3001, 4000, 4999, 6000],
                vec![(3001, 2000), (2999, 2000)],
            ),
            (
                "every 0.7 s",
                (1..=6).map(|i| 700 * i).collect(),
                vec![(2100, 2100); 2],
            ),
            ("every 1.5 s", vec![1500, 3000, 4500], vec![(3000, 2000)]),
            ("every 3 s", vec![3000, 6000, 9000], vec![(3000, 2000); 3]),
        ] {
            let got = segments_without_video(Pushed::Relayed, &times);
            assert_eq!(got, want, "{what}");
        }
    }

    /// The first cut after pushes at an even interval comes no earlier than
    /// the one `MuxPublisher` makes for keyframes at that interval.
    #[test]
    fn a_cut_without_video_is_no_shorter_than_one_with_video() {
        use tst_core::mpegts::common::Pts90khz;
        use tst_core::transport::Transport;
        for interval in (50..=3000).step_by(50) {
            let dir = tmpdir();
            let publisher = crate::HlsPublisherBuilder::new()
                .no_server()
                .output_dir(&dir)
                .segment_duration(Duration::from_secs(2))
                .build()
                .unwrap();
            let mut shell = tst_pipeline::mux_publisher::Segmented::new(publisher);
            let mut video = 0;
            while !shell
                .on_video_au(Pts90khz::new(i64::try_from(video).unwrap() * 90), true)
                .unwrap()
            {
                video += interval;
            }
            drop(shell);
            let _ = std::fs::remove_dir_all(&dir);
            let times: Vec<u64> = (1..=60).map(|i| i * interval).collect();
            for pushed in [Pushed::AfterVideo, Pushed::MuxedWithoutVideo] {
                let clock = segments_without_video(pushed, &times)[0].0;
                assert!(clock >= video, "every {interval} ms: {clock} < {video}");
            }
        }
    }

    #[test]
    fn raw_mode_tick_cuts_at_segment_duration_and_forced_cuts_stays_zero() {
        // No explicit cut ever → pre-muxed-TS relay flow: tick wall-clock-cuts
        // at segment_duration exactly as before, and forced_cuts stays 0.
        let cfg = HlsConfig {
            output_dir: tmpdir(),
            mode: HlsMode::Event,
            segment_duration: Duration::from_secs(2),
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        s.push_ts(&[0x47u8; 188]).unwrap();
        let open_at = s.current.as_ref().unwrap().opened_at;
        // Just under segment_duration: no cut.
        s.tick_at(open_at + Duration::from_millis(1999)).unwrap();
        assert!(s.current.is_some(), "must not cut before segment_duration");
        // At segment_duration: cut.
        s.tick_at(open_at + Duration::from_secs(2)).unwrap();
        assert!(
            s.current.is_none(),
            "raw-mode tick must cut at segment_duration"
        );
        assert_eq!(s.forced_cuts, 0, "raw-mode cuts are not forced_cuts");
        assert_eq!(s.segments_written(), 1);
    }

    #[test]
    fn media_duration_recorded_verbatim() {
        let cfg = HlsConfig {
            output_dir: tmpdir(),
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        s.push_ts(&[0x47u8; 188]).unwrap();
        s.cut_with_duration(Some(Duration::from_millis(2500)))
            .unwrap();
        assert_eq!(
            s.history.back().unwrap().duration,
            Duration::from_millis(2500)
        );
    }

    #[test]
    fn zero_media_duration_falls_back_to_wall_clock() {
        let cfg = HlsConfig {
            output_dir: tmpdir(),
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        s.push_ts(&[0x47u8; 188]).unwrap();
        // A degenerate single-AU segment reports zero media duration; the
        // segmenter must fall back to wall-clock so EXTINF is never 0.000.
        s.cut_with_duration(Some(Duration::ZERO)).unwrap();
        assert_eq!(s.history.len(), 1);
        // No scripted time here: only assert it is non-zero.
        assert!(s.history[0].duration > Duration::ZERO);
    }

    // -- serve_lookup unit tests -------------------------------------------

    #[cfg(feature = "serve")]
    #[test]
    fn serve_lookup_returns_some_for_history_filename() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            mode: HlsMode::Event,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        s.push_ts(&[0x47u8; 188]).unwrap();
        s.cut().unwrap();
        // segment_00000.ts is in history; lookup must resolve to the absolute path.
        let result = s.serve_lookup("segment_00000.ts");
        assert!(
            result
                .expect("known name")
                .open_read("segment_00000.ts")
                .is_ok()
        );
    }

    #[cfg(feature = "serve")]
    #[test]
    fn serve_lookup_returns_some_for_grace_filename() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            mode: HlsMode::Live,
            segment_duration: Duration::from_secs(2), // target 2 → 3× = 6 s
            playlist_window: 3,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        // Push 6 segments with 2 s each — segments 0–2 evict into grace (file
        // still on disk, still in the grace queue, still lookup-available).
        for _ in 0..6 {
            s.push_ts(&[0x47u8; 188]).unwrap();
            s.cut_with_duration(Some(Duration::from_secs(2))).unwrap();
        }
        assert_eq!(
            s.visible_segments().len(),
            3,
            "only newest 3 visible in live window"
        );
        // segment_00000.ts is in the grace queue, not history.
        assert!(
            s.history
                .iter()
                .all(|seg| seg.filename != "segment_00000.ts"),
            "segment_00000.ts must have been evicted from history"
        );
        let result = s.serve_lookup("segment_00000.ts");
        assert!(
            result
                .expect("grace-queued segment must still be lookup-available")
                .open_read("segment_00000.ts")
                .is_ok()
        );
    }

    /// A relay that pushes every 2.5 s under the default 4 s segments fills
    /// each with 5 s, listed as 4 s. The first file, out of the playlist at
    /// 35 s, is on disk for the 5 s it plays and the 30 s the six-segment
    /// playlist played.
    #[test]
    fn a_removed_file_of_a_relay_stays_for_the_time_its_segments_play() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            ..HlsConfig::default()
        };
        let t0 = Instant::now();
        let mut s = Segmenter::new_at(&cfg, t0).unwrap();
        let first = dir.join("segment_00000.ts");
        let push = |s: &mut Segmenter, from_ms: u64, to_ms: u64| {
            for at in (from_ms..=to_ms).step_by(2500) {
                let now = t0 + Duration::from_millis(at);
                s.tick_at(now).unwrap();
                s.push_ts_at(&[0x47u8; 188], now).unwrap();
            }
        };
        push(&mut s, 0, 35_000);
        assert_eq!(s.media_sequence(), 1, "the first segment is out");
        push(&mut s, 37_500, 67_500);
        assert!(first.exists(), "32.5 s after its removal");
        push(&mut s, 70_000, 70_000);
        assert!(!first.exists(), "35 s after its removal");
    }

    #[cfg(feature = "serve")]
    #[test]
    fn serve_lookup_returns_none_after_grace_purge() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            mode: HlsMode::Live,
            segment_duration: Duration::from_secs(2),
            playlist_window: 3,
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        for _ in 0..6 {
            s.push_ts(&[0x47u8; 188]).unwrap();
            s.cut_with_duration(Some(Duration::from_secs(2))).unwrap();
        }
        // Advance past all availability windows.
        let far_future = Instant::now() + Duration::from_secs(3600);
        s.purge_grace(far_future);
        // segment_00000.ts is no longer in history or grace; lookup must return None.
        assert!(s.serve_lookup("segment_00000.ts").is_none());
    }

    #[cfg(feature = "serve")]
    #[test]
    fn serve_lookup_returns_none_for_arbitrary_names() {
        let dir = tmpdir();
        let cfg = HlsConfig {
            output_dir: dir.clone(),
            ..HlsConfig::default()
        };
        let mut s = Segmenter::new(cfg).unwrap();
        s.push_ts(&[0x47u8; 188]).unwrap();
        s.cut().unwrap();

        // Names never created by this segmenter → None regardless of form.
        for name in [
            "segment_99999.ts",
            "segment_../secret.ts",
            "../../etc/passwd",
            "segment_00000.ts\0.ts",
            "",
        ] {
            assert!(
                s.serve_lookup(name).is_none(),
                "unexpected Some for never-created name {name:?}"
            );
        }
    }
}
