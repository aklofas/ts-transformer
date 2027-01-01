//! Published-mount state and the handles given back to the application.
//!
//! A publish mount's byte flow has two sinks fed from one `emit` call:
//! the mount's `broadcast::Sender<Bytes>` (TS payload bytes, the same
//! fanout a muxer-backed [`super::super::mount::MountState`] uses to
//! re-serve PLAY readers) and an application-facing bounded mpsc channel
//! (whole RTP packets, PT 33) that [`PublishMountHandle::into_recv_transport`]
//! hands out as an [`RtpRecvTransport`] — the SAME constructor the RTSP
//! *client*'s TCP-interleaved path uses, so `DemuxReceiver` and every
//! binding's receiver work against a publish mount unchanged.
//!
//! The mount's publisher slot is exclusive and carries a generation:
//!
//! ```text
//!   Free ──── try_begin_publisher ───► Held(g) ──── end_publisher ───► Free (g + 1)
//!    │                                   │
//!    └───────────────── close ───────────┴──────────────────────────► Closed
//! ```
//!
//! A claim on a `Held` or `Closed` slot returns `None`. Ending a held
//! publisher empties the slot and bumps the generation, so a stale
//! publisher reference is observably out of date; `close` does the same
//! and then keeps the slot shut for good.
//!
//! A mount whose resolved `end_on_publisher_exit` option is set (see
//! [`PublishMountConfig`]) treats the exit of a publisher that reached
//! RECORD as the end of the stream: `end_publisher` performs `close`, so the application transport
//! reads `Closed` and later ANNOUNCEs are refused.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use bytes::Bytes;

use crate::cancel::RtpCancelHandle;
use crate::error::RtspServerError;
use crate::klv::align::ClockAlignment;
use crate::transport::RtpRecvTransport;
use tst_core::transport::{EndReason, EndReasonHandle};

/// The application side of a publish mount, under one lock so a take and
/// a close never interleave.
#[derive(Default)]
struct AppSide {
    /// Producer side of the channel: `None` until [`PublishMountState::take_app_rx`]
    /// creates the channel, and again once [`PublishMountState::close`] has
    /// run — a dropped `SyncSender` is what makes the receiver observe
    /// `Disconnected`.
    tx: Option<std::sync::mpsc::SyncSender<Bytes>>,
    /// The receiver has been handed out; a second take returns `None`
    /// (`RtspServerError::TransportTaken`). [`PublishMountState::emit`]
    /// sends nothing before the take: a late `into_recv_transport()`
    /// caller must not read a backlog queued before it took the transport
    /// (possibly from an earlier publisher generation), and no frame
    /// counts in `frames_dropped_app` — there was no queue to drop from.
    taken: bool,
    /// [`PublishMountState::close`] has run: a later take builds a
    /// channel whose sender is already dropped, so the transport reads
    /// `Closed`.
    closed: bool,
}

/// Server-wide publisher counters behind [`crate::rtsp::server::ServerStats`]'s
/// `active_publishers`, `total_rtp_packets_received` and
/// `total_rtp_bytes_received`. One instance lives in `ServerState`; every
/// publish mount holds an `Arc` of it, so the receive path ticks it
/// without taking any server lock.
///
/// Relaxed atomics, updated next to (not under) the mount's stats mutex:
/// a snapshot read while a packet is being counted may see the server
/// totals one packet apart from the per-mount counters.
#[derive(Debug, Default)]
pub(crate) struct ServerCounters {
    /// Publish mounts whose publisher slot is held. Moved only by the
    /// slot's own transitions under its mutex
    /// ([`PublishMountState::try_begin_publisher`] and
    /// [`PublishMountState::end_publisher`], which every release path
    /// reaches), so it cannot drift from the slots.
    pub(crate) active_publishers: AtomicUsize,
    /// RTP packets received from publishers, across every publish mount.
    pub(crate) rtp_packets_received: AtomicU64,
    /// Bytes of those RTP packets, headers included.
    pub(crate) rtp_bytes_received: AtomicU64,
}

/// The publisher slot of a publish mount, under one mutex so a claim and a
/// close never interleave.
#[derive(Default)]
pub(crate) struct PublisherSlot {
    /// The publisher holding the mount, if any.
    pub(crate) info: Option<PublisherInfo>,
    /// [`PublishMountState::close`] has run: the slot can never be claimed
    /// again, so an ANNOUNCE that found the mount before
    /// `remove_mount`/`stop()` closed it is refused (`403`) rather than
    /// counted as a publisher of a mount nothing reads.
    pub(crate) closed: bool,
}

