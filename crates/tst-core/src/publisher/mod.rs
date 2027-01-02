//! Outbound-only, segment-aware sinks (HLS, future MPEG-DASH, ...).
//!
//! **Stability: Provisional** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
//!
//! Sits alongside [`crate::transport::Transport`] and
//! [`crate::transport::RecvTransport`] as a third trait family.
//!
//! Unlike `Transport`, a `Publisher` is outbound-only — there is no peer to
//! receive from. Unlike a simple byte sink, a `Publisher` is aware of segment
//! boundaries (e.g., HLS .ts segment cuts, .m3u8 playlist rotation).

use core::time::Duration;

/// A sink for MPEG-TS bytes that produces a segmented output stream.
pub trait Publisher {
    /// Concrete error type returned by this publisher.
    type Error: core::error::Error + Send + Sync + 'static;

    /// Push MPEG-TS bytes for the current segment.
    ///
    /// Bytes must be a whole multiple of 188.  The publisher is free to
    /// buffer; segment cuts happen at the next [`cut_segment`] call or
    /// when the configured segment duration cap is reached.
    ///
    /// [`cut_segment`]: Self::cut_segment
    fn push_ts(&mut self, ts_bytes: &[u8]) -> Result<(), Self::Error>;

    /// [`push_ts`](Self::push_ts) for bytes that a muxer has just made: the
    /// `MuxPublisher` pipeline shell pushes with this.
    ///
    /// A publisher that cuts on the wall clock may cut such a stream one push
    /// early, to list a true duration (HLS), where it leaves the timing of a
    /// relayed stream alone. The default calls `push_ts`, and an implementor
    /// has no need to override it unless it does the same. A publisher that
    /// wraps another one forwards it to the inner one: with the default, the
    /// inner publisher would take the stream for a relayed one.
    fn push_muxed_ts(&mut self, ts_bytes: &[u8]) -> Result<(), Self::Error> {
        self.push_ts(ts_bytes)
    }

    /// Cut the open segment if the publisher's own clock says that a cut is
    /// due now, and answer whether it did.
    ///
    /// The `MuxPublisher` pipeline shell calls this before it muxes each unit
    /// that is not video. After `true` it muxes the program tables (PAT, PMT)
    /// ahead of the unit, so that the new segment begins with them (RFC 8216
    /// §3.2). A cut made inside [`push_muxed_ts`](Self::push_muxed_ts) comes
    /// too late for that: a publisher that cuts by its own clock makes the cut
    /// here, and once it has been asked, not there. The call comes with every
    /// such unit, so it must be cheap when nothing is due.
    ///
    /// After an error here or from a `cut_segment` method, the shell reads
    /// [`PublisherStats::current_segment_age`]: with `None`, the cut closed
    /// the segment before it failed, the tables go ahead of the next unit,
    /// and the shell times the next segment from its own first video access
    /// unit.
    ///
    /// The default, for a publisher that does not cut by its own clock, cuts
    /// nothing and answers `false`. A publisher that wraps another one
    /// forwards it together with `push_muxed_ts`; one that does not forward it
    /// keeps the inner publisher's cuts inside the pushes. A relay that calls
    /// `push_ts` is not asked: its tables come where the relayed stream has
    /// them.
    fn cut_if_due(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }

    /// Hint that the next call to [`push_ts`] should start a new segment.
    ///
    /// Callers should invoke this on keyframe boundaries (IDR / I-frame)
    /// so segments are decodable from byte zero.  May be a no-op for
    /// publishers that segment purely on duration.
    ///
    /// [`push_ts`]: Self::push_ts
    fn cut_segment(&mut self) -> Result<(), Self::Error>;

    /// Hint that the next call to [`push_ts`] should start a new segment,
    /// supplying the media-presentation duration of the segment being
    /// closed (derived from PTS, not wall-clock).
    ///
    /// Publishers that emit per-segment durations (e.g. HLS `#EXTINF`) should
    /// record `media_duration` rather than measuring wall-clock ingestion
    /// time — RFC 8216 §4.3.2.1 defines a segment's duration in terms of
    /// media-presentation time. The `MuxPublisher` pipeline shell derives
    /// `media_duration` from the PTS span of the segment and calls this
    /// method; raw `push_ts` callers without PTS keep the wall-clock fallback.
    /// The HLS publisher lists its target duration instead of a
    /// `media_duration` that would round above it.
    ///
    /// The default implementation ignores `media_duration` and delegates to
    /// [`cut_segment`], so existing publishers keep compiling unchanged.
    ///
    /// [`push_ts`]: Self::push_ts
    /// [`cut_segment`]: Self::cut_segment
    fn cut_segment_with_duration(&mut self, media_duration: Duration) -> Result<(), Self::Error> {
        let _ = media_duration;
        self.cut_segment()
    }

