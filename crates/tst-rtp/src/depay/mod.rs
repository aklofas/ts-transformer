//! RTP depacketization shared by the H.264 (RFC 6184) and H.265
//! (RFC 7798) depacketizers: the access unit they emit, their
//! configuration and their counters. The state machine is crate-private
//! (`core`); each codec contributes only its payload-header rules.
//!
//! **Stability: Stable** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).

pub(crate) mod core;
mod parameter_sets;

use tst_core::mpegts::common::Pts90khz;

/// A fully reassembled access unit (H.264 or H.265), ready for decoding or muxing.
///
/// The `annexb` buffer contains all NALUs concatenated in Annex B framing
/// (`[0,0,0,1]` start code before each NALU), in RTP packet order.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AccessUnit {
    /// Annex B–framed NALU bytes (one or more NALUs concatenated with
    /// `[0,0,0,1]` start codes).
    pub annexb: Vec<u8>,
    /// 90 kHz presentation timestamp, delivered in decode order, derived
    /// from the RTP timestamp.
    ///
    /// Zero-based at the first started AU (even one later dropped as
    /// poisoned, so the first emitted AU need not read 0); unwrapped across the 32-bit RTP
    /// timestamp rollover. Because RTP timestamps are presentation times sent in decode order, B-frame
    /// content produces non-monotonic PTS values — the depacketizer passes them
    /// through unaltered. DTS is not derivable from RTP; callers with B-frame
    /// sources must derive DTS themselves for `push_video_to_with_dts`.
    ///
    /// Values can be negative when a picture's presentation time lies before
    /// the anchor's (a backward presentation step right after the anchor,
    /// as B-frame content sends). An SSRC reset does not make them negative:
    /// the PTS is re-anchored there, one nominal frame step (3003 ticks at
    /// 90 kHz ≈ 30 fps) after the last emitted value. The same re-anchor
    /// happens when one SSRC restarts its timestamps: a step from one access
    /// unit to the next of more than 10 s back or more than one hour ahead.
    pub pts: Pts90khz,
    /// `true` if the access unit contains a random-access picture: an H.264
    /// IDR (NAL type 5) or an H.265 IRAP picture (BLA, IDR or CRA: types 16
    /// to 21).
    pub key_frame: bool,
    /// The RTP timestamp for this AU as carried in the RTP header.
    pub rtp_timestamp: u32,
}

/// Controls whether cached parameter sets are injected before random-access
/// pictures.
///
/// See the parameter-set cache section of the
/// [`H264Depacketizer`](crate::h264::H264Depacketizer) docs for the full
/// cache-and-injection contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ParameterSetInjection {
    /// No injection — pass NALUs through exactly as received.
    None,
    /// Give every access unit that holds a random-access picture (H.264: an
    /// IDR, which names the variant; H.265: a BLA, IDR or CRA picture) each
    /// cached parameter set (H.264: SPS, PPS; H.265: VPS, SPS, PPS; one per
    /// id) that it does not carry itself.
    /// The sets are written after an access unit delimiter the unit starts
    /// with, and after its own sets of an earlier kind.
    #[default]
    BeforeIdr,
}