/// Internal per-mount state for a publish mount. Held inside
/// `ServerState::mounts` as `Arc<PublishMountState>` (via
/// `MountEntry::Publish`). Public surface is via [`PublishMountHandle`]
/// only.
pub(crate) struct PublishMountState {
    pub(crate) path: String,
    /// Created by an ANNOUNCE on an unregistered path (see
    /// `RtspServerBuilder::accept_unregistered_publishers`), not by
    /// `add_publish_mount`. Only these count toward
    /// [`crate::rtsp::server::ON_DEMAND_MOUNT_CAP`], counted under the
    /// mounts lock, so removing the entry from the table is what frees a
    /// slot.
    pub(crate) on_demand: bool,
    /// The resolved per-mount option: a publisher's exit closes the mount.
    pub(crate) end_on_publisher_exit: bool,
    /// Broadcast sender — TS payload bytes, re-serving PLAY readers.
    /// Fed by [`Self::emit`]'s `ts` argument, same as a muxer-backed
    /// mount's `MountState::fanout`.
    pub(crate) fanout: tokio::sync::broadcast::Sender<Bytes>,
    /// The application-facing bridge: a bounded mpsc channel of
    /// [`app_queue_bound`] frames, allocated by [`Self::take_app_rx`]
    /// (about 263 KB preallocated) rather than here, so a mount whose
    /// transport is never taken (an idle on-demand mount) costs only its
    /// reader broadcast. See [`AppSide`].
    app: Mutex<AppSide>,
    /// Shared with every `RtpRecvTransport` built from this mount (there
    /// is at most one live at a time, enforced by the take-once
    /// [`AppSide::taken`]) so [`PublishMountHandle::cancel`] can wake a
    /// parked `recv_bytes` from any thread, exactly like a real
    /// TCP-interleaved transport's cancel handle.
    app_cancel: Arc<RtpCancelHandle>,
    /// Shared with the `RtpRecvTransport` built from this mount so
    /// [`Self::close`] can record `CleanTeardown` before dropping the
    /// channel's sender — the same first-writer-wins remap
    /// `recv_bytes_inner` already applies when the RTSP client's thread
    /// records `CleanTeardown` before closing its media queue. Without
    /// this, a dropped `SyncSender` is indistinguishable from a wire
    /// failure and the transport would report `Broken`, not `Closed`.
    app_end_reason: EndReasonHandle,
    /// `pub(crate)` so the publisher handlers' own test module
    /// (`publish::handlers::tests`, a sibling of this module) can assert
    /// directly on the slot and generation counter.
    pub(crate) publisher: Mutex<PublisherSlot>,
    pub(crate) generation: AtomicU64,
    stats: Mutex<PublishMountStatsInner>,
    /// Mount-level dropped-frame total for PLAY readers lagging behind
    /// the fanout — mirrors `MountState::frames_dropped`. Lives outside
    /// `stats` so a lagging peer's fanout task can bump it without
    /// contending on the push-path stats mutex.
    pub(crate) frames_dropped_readers: Arc<AtomicU64>,
    /// The server's publisher counters (see [`ServerCounters`]).
    counters: Arc<ServerCounters>,
}

/// The reasons the application transport of a publish mount can end with
/// (see `tst_core::transport::EndReason`'s table): the server closing the
/// mount, or the caller cancelling the transport it was handed.
pub(crate) fn mount_transport_can_end_with(r: &EndReason) -> bool {
    matches!(r, EndReason::CleanTeardown | EndReason::Cancelled)
}

/// Record why a mount's application transport ended (first writer wins).
fn record_mount_end(h: &EndReasonHandle, r: EndReason) {
    debug_assert!(
        mount_transport_can_end_with(&r),
        "a publish mount's transport cannot end with {r:?}"
    );
    h.record(r);
}

/// Per-mount options for [`RtspServer::add_publish_mount_with`](crate::RtspServer::add_publish_mount_with).
///
/// Every field left unset inherits the server-wide default.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct PublishMountConfig {
    end_on_publisher_exit: Option<bool>,
}

impl PublishMountConfig {
    /// Options that inherit every server-wide default.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// End the mount's application transport when a publisher that reached
    /// RECORD leaves (`true`), or keep it open for the next publisher
    /// (`false`). Unset,
    /// the mount follows
    /// [`RtspServerBuilder::end_publish_mount_on_publisher_exit`](crate::RtspServerBuilder::end_publish_mount_on_publisher_exit).
    #[must_use]
    pub fn end_on_publisher_exit(mut self, yes: bool) -> Self {
        self.end_on_publisher_exit = Some(yes);
        self
    }

    /// The effective value against the server-wide default.
    pub(crate) fn resolve(&self, server_default: bool) -> bool {
        self.end_on_publisher_exit.unwrap_or(server_default)
    }
}

impl PublishMountState {
    /// Construct a fresh `PublishMountState`. `fanout_capacity` sizes
    /// the PLAY-reader broadcast (mirrors `MountState::new`); the
    /// application-facing bridge, created when the transport is taken, is
    /// sized at [`app_queue_bound`] frames (drop-newest past the bound,
    /// never block the publisher).
    /// `counters` is the server's [`ServerCounters`].
    #[cfg(test)]
    pub(crate) fn new(
        path: &str,
        fanout_capacity: usize,
        counters: Arc<ServerCounters>,
    ) -> Arc<Self> {
        Self::build(path, fanout_capacity, false, false, counters)
    }

    /// [`Self::new`] with the resolved `end_on_publisher_exit` option.
    pub(crate) fn new_with_exit(
        path: &str,
        fanout_capacity: usize,
        end_on_publisher_exit: bool,
        counters: Arc<ServerCounters>,
    ) -> Arc<Self> {
        Self::build(
            path,
            fanout_capacity,
            false,
            end_on_publisher_exit,
            counters,
        )
    }

