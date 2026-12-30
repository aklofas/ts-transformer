//! Per-peer fanout subscriber task — spawned by the PLAY handler for
//! each connected client. Drains the mount's broadcast channel and
//! writes RTP frames to the peer over UDP or TCP-interleaved.
//!
//! Spawned by [`super::handlers`]'s handle_play for a PLAY that starts the
//! stream.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::clock::RtpClock;
use crate::packet::{RTP_HEADER_LEN, RtpHeader};
use crate::rtsp::server::socket::is_given_up;

/// Per-peer transport choice — UDP unicast or TCP-interleaved over the
/// per-session TCP stream.
///
/// Multicast mounts don't spawn per-peer tasks — they have a single
/// shared sender; see the `multicast` module for that path.
pub(crate) enum PeerTransport {
    Udp {
        socket: Arc<tokio::net::UdpSocket>,
        peer_addr: SocketAddr,
    },
    Interleaved {
        /// The session's writer (plain TCP or TLS). Per-session task owns
        /// this; the fanout task locks per-frame.
        writer: crate::rtsp::server::session::SessionWriter,
        /// SETUP-allocated channel for RTP (server's response Transport
        /// header carried e.g. `interleaved=0-1`; RTP rides 0, RTCP 1).
        rtp_channel: u8,
        /// Fired when the reader's role ends, and by nothing else: not by a
        /// PAUSE, whose retired fanout still writes the payload it has
        /// numbered.
        role_ended: CancellationToken,
        /// The server's [`InterleavedWriteProbe`].
        probe: Arc<InterleavedWriteProbe>,
    },
}

/// Server-wide counters of TCP-interleaved RTP frame writes, read through
/// `RtspServer::interleaved_write_probe` by tests that need a fanout parked
/// on a peer that stopped reading.
#[derive(Default)]
pub(crate) struct InterleavedWriteProbe {
    /// Frames whose write holds a session's writer lock and has not
    /// finished (an aborted fanout leaves this count too).
    pub(crate) in_flight: AtomicU64,
    /// Frames written and flushed in full.
    pub(crate) written: AtomicU64,
    /// Stop between a fanout's take of a payload from the mount's queue and
    /// its look at the cancel.
    #[cfg(test)]
    taken: std::sync::Mutex<Option<crate::rtsp::server::mount_rules::Pause>>,
}

/// One frame in [`InterleavedWriteProbe::in_flight`] for as long as it
/// lives.
struct InFlight<'a>(&'a AtomicU64);