/// Configuration for a depacketizer ([`H264Depacketizer`](crate::h264::H264Depacketizer)).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DepayConfig {
    /// Expected RTP payload type (7 bits).
    ///
    /// This field is carried here so that SDP negotiation can hand the receiver
    /// a single config object. The depacketizer's `feed` itself does **not**
    /// read it — the depacketizer processes whatever packet it is given,
    /// regardless of PT. PT filtering is the I/O layer's responsibility: the
    /// receiver ([`H264Receiver`](crate::h264::H264Receiver)) compares `header.payload_type`
    /// against this value before calling `feed`. Callers that source packets
    /// from a foreign mux or socket must filter PT upstream before feeding.
    pub payload_type: u8,
    /// Whether to inject cached parameter sets before random-access pictures.
    pub parameter_set_injection: ParameterSetInjection,
    /// Out-of-band parameter sets from SDP (`sprop-parameter-sets` for H.264;
    /// `sprop-vps`, `sprop-sps`, `sprop-pps` for H.265). Each element is one
    /// NAL unit with its header (H.264 SPS 7 / PPS 8; H.265 VPS 32 / SPS 33 /
    /// PPS 34), and several of a kind may be given: each is kept under its
    /// id (the last body given for an id is kept when it fits; a set whose
    /// id cannot be read is not kept). Seeded into the cache at construction, used by
    /// [`ParameterSetInjection::BeforeIdr`], and restored when the SSRC
    /// changes. They are taken in the order given, each one when it fits
    /// beside the ones taken before it inside 64 KiB (NAL bytes, no start
    /// codes; [`max_au_bytes`](Self::max_au_bytes) when that is smaller); a
    /// set that does not fit is not kept.
    pub initial_parameter_sets: Vec<Vec<u8>>,
    /// Maximum combined byte count for a single AU's accumulation buffers
    /// (`au_buf` + the open FU-A buffer). When this limit is exceeded the
    /// buffers are immediately cleared (memory released, not just flagged),
    /// the AU is poisoned, and [`DepayStats::aus_dropped_oversize`] is
    /// incremented. The drop is also counted in
    /// [`DepayStats::aus_dropped`] at the normal AU-boundary tick site.
    ///
    /// This bound closes a DoS vector: on an unconnected UDP socket (or a
    /// hostile interleaved RTSP server) an attacker can hold a constant RTP
    /// timestamp and send contiguous sequence numbers indefinitely, causing
    /// `au_buf` to grow without limit. The default (8 MiB) is generous for
    /// any real H.264 AU; lower the value in memory-constrained environments.
    ///
    /// The parameter sets the depacketizer keeps are held to 64 KiB, or to
    /// this value when it is smaller: the sets in effect (in-band and from
    /// [`initial_parameter_sets`](Self::initial_parameter_sets) together)
    /// hold at most that many bytes, and so do the sets kept from
    /// `initial_parameter_sets` alone, so up to twice that can be held in
    /// parameter sets. A set that would take the sets in effect past it is
    /// not kept. It still reaches the decoder in the access unit it came in,
    /// unless the set alone, with its start code, is over this value: that
    /// access unit is then dropped. When the source sent such a set in-band
    /// for an id in effect (announced or sent before), that id is out of
    /// effect until the source changes: nothing is injected for it, since
    /// the source has replaced the body held before. A body that fits later
    /// is kept for it again. A set sent in fragments whose access unit a
    /// fragment takes over this value is lost with that unit and takes its
    /// id out of effect the same way, also when the set alone would have fit
    /// (a whole set that fits is kept then). A set in an access unit already
    /// dropped when the bytes that hold its id arrive, whole or in fragments
    /// (a fragment can cut a set off at most 133 bytes into it), is not read:
    /// the body held before stays in effect. A key frame therefore grows by
    /// at most that many bytes plus four bytes a set (each injected set's
    /// start code). Injected sets count toward the access unit they are
    /// written into: a key frame whose missing sets do not fit beside it is
    /// dropped as oversize.
    ///
    /// A value of `0` is degenerate: every non-empty AU exceeds a zero cap and
    /// is dropped, so nothing is ever emitted. The Python and JVM config
    /// builders reject `0`; the raw Rust struct accepts it (documented here).
    pub max_au_bytes: usize,
}

impl Default for DepayConfig {
    fn default() -> Self {
        Self {
            payload_type: 96,
            parameter_set_injection: ParameterSetInjection::BeforeIdr,
            initial_parameter_sets: Vec::new(),
            max_au_bytes: 8 * 1024 * 1024, // 8 MiB
        }
    }
}

tst_core::binding_record! {
    /// RFC 6184 depacketizer counters: a frozen snapshot. All counters are
    /// cumulative since the receiver started listening (or since the RTSP
    /// session started).
    ///
    /// <!-- rust-only -->
    /// Returned by value from the depacketizer's `stats` (the struct is `Copy`).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct DepayStats {
        /// Number of unpoisoned AUs emitted, including the open AU that
        /// `flush()` completes when its marker never came (the H.264
        /// receiver flushes when its session ends or is cancelled, not at
        /// `close()`).
        pub aus_emitted: u64,
        /// Number of AUs discarded due to poisoning (seq gaps, F-bit, etc.).
        /// Includes AUs dropped for exceeding the configured maximum
        /// size (those are also counted in `aus_dropped_oversize`), and a
        /// poisoned AU that an SSRC change cut short; a sound open AU that
        /// an SSRC change discards is not counted.
        pub aus_dropped: u64,
        /// Number of AUs dropped specifically because their accumulated buffer
        /// size exceeded the configured maximum. Every oversize drop is
        /// also counted in `aus_dropped`.
        pub aus_dropped_oversize: u64,
        /// Number of RTP packets discarded (empty, reserved, interleaved
        /// types), and malformed ones, among them an H.265 fragmentation
        /// unit without data and a unit inside an aggregation packet or rebuilt
        /// from fragments that is itself an aggregation packet, a
        /// fragmentation unit, an interleaved-mode type or shorter than its
        /// header.
        pub packets_discarded: u64,
        /// Number of NALUs discarded (F-bit set, open FU at AU completion,
        /// etc.), including a reserved type inside an aggregation packet or
        /// rebuilt from fragments, and an open fragmentation unit given up
        /// because a fragment named another type.
        pub nalus_discarded: u64,
        /// Number of sequence-number gaps detected.
        pub seq_gaps: u64,
        /// Number of duplicate sequence numbers detected.
        pub duplicate_packets: u64,
        /// Number of times an in-band parameter set changed the cache: a
        /// set with an id the cache did not hold, or a new body for an id it
        /// held. The sets given at construction are not counted. After an
        /// SSRC change has returned the cache to those sets, the new
        /// source's first in-band set that differs from them counts again.
        pub parameter_set_updates: u64,
        /// Number of SSRC changes (source restarts) detected.
        pub ssrc_changes: u64,
    }
}