    /// [`Self::new`] for a mount an ANNOUNCE creates on demand
    /// (`on_demand` set).
    #[cfg(test)]
    pub(crate) fn new_on_demand(
        path: &str,
        fanout_capacity: usize,
        counters: Arc<ServerCounters>,
    ) -> Arc<Self> {
        Self::build(path, fanout_capacity, true, false, counters)
    }

    /// [`Self::new_on_demand`] with the resolved `end_on_publisher_exit`
    /// option.
    pub(crate) fn new_on_demand_with_exit(
        path: &str,
        fanout_capacity: usize,
        end_on_publisher_exit: bool,
        counters: Arc<ServerCounters>,
    ) -> Arc<Self> {
        Self::build(path, fanout_capacity, true, end_on_publisher_exit, counters)
    }

    fn build(
        path: &str,
        fanout_capacity: usize,
        on_demand: bool,
        end_on_publisher_exit: bool,
        counters: Arc<ServerCounters>,
    ) -> Arc<Self> {
        let (fanout, _rx) = tokio::sync::broadcast::channel(fanout_capacity.max(1));
        Arc::new(Self {
            path: path.to_string(),
            on_demand,
            end_on_publisher_exit,
            fanout,
            app: Mutex::new(AppSide::default()),
            app_cancel: RtpCancelHandle::new(),
            app_end_reason: EndReasonHandle::default(),
            publisher: Mutex::new(PublisherSlot::default()),
            generation: AtomicU64::new(0),
            stats: Mutex::new(PublishMountStatsInner::default()),
            frames_dropped_readers: Arc::new(AtomicU64::new(0)),
            counters,
        })
    }

    /// One frame to both sinks. `ts` = TS payload for readers; `rtp` =
    /// whole RTP packet (PT 33) for the app. A full application channel
    /// drops `rtp` (newest) and ticks `frames_dropped_app`; the reader
    /// fanout never blocks or drops here (a lagging reader's own fanout
    /// task tracks its drops via `frames_dropped_readers`, same as a
    /// muxer-backed mount).
    ///
    /// Before [`Self::take_app_rx`] has run there is no channel and the
    /// application side isn't attempted at all (see [`AppSide::taken`])
    /// — `frames_emitted` still counts the frame (readers got it), but
    /// `frames_dropped_app` does not, since nothing was dropped.
    ///
    /// `frames_emitted` is counted before the frame is offered to either
    /// sink, so an application that has read a frame always sees it
    /// counted; `frames_dropped_app` is counted after the full channel
    /// refused it.
    pub(crate) fn emit(&self, ts: Bytes, rtp: Bytes) {
        self.tick(|s| s.frames_emitted += 1);
        let _ = self.fanout.send(ts); // no readers → Err, fine
        let dropped = match &self.app.lock().unwrap_or_else(|e| e.into_inner()).tx {
            Some(tx) => matches!(
                tx.try_send(rtp),
                Err(std::sync::mpsc::TrySendError::Full(_))
            ),
            // Not taken yet, or closed: nothing to count.
            None => false,
        };
        if dropped {
            self.tick(|s| s.frames_dropped_app += 1);
        }
    }

    /// Claim the publisher slot. Returns the claimed slot's generation, or
    /// `None` if another publisher already holds it (the slot is exclusive
    /// — only one ANNOUNCE/RECORD session may feed a mount at a time) or
    /// the mount was closed (see [`PublisherSlot::closed`]).
    pub(crate) fn try_begin_publisher(&self, mut info: PublisherInfo) -> Option<u64> {
        let mut g = self.publisher.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed || g.info.is_some() {
            return None;
        }
        let generation = self.generation.load(Ordering::Relaxed);
        info.generation = generation;
        g.info = Some(info);
        self.counters
            .active_publishers
            .fetch_add(1, Ordering::Relaxed);
        Some(generation)
    }

    /// Whether the publisher slot is still held by the claim
    /// [`Self::try_begin_publisher`] returned `generation` for. `false`
    /// once that publisher ended or the mount was closed (`stop()`,
    /// `remove_mount()`), even if another publisher has claimed it since.
    pub(crate) fn holds_publisher(&self, generation: u64) -> bool {
        self.publisher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .info
            .as_ref()
            .is_some_and(|i| i.generation == generation)
    }

    /// Release the publisher slot (RECORD session ended). Bumps
    /// `generation` so a stale publisher reference is observably out of
    /// date. By default the application transport stays open — a reader
    /// waiting on `into_recv_transport`'s output just sees the stream
    /// idle until the next publisher begins; a mount with
    /// `end_on_publisher_exit` set closes instead ([`Self::close`]).
    pub(crate) fn end_publisher(&self) {
        if self.end_on_publisher_exit {
            self.close();
            return;
        }
        let mut g = self.publisher.lock().unwrap_or_else(|e| e.into_inner());
        self.release_slot(&mut g);
    }