impl<'a> InFlight<'a> {
    fn enter(n: &'a AtomicU64) -> Self {
        n.fetch_add(1, Ordering::Relaxed);
        Self(n)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The server's totals of the RTP it sent, shared with every fanout and
/// multicast sender task and read by `RtspServer::stats`.
#[derive(Default)]
pub(crate) struct SentCounters {
    pub(crate) packets: AtomicU64,
    pub(crate) bytes: AtomicU64,
}

impl SentCounters {
    /// One RTP packet of `len` bytes was sent. The bytes are added first and
    /// the packet with `Release`, so a reader that loads `packets` with
    /// `Acquire` and then `bytes` never counts a packet whose bytes it lacks.
    pub(crate) fn add(&self, len: usize) {
        self.bytes.fetch_add(len as u64, Ordering::Relaxed);
        self.packets.fetch_add(1, Ordering::Release);
    }
}

/// A reader session's RTP sequence counter: every fanout of the session
/// takes its numbers from it, and a PLAY reads from it the number it names.
///
/// A fanout's look at its cancel and its taking of a number are one step
/// under this counter's lock, and a read waits for that step. A PAUSE
/// fires the cancel before the PLAY behind it reads, so a retired fanout
/// has either taken its number before that read or sees its cancel: the
/// number the PLAY reads is the one its own fanout's first packet carries.
pub(crate) struct SeqCounter {
    next: std::sync::Mutex<u16>,
    /// Stop between a fanout's look at the cancel and its numbering.
    #[cfg(test)]
    checked: std::sync::Mutex<Option<crate::rtsp::server::mount_rules::Pause>>,
}

impl SeqCounter {
    pub(crate) fn new(first: u16) -> Self {
        Self {
            next: std::sync::Mutex::new(first),
            #[cfg(test)]
            checked: std::sync::Mutex::new(None),
        }
    }

    // Nothing panics under the lock, and a number is valid at every moment.
    fn lock(&self) -> std::sync::MutexGuard<'_, u16> {
        self.next
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The number the next packet takes. A fanout that has looked at its
    /// cancel and not numbered yet takes its number first.
    pub(crate) fn next(&self) -> u16 {
        *self.lock()
    }

    /// The next number for a fanout whose cancel is `cancel`, or `None`
    /// when that cancel has fired: the retired fanout sends nothing more.
    fn take_unless_retired(&self, cancel: &CancellationToken) -> Option<u16> {
        let mut next = self.lock();
        if cancel.is_cancelled() {
            return None;
        }
        #[cfg(test)]
        crate::rtsp::server::mount_rules::Pause::hit(&self.checked);
        let number = *next;
        *next = number.wrapping_add(1);
        Some(number)
    }

    /// Arms the stop between a fanout's look at the cancel and its
    /// numbering; the test keeps the returned ends.
    #[cfg(test)]
    pub(crate) fn pause_before_numbering(
        &self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        crate::rtsp::server::mount_rules::Pause::arm(&self.checked)
    }
}

/// Per-peer dropped-frame counter, observable from outside the task.
///
/// When constructed with [`Self::with_mount_total`], every `add` also
/// bumps a shared mount-level total so `MountStats::frames_dropped_total`
/// sums the drops across all of a mount's peers in real time. Constructed
/// via `Default` (no mount link) the per-peer count is still tracked but
/// not aggregated — used by the fanout unit tests.
#[derive(Default)]
pub(crate) struct PeerDropCounter {
    pub(crate) dropped: AtomicU64,
    /// Shared mount-level dropped-frame total; `None` for unlinked
    /// counters (unit tests). Bumped alongside `dropped` on every `add`.
    mount_total: Option<Arc<AtomicU64>>,
}

impl PeerDropCounter {
    /// Construct a counter linked to a mount's shared dropped-frame total.
    pub(crate) fn with_mount_total(mount_total: Arc<AtomicU64>) -> Arc<Self> {
        Arc::new(Self {
            dropped: AtomicU64::new(0),
            mount_total: Some(mount_total),
        })
    }
    pub(crate) fn add(&self, n: u64) {
        self.dropped.fetch_add(n, Ordering::Relaxed);
        if let Some(total) = &self.mount_total {
            total.fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// Spawn the per-peer fanout subscriber task. Returns a `JoinHandle` +
/// the per-peer drop counter so the caller (the PLAY handler / session
/// state) can observe progress.
///
/// The task exits when:
/// - `cancel` is triggered (graceful or hard).
/// - `server_cancel` (the server's graceful cancel) is triggered.
/// - The reader's role ended while a TCP-interleaved frame waited for the
///   writer; that frame is not written.
/// - The broadcast channel is closed (mount removed / server shutting down).
/// - A TCP-interleaved write fails: the connection has ended.
///
/// A UDP send that fails loses that packet only, as on a multicast mount:
/// the reader's session goes on, so its media does too. A reader that is
/// gone shows no liveness and is ended by the session's idle bound.
///
/// Every exit lands at a FRAME BOUNDARY: a frame write runs to completion
/// inside its select arm, and the cancel arms are polled first (`biased;`)
/// so a cancelled task never sends one more stale frame. PAUSE and TEARDOWN
/// rely on this — an interleaved frame is written under the session's
/// shared TCP writer, and only `JoinHandle::abort()` (the session's Drop,
/// where FIN follows) may ever cut one in half.
///
/// `ssrc` is the RTP SSRC for this peer (random per-peer to keep peer-side
/// jitter buffers isolated even though they all carry identical TS bytes).
/// `seq` is the session's sequence counter: each packet takes the next
/// number from it, so a later fanout of the same session continues the
/// numbering (it starts random per RFC 3550 §5.1 to avoid known-plaintext
/// attacks on encrypted RTP — not strictly needed since we don't ship
/// SRTP, but matches the convention). `clock` is the session's 90 kHz
/// timestamp source. The caller snapshots `clock.now_ticks()` and `seq`
/// before calling this function and reports them in the `RTP-Info`
/// `rtptime` and `seq` fields of the PLAY that starts the fanout
/// (RFC 7826 §18.45). There `seq` is the first packet's exactly; a packet
/// carries the clock read when it is sent, so the first one carries
/// `rtptime` plus the time until the mount next emits.
///
/// `sent` counts each RTP packet once its send or write returned `Ok`.
// Nine positional arguments: the two cancel tokens, the three RTP seeds
// and the three shared handles are each spawn-time constants with one
// caller (`handle_play`); a struct would only move the same list.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_peer_fanout(
    mut rx: broadcast::Receiver<Bytes>,
    transport: PeerTransport,
    cancel: CancellationToken,
    server_cancel: CancellationToken,
    ssrc: u32,
    seq: Arc<SeqCounter>,
    clock: RtpClock,
    drop_counter: Arc<PeerDropCounter>,
    sent: Arc<SentCounters>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        // Task-owned scratch buffers: hoisted above the recv loop so the
        // heap allocation is reused across frames rather than re-allocated
        // per payload. Sized for one default TS burst; capacity grows to
        // the high-water mark after the first few frames and stays there.
        let mut datagram: Vec<u8> =
            Vec::with_capacity(RTP_HEADER_LEN + crate::url::DEFAULT_PKT_SIZE);
        let mut framed: Vec<u8> =
            Vec::with_capacity(4 + RTP_HEADER_LEN + crate::url::DEFAULT_PKT_SIZE);
        // One warning per run of failed UDP sends, not one per packet.
        let mut failing = false;
        loop {
            tokio::select! {
                // Cancel arms first, biased: when a payload and a cancel are
                // both ready the task exits instead of writing the frame.
                biased;
                _ = cancel.cancelled() => {
                    return;
                }
                // The server's graceful cancel: belt-and-braces beside the
                // session Drop so a fanout can never outlive
                // `RtspServer::stop`.
                _ = server_cancel.cancelled() => {
                    return;
                }
                payload_res = rx.recv() => match payload_res {
                    Ok(payload) => {
                        #[cfg(test)]
                        if let PeerTransport::Interleaved { probe, .. } = &transport {
                            crate::rtsp::server::mount_rules::Pause::hit(&probe.taken);
                        }
                        // Retired while it was being taken: the fanout of a later PLAY
                        // may have this payload too.
                        // The look at the cancel and the numbering are one
                        // step for a PLAY's read of the next number: after a
                        // PAUSE it names a number this fanout does not take.
                        let Some(number) = seq.take_unless_retired(&cancel) else {
                            return;
                        };
                        // Build RTP datagram: 12-byte header + payload.
                        datagram.clear();
                        datagram.resize(RTP_HEADER_LEN, 0);
                        RtpHeader::new(number, clock.now_ticks(), ssrc)
                            .encode_into(&mut datagram);
                        datagram.extend_from_slice(&payload);

                        match &transport {
                            PeerTransport::Udp { socket, peer_addr } => {
                                match socket.send_to(&datagram, *peer_addr).await {
                                    Ok(_) => {
                                        sent.add(datagram.len());
                                        failing = false;
                                    }
                                    Err(e) => {
                                        if !failing {
                                            tracing::warn!(
                                                target: "tst_rtp::server",
                                                peer = %peer_addr, error = %e,
                                                "UDP send failed; packets to this reader are lost until a send succeeds"
                                            );
                                        }
                                        failing = true;
                                    }
                                }
                            }
                            PeerTransport::Interleaved { writer, rtp_channel, role_ended, probe } => {
                                // RFC 7826 §14: `$<channel:u8><length:u16-BE><payload>`.
                                framed.clear();
                                framed.push(b'$');
                                framed.push(*rtp_channel);
                                framed.extend_from_slice(&(datagram.len() as u16).to_be_bytes());
                                framed.extend_from_slice(&datagram);
                                let mut g = writer.lock().await;
                                // Under the lock: replies take it too, so past
                                // this check no SETUP reply that gives these
                                // channels to a new session is on the wire yet.
                                if role_ended.is_cancelled() {
                                    return;
                                }
                                let in_flight = InFlight::enter(&probe.in_flight);
                                if let Err(e) = crate::rtsp::server::session::write_flushed(&mut **g, &framed).await {
                                    if is_given_up(&e) {
                                        tracing::debug!(
                                            target: "tst_rtp::server",
                                            error = %e,
                                            "interleaved write failed; exiting fanout task"
                                        );
                                    } else {
                                        tracing::warn!(
                                            target: "tst_rtp::server",
                                            error = %e,
                                            "interleaved write failed; exiting fanout task"
                                        );
                                    }
                                    return;
                                }
                                drop(in_flight);
                                probe.written.fetch_add(1, Ordering::Relaxed);
                                sent.add(datagram.len());
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        drop_counter.add(n);
                        tracing::warn!(
                            target: "tst_rtp::server",
                            lagged = n,
                            "peer lagged broadcast; frames dropped"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        // Mount removed or server shut down.
                        return;
                    }
                },
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UdpSocket;

    /// Spawn a UDP-peer fanout task, push 3 payloads, verify the peer
    /// receives 3 RTP datagrams (12-byte header + payload bytes).
    #[tokio::test]
    async fn udp_fanout_delivers_three_frames() {
        // Peer socket — receives what the fanout task sends.
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();

        // Fanout side: bind a sender socket + create the broadcast channel.
        let send_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (tx, rx) = broadcast::channel::<Bytes>(8);
        let cancel = CancellationToken::new();
        let drop_counter = Arc::new(PeerDropCounter::default());
        let transport = PeerTransport::Udp {
            socket: send_sock,
            peer_addr,
        };
        let handle = spawn_peer_fanout(
            rx,
            transport,
            cancel.clone(),
            CancellationToken::new(),
            0x12345678,
            Arc::new(SeqCounter::new(1000)),
            RtpClock::new(0),
            drop_counter.clone(),
            Arc::default(),
        );

        // Push 3 payloads of 16 bytes each.
        for i in 0..3u8 {
            let mut buf = vec![0u8; 16];
            buf[0] = i;
            tx.send(Bytes::from(buf)).unwrap();
        }

        // Receive 3 datagrams, each 12-byte header + 16-byte payload = 28 bytes.
        for i in 0..3u8 {
            let mut recv = [0u8; 64];
            let (n, _) =
                tokio::time::timeout(std::time::Duration::from_secs(2), peer.recv_from(&mut recv))
                    .await
                    .expect("timeout")
                    .unwrap();
            assert_eq!(n, RTP_HEADER_LEN + 16);
            // First byte of payload is the per-frame index we set above.
            assert_eq!(recv[RTP_HEADER_LEN], i);
        }

        // Cancel — task exits cleanly.
        cancel.cancel();
        let _ = handle.await;
    }

    /// Drop-counter ticks when broadcast lags. Capacity 2; push 5
    /// before the task drains any → at least 3 frames lag.
    #[tokio::test]
    async fn drop_counter_ticks_on_lag() {
        let send_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let (tx, rx) = broadcast::channel::<Bytes>(2); // very small
        let cancel = CancellationToken::new();
        let drop_counter = Arc::new(PeerDropCounter::default());
        let transport = PeerTransport::Udp {
            socket: send_sock,
            peer_addr,
        };

        // Push 5 BEFORE spawning the task — guarantees broadcast::Sender's
        // backlog has lagged the (yet-to-be-created) subscriber by 3 frames.
        for i in 0..5u8 {
            // .send may return Err once the channel rolls over, but we ignore.
            let _ = tx.send(Bytes::from(vec![i; 8]));
        }
        let handle = spawn_peer_fanout(
            rx,
            transport,
            cancel.clone(),
            CancellationToken::new(),
            0xCAFEBABE,
            Arc::new(SeqCounter::new(1)),
            RtpClock::new(0),
            drop_counter.clone(),
            Arc::default(),
        );

        // Give the task a moment to wake + observe lag.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let dropped = drop_counter.dropped.load(Ordering::Relaxed);
        assert!(dropped > 0, "expected drop counter to tick; got {dropped}");

        cancel.cancel();
        let _ = handle.await;
    }

    /// Frames dropped for a lagging peer are not sent, so they are not
    /// counted as sent: with a backlog of five on a channel of two, the two
    /// delivered packets are counted and the three dropped are not.
    #[tokio::test]
    async fn a_lagged_frame_is_not_counted_as_sent() {
        let send_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let (tx, rx) = broadcast::channel::<Bytes>(2);
        for i in 0..5u8 {
            let _ = tx.send(Bytes::from(vec![i; 8]));
        }
        let cancel = CancellationToken::new();
        let drop_counter = Arc::new(PeerDropCounter::default());
        let sent = Arc::new(SentCounters::default());
        let handle = spawn_peer_fanout(
            rx,
            PeerTransport::Udp {
                socket: send_sock,
                peer_addr,
            },
            cancel.clone(),
            CancellationToken::new(),
            0xCAFEBABE,
            Arc::new(SeqCounter::new(1)),
            RtpClock::new(0),
            drop_counter.clone(),
            Arc::clone(&sent),
        );
        let mut buf = [0u8; 64];
        for _ in 0..2 {
            tokio::time::timeout(std::time::Duration::from_secs(10), peer.recv(&mut buf))
                .await
                .expect("a datagram within the deadline")
                .unwrap();
        }
        // The add follows the send: wait for both with a deadline.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while sent.packets.load(Ordering::Acquire) < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "packets not counted"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(drop_counter.dropped.load(Ordering::Relaxed), 3);
        assert_eq!(sent.packets.load(Ordering::Acquire), 2);
        assert_eq!(
            sent.bytes.load(Ordering::Relaxed),
            2 * (RTP_HEADER_LEN as u64 + 8)
        );
        cancel.cancel();
        let _ = handle.await;
    }

    /// UDP sends that keep failing count nothing and do not end the fanout:
    /// it numbers the next frame, and its cancel still ends it. A socket
    /// bound to an IPv4 address cannot send to an IPv6 one, on every
    /// platform.
    #[tokio::test]
    async fn a_failed_udp_send_is_not_counted_and_does_not_end_the_fanout() {
        let bound = std::time::Duration::from_secs(10);
        let send_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (tx, rx) = broadcast::channel::<Bytes>(8);
        let sent = Arc::new(SentCounters::default());
        let cancel = CancellationToken::new();
        let seq = Arc::new(SeqCounter::new(1));
        let handle = spawn_peer_fanout(
            rx,
            PeerTransport::Udp {
                socket: send_sock,
                peer_addr: "[::1]:9".parse().unwrap(),
            },
            cancel.clone(),
            CancellationToken::new(),
            1,
            Arc::clone(&seq),
            RtpClock::new(0),
            Arc::new(PeerDropCounter::default()),
            Arc::clone(&sent),
        );
        tx.send(Bytes::from_static(&[0x47; 188])).unwrap();
        tx.send(Bytes::from_static(&[0x47; 188])).unwrap();
        // The second frame is numbered only after the first one's send failed.
        let deadline = tokio::time::Instant::now() + bound;
        while seq.next() < 3 {
            assert!(
                !handle.is_finished(),
                "the fanout ended at a failed send, with {} frame(s) numbered",
                seq.next() - 1
            );
            assert!(
                tokio::time::Instant::now() < deadline,
                "the second frame was not numbered"
            );
            tokio::task::yield_now().await;
        }
        cancel.cancel();
        tokio::time::timeout(bound, handle)
            .await
            .expect("the cancel ends the fanout")
            .unwrap();
        assert_eq!(sent.packets.load(Ordering::Acquire), 0);
        assert_eq!(sent.bytes.load(Ordering::Relaxed), 0);
    }

    /// A UDP send that fails loses that packet only: it counts nothing, its
    /// sequence number is not used again, and the fanout sends the next
    /// frame. A datagram over the largest UDP payload fails on every
    /// platform, and the frames are sent in order, so the failed send has
    /// happened when the next frame arrives.
    #[tokio::test]
    async fn a_failed_udp_send_loses_that_packet_only() {
        let bound = std::time::Duration::from_secs(10);
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let send_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (tx, rx) = broadcast::channel::<Bytes>(8);
        let sent = Arc::new(SentCounters::default());
        let cancel = CancellationToken::new();
        let _task = spawn_peer_fanout(
            rx,
            PeerTransport::Udp {
                socket: send_sock,
                peer_addr: peer.local_addr().unwrap(),
            },
            cancel.clone(),
            CancellationToken::new(),
            1,
            Arc::new(SeqCounter::new(7)),
            RtpClock::new(0),
            Arc::new(PeerDropCounter::default()),
            Arc::clone(&sent),
        );
        tx.send(Bytes::from(vec![0x47; 70_000])).unwrap();
        tx.send(Bytes::from_static(&[0x47; 188])).unwrap();
        let mut buf = [0u8; 2048];
        let n = tokio::time::timeout(bound, peer.recv(&mut buf))
            .await
            .expect("the frame after the failed send within the deadline")
            .unwrap();
        assert_eq!(n, RTP_HEADER_LEN + 188);
        assert_eq!(
            u16::from_be_bytes([buf[2], buf[3]]),
            8,
            "the lost packet keeps its sequence number"
        );
        // The add follows the send, so wait for it with a deadline.
        let deadline = tokio::time::Instant::now() + bound;
        while sent.packets.load(Ordering::Acquire) < 1 {
            assert!(tokio::time::Instant::now() < deadline, "packet not counted");
            tokio::task::yield_now().await;
        }
        assert_eq!(sent.packets.load(Ordering::Acquire), 1);
        assert_eq!(
            sent.bytes.load(Ordering::Relaxed),
            (RTP_HEADER_LEN + 188) as u64
        );
        cancel.cancel();
    }

    /// Counts the fanout's warnings of a failed send (those that carry an
    /// `error` field).
    struct FailedSendWarnings(Arc<std::sync::atomic::AtomicUsize>);

    impl tracing::Subscriber for FailedSendWarnings {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let m = event.metadata();
            if *m.level() == tracing::Level::WARN
                && m.target() == "tst_rtp::server"
                && m.fields().field("error").is_some()
            {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// One warning per run of failed UDP sends: three failures in a row give
    /// one, and a failure after a successful send gives the next. The test
    /// runtime has one thread, so the fanout task logs to the subscriber
    /// this thread sets; a datagram over the largest UDP payload fails on
    /// every platform, and the frames are sent in order, so each failure
    /// has been logged when the frame behind it arrives.
    #[tokio::test]
    async fn a_run_of_failed_udp_sends_gives_one_warning() {
        let warnings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // With a single subscriber alive, a callsite another test's thread
        // reaches first is cached as of no interest to anyone; a second
        // one makes every callsite ask each subscriber.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _logs = tracing::subscriber::set_default(FailedSendWarnings(Arc::clone(&warnings)));
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let send_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (tx, rx) = broadcast::channel::<Bytes>(16);
        let cancel = CancellationToken::new();
        let _task = spawn_peer_fanout(
            rx,
            PeerTransport::Udp {
                socket: send_sock,
                peer_addr: peer.local_addr().unwrap(),
            },
            cancel.clone(),
            CancellationToken::new(),
            1,
            Arc::new(SeqCounter::new(1)),
            RtpClock::new(0),
            Arc::new(PeerDropCounter::default()),
            Arc::default(),
        );
        let fails = || Bytes::from(vec![0x47; 70_000]);
        let mut buf = [0u8; 2048];
        for (failures, warned) in [(3, 1), (1, 2)] {
            for _ in 0..failures {
                tx.send(fails()).unwrap();
            }
            tx.send(Bytes::from_static(&[0x47; 188])).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), peer.recv(&mut buf))
                .await
                .expect("the frame after the failed sends within the deadline")
                .unwrap();
            assert_eq!(
                warnings.load(Ordering::Relaxed),
                warned,
                "after {failures} failed sends and a sent frame"
            );
        }
        cancel.cancel();
    }

    /// An interleaved write that fails ends the fanout and counts nothing:
    /// the session's stream is a duplex whose other end is gone.
    #[tokio::test]
    async fn a_failed_interleaved_write_is_not_counted() {
        let (ours, theirs) = tokio::io::duplex(4096);
        drop(theirs);
        let (tx, rx) = broadcast::channel::<Bytes>(8);
        let sent = Arc::new(SentCounters::default());
        let probe = Arc::new(InterleavedWriteProbe::default());
        let handle = spawn_peer_fanout(
            rx,
            PeerTransport::Interleaved {
                writer: crate::rtsp::server::session::session_writer(ours),
                rtp_channel: 0,
                role_ended: CancellationToken::new(),
                probe: Arc::clone(&probe),
            },
            CancellationToken::new(),
            CancellationToken::new(),
            1,
            Arc::new(SeqCounter::new(1)),
            RtpClock::new(0),
            Arc::new(PeerDropCounter::default()),
            Arc::clone(&sent),
        );
        tx.send(Bytes::from_static(&[0x47; 188])).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), handle)
            .await
            .expect("the fanout ends on the failed write")
            .unwrap();
        assert_eq!(probe.written.load(Ordering::Relaxed), 0, "the write failed");
        assert_eq!(sent.packets.load(Ordering::Acquire), 0);
        assert_eq!(sent.bytes.load(Ordering::Relaxed), 0);
    }

    /// A fanout retired between its take of a payload and the numbering of
    /// it sends nothing and uses no sequence number: the fanout of a PLAY
    /// that follows may have the same payload.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_payload_taken_as_the_fanout_is_retired_is_not_sent() {
        use tokio::io::AsyncReadExt;
        let bound = std::time::Duration::from_secs(10);
        let (ours, mut theirs) = tokio::io::duplex(4096);
        let (tx, rx) = broadcast::channel::<Bytes>(8);
        let cancel = CancellationToken::new();
        let seq = Arc::new(SeqCounter::new(7));
        let probe = Arc::new(InterleavedWriteProbe::default());
        let (taken, go_on) = crate::rtsp::server::mount_rules::Pause::arm(&probe.taken);
        let handle = spawn_peer_fanout(
            rx,
            PeerTransport::Interleaved {
                writer: crate::rtsp::server::session::session_writer(ours),
                rtp_channel: 0,
                role_ended: CancellationToken::new(),
                probe: Arc::clone(&probe),
            },
            cancel.clone(),
            CancellationToken::new(),
            1,
            Arc::clone(&seq),
            RtpClock::new(0),
            Arc::new(PeerDropCounter::default()),
            Arc::default(),
        );
        tx.send(Bytes::from_static(&[0x47; 188])).unwrap();
        taken.recv_timeout(bound).expect("the payload is taken");
        cancel.cancel();
        go_on.send(()).unwrap();
        tokio::time::timeout(bound, handle)
            .await
            .expect("the retired fanout ends")
            .unwrap();
        // The task held the only writer, so the stream has ended.
        let mut wire = Vec::new();
        theirs.read_to_end(&mut wire).await.unwrap();
        assert!(wire.is_empty(), "{} bytes were sent", wire.len());
        assert_eq!(seq.next(), 7, "a number was used");
    }

    /// A fanout that stands between its look at the cancel and its numbering
    /// of a payload when a PAUSE retires it: the PLAY that follows names a
    /// number the retired fanout does not take.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retired_fanout_takes_no_number_the_next_play_names() {
        use tokio::io::AsyncReadExt;
        let bound = std::time::Duration::from_secs(10);
        let (ours, mut theirs) = tokio::io::duplex(4096);
        let (tx, rx) = broadcast::channel::<Bytes>(8);
        let cancel = CancellationToken::new();
        let seq = Arc::new(SeqCounter::new(7));
        let probe = Arc::new(InterleavedWriteProbe::default());
        let (checked, go_on) = seq.pause_before_numbering();
        let handle = spawn_peer_fanout(
            rx,
            PeerTransport::Interleaved {
                writer: crate::rtsp::server::session::session_writer(ours),
                rtp_channel: 0,
                role_ended: CancellationToken::new(),
                probe: Arc::clone(&probe),
            },
            cancel.clone(),
            CancellationToken::new(),
            1,
            Arc::clone(&seq),
            RtpClock::new(0),
            Arc::new(PeerDropCounter::default()),
            Arc::default(),
        );
        tx.send(Bytes::from_static(&[0x47; 188])).unwrap();
        checked
            .recv_timeout(bound)
            .expect("the fanout looked at its cancel");
        // A PAUSE retires the fanout, then a PLAY reads the number it names.
        let (named_tx, named) = std::sync::mpsc::channel();
        let pause_then_play = {
            let (seq, cancel) = (Arc::clone(&seq), cancel.clone());
            std::thread::spawn(move || {
                cancel.cancel();
                named_tx.send(seq.next()).unwrap();
            })
        };
        // The read waits for a fanout that has looked and not numbered
        // yet. One that does not wait names, within this margin, the number
        // the fanout then takes.
        let early = named
            .recv_timeout(std::time::Duration::from_millis(200))
            .ok();
        go_on.send(()).unwrap();
        let named = early.unwrap_or_else(|| named.recv_timeout(bound).expect("the read ends"));
        pause_then_play.join().unwrap();
        tokio::time::timeout(bound, handle)
            .await
            .expect("the retired fanout ends")
            .unwrap();
        // The task held the only writer, so the stream has ended: one frame
        // of four bytes, the RTP header and the payload.
        let mut wire = Vec::new();
        theirs.read_to_end(&mut wire).await.unwrap();
        assert_eq!(wire.len(), 4 + RTP_HEADER_LEN + 188);
        let sent = u16::from_be_bytes([wire[6], wire[7]]);
        assert_eq!(sent, 7, "the retired fanout's packet");
        assert_eq!(
            named, 8,
            "the PLAY names the number the retired fanout took"
        );
    }

    /// A peer counter built with `with_mount_total` aggregates its drops
    /// into the shared mount-level total in real time — the wiring behind
    /// `MountStats::frames_dropped_total`. Same deterministic push-before-
    /// drain setup as `drop_counter_ticks_on_lag`.
    #[tokio::test]
    async fn mount_total_aggregates_peer_drops() {
        let send_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let (tx, rx) = broadcast::channel::<Bytes>(2);
        let cancel = CancellationToken::new();
        let mount_total = Arc::new(AtomicU64::new(0));
        let drop_counter = PeerDropCounter::with_mount_total(mount_total.clone());
        let transport = PeerTransport::Udp {
            socket: send_sock,
            peer_addr,
        };

        for i in 0..5u8 {
            let _ = tx.send(Bytes::from(vec![i; 8]));
        }
        let handle = spawn_peer_fanout(
            rx,
            transport,
            cancel.clone(),
            CancellationToken::new(),
            0xCAFEBABE,
            Arc::new(SeqCounter::new(1)),
            RtpClock::new(0),
            drop_counter.clone(),
            Arc::default(),
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let peer_dropped = drop_counter.dropped.load(Ordering::Relaxed);
        let mount_dropped = mount_total.load(Ordering::Relaxed);
        assert!(
            peer_dropped > 0,
            "per-peer drop counter should tick; got {peer_dropped}"
        );
        assert_eq!(
            mount_dropped, peer_dropped,
            "mount total should equal the single peer's drops"
        );

        cancel.cancel();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn cancel_exits_task() {
        let send_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let (_tx, rx) = broadcast::channel::<Bytes>(8);
        let cancel = CancellationToken::new();
        let drop_counter = Arc::new(PeerDropCounter::default());
        let transport = PeerTransport::Udp {
            socket: send_sock,
            peer_addr,
        };
        let handle = spawn_peer_fanout(
            rx,
            transport,
            cancel.clone(),
            CancellationToken::new(),
            0,
            Arc::new(SeqCounter::new(0)),
            RtpClock::new(0),
            drop_counter,
            Arc::default(),
        );
        cancel.cancel();
        // Should exit within a reasonable bound.
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("fanout task did not exit on cancel")
            .unwrap();
    }

    /// The server's graceful cancel alone ends the fanout; the per-peer
    /// `cancel` is never fired here. Without the `server_cancel` arm the
    /// task would keep sending until its broadcast closed.
    #[tokio::test]
    async fn server_cancel_exits_task() {
        let send_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let (_tx, rx) = broadcast::channel::<Bytes>(8);
        let cancel = CancellationToken::new();
        let server_cancel = CancellationToken::new();
        let drop_counter = Arc::new(PeerDropCounter::default());
        let transport = PeerTransport::Udp {
            socket: send_sock,
            peer_addr,
        };
        let handle = spawn_peer_fanout(
            rx,
            transport,
            cancel,
            server_cancel.clone(),
            0,
            Arc::new(SeqCounter::new(0)),
            RtpClock::new(0),
            drop_counter,
            Arc::default(),
        );
        server_cancel.cancel();
        // Should exit within a reasonable bound.
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("fanout task did not exit on server cancel")
            .unwrap();
    }

    /// The first RTP packet's sequence number equals `initial_seq`, and its
    /// timestamp is the clock read when it is sent: at most the time until
    /// the send past the caller's clock snapshot (`initial_rtptime`).
    ///
    /// RFC 7826 §18.45 / RFC 2326 §12.33: the server's PLAY `RTP-Info`
    /// `seq=` and `rtptime=` fields describe the stream from its first
    /// packet, not hardcoded zeros.
    #[tokio::test]
    async fn first_rtp_packet_seq_matches_initial_seq() {
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let send_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (tx, rx) = broadcast::channel::<Bytes>(8);
        let cancel = CancellationToken::new();
        let drop_counter = Arc::new(PeerDropCounter::default());
        let transport = PeerTransport::Udp {
            socket: send_sock,
            peer_addr,
        };

        // Use a distinctive initial sequence number and clock snapshot
        // so a zero-regression would be obvious.
        let initial_seq: u16 = 0x1A2B;
        let clock = RtpClock::new(0);
        let initial_rtptime = clock.now_ticks();

        let handle = spawn_peer_fanout(
            rx,
            transport,
            cancel.clone(),
            CancellationToken::new(),
            0xDEAD_BEEF,
            Arc::new(SeqCounter::new(initial_seq)),
            clock,
            drop_counter,
            Arc::default(),
        );

        tx.send(Bytes::from(vec![0xAAu8; 8])).unwrap();

        let mut buf = [0u8; 64];
        let (n, _) =
            tokio::time::timeout(std::time::Duration::from_secs(2), peer.recv_from(&mut buf))
                .await
                .expect("timeout receiving first RTP packet")
                .unwrap();
        assert!(n >= RTP_HEADER_LEN, "datagram too short: {n}");

        // RFC 3550 §5.1: sequence number is bytes 2-3, big-endian.
        let pkt_seq = u16::from_be_bytes([buf[2], buf[3]]);
        assert_eq!(
            pkt_seq, initial_seq,
            "first packet seq {pkt_seq} must equal initial_seq {initial_seq} \
             (the value reported in the PLAY RTP-Info header)"
        );

        // RFC 3550 §5.1: timestamp is bytes 4-7, big-endian.
        // The packet timestamp is clock.now_ticks() at send time, which must
        // be >= initial_rtptime (a few ticks may have elapsed between the
        // snapshot and the send). Allow up to 90_000 ticks (1 second).
        let pkt_rtptime = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let delta = pkt_rtptime.wrapping_sub(initial_rtptime);
        assert!(
            delta < 90_000,
            "packet rtptime {pkt_rtptime} is more than 1 s after \
             initial_rtptime {initial_rtptime} (delta={delta} ticks)"
        );

        cancel.cancel();
        let _ = handle.await;
    }
}