    /// Close the open segment with `media_duration`, as
    /// [`cut_segment_with_duration`](Self::cut_segment_with_duration) does, and
    /// mark the next segment as starting a new timestamp sequence (RFC 8216
    /// §4.3.2.3). The `MuxPublisher` shell calls this after an encoder reset or
    /// a forward gap; the default ignores the marker.
    fn cut_segment_discontinuous(&mut self, media_duration: Duration) -> Result<(), Self::Error> {
        self.cut_segment_with_duration(media_duration)
    }

    /// The longest a segment may run, in media time, when the publisher
    /// advertises a fixed bound to its clients (the HLS target duration).
    ///
    /// The `MuxPublisher` pipeline shell reads this once at construction.
    /// `Some(d)`: it cuts on the first keyframe at or after `d` of media time
    /// and force-cuts early enough that, at a steady frame cadence, every
    /// segment rounds to at most the advertised bound; the shell's
    /// `Segmented` transport documents the exact rules. `None` (the
    /// default): every keyframe after the first cuts.
    fn segment_duration(&self) -> Option<Duration> {
        None
    }

    /// The shell tells the publisher that keyframes, not the wall clock,
    /// will drive its cuts.
    ///
    /// The `MuxPublisher` pipeline shell calls this before the first bytes
    /// of every video access unit, when [`segment_duration`] is `Some`; a
    /// unit the muxer refuses has no bytes and no call. It closes nothing: a
    /// publisher with a wall-clock fallback (HLS) does not cut on the wall
    /// clock while these calls keep coming, so the segment already open,
    /// even one that metadata or audio opened before the first video access
    /// unit, is cut by the shell's media-time bound. The default does
    /// nothing.
    ///
    /// [`segment_duration`]: Self::segment_duration
    fn keyframe_driven(&mut self) {}

    /// How many segments the publisher has ended by itself although explicit
    /// cuts drive it: cut on its own clock because no cut came (HLS: video
    /// stopped while metadata or audio went on), or given up after a failed
    /// write.
    ///
    /// The `MuxPublisher` pipeline shell reads this before it cuts: the
    /// segment that follows does not start where the shell's last one did, so
    /// the shell leaves its duration to the publisher. The default, for a
    /// publisher that never ends one by itself, is 0.
    fn forced_cuts(&self) -> u64 {
        0
    }

    /// Cleanly finalize: flush pending segment, write a terminating
    /// playlist tag (e.g., HLS `#EXT-X-ENDLIST`), tear down sinks.
    ///
    /// Consumes `self`.  After this returns the publisher's resources
    /// (HTTP server, file handles, runtime) are released.
    fn finish(self) -> Result<(), Self::Error>
    where
        Self: Sized;

    /// Snapshot of publisher health.  Cheap to call (read-only over
    /// atomic counters).
    fn stats(&self) -> PublisherStats;
}

/// Universal cross-publisher stats.
///
/// Concrete impls expose richer stats via an inherent `stats() -> ConcreteStats`
/// method that this trait method projects from.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct PublisherStats {
    /// Segments begun so far. The HLS publisher counts the segment being
    /// written too, and takes back one it gives up after a failed write, so
    /// the number can go down.
    pub segments_written: u64,
    /// Total bytes pushed (counts toward whatever sink the publisher uses;
    /// for HLS this is bytes written to .ts files).
    pub bytes_written: u64,
    /// Wall-clock age of the segment currently open for writes.  `None`
    /// when no segment is open (between cuts or before first push).
    pub current_segment_age: Option<Duration>,
    /// Duration of the most recently completed segment. The HLS publisher
    /// gives the length its playlist lists: the media duration given with the
    /// cut, else the time the segment was open, held to the target duration.
    pub last_segment_duration: Option<Duration>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal Publisher impl proving the trait is object-safe-via-generics
    /// and that `finish` consumes self correctly.
    struct NoopPublisher {
        segments: u64,
        bytes: u64,
    }

    #[derive(Debug, thiserror::Error)]
    #[error("noop")]
    struct NoopErr;

    impl Publisher for NoopPublisher {
        type Error = NoopErr;
        fn push_ts(&mut self, ts: &[u8]) -> Result<(), NoopErr> {
            self.bytes += ts.len() as u64;
            Ok(())
        }
        fn cut_segment(&mut self) -> Result<(), NoopErr> {
            self.segments += 1;
            Ok(())
        }
        fn finish(self) -> Result<(), NoopErr> {
            Ok(())
        }
        fn stats(&self) -> PublisherStats {
            PublisherStats {
                segments_written: self.segments,
                bytes_written: self.bytes,
                ..Default::default()
            }
        }
    }

    #[test]
    fn default_cut_with_duration_delegates_to_cut_segment() {
        let mut p = NoopPublisher {
            segments: 0,
            bytes: 0,
        };
        p.cut_segment_with_duration(core::time::Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            p.stats().segments_written,
            1,
            "default impl must delegate to cut_segment"
        );
    }

    #[test]
    fn default_segment_duration_is_none() {
        let p = NoopPublisher {
            segments: 0,
            bytes: 0,
        };
        assert_eq!(p.segment_duration(), None);
    }
}