    /// Undo a claim that never became a live publisher (a refused or failed
    /// ANNOUNCE). Releases the slot like [`Self::end_publisher`] without
    /// closing the mount, whatever `end_on_publisher_exit` says: rolling back
    /// a claim is not a publisher leaving.
    pub(crate) fn rollback_claim(&self) {
        let mut g = self.publisher.lock().unwrap_or_else(|e| e.into_inner());
        self.release_slot(&mut g);
    }

    /// Empty the slot under its held mutex: bump `generation` and the
    /// server's publisher count if a publisher held it, else nothing.
    fn release_slot(&self, slot: &mut PublisherSlot) {
        if slot.info.take().is_some() {
            self.generation.fetch_add(1, Ordering::Relaxed);
            self.counters
                .active_publishers
                .fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Count one RTP packet of `len` bytes received from the publisher,
    /// on the mount and in the server totals (see [`ServerCounters`] for
    /// how far apart the two may read).
    pub(crate) fn count_received(&self, len: usize) {
        self.counters
            .rtp_packets_received
            .fetch_add(1, Ordering::Relaxed);
        self.counters
            .rtp_bytes_received
            .fetch_add(len as u64, Ordering::Relaxed);
        self.tick(|s| {
            s.rtp_packets_received += 1;
            s.bytes_received += len as u64;
        });
    }

    /// Create the application-facing bridge and take its consumer side.
    /// Used by [`PublishMountHandle::into_recv_transport`] — take-once, so
    /// a second call (from another clone of the handle) sees `None`. After
    /// [`Self::close`] the channel's sender is dropped at once, so the
    /// receiver reads a disconnect.
    pub(crate) fn take_app_rx(&self) -> Option<std::sync::mpsc::Receiver<Bytes>> {
        let mut app = self.app.lock().unwrap_or_else(|e| e.into_inner());
        if app.taken {
            return None;
        }
        app.taken = true;
        let (tx, rx) = std::sync::mpsc::sync_channel(app_queue_bound());
        if !app.closed {
            app.tx = Some(tx);
        }
        Some(rx)
    }

    /// Permanently close the application transport: drops the channel's
    /// sender (and makes a later take build one already dropped) so a
    /// parked (or future) `recv_bytes` on the transport this mount
    /// handed out observes a clean disconnect, reported as
    /// `TransportError::Closed` — not `Broken` — because
    /// `app_end_reason` records `CleanTeardown` first (see the field
    /// doc). Also ends the current publisher, if any, and refuses every
    /// later claim (see [`PublisherSlot::closed`]). Called by
    /// [`crate::rtsp::server::RtspServer::stop`],
    /// [`crate::rtsp::server::RtspServer::remove_mount`] and the server's
    /// `Drop`, and by `end_publisher` when the mount ends on publisher
    /// exit; otherwise a publisher leaving does not close the transport (a
    /// reader stays attached across publisher churn).
    ///
    /// Takes the `app` mutex, releases it, then takes the `publisher`
    /// mutex: the two are never held together.
    pub(crate) fn close(&self) {
        record_mount_end(&self.app_end_reason, EndReason::CleanTeardown);
        {
            let mut app = self.app.lock().unwrap_or_else(|e| e.into_inner());
            app.closed = true;
            app.tx = None;
        }
        let mut slot = self.publisher.lock().unwrap_or_else(|e| e.into_inner());
        slot.closed = true;
        self.release_slot(&mut slot);
    }

    /// Test-only: whether the application-facing channel exists.
    #[cfg(test)]
    pub(crate) fn app_channel_allocated(&self) -> bool {
        self.app.lock().unwrap().tx.is_some()
    }

    /// Mutate the stats accumulator under its mutex.
    pub(crate) fn tick(&self, f: impl FnOnce(&mut PublishMountStatsInner)) {
        let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut s);
    }

    /// Snapshot of cumulative + live mount stats. Mutates nothing.
    pub(crate) fn stats_snapshot(&self) -> PublishMountStats {
        let inner = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        PublishMountStats {
            rtp_packets_received: inner.rtp_packets_received,
            bytes_received: inner.bytes_received,
            malformed_packets: inner.malformed_packets,
            source_rejected: inner.source_rejected,
            frames_emitted: inner.frames_emitted,
            frames_dropped_app: inner.frames_dropped_app,
            frames_dropped_readers: self.frames_dropped_readers.load(Ordering::Relaxed),
            aus_emitted: inner.aus_emitted,
            aus_dropped: inner.aus_dropped,
            aus_reordered: inner.aus_reordered,
            klv_units_emitted: inner.klv_units_emitted,
            klv_units_dropped: inner.klv_units_dropped,
            alignment: inner.alignment,
            alignment_steps: inner.alignment_steps,
            ssrc_changes: inner.ssrc_changes,
            generation: self.generation.load(Ordering::Relaxed),
            peer_count: self.fanout.receiver_count(),
        }
    }
}

/// Bound of a publish mount's application-facing channel, in frames.
///
/// An elementary publisher's muxer emits a whole access unit in one
/// synchronous burst, so the channel must hold the largest AU the H.264
/// depacketizer emits (its default `max_au_bytes`, 8 MiB) even when the
/// application thread is not scheduled during the burst: the AU's TS
/// packets (⌈8 MiB / 184⌉ = 45 591) in 7-packet frames is 6 513 frames,
/// plus 64 frames of headroom for PSI, PCR and KLV — 6 577 frames, about
/// 8.7 MB of 1 328-byte RTP packets when full. The queue holds only what
/// the application has not read yet, and nothing waits for room in it: it
/// fills when the application stops reading, or when frames come faster
/// than it reads. Held KLV released in the same burst narrows the
/// headroom; see [`PublishMountStats::frames_dropped_app`].
pub(crate) fn app_queue_bound() -> usize {
    super::limits::PublishLimits::DEFAULT.app_queue_frames()
}

/// Which publisher currently (or most recently) holds the mount's
/// publisher slot.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PublisherInfo {
    /// Address of the publisher's RTSP control connection.
    pub peer: SocketAddr,
    /// Wire shape the publisher's ANNOUNCE declared.
    pub shape: super::PublishShape,
    /// When the ANNOUNCE claimed the mount.
    pub since: SystemTime,
    /// The mount's publisher generation while this publisher holds it
    /// (the count of publishers that ended on this mount before it).
    pub generation: u64,
}

/// Internal stats accumulator. Public [`PublishMountStats`] snapshot
/// derived from this plus [`PublishMountState::frames_dropped_readers`],
/// `generation`, and the fanout's live subscriber count.
#[derive(Debug, Clone)]
pub(crate) struct PublishMountStatsInner {
    pub(crate) rtp_packets_received: u64,
    pub(crate) bytes_received: u64,
    pub(crate) malformed_packets: u64,
    pub(crate) source_rejected: u64,
    pub(crate) frames_emitted: u64,
    pub(crate) frames_dropped_app: u64,
    pub(crate) aus_emitted: u64,
    pub(crate) aus_dropped: u64,
    pub(crate) aus_reordered: u64,
    pub(crate) klv_units_emitted: u64,
    pub(crate) klv_units_dropped: u64,
    pub(crate) alignment: ClockAlignment,
    pub(crate) alignment_steps: u64,
    pub(crate) ssrc_changes: u64,
}

impl Default for PublishMountStatsInner {
    fn default() -> Self {
        Self {
            rtp_packets_received: 0,
            bytes_received: 0,
            malformed_packets: 0,
            source_rejected: 0,
            frames_emitted: 0,
            frames_dropped_app: 0,
            aus_emitted: 0,
            aus_dropped: 0,
            aus_reordered: 0,
            klv_units_emitted: 0,
            klv_units_dropped: 0,
            alignment: ClockAlignment::NotApplicable,
            alignment_steps: 0,
            ssrc_changes: 0,
        }
    }
}

tst_core::binding_record! {
    /// Frozen snapshot of a publish mount's stats. Counters are cumulative
    /// over the mount's life, across publishers.
    ///
    /// <!-- rust-only -->
    /// Snapshot of [`PublishMountHandle::stats`].
    #[derive(Debug, Clone, Default)]
    #[non_exhaustive]
    pub struct PublishMountStats {
        /// RTP packets received from publishers, counted before validation.
        pub rtp_packets_received: u64,
        /// Bytes of those RTP packets, headers included.
        pub bytes_received: u64,
        /// Packets dropped as unusable: not RTP, the wrong payload type, an
        /// invalid MP2T payload, or an interleaved frame on an unknown channel.
        pub malformed_packets: u64,
        /// Packets dropped because they were not from the publisher's source:
        /// UDP datagrams from an IP other than the publisher's control
        /// connection, and RTP packets of another SSRC while a track's own
        /// source is live. A track takes one SSRC at a time: the first valid
        /// packet's, then another only once that one has been quiet for a
        /// second, or at once for the first new SSRC within a second after a
        /// RECORD the server answered 200, unless the track's own source has
        /// sent since that RECORD (see [`Self::ssrc_changes`]). A track that sends
        /// less than one packet a second is quiet between its packets, so it
        /// refuses nothing. A packet refused for its SSRC is also counted in
        /// [`Self::rtp_packets_received`] and [`Self::bytes_received`]; a
        /// datagram from another IP is not.
        pub source_rejected: u64,
        /// Frames emitted to the mount's sinks (PLAY readers and the
        /// application transport).
        pub frames_emitted: u64,
        /// Frames dropped because the application transport's queue was full.
        /// The queue holds 6 577 frames (about 8.7 MB): one maximum-size
        /// (8 MiB) elementary access unit, re-muxed, plus 64 frames of
        /// headroom. It fills when the application stops reading, or when
        /// frames come faster than it reads. Held KLV released in one burst
        /// (up to the 4 MiB / 4 096-unit hold) takes at least one frame for
        /// each unit, so 4 096 frames for a hold full of small units and more
        /// than 7 000 for some mixes of sizes: alone, or together with an
        /// access unit, it can overflow the queue, also while the application
        /// reads.
        pub frames_dropped_app: u64,
        /// Frames dropped across PLAY readers that lagged behind the fan-out.
        pub frames_dropped_readers: u64,
        /// Access units emitted by an elementary-shape adapter.
        pub aus_emitted: u64,
        /// Access units an elementary-shape adapter dropped.
        pub aus_dropped: u64,
        /// Access units an elementary-shape adapter muxed with a PTS below one
        /// it had already muxed: a publisher sending B-frames (RTP carries
        /// presentation times in decode order). They are still muxed, but the
        /// re-muxed TS carries a PTS and no DTS, so a player slaved to its PCR
        /// may show them late. Nonzero means the publisher uses B-frames.
        pub aus_reordered: u64,
        /// KLV units emitted by an elementary-shape adapter.
        pub klv_units_emitted: u64,
        /// KLV units an elementary-shape adapter dropped: damaged or oversize
        /// on the wire, past the hold's bounds (4 096 units or 4 MiB, held
        /// for alignment and waiting for the video together; two seconds
        /// without a video track, or ten seconds placed but not reached by
        /// the video), held at a source restart, placed before the video's
        /// first frame, or refused by the muxer.
        pub klv_units_dropped: u64,
        /// How the current publisher's tracks are aligned to one clock.
        pub alignment: ClockAlignment,
        /// Times a new clock mapping replaced the previous one.
        pub alignment_steps: u64,
        /// Source restarts taken on a publisher's tracks: each time a track
        /// (an elementary publisher's video or KLV track, an MPEG-TS
        /// publisher's one track) took a new RTP SSRC in place of its current
        /// one mid-session, counted once per change per track. Packets of
        /// another SSRC that were refused change nothing and are counted in
        /// [`Self::source_rejected`] instead. On an elementary track the
        /// depacketizer and its clock alignment restart (KLV units held at
        /// that moment are dropped and counted in
        /// [`Self::klv_units_dropped`]); RTCP sender reports are only taken
        /// from a track's current SSRC.
        pub ssrc_changes: u64,
        /// Publishers that have ended on this mount.
        pub generation: u64,
        /// Live PLAY readers subscribed to the mount's fan-out.
        pub peer_count: usize,
    }
}

/// Public mount surface for a publish mount. Returned by
/// [`crate::rtsp::server::RtspServer::add_publish_mount`]. Cloning is
/// cheap (clones the `Arc`); the application transport, however, is
/// take-once — see [`Self::into_recv_transport`].
#[derive(Clone)]
pub struct PublishMountHandle {
    pub(crate) state: Arc<PublishMountState>,
}

impl PublishMountHandle {
    /// The mount path registered via `add_publish_mount("/path")`.
    pub fn mount_path(&self) -> &str {
        &self.state.path
    }

    /// Live subscriber count on the reader broadcast channel (PLAY
    /// readers re-served from the publisher's TS bytes).
    pub fn peer_count(&self) -> usize {
        self.state.fanout.receiver_count()
    }

    /// Current publisher generation — bumped every time a publisher's
    /// RECORD session ends (see `PublishMountState::end_publisher`).
    pub fn generation(&self) -> u64 {
        self.state.generation.load(Ordering::Relaxed)
    }

    /// The current publisher, if one holds the mount's publisher slot.
    pub fn publisher(&self) -> Option<PublisherInfo> {
        self.state
            .publisher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .info
            .clone()
    }

    /// Snapshot of cumulative + live mount stats. Mutates nothing.
    pub fn stats(&self) -> PublishMountStats {
        self.state.stats_snapshot()
    }

    /// Ends the application side only: fires the shared cancel handle
    /// also installed on the `RtpRecvTransport` this mount hands out
    /// (see [`Self::into_recv_transport`]), waking a parked `recv_bytes`
    /// with `TransportError::ExplicitClose`. Does not affect PLAY
    /// readers or the publisher slot.
    pub fn cancel(&self) {
        self.state.app_cancel.cancel();
    }

    /// Take the application-facing transport. Take-once across every
    /// clone of this handle — a second call returns
    /// [`RtspServerError::TransportTaken`].
    ///
    /// The returned [`RtpRecvTransport`] is built through the same
    /// `from_packet_channel` constructor the RTSP *client*'s
    /// TCP-interleaved path uses, so `DemuxReceiver` and every binding's
    /// receiver work against it unchanged. Its cancel handle and
    /// end-reason slot are swapped for this mount's shared ones (mirrors
    /// [`crate::rtsp::client::session::RtspSession::into_recv_transport`])
    /// so [`Self::cancel`] and `PublishMountState::close` reach it from
    /// any thread, at any time — including after this handle (and the
    /// transport itself) have been dropped.
    ///
    /// By default the transport outlives publisher churn: when a publisher
    /// ends it stays open and silent until the next one, and it takes the
    /// next publisher's packets at once whatever their SSRC (it keeps no
    /// "one source at a time" latch, unlike an `rtp://` receiver: the
    /// mount's UDP ingest admits only the publisher's IP and its
    /// interleaved path carries one connection). On a mount whose
    /// resolved end-on-exit option is set (see [`PublishMountConfig`]), a
    /// publisher that reached RECORD ends it as it leaves: the transport
    /// returns what was already queued, then `TransportError::Closed`.
    /// [`Self::cancel`] ends it with `TransportError::ExplicitClose`;
    /// [`crate::rtsp::server::RtspServer::stop`] and
    /// [`crate::rtsp::server::RtspServer::remove_mount`] end it with
    /// `TransportError::Closed`.
    pub fn into_recv_transport(self) -> Result<RtpRecvTransport, RtspServerError> {
        let rx = self
            .state
            .take_app_rx()
            .ok_or(RtspServerError::TransportTaken)?;
        let mut t = RtpRecvTransport::from_packet_channel(rx)
            .with_cancel_handle(self.state.app_cancel.clone());
        t.set_end_reason_slot(self.state.app_end_reason.clone());
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::time::Duration;
    use tst_core::transport::{RecvTransport, TransportError};

    #[test]
    fn a_publish_mount_transport_ends_only_by_its_server_or_its_caller() {
        use tst_core::transport::EndReason as E;
        let all = [
            E::EndOfStream,
            E::ReconnectExhausted,
            E::Cancelled,
            E::CleanTeardown,
            E::SessionExpired,
            E::KeepaliveFailed { msg: String::new() },
            E::TransportFailed { msg: String::new() },
            E::ProtocolError { msg: String::new() },
        ];
        let can: Vec<_> = all
            .iter()
            .filter(|r| mount_transport_can_end_with(r))
            .cloned()
            .collect();
        assert_eq!(can, vec![E::Cancelled, E::CleanTeardown]);
    }

    fn info(g: u64) -> PublisherInfo {
        PublisherInfo {
            peer: "127.0.0.1:5000".parse::<SocketAddr>().unwrap(),
            shape: super::super::PublishShape::Mp2t,
            since: std::time::SystemTime::now(),
            generation: g,
        }
    }
    fn rtp_mp2t(n: usize) -> bytes::Bytes {
        let mut v = vec![0x80u8, 33, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1];
        for _ in 0..n {
            v.push(0x47);
            v.extend(std::iter::repeat_n(0u8, 187));
        }
        v.into()
    }

    #[test]
    fn publisher_slot_is_exclusive_and_generation_counts_ends() {
        let m = PublishMountState::new("/p", 16, Default::default());
        assert_eq!(m.try_begin_publisher(info(0)), Some(0));
        assert!(
            m.try_begin_publisher(info(0)).is_none(),
            "second publisher refused"
        );
        assert_eq!(m.generation.load(std::sync::atomic::Ordering::Relaxed), 0);
        m.end_publisher();
        assert_eq!(m.generation.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(m.publisher.lock().unwrap().info.is_none());
        assert_eq!(m.try_begin_publisher(info(1)), Some(1));
    }

    #[test]
    fn a_closed_mount_refuses_a_claim_and_counts_no_publisher() {
        // An ANNOUNCE that found the mount before `remove_mount` closed it
        // claims after the close: refused, never counted.
        let counters = Arc::new(ServerCounters::default());
        let m = PublishMountState::new_on_demand("/p", 16, counters.clone());
        m.close();
        assert_eq!(m.try_begin_publisher(info(0)), None);
        assert_eq!(counters.active_publishers.load(Ordering::Relaxed), 0);
        assert!(m.publisher.lock().unwrap().info.is_none());
    }

    #[test]
    fn server_counters_follow_the_publisher_slot_and_the_receive_path() {
        let counters = Arc::new(ServerCounters::default());
        let a = PublishMountState::new("/a", 16, counters.clone());
        let b = PublishMountState::new_on_demand("/b", 16, counters.clone());
        let active = || counters.active_publishers.load(Ordering::Relaxed);
        assert!(a.try_begin_publisher(info(0)).is_some());
        assert!(a.try_begin_publisher(info(0)).is_none());
        assert_eq!(active(), 1, "a refused claim counts nothing");
        assert!(b.try_begin_publisher(info(0)).is_some());
        assert_eq!(active(), 2);
        a.end_publisher();
        a.end_publisher();
        assert_eq!(active(), 1, "a second end is a no-op");
        b.close();
        b.close();
        assert_eq!(active(), 0, "close releases a held slot once");
        a.count_received(100);
        b.count_received(28);
        assert_eq!(counters.rtp_packets_received.load(Ordering::Relaxed), 2);
        assert_eq!(counters.rtp_bytes_received.load(Ordering::Relaxed), 128);
        let s = a.stats_snapshot();
        assert_eq!((s.rtp_packets_received, s.bytes_received), (1, 100));
    }

    #[test]
    fn emit_reaches_app_transport_and_readers() {
        let m = PublishMountState::new("/p", 16, Default::default());
        let mut reader = m.fanout.subscribe();
        let h = PublishMountHandle { state: m.clone() };
        let mut t = h.clone().into_recv_transport().unwrap();
        let pkt = rtp_mp2t(2);
        m.emit(pkt.slice(12..), pkt.clone());
        let mut buf = vec![0u8; 4096];
        let n = t.recv_bytes(&mut buf).unwrap();
        assert_eq!(&buf[..n], &pkt[12..]);
        assert_eq!(reader.try_recv().unwrap(), pkt.slice(12..));
        assert_eq!(m.stats.lock().unwrap().frames_emitted, 1);
    }

    #[test]
    fn emit_before_take_reaches_readers_only_a_late_taker_sees_no_backlog() {
        let m = PublishMountState::new("/p", 16, Default::default());
        for packets in 1..=5 {
            let early = rtp_mp2t(packets);
            m.emit(early.slice(12..), early.clone());
        }
        let mut t = PublishMountHandle { state: m.clone() }
            .into_recv_transport()
            .unwrap();
        let sixth = rtp_mp2t(6);
        m.emit(sixth.slice(12..), sixth.clone());
        let mut buf = vec![0u8; 4096];
        let n = t.recv_bytes(&mut buf).unwrap();
        assert_eq!(
            &buf[..n],
            &sixth[12..],
            "first read is the 6th frame, not a backlog"
        );
        let s = m.stats_snapshot();
        assert_eq!(s.frames_dropped_app, 0);
        assert_eq!(s.frames_emitted, 6);
    }

    #[test]
    fn the_application_channel_is_allocated_when_the_transport_is_taken() {
        let m = PublishMountState::new_on_demand("/p", 16, Default::default());
        assert!(
            !m.app_channel_allocated(),
            "an untaken mount holds no channel"
        );
        m.emit(rtp_mp2t(1).slice(12..), rtp_mp2t(1));
        assert!(!m.app_channel_allocated(), "emitting allocates nothing");
        let _t = PublishMountHandle { state: m.clone() }
            .into_recv_transport()
            .unwrap();
        assert!(m.app_channel_allocated());
        m.close();
        assert!(!m.app_channel_allocated(), "close releases it");
    }

    #[test]
    fn close_before_the_take_still_ends_the_transport_with_closed() {
        let m = PublishMountState::new("/p", 16, Default::default());
        m.close();
        let h = PublishMountHandle { state: m.clone() };
        let mut t = h.clone().into_recv_transport().unwrap();
        m.emit(rtp_mp2t(1).slice(12..), rtp_mp2t(1));
        let mut buf = vec![0u8; 2048];
        assert!(matches!(
            t.recv_bytes(&mut buf),
            Err(TransportError::Closed)
        ));
        assert!(matches!(
            h.into_recv_transport(),
            Err(crate::error::RtspServerError::TransportTaken)
        ));
        assert_eq!(m.stats_snapshot().frames_dropped_app, 0);
    }

    #[test]
    fn transport_can_be_taken_once() {
        let m = PublishMountState::new("/p", 16, Default::default());
        let h = PublishMountHandle { state: m.clone() };
        let _t = h.clone().into_recv_transport().unwrap();
        assert!(matches!(
            h.into_recv_transport(),
            Err(crate::error::RtspServerError::TransportTaken)
        ));
    }

    #[test]
    fn full_app_channel_drops_newest_and_counts() {
        let m = PublishMountState::new("/p", 16, Default::default());
        let h = PublishMountHandle { state: m.clone() };
        let _t = h.clone().into_recv_transport().unwrap(); // nobody drains
        let pkt = rtp_mp2t(1);
        for _ in 0..(app_queue_bound() + 3) {
            m.emit(pkt.slice(12..), pkt.clone());
        }
        assert_eq!(m.stats.lock().unwrap().frames_dropped_app, 3);
    }

    #[test]
    fn close_makes_the_transport_read_closed_and_cancel_wakes_a_parked_recv() {
        let m = PublishMountState::new("/p", 16, Default::default());
        let h = PublishMountHandle { state: m.clone() };
        let mut t = h.clone().into_recv_transport().unwrap();
        let mut buf = vec![0u8; 2048];
        // cancel from another thread while parked
        let h2 = h.clone();
        let j = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            h2.cancel();
        });
        assert!(matches!(
            t.recv_bytes(&mut buf),
            Err(TransportError::ExplicitClose)
        ));
        j.join().unwrap();
        // a fresh mount: close() → Closed
        let m2 = PublishMountState::new("/q", 16, Default::default());
        let mut t2 = PublishMountHandle { state: m2.clone() }
            .into_recv_transport()
            .unwrap();
        m2.close();
        assert!(matches!(
            t2.recv_bytes(&mut buf),
            Err(TransportError::Closed)
        ));
    }

    #[test]
    fn mount_publisher_ending_does_not_close_the_transport() {
        let m = PublishMountState::new("/p", 16, Default::default());
        let mut t = PublishMountHandle { state: m.clone() }
            .into_recv_transport()
            .unwrap();
        t.set_recv_timeout(Some(Duration::from_millis(150)));
        assert!(m.try_begin_publisher(info(0)).is_some());
        m.end_publisher();
        let mut buf = vec![0u8; 2048];
        assert!(
            matches!(
                t.recv_bytes(&mut buf),
                Err(TransportError::Backpressure { .. })
            ),
            "idle, still open"
        );
    }

    #[test]
    fn rollback_claim_frees_the_slot_without_closing_even_when_the_mount_ends_on_exit() {
        let m = PublishMountState::new_with_exit("/p", 16, true, Default::default());
        assert!(m.try_begin_publisher(info(0)).is_some());
        m.rollback_claim();
        assert!(m.try_begin_publisher(info(0)).is_some(), "slot reopened");
        m.end_publisher();
        assert!(
            m.try_begin_publisher(info(0)).is_none(),
            "a real exit closes"
        );
    }
}
