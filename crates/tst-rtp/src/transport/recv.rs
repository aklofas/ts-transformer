//! The receiving half: [`RtpRecvTransport`] and the byte source behind it.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tst_core::cancel::CANCEL_POLL_INTERVAL;
use tst_core::net::udp_socket::{bind_udp_socket_multicast_group, set_socket_buffers};
use tst_core::net::{RecvAction, classify_recv_error};
use tst_core::transport::{
    BrokenCause, EndReason, EndReasonHandle, RecvTransport, SocketStats, TransportCancel,
    TransportError,
};

use super::{RtpConnectError, random_u32, udp_err_to_connect};
use crate::cancel::RtpCancelHandle;
use crate::packet::{RTP_HEADER_LEN, RTP_PT_MP2T, RtpHeader};
use crate::rtcp::reception::Reception;
use crate::rtcp::stats::RtcpStats;
use crate::url::{RtpUrl, RtpUrlError};

/// Size of the receive scratch buffer: one whole RTP packet, at the
/// largest size any source can legally deliver.
///
/// - **UDP:** the UDP length field is 16 bits, so 65535 is the ceiling on
///   any legal datagram — `UdpSocket::recv` into a buffer this large can
///   never truncate. Sizing from `pkt_size` instead would truncate
///   full-MTU datagrams from conformant peers (a 7×188 TS bundle is a
///   1328-byte packet, and CSRC/extension headers push it further —
///   CC=15 alone adds 60 bytes) because the OS silently discards the
///   excess bytes on a short `recv`.
/// - **Mpsc (TCP-interleaved):** RFC 7826 §14 interleaved frames carry a
///   u16 length prefix, so the same 65535 ceiling applies.
pub(crate) const RECV_SCRATCH_LEN: usize = 65535;

/// Sentinel `TransportError::Broken.msg` emitted by [`Source::recv_raw`]'s
/// mpsc arm when the RTSP client's thread drops its `Sender`: the control
/// connection ended, a TEARDOWN was accepted, the client was dropped, or a
/// later SETUP replaced the queue (a keepalive `454` keeps it open). The
/// disconnect carries no reason: the end reason recorded before the queue
/// closed decides what a receiver returns (`CleanTeardown` the end of
/// stream, `Cancelled` the cancel, any other reason or none a failure).
/// [`RtpRecvTransport`] and `H264Receiver::recv_au` match against this
/// const, NOT a string literal, so a wording change can't silently change
/// that rule.
pub(crate) const MEDIA_QUEUE_CLOSED: &str = "interleaved media queue closed";

/// Inner data source for [`RtpRecvTransport`].
///
/// `Udp` — the default: read UDP datagrams off a bound socket
/// and strip the RTP header in `recv_bytes`.
///
/// `Mpsc` — the TCP-interleaved bridge:
/// the RTSP client's thread parses `$<ch><len><data>`
/// frames off the RTSP control TCP and pushes **whole RTP packets**
/// (header intact) through the mpsc channel. `recv_bytes` decodes the
/// RTP header, enforces PT=33, strips CSRC/extension/padding, and
/// validates the MP2T payload shape — mirroring the UDP arm end-to-end.
pub(crate) enum Source {
    Udp(UdpSocket),
    Mpsc(std::sync::mpsc::Receiver<bytes::Bytes>),
}

/// Where [`Source::recv_raw`] counts a datagram the `?source=` pin
/// dropped: a counter its caller owns, or the shared atomic an
/// [`RtpStatsHandle`] reads while the receive call is still running.
/// The addresses a pinned receiver takes datagrams from, canonical (an
/// IPv4-mapped IPv6 address compares as its IPv4 form): one, a `?source=`
/// pin's; or two, an RTSP session's server address and the address its
/// SETUP reply names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourcePins {
    first: IpAddr,
    second: Option<IpAddr>,
}

impl SourcePins {
    pub(crate) fn one(ip: IpAddr) -> Self {
        Self {
            first: ip.to_canonical(),
            second: None,
        }
    }

    pub(crate) fn two(a: IpAddr, b: IpAddr) -> Self {
        let (a, b) = (a.to_canonical(), b.to_canonical());
        Self {
            first: a,
            second: (a != b).then_some(b),
        }
    }

    /// Whether a datagram from the canonical address `ip` is taken.
    pub(crate) fn admits(&self, ip: IpAddr) -> bool {
        ip == self.first || self.second == Some(ip)
    }
}

pub(crate) trait RejectCounter {
    fn tick(&mut self);
}

impl RejectCounter for &mut u64 {
    fn tick(&mut self) {
        **self = self.saturating_add(1);
    }
}

impl RejectCounter for &AtomicU64 {
    fn tick(&mut self) {
        self.fetch_add(1, Ordering::Relaxed);
    }
}

impl Source {
    /// Block (polling `cancel` between timeouts) until one raw packet is
    /// available; copy it into `scratch` and return its byte length.
    ///
    /// # Contract
    ///
    /// - **Blocking with cancel polling:** for the UDP arm the socket's
    ///   `SO_RCVTIMEO` is set to `CANCEL_POLL_INTERVAL` at construction;
    ///   `WouldBlock`/`TimedOut` wakes the loop which re-checks `cancel`
    ///   before blocking again. The mpsc arm uses `recv_timeout` with the
    ///   same interval.
    ///
    /// - **Returns `Ok(n)`** when `scratch[..n]` holds the raw RTP packet
    ///   (header + payload, as received from the underlying source). The
    ///   caller is responsible for decoding the RTP header, applying PT
    ///   policy, stripping CSRC/extension/padding, and validating MP2T
    ///   shape before copying the TS payload into the caller's buffer.
    ///
    /// - **Returns `Err(TransportError::ExplicitClose)`** when `cancel` is
    ///   set, and in place of any `Broken` below that arrives while it is
    ///   set (the failure is reported as the cancel).
    ///
    /// - **Returns `Err(TransportError::Backpressure)`** when `deadline` is
    ///   `Some` and has passed. Checked at the top of each poll iteration
    ///   (after the cancel check), so the granularity is one
    ///   [`CANCEL_POLL_INTERVAL`] (~100 ms) — a deadline can expire up to
    ///   that long after its instant before the caller observes it. The
    ///   source is left usable; callers may call `recv_raw` again.
    ///
    /// - **Returns `Err(TransportError::Broken)`** when the underlying
    ///   source reports a hard error:
    ///   - UDP: any `io::Error` the shared receive classifier reports as
    ///     fatal (`WouldBlock`, `TimedOut` and `Interrupted` are retried),
    ///     unless `cancel` is set — `errno_code` carries the OS errno.
    ///   - Mpsc: `RecvTimeoutError::Disconnected` (the RTSP client's
    ///     thread dropped its `Sender`), unless `cancel` is set — `errno_code` is `None`.
    ///   - Mpsc: a frame larger than `scratch`, unless `cancel` is set —
    ///     `errno_code` is `None`.
    ///     Unreachable when `scratch` is [`RECV_SCRATCH_LEN`] bytes (the
    ///     interleaved u16 frame cap); kept as defence.
    ///
    /// # Scratch sizing
    ///
    /// `scratch` must be at least [`RECV_SCRATCH_LEN`] bytes. The UDP arm
    /// has **no oversize signal** — `UdpSocket::recv` silently truncates a
    /// datagram larger than the buffer — so only a buffer at the 16-bit
    /// datagram ceiling guarantees no legal packet (full-MTU 7×188 bundle,
    /// CSRC list, header extension) is corrupted.
    ///
    /// # Side effects
    ///
    /// `source_pin` is `Some((pins, rejected))` when the receiver is pinned
    /// (`?source=`, or an RTSP session over UDP): the UDP arm then reads
    /// with `recv_from`, drops any datagram whose canonical peer IP is not
    /// one of `pins` (the port is not compared), ticks `rejected`, and
    /// keeps looping with the same cancel and deadline checks. `None` keeps the UDP arm on plain `recv`. The
    /// mpsc arm ignores it (interleaved frames have no per-datagram peer).
    ///
    /// Apart from `rejected`, `recv_raw` takes `&self` and performs no
    /// side effects on the source or any counters. Callers are responsible for:
    /// - Ticking `bytes_received` / `packets_received` after `Ok`.
    /// - Clearing `self.source = None` after a `Broken` return.
    pub(crate) fn recv_raw(
        &self,
        scratch: &mut [u8],
        cancel: &RtpCancelHandle,
        deadline: Option<Instant>,
        mut source_pin: Option<(SourcePins, impl RejectCounter)>,
    ) -> Result<usize, TransportError> {
        match self {
            Source::Udp(socket) => loop {
                if cancel.is_cancelled() {
                    return Err(TransportError::ExplicitClose);
                }
                if let Some(d) = deadline
                    && Instant::now() >= d
                {
                    return Err(TransportError::Backpressure {
                        msg: "recv deadline elapsed".to_string(),
                        errno_code: None,
                    });
                }
                let received = match source_pin.as_mut() {
                    None => socket.recv(scratch),
                    Some((pin, rejected)) => match socket.recv_from(scratch) {
                        Ok((_, peer)) if !pin.admits(peer.ip().to_canonical()) => {
                            rejected.tick();
                            continue;
                        }
                        Ok((n, _)) => Ok(n),
                        Err(e) => Err(e),
                    },
                };
                match received {
                    Ok(0) => continue, // Zero-byte recv is meaningless on UDP; loop.
                    Ok(n) => return Ok(n),
                    Err(e) if classify_recv_error(e.kind()) == RecvAction::Retry => continue,
                    Err(e) => return Err(fatal_recv_error(&e, cancel.is_cancelled())),
                }
            },
            Source::Mpsc(rx) => loop {
                if cancel.is_cancelled() {
                    return Err(TransportError::ExplicitClose);
                }
                if let Some(d) = deadline
                    && Instant::now() >= d
                {
                    return Err(TransportError::Backpressure {
                        msg: "recv deadline elapsed".to_string(),
                        errno_code: None,
                    });
                }
                // Same cancel-poll cadence as the UDP path. recv_timeout
                // wakes on either a value arriving or the timeout
                // elapsing — the latter just loops to re-check cancel.
                match rx.recv_timeout(CANCEL_POLL_INTERVAL) {
                    Ok(packet) => {
                        if packet.len() > scratch.len() {
                            // Unreachable with a RECV_SCRATCH_LEN-sized
                            // scratch (interleaved frames are capped by
                            // their u16 length prefix) — kept as defence.
                            // Treat as broken so the recv shell stops the
                            // demux loop, unless a cancel is latched.
                            if cancel.is_cancelled() {
                                return Err(TransportError::ExplicitClose);
                            }
                            return Err(TransportError::Broken {
                                msg: format!(
                                    "interleaved frame ({} B) exceeds scratch buffer ({} B)",
                                    packet.len(),
                                    scratch.len()
                                ),
                                errno_code: None,
                                cause: BrokenCause::Unspecified,
                            });
                        }
                        let n = packet.len();
                        scratch[..n].copy_from_slice(&packet);
                        return Ok(n);
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        // The client's thread dropped its Sender — surface as a
                        // broken transport so the recv shell can stop the
                        // demux loop. A cancel latched meanwhile wins: the
                        // call failed while the caller was cancelling.
                        if cancel.is_cancelled() {
                            return Err(TransportError::ExplicitClose);
                        }
                        return Err(TransportError::Broken {
                            msg: MEDIA_QUEUE_CLOSED.to_string(),
                            errno_code: None,
                            cause: BrokenCause::Unspecified,
                        });
                    }
                }
            },
        }
    }
}

/// RTP receive-side transport: reads UDP datagrams, strips the 12-byte
/// RTP header, returns the TS payload bytes to callers.
///
/// Malformed packets (wrong version, wrong payload type, truncated,
/// CSRC list overflowing the datagram) are silently dropped — the
/// counter on [`Self::rtp_stats`] ticks for diagnosis. RFC 3550 §5.1
/// expects receivers to ignore unparseable packets.
///
/// # Arrival order
///
/// Payloads are handed out in the order their packets arrive. There is no
/// reorder window and no duplicate filter (the RTP sequence number is not
/// read), so a packet the network reordered or duplicated reaches the
/// caller as it came.
///
/// # One source at a time
///
/// RFC 3550 §3 tells the sources of an RTP session apart by SSRC, and one
/// MPEG-TS byte stream can carry one of them. Two receivers take one SSRC
/// at a time: a plain `rtp://` receiver ([`Self::listen`]), whose caller
/// can constrain who sends with the `?source=` pin, and an RTSP client's
/// session over TCP-interleaved, whose media only the server can send (it
/// arrives on the server's connection). Such a receiver takes the SSRC of
/// the first packet that passes every check above (and the `?source=` pin
/// before them); a packet of another SSRC is dropped and counted in
/// [`RtpStats::ssrc_rejected`] until the taken SSRC has been quiet for 1 s
/// while the receiver was reading, and the next valid packet's SSRC is then
/// taken. Time outside a receive call is not quiet time, so a pause in
/// reading never hands the stream to a second sender. On the
/// TCP-interleaved session each PLAY the client sends (a refused one too)
/// arms one switch (a server may start a new source at every PLAY): for
/// the first second of reading time from the first valid packet read after
/// it, the taken SSRC's packets are still handed out (a backlog queued
/// before the PLAY comes first) and the first valid packet of another SSRC
/// takes the stream at once, which uses the switch up; once it is used or
/// that second has passed, the one-second rule holds. A plain `rtp://`
/// receiver has no such signal and keeps the one-second rule.
///
/// An RTSP client's session over UDP takes one SSRC at a time only while
/// it is pinned (to its server's addresses by the default
/// [`RtspMediaSource`](crate::RtspMediaSource), or to the one
/// [`RtspMediaSource::Ip`](crate::RtspMediaSource::Ip) names), so the latch
/// chooses only among those addresses' packets; under the default, when
/// the SETUP reply named an `ssrc=`, it takes that SSRC alone, and without
/// one a PLAY's switch is taken only within 256 sequence numbers of the
/// `seq=` the PLAY reply's `RTP-Info` names. Unpinned
/// ([`RtspMediaSource::Any`](crate::RtspMediaSource::Any)) it takes every
/// SSRC and hands out each valid packet as it comes: a latch would give
/// the whole session to whichever sender reached the port first, such as
/// a server still sending to an earlier session on the same port. The
/// transport an RTSP server's publish mount hands out takes every SSRC
/// too: successive publishers reach the application through it, and its
/// ingest admits only the publisher's own connection or IP.
///
/// # `SocketStats` field mapping
///
/// | [`SocketStats`] field | Source |
/// |---|---|
/// | `bytes_received` / `packets_received` | Local counters; incremented on every received datagram/chunk before RTP-header or MP2T-shape validation. Malformed-but-received packets are counted here; their drops are separately tracked in [`RtpStats::malformed_packets`]. |
/// | `rtt_us` | Always 0. RTT computation is deferred; see `docs/project/deferred-features.md` (RTCP statistics reporting). |
/// | `packets_lost_send` | The cumulative-lost field of the last report block about this receiver's SSRC, in a receiver or sender report on an RTSP session's RTCP (its interleaved RTCP channel, or the RTCP socket of a session over UDP); `0` on every other path. This receiver sends no RTP under that SSRC, so a peer has no reception report about it and the field reads 0 on a receive-only session. |
/// | `bytes_sent` / `packets_sent` | 0 (this is the receive half) |
/// | All other fields | 0 |
pub struct RtpRecvTransport {
    /// Underlying byte source — UDP socket or mpsc-fed
    /// TCP-interleaved bridge. `None` after [`Self::close`].
    pub(super) source: Option<Source>,
    cancel: Arc<RtpCancelHandle>,
    bytes_received: u64,
    packets_received: u64,
    /// The [`RtpStats`] counters, shared with every [`RtpStatsHandle`].
    counters: Arc<RtpCounters>,
    /// The addresses datagrams are taken from (`?source=`, or an RTSP
    /// session's). `None` keeps the receive loop on plain `recv`.
    source_pin: Option<SourcePins>,
    /// The address the UDP socket was bound to, read once at bind time.
    /// `None` for the interleaved source, which has no socket.
    local_addr: Option<SocketAddr>,
    /// Per-recv scratch, sized to [`RECV_SCRATCH_LEN`] — heap allocated
    /// once; holds one whole RTP packet (header + payload) per recv.
    scratch: Vec<u8>,
    /// RTCP-derived counters. Filled by the RTSP client's thread on an
    /// RTSP session: from its interleaved RTCP channel
    /// ([`Self::from_interleaved`]) or its UDP RTCP socket
    /// ([`Self::set_rtcp_cell`]); stay at their defaults on a plain
    /// `rtp://` receiver, which ingests no RTCP.
    rtcp_stats: Arc<Mutex<RtcpStats>>,
    /// Local SSRC: random at bind time unless the URL sets `?ssrc=`. On an
    /// RTSP session it is the one the client's thread matches a peer's
    /// report blocks against ([`Self::from_interleaved`],
    /// [`Self::set_rtcp_cell`]).
    pub(super) ssrc: u32,
    /// Persistent deadline applied by the blocking
    /// [`RecvTransport::recv_bytes`] path. `None` (the default) blocks
    /// indefinitely. See [`Self::set_recv_timeout`].
    recv_timeout: Option<Duration>,
    /// Structured record of why the session ended. For an RTSP-backed
    /// transport (built via [`crate::rtsp::client::session::RtspSession::into_recv_transport`])
    /// this is a clone of the owning `RtspClient`'s slot — populated by
    /// the RTSP client's thread. For a plain `rtp://`
    /// transport (`listen*` / `from_udp_socket`) this is a fresh slot
    /// written only by [`Self::close`] / an explicit
    /// [`Self::cancel_handle`] fire and by a hard receive error
    /// (`TransportFailed`) — see [`Self::set_end_reason_slot`].
    end_reason: EndReasonHandle,
    /// The SSRC this receiver takes ("One source at a time"); `None` for
    /// an RTSP client's UDP session and the publish mount's transport,
    /// which take every SSRC.
    ssrc_latch: Option<SsrcLatch>,
    /// The owning `RtspClient`'s PLAY count (see
    /// [`Self::set_play_generation`]); `None` for a plain `rtp://`
    /// receiver.
    play_generation: Option<Arc<AtomicU64>>,
    /// The reception statistics of the source this transport hands out,
    /// which the RTSP client's thread sends receiver reports from; `None`
    /// but on an RTSP session over UDP ([`Self::set_rtcp_cell`]).
    reception: Option<Reception>,
    /// Where a transport without the one-SSRC latch publishes the source
    /// it hands out, which is the source `reception` is about; `None` with
    /// a latch, which publishes the SSRC it takes itself.
    handed_out: Option<TakenSsrc>,
}

/// How long the taken SSRC must have been quiet, counted inside receive
/// calls, before a packet of another SSRC is taken; also how long, in the
/// same reading time, the one switch a PLAY arms stays armed.
pub(crate) const SSRC_RELATCH_IDLE: Duration = Duration::from_secs(1);

/// The SSRC a session's receiver has taken (the one-SSRC latch) or hands
/// out (a receiver without it, MPEG-TS or H.264), published for the RTSP
/// client's thread: a route's sender-report anchor follows the source the
/// application receives. Empty until the receiver takes one.
#[derive(Clone, Debug, Default)]
pub(crate) struct TakenSsrc(Arc<AtomicU64>);

impl TakenSsrc {
    /// Set above the 32 SSRC bits once an SSRC is taken.
    const TAKEN: u64 = 1 << 32;

    pub(crate) fn publish(&self, ssrc: u32) {
        self.0
            .store(Self::TAKEN | u64::from(ssrc), Ordering::Release);
    }

    /// The SSRC taken last, `None` before the first.
    pub(crate) fn get(&self) -> Option<u32> {
        let v = self.0.load(Ordering::Acquire);
        (v & Self::TAKEN != 0).then_some(v as u32)
    }
}

/// What a PLAY reply named for one stream of an RTSP session over UDP: the
/// `seq=` of its `RTP-Info` entry (RFC 2326 §12.33, "the sequence number of
/// the first packet of the stream"), by the PLAY count it answered. The
/// client publishes it when it has read the reply; the session's receiver
/// reads it to decide which packet may take the switch that PLAY armed.
#[derive(Debug, Default)]
pub(crate) struct PlaySeq {
    reply: Mutex<Option<(u64, Option<u16>)>>,
    read: Condvar,
}

/// The reply a PLAY count has had, as [`PlaySeq`] holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlayReply {
    NotYet,
    NoSeq,
    Seq(u16),
}

impl PlaySeq {
    /// The reply to PLAY count `generation` has been read, naming `seq`.
    pub(crate) fn publish(&self, generation: u64, seq: Option<u16>) {
        *self.reply.lock().unwrap_or_else(|e| e.into_inner()) = Some((generation, seq));
        self.read.notify_all();
    }

    /// What the reply to PLAY count `generation` (or a later one) named,
    /// waiting at most `wait` for it to be read, in slices short enough
    /// that `stop` (the receive call's cancel, and its deadline as late as
    /// a socket read would notice it) is seen at once.
    fn reply_for(&self, generation: u64, wait: Duration, stop: impl Fn() -> bool) -> PlayReply {
        let until = Instant::now() + wait;
        let mut reply = self.reply.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some((g, seq)) = *reply
                && g >= generation
            {
                return seq.map_or(PlayReply::NoSeq, PlayReply::Seq);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || stop() {
                return PlayReply::NotYet;
            }
            reply = self
                .read
                .wait_timeout(reply, left.min(PLAY_REPLY_WAIT_SLICE))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// How far past a PLAY reply's `seq=` a packet may be and still take the
/// switch that PLAY armed: a first packet lost or reordered does not leave
/// the switch untaken.
const PLAY_SEQ_WINDOW: u16 = 255;

/// The longest a packet that may take the latch after a PLAY waits for
/// that PLAY's reply to be read (the server's first packets can come
/// before it); once per PLAY.
const PLAY_REPLY_WAIT: Duration = Duration::from_millis(250);

/// How often that wait looks at the receive call's cancel and deadline.
const PLAY_REPLY_WAIT_SLICE: Duration = Duration::from_millis(20);

/// How many SSRCs seen before a UDP session's first PLAY the latch keeps
/// out of the PLAY switches.
const EARLY_SSRCS: usize = 4;

/// The one SSRC an MPEG-TS receiver takes, and when it was last seen.
#[derive(Debug, Default)]
pub(crate) struct SsrcLatch {
    ssrc: Option<u32>,
    /// Where each SSRC taken is published.
    taken: TakenSsrc,
    /// When the taken SSRC's last packet was admitted, moved forward past
    /// every pause between two receive calls.
    last_seen: Option<Instant>,
    /// When the last receive call returned.
    left_at: Option<Instant>,
    /// The owning RTSP client's PLAY count the latch last saw.
    play_generation: u64,
    /// When a new PLAY count was noted while an SSRC was held (on an RTSP
    /// session over UDP, also while none was): for the first
    /// `SSRC_RELATCH_IDLE` of reading time after it, the first valid packet
    /// of another SSRC takes the latch at once (one switch per PLAY; over
    /// UDP only a packet in the PLAY reply's window, and then also the
    /// first SSRC taken). Moved forward past every pause between two
    /// receive calls.
    switch_armed_at: Option<Instant>,
    /// `ssrc` is the one the session's SETUP reply named: no other is ever
    /// taken.
    named: bool,
    /// On an RTSP session over UDP, what each PLAY's reply named: the
    /// switch a PLAY arms is then taken only by a packet in that reply's
    /// window (`seq ..= seq + PLAY_SEQ_WINDOW`), and none when the reply
    /// named no `seq=`. `None` (TCP-interleaved, where only the server can
    /// send): the switch is taken by any other SSRC's packet.
    play_seq: Option<Arc<PlaySeq>>,
    /// The current PLAY count's reply has been waited for once.
    reply_waited: bool,
    /// An RTSP session over UDP whose client has not sent its first PLAY
    /// (the PLAY count is still the one at the session's SETUP): every
    /// packet is dropped (RFC 2326: a server sends media after PLAY).
    before_play: bool,
    /// The first `EARLY_SSRCS` SSRCs dropped while `before_play`: streams
    /// already aimed at the port before the session was played (an earlier
    /// session the server still sends to), which take no PLAY's switch.
    early: [Option<u32>; EARLY_SSRCS],
    /// A multicast session's: the group's stream flows before the client's
    /// first PLAY and is the session's own, so none is kept in `early`.
    group: bool,
}

impl SsrcLatch {
    /// A receive call starts: the time since the last one returned was not
    /// spent reading, so it counts neither as quiet nor toward the switch.
    fn resumed(&mut self, now: Instant) {
        if let Some(left) = self.left_at.take() {
            let paused = now.saturating_duration_since(left);
            for at in [&mut self.last_seen, &mut self.switch_armed_at]
                .into_iter()
                .flatten()
            {
                *at = at.checked_add(paused).unwrap_or(*at);
            }
        }
    }

    /// A receive call returns.
    fn left(&mut self, now: Instant) {
        self.left_at = Some(now);
    }

    /// The owning RTSP client's PLAY count, seen at `now`. A server may
    /// start a new source at every PLAY, so a new count arms one switch
    /// while an SSRC is held; the held SSRC's packets are still admitted
    /// (the ones queued before the PLAY come first). On a session over UDP
    /// it is armed while none is held too: there the PLAY reply's window
    /// also decides which stream is taken first.
    pub(crate) fn note_play_generation(&mut self, generation: u64, now: Instant) {
        if generation != self.play_generation {
            self.play_generation = generation;
            self.reply_waited = false;
            self.before_play = false;
            if self.ssrc.is_some() || self.play_seq.is_some() {
                self.switch_armed_at = Some(now);
            }
        }
    }

    /// [`Self::admit_packet`] after noting the owning client's PLAY count,
    /// if there is one.
    fn admit_after(
        &mut self,
        play_generation: Option<&AtomicU64>,
        ssrc: u32,
        seq: u16,
        now: Instant,
        stop: impl Fn() -> bool,
    ) -> bool {
        if let Some(generation) = play_generation {
            self.note_play_generation(generation.load(Ordering::Acquire), now);
        }
        self.admit_packet(ssrc, seq, now, stop)
    }

    /// [`Self::admit_packet`] on a latch without a PLAY reply to wait for.
    #[cfg(test)]
    fn admit(&mut self, ssrc: u32, now: Instant) -> bool {
        self.admit_packet(ssrc, 0, now, || true)
    }

    /// Whether a valid packet of `ssrc`, sequence number `seq`, arriving at
    /// `now` is taken. Only a taken packet refreshes the latch. Another
    /// SSRC is taken when the switch a PLAY armed is still armed (which
    /// uses it up; on a session over UDP only a packet in that PLAY reply's
    /// window takes it, and a reply without `seq=` disarms it), or when the
    /// held one has been quiet for `SSRC_RELATCH_IDLE` (or none is held)
    /// and no switch is armed. `stop` ends a wait for the PLAY's reply.
    pub(crate) fn admit_packet(
        &mut self,
        ssrc: u32,
        seq: u16,
        now: Instant,
        stop: impl Fn() -> bool,
    ) -> bool {
        if self.before_play {
            if !self.group
                && !self.early.contains(&Some(ssrc))
                && let Some(free) = self.early.iter_mut().find(|e| e.is_none())
            {
                *free = Some(ssrc);
            }
            return false;
        }
        if self.ssrc == Some(ssrc) {
            self.last_seen = Some(now);
            return true;
        }
        if self.named {
            return false;
        }
        let armed = self
            .switch_armed_at
            .is_some_and(|armed| now.saturating_duration_since(armed) < SSRC_RELATCH_IDLE);
        let quiet = self
            .last_seen
            .is_none_or(|seen| now.saturating_duration_since(seen) >= SSRC_RELATCH_IDLE);
        let take = if !armed {
            quiet
        } else if self.early.contains(&Some(ssrc)) {
            // A stream that was sending before the session was played: not
            // the one the PLAY started.
            false
        } else if let Some(play_seq) = &self.play_seq {
            let wait = if self.reply_waited {
                Duration::ZERO
            } else {
                PLAY_REPLY_WAIT
            };
            self.reply_waited = true;
            match play_seq.reply_for(self.play_generation, wait, stop) {
                // Still armed: a later packet is judged once the reply is in.
                PlayReply::NotYet => return false,
                PlayReply::NoSeq => {
                    self.switch_armed_at = None;
                    quiet
                }
                PlayReply::Seq(first) => seq.wrapping_sub(first) <= PLAY_SEQ_WINDOW,
            }
        } else {
            true
        };
        if !take {
            return false;
        }
        self.switch_armed_at = None;
        self.ssrc = Some(ssrc);
        self.taken.publish(ssrc);
        self.last_seen = Some(now);
        true
    }

    /// Drops the switch a PLAY count armed, if it is still armed. For the
    /// RTSP server's publish tracks, whose held source may go on sending
    /// after a RECORD; the client's latch never calls it.
    #[cfg(feature = "rtsp-server")]
    pub(crate) fn disarm_switch(&mut self) {
        self.switch_armed_at = None;
    }
}

tst_core::binding_record! {
    /// RTP protocol-level statistics snapshot, separate from the socket stats.
    ///
    /// Exposes the malformed-packet, source-rejected and SSRC-rejected
    /// counters.
    ///
    /// <!-- rust-only -->
    /// Future fields (out-of-order delta, gap counter, etc.) can be added under
    /// `#[non_exhaustive]` without breaking consumers.
    #[must_use]
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct RtpStats {
        /// Number of UDP datagrams received whose RTP header was invalid
        /// (wrong V, wrong PT, truncated, CSRC overflow). Cumulative since
        /// the receiver started listening.
        /// Also counts datagrams with a valid RTP header (PT=33) whose
        /// MP2T payload fails RFC 2250 shape checks (not 188-byte aligned,
        /// missing `0x47` sync byte, or empty).
        pub malformed_packets: u64,
        /// Datagrams dropped because their peer IP did not match the
        /// `?source=` pin, or on an RTSP client's session over UDP the
        /// address the session takes media from (its media source); 0 when no
        /// pin is set. Rejected datagrams are not counted in the received
        /// counters of the socket stats.
        pub source_rejected: u64,
        /// Packets dropped because they came from another SSRC than the
        /// one the receiver is taking. A plain `rtp://` MPEG-TS receiver
        /// and an RTSP client's MPEG-TS session take one SSRC at a time
        /// (RFC 3550 §3) and take another only after the current one has
        /// been quiet for 1 s while the receiver was reading. On the RTSP
        /// session, after each PLAY the first packet of a new source is
        /// taken at once when it comes within 1 s of reading time of the
        /// first packet read after the PLAY; packets of the old source still
        /// queued are handed out first. A session over UDP takes one SSRC
        /// only while it is pinned (to its server's addresses by the
        /// default media source, or to the one an `Ip` media source names),
        /// and then, under the default when its SETUP reply named an
        /// `ssrc=`, that SSRC alone. Without one, in that second after a PLAY a
        /// packet is taken as a new source (or as the first source) only
        /// when its sequence number is the `seq=` the PLAY reply's
        /// `RTP-Info` names for the stream or up to 255 past it; after a
        /// reply without `seq=` a new source waits for the old one's quiet
        /// second. Pinned, it takes nothing before the client's first PLAY
        /// (RFC 2326: a server sends media after PLAY): every packet that
        /// comes earlier is dropped and counted here, and a stream seen then
        /// (an earlier session still aimed at the port pair) is not taken
        /// in the second after a PLAY.
        /// Dropped packets are counted in the received counters of the
        /// socket stats. Always 0 for an RTSP client's session over UDP
        /// whose media source is "any", whose port any host can send to, and
        /// for the transport an RTSP server's publish mount hands out, which
        /// takes every publisher's packets. The H.264 receiver takes every
        /// SSRC (its depacketizer treats a new SSRC as a restart) and counts
        /// here only on an RTSP session over UDP pinned to its media source:
        /// the packets that come before the client's first PLAY, and, when
        /// its SETUP reply named an `ssrc=`, every packet of another SSRC.
        pub ssrc_rejected: u64,
    }
}

/// The [`RtpStats`] counters of one receiver: atomics, so a handle reads
/// them while a receive call holds the transport.
#[derive(Debug, Default)]
struct RtpCounters {
    /// RTP packets that failed the header or MP2T shape check.
    malformed_packets: AtomicU64,
    /// Datagrams dropped because their peer IP did not match the pin.
    source_rejected: AtomicU64,
    /// Packets dropped because another SSRC is latched.
    ssrc_rejected: AtomicU64,
}

impl RtpCounters {
    fn snapshot(&self) -> RtpStats {
        RtpStats {
            malformed_packets: self.malformed_packets.load(Ordering::Relaxed),
            source_rejected: self.source_rejected.load(Ordering::Relaxed),
            ssrc_rejected: self.ssrc_rejected.load(Ordering::Relaxed),
        }
    }

    fn count_malformed(&self) {
        self.malformed_packets.fetch_add(1, Ordering::Relaxed);
    }
}

/// A reader of an [`RtpRecvTransport`]'s [`RtpStats`] that does not borrow
/// the transport: it never waits for a receive call in progress, and it
/// keeps answering the last values after the transport is closed or
/// dropped. Obtain it with [`RtpRecvTransport::stats_handle`].
#[derive(Clone, Debug)]
pub struct RtpStatsHandle(Arc<RtpCounters>);

impl RtpStatsHandle {
    /// The counters now; the same values [`RtpRecvTransport::rtp_stats`]
    /// reports.
    pub fn stats(&self) -> RtpStats {
        self.0.snapshot()
    }
}

impl RtpRecvTransport {
    /// Bind to `url`'s host:port and (for multicast) join the group.
    pub fn listen(url: &str) -> Result<Self, RtpConnectError> {
        let parsed = RtpUrl::parse(url).map_err(RtpConnectError::Url)?;
        Self::listen_with(&parsed)
    }

    /// Bind using an already-parsed URL — convenient for callers that hold
    /// an `RtpUrl` (e.g., binding crates).
    pub fn listen_with(url: &RtpUrl) -> Result<Self, RtpConnectError> {
        if url.pkt_size.is_some() {
            return Err(RtpConnectError::Url(RtpUrlError::RecvPktSize));
        }
        if url.sndbuf.is_some() {
            return Err(RtpConnectError::Url(RtpUrlError::RecvSndbuf));
        }
        if url.pt.is_some() {
            return Err(RtpConnectError::PayloadTypeParam);
        }
        let ip: IpAddr = url.host.parse().map_err(|e: std::net::AddrParseError| {
            RtpConnectError::HostNotLiteral {
                host: "<redacted>".to_string(),
                detail: e.to_string(),
            }
        })?;
        // A multicast receiver binds its IPv4 group (the wildcard for an IPv6
        // group, and on Windows), joins it on `iface` and, on Linux, takes no
        // other group's traffic; several receivers share group:port
        // (SO_REUSEADDR, + SO_REUSEPORT on BSD/macOS). A unicast receiver
        // binds the literal host:port.
        let socket = if ip.is_multicast() {
            bind_udp_socket_multicast_group(ip, url.port, url.iface.as_deref())
                .map_err(udp_err_to_connect)?
        } else {
            UdpSocket::bind(SocketAddr::new(ip, url.port)).map_err(RtpConnectError::Io)?
        };
        // `?rcvbuf=` sizes the receive socket.
        set_socket_buffers(&socket, url.rcvbuf, None).map_err(RtpConnectError::Io)?;
        // For the multicast path this re-sets SO_RCVTIMEO to the same
        // value the helper already applied — redundant but harmless.
        socket
            .set_read_timeout(Some(CANCEL_POLL_INTERVAL))
            .map_err(RtpConnectError::Io)?;
        let ssrc = url.ssrc.unwrap_or_else(random_u32);
        let local_addr = socket.local_addr().ok();
        Ok(Self {
            source: Some(Source::Udp(socket)),
            cancel: RtpCancelHandle::new(),
            bytes_received: 0,
            packets_received: 0,
            counters: Arc::default(),
            source_pin: url.source.map(SourcePins::one),
            local_addr,
            scratch: vec![0u8; RECV_SCRATCH_LEN],
            rtcp_stats: Arc::new(Mutex::new(RtcpStats::default())),
            ssrc,
            recv_timeout: url.recv_timeout,
            end_reason: EndReasonHandle::default(),
            ssrc_latch: Some(SsrcLatch::default()),
            play_generation: None,
            reception: None,
            handed_out: None,
        })
    }

    /// Build an `RtpRecvTransport` from an already-bound UDP socket.
    ///
    /// Used by [`crate::rtsp::client::session::RtspSession::into_recv_transport`]
    /// to wrap the RTP socket the RTSP SETUP exchange allocated,
    /// without re-binding via [`Self::listen`]. It starts no RTCP ingest:
    /// the RTSP client's thread reads the session's RTCP socket into the
    /// cell [`Self::set_rtcp_cell`] hands over.
    ///
    /// The caller is responsible for any platform-specific setup
    /// (multicast joins, TTL, etc.) before passing the socket in. This
    /// constructor only sets the cancel-poll read timeout to match the
    /// rest of the recv-side machinery.
    ///
    /// The transport takes every SSRC (no "one source at a time" latch)
    /// until [`Self::latch_one_ssrc`] turns the latch on: without a pin
    /// nothing constrains who sends to the session's port, and a latch
    /// would hand the stream to whichever sender reached it first.
    pub(crate) fn from_udp_socket(socket: UdpSocket) -> Result<Self, RtpConnectError> {
        socket
            .set_read_timeout(Some(CANCEL_POLL_INTERVAL))
            .map_err(RtpConnectError::Io)?;
        let ssrc = random_u32();
        let local_addr = socket.local_addr().ok();
        Ok(Self {
            source: Some(Source::Udp(socket)),
            cancel: RtpCancelHandle::new(),
            bytes_received: 0,
            packets_received: 0,
            counters: Arc::default(),
            source_pin: None,
            local_addr,
            scratch: vec![0u8; RECV_SCRATCH_LEN],
            rtcp_stats: Arc::new(Mutex::new(RtcpStats::default())),
            ssrc,
            recv_timeout: None,
            end_reason: EndReasonHandle::default(),
            ssrc_latch: None,
            play_generation: None,
            reception: None,
            handed_out: None,
        })
    }

    /// Construct an `RtpRecvTransport` whose source is an mpsc channel,
    /// such as the one the RTSP client's thread feeds on an interleaved
    /// session.
    ///
    /// Used through [`Self::from_interleaved`] when SETUP negotiated
    /// TCP-interleaved transport. The producer (the RTSP client's
    /// thread) parses `$<ch><len><data>`
    /// frames off the RTSP control TCP, validates the RTP header, and
    /// pushes the **whole RTP packet** (header intact) into `rx`'s paired
    /// sender. `recv_bytes` on the resulting transport decodes the header,
    /// enforces PT=33, strips CSRC/extension/padding, applies MP2T shape
    /// checks, and copies the TS payload into the caller's buffer —
    /// mirroring the UDP arm end-to-end.
    ///
    /// `rx` is the consumer side of the bridge; the producer side is held
    /// by the RTSP client's thread.
    ///
    /// Built as it is, the transport takes every SSRC (no "one source at
    /// a time" latch): it is the one an RTSP server's publish mount hands
    /// out, where successive publishers arrive on purpose.
    /// [`Self::from_interleaved`] turns the latch on.
    pub(crate) fn from_packet_channel(rx: std::sync::mpsc::Receiver<bytes::Bytes>) -> Self {
        let ssrc = random_u32();
        Self {
            source: Some(Source::Mpsc(rx)),
            cancel: RtpCancelHandle::new(),
            bytes_received: 0,
            packets_received: 0,
            counters: Arc::default(),
            source_pin: None,
            local_addr: None,
            // Scratch holds one whole RTP packet (header + TS payload).
            // recv_raw (Source::Mpsc arm) copies the incoming Bytes into
            // scratch before recv_bytes decodes the header and strips the
            // payload — same buffer + ceiling as the UDP arm.
            scratch: vec![0u8; RECV_SCRATCH_LEN],
            rtcp_stats: Arc::new(Mutex::new(RtcpStats::default())),
            ssrc,
            recv_timeout: None,
            end_reason: EndReasonHandle::default(),
            ssrc_latch: None,
            play_generation: None,
            reception: None,
            handed_out: None,
        }
    }

    /// Replace the cancel handle (publisher mounts share one handle between
    /// the `PublishMountHandle` and the transport it hands out). Only
    /// consumed under `rtsp-server` (the only caller is
    /// `PublishMountHandle::into_recv_transport`); gated to match so a
    /// `--no-default-features` build has no orphaned method.
    #[cfg(feature = "rtsp-server")]
    pub(crate) fn with_cancel_handle(mut self, cancel: Arc<RtpCancelHandle>) -> Self {
        self.cancel = cancel;
        self
    }

    /// Variant of [`Self::from_packet_channel`] for an interleaved RTSP
    /// session: it adopts the RTCP statistics cell the RTSP client's
    /// thread counts the session's RTCP channel into and the SSRC that
    /// thread matches report blocks against, so `rtcp_stats()` and
    /// `socket_stats()` report them. It starts no thread. Unlike
    /// [`Self::from_packet_channel`] it takes one SSRC at a time, and
    /// publishes each SSRC it takes into `taken`, which that thread's
    /// sender-report anchor follows.
    ///
    /// Used by
    /// [`crate::rtsp::client::session::RtspSession::into_recv_transport`]
    /// on the TCP-interleaved path.
    pub(crate) fn from_interleaved(
        data_rx: std::sync::mpsc::Receiver<bytes::Bytes>,
        rtcp_stats: Arc<Mutex<RtcpStats>>,
        ssrc: u32,
        taken: TakenSsrc,
    ) -> Self {
        let mut t = Self::from_packet_channel(data_rx);
        t.rtcp_stats = rtcp_stats;
        t.ssrc = ssrc;
        t.ssrc_latch = Some(SsrcLatch {
            taken,
            ..SsrcLatch::default()
        });
        t
    }

    /// RTP-protocol-level stats — separate from [`SocketStats`].
    pub fn rtp_stats(&self) -> RtpStats {
        self.counters.snapshot()
    }

    /// A reader of [`Self::rtp_stats`] that outlives the transport and never
    /// waits for it: take it before the transport moves into a shell or a
    /// receive call parks.
    #[must_use]
    pub fn stats_handle(&self) -> RtpStatsHandle {
        RtpStatsHandle(Arc::clone(&self.counters))
    }

    /// The local address of the UDP socket, read when it was bound (the
    /// kernel's port for a port-0 URL), and still reported after
    /// [`RecvTransport::close`]. A multicast receiver reports its IPv4
    /// group's address (the wildcard on Windows, and for an IPv6 group).
    /// `None` for a receiver fed by an RTSP TCP-interleaved session, which
    /// has no socket of its own.
    #[must_use]
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// Snapshot of the RTCP-derived counters. Returns a clone of the
    /// internal `RtcpStats` (cheap — counters are plain integers).
    pub fn rtcp_stats(&self) -> RtcpStats {
        self.rtcp_stats
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// The recorded [`EndReason`], or `None` if the session hasn't
    /// ended yet (or ended through a path that records no reason —
    /// see the field doc on `end_reason` for the plain-`rtp://` case).
    pub fn end_reason(&self) -> Option<EndReason> {
        self.end_reason.get()
    }

    /// A cloneable, cross-thread-safe handle onto this transport's end
    /// reason — for a watchdog thread that wants to poll
    /// [`EndReasonHandle::get`] without holding a reference to the
    /// transport itself (which a single-owner `recv_bytes` loop is
    /// using).
    pub fn end_reason_handle(&self) -> EndReasonHandle {
        self.end_reason.clone()
    }

    /// Replace this transport's end-reason slot with `slot`.
    ///
    /// Used by [`crate::rtsp::client::session::RtspSession::into_recv_transport`]
    /// to swap in this media's slot in its session's life — so
    /// [`Self::end_reason`] reports the reason the RTSP client's thread
    /// recorded for the session, rather than the
    /// fresh (always-empty) slot every constructor starts with. A plain
    /// `rtp://` transport (built via [`Self::listen`] et al., with no
    /// owning `RtspClient`) never has this called — its slot stays the
    /// fresh one from construction, written only by [`Self::close`] or
    /// an explicit [`Self::cancel_handle`] fire and by a hard receive error.
    pub(crate) fn set_end_reason_slot(&mut self, slot: EndReasonHandle) {
        self.end_reason = slot;
    }

    /// Take datagrams only from `pins`, or from any sender with `None`.
    /// Used by
    /// [`crate::rtsp::client::session::RtspSession::into_recv_transport`].
    pub(crate) fn set_source_pin(&mut self, pins: Option<SourcePins>) {
        self.source_pin = pins;
    }

    /// Adopt the RTCP statistics cell the RTSP client's thread counts a
    /// UDP session's RTCP socket into and the SSRC it matches report blocks
    /// against, as [`Self::from_interleaved`] does, publish the SSRC the
    /// latch takes (the one it holds already too) into `taken`, which that
    /// thread's sender-report anchor follows, and count each packet handed
    /// out into `reception`, which its receiver reports are made from.
    /// Without a latch every SSRC is handed out, and `taken` gets the
    /// source the statistics are about: the anchor follows the reports.
    /// Used by
    /// [`crate::rtsp::client::session::RtspSession::into_recv_transport`]
    /// after [`Self::latch_one_ssrc`].
    pub(crate) fn set_rtcp_cell(
        &mut self,
        stats: Arc<Mutex<RtcpStats>>,
        ssrc: u32,
        taken: TakenSsrc,
        reception: Reception,
    ) {
        self.rtcp_stats = stats;
        self.ssrc = ssrc;
        self.reception = Some(reception);
        match self.ssrc_latch.as_mut() {
            Some(latch) => {
                if let Some(held) = latch.taken.get() {
                    taken.publish(held);
                }
                latch.taken = taken;
            }
            None => self.handed_out = Some(taken),
        }
    }

    /// Take one SSRC at a time, as [`Self::listen`] does, with the PLAY
    /// switch of [`Self::set_play_generation`], taken only in the window
    /// of the `seq=` each PLAY's reply names (published in `play_seq`);
    /// with `named` (the SSRC the session's SETUP reply named) that SSRC is
    /// the only one ever taken.
    /// Used by
    /// [`crate::rtsp::client::session::RtspSession::into_recv_transport`]
    /// for a pinned UDP session (the default media source, or `Ip`).
    pub(crate) fn latch_one_ssrc(
        &mut self,
        named: Option<u32>,
        play_seq: Arc<PlaySeq>,
        start_play: u64,
    ) {
        let latch = SsrcLatch {
            ssrc: named,
            named: named.is_some(),
            play_seq: Some(play_seq),
            play_generation: start_play,
            before_play: true,
            ..SsrcLatch::default()
        };
        if let Some(ssrc) = named {
            latch.taken.publish(ssrc);
        }
        self.ssrc_latch = Some(latch);
    }

    /// The latch of [`Self::latch_one_ssrc`] on a multicast session: the
    /// stream read before the client's first PLAY is not kept from that
    /// PLAY's switch.
    pub(crate) fn latch_a_groups_stream(&mut self) {
        if let Some(latch) = self.ssrc_latch.as_mut() {
            latch.group = true;
        }
    }

    /// Share the owning `RtspClient`'s PLAY count with this transport: a
    /// server may start a new SSRC at every PLAY, and each new count arms
    /// one switch, so the new source's first packet is taken at once
    /// instead of after the old one's quiet second.
    /// Used by [`crate::rtsp::client::session::RtspSession::into_recv_transport`].
    pub(crate) fn set_play_generation(&mut self, generation: Arc<AtomicU64>) {
        self.play_generation = Some(generation);
    }

    /// Configure a persistent receive deadline for the blocking
    /// [`RecvTransport::recv_bytes`] path — and therefore for any shell
    /// wrapping this transport (`DemuxReceiver`, `Receiver`,
    /// `RawReceiver`).
    ///
    /// With `Some(timeout)`, a `recv_bytes` call that sees no valid MP2T
    /// bundle within `timeout` returns
    /// [`TransportError::Backpressure`]; the transport stays alive and
    /// the next call starts a fresh deadline. This is the
    /// configured-knob mirror of [`Self::recv_timeout`]'s one-shot
    /// deadline, aligned with the SRT transport's builder-configured
    /// receive timeout: shells surface the expiry as their
    /// `Backpressure`-kind error (see `DemuxReceiverError`'s
    /// reachable-kinds table in `tst-pipeline`) rather than a terminal
    /// one. That makes a deadline-driven stall watchdog possible with no
    /// cancel thread — a stalled-but-healthy session (peer stops
    /// sending; no error, no EOS) hands control back to the caller every
    /// `timeout`. `ManagedRecvTransport` propagates the `Backpressure`
    /// unchanged (a recv timeout is not a reconnect trigger).
    ///
    /// `None` (the default) restores the indefinite-block behavior.
    ///
    /// Deadline granularity is the internal cancel-poll interval
    /// (~100 ms). A `timeout` too large to represent as a deadline
    /// (e.g. `Duration::MAX`) saturates to "no deadline". The one-shot
    /// [`Self::recv_timeout`] method ignores this setting — its explicit
    /// argument always wins for that call.
    ///
    /// The setting belongs to THIS transport instance. A
    /// `ManagedRecvTransport` factory that rebuilds an
    /// `RtpRecvTransport` after a genuine `Closed`/`Broken` error must
    /// call `set_recv_timeout` on the newly constructed transport —
    /// configuration does not automatically cross a factory
    /// reconstruction.
    pub fn set_recv_timeout(&mut self, timeout: Option<Duration>) {
        self.recv_timeout = timeout;
    }

    /// [`RecvTransport::recv_bytes`] with a deadline. Returns `Ok(None)` if
    /// no valid MP2T bundle arrives within `timeout` — the transport
    /// stays alive and callers may call this again to keep waiting.
    /// Mirrors `UdpRecvTransport::recv_timeout`'s `Ok(None)` shape
    /// (`crates/tst-udp/src/recv.rs`); `recv_bytes` still blocks
    /// indefinitely unless a persistent deadline was configured via
    /// [`Self::set_recv_timeout`] (which this one-shot method ignores —
    /// the explicit `timeout` argument always wins for this call).
    ///
    /// Deadline granularity is the internal cancel-poll interval
    /// (~100 ms): RTP-header-decode failures and PT mismatches keep
    /// retrying inside the receive loop, but each retry re-checks the
    /// same absolute deadline rather than extending it.
    ///
    /// An empty `buf` returns `Ok(Some(0))` immediately.
    pub fn recv_timeout(
        &mut self,
        buf: &mut [u8],
        timeout: Duration,
    ) -> Result<Option<usize>, TransportError> {
        // checked_add: a timeout too large to represent as an `Instant`
        // (e.g. `Duration::MAX`) saturates to "no deadline" rather than
        // panicking on a public input; `Duration::ZERO` expires at the
        // first poll.
        match self.recv_bytes_inner(buf, Instant::now().checked_add(timeout)) {
            Ok(n) => Ok(Some(n)),
            Err(TransportError::Backpressure { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Shared body for [`RecvTransport::recv_bytes`] and
    /// [`Self::recv_timeout`]. `deadline` is `None` for an unbounded
    /// wait (the trait `recv_bytes` with no
    /// [`Self::set_recv_timeout`] value configured); `Some` — from the
    /// one-shot `recv_timeout` argument or the configured persistent
    /// timeout — threads an absolute instant down to
    /// [`Source::recv_raw`] so a stalled source (no packets, no
    /// disconnect) can surface `Backpressure` instead of blocking
    /// forever.
    fn recv_bytes_inner(
        &mut self,
        buf: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, TransportError> {
        // The SSRC latch counts quiet time only inside receive calls.
        if let Some(latch) = self.ssrc_latch.as_mut() {
            latch.resumed(Instant::now());
        }
        let r = self.recv_bytes_loop(buf, deadline);
        if let Some(latch) = self.ssrc_latch.as_mut() {
            latch.left(Instant::now());
        }
        r
    }

    fn recv_bytes_loop(
        &mut self,
        buf: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, TransportError> {
        // An empty destination is a no-op — return before the
        // liveness check and before touching the source, so it can neither
        // park nor be reported as "buf too small" (that refusal returns
        // `Broken` but keeps the source open, and loses the packet that
        // did not fit).
        if buf.is_empty() {
            return Ok(0);
        }
        if self.source.is_none() {
            return Err(TransportError::Closed);
        }
        loop {
            // Borrow source for the duration of recv_raw only; we re-check
            // self.source at the top of each iteration via the outer guard
            // so the mutable `self.source = None` on Broken is unambiguous.
            let raw_result = self
                .source
                .as_ref()
                .expect("source checked above; cannot be None here")
                .recv_raw(
                    &mut self.scratch,
                    &self.cancel,
                    deadline,
                    self.source_pin
                        .map(|pins| (pins, &self.counters.source_rejected)),
                );
            let n = match raw_result {
                Ok(n) => n,
                Err(TransportError::Broken { ref msg, .. })
                    if msg == MEDIA_QUEUE_CLOSED
                        && matches!(self.end_reason.get(), Some(EndReason::CleanTeardown)) =>
                {
                    // The client thread's `Sender` drop (Disconnected)
                    // looks identical whether the session ended cleanly or
                    // the wire broke — the recorded end reason (recorded
                    // before the Sender is dropped: by the client's thread,
                    // or for `Cancelled` also by the client's `Drop` or a
                    // TEARDOWN on a cancelled client, on the caller's
                    // thread) tells them apart. Only a recorded CleanTeardown remaps this
                    // disconnect to `Closed` (→ `EndOfStream` at the
                    // Receiver/DemuxReceiver shells); every other reason —
                    // or a still-empty slot, e.g. a plain `rtp://` source
                    // with no owning `RtspClient` — falls through to the
                    // generic `Broken` arm below unchanged.
                    self.source = None;
                    return Err(TransportError::Closed);
                }
                Err(TransportError::Broken { ref msg, .. })
                    if msg == MEDIA_QUEUE_CLOSED
                        && matches!(self.end_reason.get(), Some(EndReason::Cancelled)) =>
                {
                    // `Cancelled` was recorded before the queue closed: by
                    // the owning `RtspClient`'s `Drop`, by a TEARDOWN sent on
                    // a cancelled client, or by its thread when stopped.
                    // This end is the cancel, not a broken wire.
                    // Latched as this transport's own cancel, so every later
                    // call answers it too.
                    self.cancel.cancel();
                    return Err(TransportError::ExplicitClose);
                }
                Err(e @ TransportError::Broken { .. }) => {
                    // Hard error from the underlying source — record it, mark
                    // the transport dead, then propagate. The media queue's
                    // end records nothing: on an RTSP session the slot is
                    // the client's, and its thread records its own reason
                    // before it closes the queue (an empty slot there means a
                    // later SETUP replaced the queue).
                    if let TransportError::Broken { msg, .. } = &e
                        && msg != MEDIA_QUEUE_CLOSED
                    {
                        record_end(
                            &self.end_reason,
                            EndReason::TransportFailed { msg: msg.clone() },
                        );
                    }
                    self.source = None;
                    return Err(e);
                }
                Err(e @ TransportError::ExplicitClose) => {
                    // `cancel` was observed set by the underlying source —
                    // either `Self::close` already ran (which also records
                    // this directly, since a closed transport with no recv
                    // in flight never reaches here) or a bare
                    // `cancel_handle().cancel()` fired while this call was
                    // blocked. Either way the session ended because the
                    // caller asked it to, not a wire failure.
                    record_end(&self.end_reason, EndReason::Cancelled);
                    return Err(e);
                }
                Err(e) => return Err(e),
            };
            // Count at wire-level, before the RTP-header and MP2T-shape
            // checks. Malformed-but-received packets are counted
            // here; drops are tracked in `malformed_packets`.
            self.bytes_received = self.bytes_received.saturating_add(n as u64);
            self.packets_received = self.packets_received.saturating_add(1);
            // Decode the RTP header from scratch — applies to both UDP and
            // mpsc paths after recv_raw copied the whole packet into scratch.
            let parsed = match RtpHeader::decode(&self.scratch[..n]) {
                Ok(p) => p,
                Err(parse_err) => {
                    self.counters.count_malformed();
                    tracing::debug!(
                        error = ?parse_err,
                        "RTP packet rejected at recv; counter ticked",
                    );
                    continue;
                }
            };
            if parsed.header.payload_type != RTP_PT_MP2T {
                self.counters.count_malformed();
                tracing::debug!(
                    pt = parsed.header.payload_type,
                    "non-MP2T payload type at MP2T receiver; packet dropped",
                );
                continue;
            }
            // Use payload_end (not n) to exclude any RFC 3550 padding bytes
            // and to reflect extension skipping.
            let payload = &self.scratch[parsed.payload_offset..parsed.payload_end];
            // RFC 2250 shape guard — payload must be non-empty,
            // 188-byte aligned, and begin with 0x47. RTP-header validation
            // above already pinned PT=33 (MP2T); this catches a corrupt or
            // misaligned bundle.
            if !is_valid_mp2t_payload(payload) {
                self.counters.count_malformed();
                tracing::debug!(
                    payload_len = payload.len(),
                    first_byte = payload.first().copied().unwrap_or(0),
                    "MP2T payload shape invalid (len%188≠0 or no 0x47 sync byte); packet dropped",
                );
                continue;
            }
            // One SSRC at a time: only a packet that passed every check above
            // may take or refresh the latch. A wait for a PLAY's reply ends
            // at a cancel, and no later after the deadline than a socket read
            // notices it.
            let cancel = &self.cancel;
            let late = deadline.and_then(|d| d.checked_add(CANCEL_POLL_INTERVAL));
            // One clock reading for the latch and the reception statistics.
            let now = Instant::now();
            if let Some(latch) = self.ssrc_latch.as_mut()
                && !latch.admit_after(
                    self.play_generation.as_deref(),
                    parsed.header.ssrc,
                    parsed.header.seq,
                    now,
                    || cancel.is_cancelled() || late.is_some_and(|late| Instant::now() >= late),
                )
            {
                self.counters.ssrc_rejected.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    ssrc = parsed.header.ssrc,
                    "RTP packet of an SSRC other than the one taken; packet dropped",
                );
                continue;
            }
            // A packet handed out (RFC 3550 A.1, A.8), for the receiver
            // reports of an RTSP session over UDP.
            if let Some(reception) = self.reception.as_mut() {
                let h = &parsed.header;
                if reception.on_packet(h.ssrc, h.seq, h.timestamp, now)
                    && let Some(taken) = &self.handed_out
                {
                    taken.publish(h.ssrc);
                }
            }
            if payload.len() > buf.len() {
                // Caller buf too small. Treat as broken, since the recv shell
                // is misconfigured (it should have sized buf to at least
                // max_payload()), unless a cancel is latched. The source
                // stays open: this packet is lost and the next call reads
                // the next one.
                if self.cancel.is_cancelled() {
                    record_end(&self.end_reason, EndReason::Cancelled);
                    return Err(TransportError::ExplicitClose);
                }
                return Err(TransportError::Broken {
                    msg: format!("recv buf too small: {} < {}", buf.len(), payload.len()),
                    errno_code: None,
                    cause: BrokenCause::Unspecified,
                });
            }
            buf[..payload.len()].copy_from_slice(payload);
            return Ok(payload.len());
        }
    }
}

/// The error for a hard `recv` failure: the cancel when one is latched, else a
/// `Broken` carrying the OS error.
fn fatal_recv_error(e: &std::io::Error, cancelled: bool) -> TransportError {
    if cancelled {
        return TransportError::ExplicitClose;
    }
    TransportError::Broken {
        msg: format!("UDP recv failed: {e}"),
        errno_code: e.raw_os_error(),
        cause: BrokenCause::Unspecified,
    }
}

/// The reasons an RTP or RTSP receive stream can end with (see
/// `tst_core::transport::EndReason`'s table). Every recording site in this
/// crate goes through [`record_end`].
pub(crate) fn rtp_receiver_can_end_with(r: &EndReason) -> bool {
    matches!(
        r,
        EndReason::CleanTeardown
            | EndReason::SessionExpired
            | EndReason::KeepaliveFailed { .. }
            | EndReason::TransportFailed { .. }
            | EndReason::ProtocolError { .. }
            | EndReason::Redirected { .. }
            | EndReason::Cancelled
    )
}

/// Record why an RTP/RTSP receive stream ended (first writer wins).
///
/// A plain `rtp://` receiver reaches `Cancelled` (the cancel path) and,
/// at a hard receive error, `TransportFailed`; the other reasons come
/// from the RTSP client sharing its handle with the receiver.
pub(crate) fn record_end(h: &EndReasonHandle, r: EndReason) {
    debug_assert!(
        rtp_receiver_can_end_with(&r),
        "an RTP receiver cannot end with {r:?}"
    );
    h.record(r);
}

impl RecvTransport for RtpRecvTransport {
    /// Receive the next valid MP2T bundle from the RTP stream.
    ///
    /// # MP2T shape enforcement
    ///
    /// After stripping and validating the RTP header (V=2, PT=33), the payload
    /// is checked against RFC 2250 shape requirements before being returned:
    ///
    /// - Non-empty
    /// - `len % 188 == 0` — integral number of 188-byte TS packets
    /// - First byte is `0x47` — the TS sync byte of the leading packet
    ///
    /// Payloads that fail any of these checks are **silently dropped**
    /// (the `malformed_packets` counter in [`RtpStats`] is incremented, and the
    /// recv loop continues to the next datagram). The same check applies to the
    /// TCP-interleaved mpsc path.
    ///
    /// The demuxer's own resync logic remains defense-in-depth and is
    /// unchanged.
    ///
    /// # Blocking and the configured deadline
    ///
    /// Blocks indefinitely by default. With a persistent deadline
    /// configured via [`RtpRecvTransport::set_recv_timeout`], returns
    /// [`TransportError::Backpressure`] when no valid MP2T bundle
    /// arrives within the configured window — the transport stays
    /// alive and the next call starts a fresh deadline (the receive
    /// shells surface this as their `Backpressure`-kind error).
    ///
    /// # End of an RTSP interleaved session
    ///
    /// On a transport from an interleaved RTSP session the packets already
    /// queued are returned first; then the recorded reason decides (first
    /// writer wins). The server's orderly close, or a TEARDOWN the server
    /// accepted that `RtspClient::teardown`, `teardown_within` or `close`
    /// sent on a client whose cancel was not set (`CleanTeardown`), is
    /// [`TransportError::Closed`], which the receive shells report as end
    /// of stream. A cancel (`Cancelled`) is [`TransportError::ExplicitClose`]
    /// on that call and every later one: the owning `RtspClient` dropped
    /// (its `Drop` records it before its TEARDOWN), a TEARDOWN sent on a
    /// client whose cancel had fired (recorded before it is written), or
    /// `close` after a TEARDOWN refused or not answered; nothing the server
    /// does next changes it. After such an end the transport's own cancel
    /// handle reads cancelled and `socket_stats()` keeps answering. A
    /// session that had already ended for its own reason keeps it: any
    /// other end is [`TransportError::Broken`];
    /// [`RtpRecvTransport::end_reason`] names it. The reason is the
    /// session's: each of a client's sessions has its own, and what ends
    /// the session is read by every media's receiver, while a receiver's
    /// own close, drop or cancel is read by that receiver alone. A
    /// transport on a UDP session reads its own socket and is not ended by
    /// any of this; its `end_reason` reads the session's reason while it
    /// still receives. A fatal error on that socket is
    /// [`TransportError::Broken`] and records `TransportFailed` as this
    /// transport's reason (first writer wins); another media's receiver
    /// does not read it.
    fn recv_bytes(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        // checked_add mirrors `recv_timeout`'s saturation: a configured
        // timeout too large to represent as an `Instant` (e.g.
        // `Duration::MAX`) means "no deadline" rather than a panic on a
        // public input.
        let deadline = self
            .recv_timeout
            .and_then(|t| Instant::now().checked_add(t));
        self.recv_bytes_inner(buf, deadline)
    }

    fn max_payload(&self) -> usize {
        // Recv-side deliverable ceiling (see RecvTransport::max_payload
        // in tst-core): one whole RTP payload at the largest size any
        // legal source can deliver — RECV_SCRATCH_LEN (the 16-bit
        // UDP-datagram / interleaved-frame limit) minus the fixed RTP
        // header. Deliberately NOT derived from the URL's pkt_size:
        // that is the send-side budget, and conformant foreign senders
        // (gst/ffmpeg full-MTU 7×188 bundles) exceed it.
        RECV_SCRATCH_LEN - RTP_HEADER_LEN
    }

    fn is_alive(&self) -> bool {
        // Latches on cancel — see `RtpTransport::is_alive`.
        self.source.is_some() && !self.cancel.is_cancelled()
    }

    fn close(&mut self) {
        self.source = None;
        record_end(&self.end_reason, EndReason::Cancelled);
    }

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        Some(self.cancel.clone() as Arc<dyn TransportCancel + Send + Sync>)
    }

    fn socket_stats(&self) -> Option<SocketStats> {
        self.source.as_ref()?;
        #[allow(clippy::field_reassign_with_default)]
        // SocketStats is #[non_exhaustive] in tst-core, so the
        // default-and-assign pattern is the only way to construct one
        // from outside that crate.
        let mut s = SocketStats::default();
        s.bytes_received = self.bytes_received;
        s.packets_received = self.packets_received;
        // Project RTCP-derived fields when ingest has populated them.
        // Paths that ingest no RTCP (UDP, `from_packet_channel`) leave
        // these at 0.
        if let Ok(rtcp) = self.rtcp_stats.lock() {
            s.rtt_us = rtcp.rtt_us;
            s.packets_lost_send = rtcp.cumulative_lost_send as u64;
        }
        Some(s)
    }

    fn end_reason_handle(&self) -> Option<EndReasonHandle> {
        Some(RtpRecvTransport::end_reason_handle(self))
    }
}

impl Drop for RtpRecvTransport {
    fn drop(&mut self) {
        self.close();
    }
}

/// Returns `true` iff `payload` is a well-formed RFC 2250 MP2T bundle:
/// non-empty, an integral number of 188-byte TS packets, and the first
/// byte is the TS sync byte `0x47`.
///
/// Used by [`RtpRecvTransport::recv_bytes`] to gate payloads before they
/// reach the demuxer. A failed check ticks `malformed_packets`.
#[inline]
pub(crate) fn is_valid_mp2t_payload(payload: &[u8]) -> bool {
    !payload.is_empty() && payload.len().is_multiple_of(188) && payload[0] == 0x47
}

#[cfg(test)]
mod fatal_error_tests {
    use super::*;

    #[test]
    fn fatal_recv_error_prefers_the_cancel() {
        let e = std::io::Error::from_raw_os_error(9);
        assert!(matches!(
            fatal_recv_error(&e, true),
            TransportError::ExplicitClose
        ));
        assert!(matches!(
            fatal_recv_error(&e, false),
            TransportError::Broken {
                errno_code: Some(9),
                ..
            }
        ));
    }
}

#[cfg(test)]
mod mpsc_source_tests {
    use super::*;
    use bytes::Bytes;
    use std::sync::mpsc;

    /// Sets the cancel, then `end`s the channel, from another thread. The
    /// short pause lets `recv_raw` pass its entry check and park on the
    /// channel first, so the end is what wakes it; the cancel must win
    /// whichever way that goes.
    fn cancel_then(cancel: &Arc<RtpCancelHandle>, end: impl FnOnce() + Send + 'static) {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            cancel.cancel();
            end();
        });
    }

    #[test]
    fn an_interleaved_receiver_has_no_local_addr() {
        let (_tx, rx) = mpsc::channel::<Bytes>();
        let t = RtpRecvTransport::from_packet_channel(rx);
        assert_eq!(t.local_addr(), None);
        assert_eq!(t.stats_handle().stats(), RtpStats::default());
    }

    #[test]
    fn a_media_queue_end_under_a_latched_cancel_reports_the_cancel() {
        let (tx, rx) = mpsc::channel::<Bytes>();
        let source = Source::Mpsc(rx);
        let cancel = RtpCancelHandle::new();
        cancel_then(&cancel, move || drop(tx));
        let mut scratch = vec![0u8; RECV_SCRATCH_LEN];
        let r = source.recv_raw(&mut scratch, &cancel, None, None::<(SourcePins, &mut u64)>);
        assert!(matches!(r, Err(TransportError::ExplicitClose)), "got {r:?}");
    }

    #[test]
    fn an_oversize_frame_under_a_latched_cancel_reports_the_cancel() {
        let (tx, rx) = mpsc::channel::<Bytes>();
        let source = Source::Mpsc(rx);
        let cancel = RtpCancelHandle::new();
        cancel_then(&cancel, move || {
            let _ = tx.send(Bytes::from(vec![0u8; 64]));
        });
        let mut scratch = vec![0u8; 16];
        let r = source.recv_raw(&mut scratch, &cancel, None, None::<(SourcePins, &mut u64)>);
        assert!(matches!(r, Err(TransportError::ExplicitClose)), "got {r:?}");
    }

    /// A packet too big for the caller's buffer, arriving as the cancel
    /// lands, is reported as the cancel; with no cancel it stays `Broken`.
    #[test]
    fn a_too_small_buffer_under_a_latched_cancel_reports_the_cancel() {
        let mut pkt = vec![0u8; RTP_HEADER_LEN];
        RtpHeader::new(1, 0, 0xABCD).encode_into(&mut pkt);
        pkt.extend_from_slice(&[0x47; 188]);
        let pkt = Bytes::from(pkt);

        let (tx, rx) = mpsc::channel::<Bytes>();
        let mut t = RtpRecvTransport::from_packet_channel(rx);
        let sent = pkt.clone();
        cancel_then(&t.cancel, move || {
            let _ = tx.send(sent);
        });
        let r = t.recv_bytes(&mut [0u8; 100]);
        assert!(matches!(r, Err(TransportError::ExplicitClose)), "got {r:?}");
        assert!(matches!(t.end_reason(), Some(EndReason::Cancelled)));

        let (tx, rx) = mpsc::channel::<Bytes>();
        let mut t = RtpRecvTransport::from_packet_channel(rx);
        tx.send(pkt).unwrap();
        let r = t.recv_bytes(&mut [0u8; 100]);
        assert!(
            matches!(&r, Err(TransportError::Broken { msg, .. }) if msg.contains("too small")),
            "got {r:?}"
        );
    }

    /// A frame larger than the receive scratch is a hard receive error: the
    /// transport records `TransportFailed`, and dropping it keeps the record
    /// (its `close()` records `Cancelled` second, and the first writer wins).
    #[test]
    fn an_oversize_frame_records_transport_failed_and_drop_keeps_it() {
        let (tx, rx) = mpsc::channel::<Bytes>();
        let mut t = RtpRecvTransport::from_packet_channel(rx);
        let handle = t.end_reason_handle();
        tx.send(Bytes::from(vec![0u8; 70_000])).unwrap();
        let mut buf = vec![0u8; RECV_SCRATCH_LEN];
        let r = t.recv_bytes(&mut buf);
        assert!(
            matches!(&r, Err(TransportError::Broken { msg, .. }) if msg.contains("exceeds scratch buffer")),
            "got {r:?}"
        );
        assert!(
            matches!(handle.get(), Some(EndReason::TransportFailed { msg }) if msg.contains("exceeds scratch buffer")),
            "got {:?}",
            handle.get()
        );
        drop(t);
        assert!(
            matches!(handle.get(), Some(EndReason::TransportFailed { .. })),
            "the drop must not replace the failure, got {:?}",
            handle.get()
        );
    }

    /// The media queue's end with an empty slot (a later SETUP replaced the
    /// queue) records nothing in the slot it shares with the client: the
    /// client's thread records its own reason. It stays empty until the
    /// transport is closed, which records `Cancelled`.
    #[test]
    fn a_replaced_queue_records_nothing_in_the_clients_slot() {
        let (tx, rx) = mpsc::channel::<Bytes>();
        let mut t = RtpRecvTransport::from_packet_channel(rx);
        let clients_slot = EndReasonHandle::default();
        t.set_end_reason_slot(clients_slot.clone());
        drop(tx);
        let mut buf = vec![0u8; RECV_SCRATCH_LEN];
        let r = t.recv_bytes(&mut buf);
        assert!(
            matches!(&r, Err(TransportError::Broken { msg, .. }) if msg == MEDIA_QUEUE_CLOSED),
            "got {r:?}"
        );
        assert_eq!(clients_slot.get(), None);
        assert!(matches!(
            t.recv_bytes(&mut buf),
            Err(TransportError::Closed)
        ));
        assert_eq!(clients_slot.get(), None);
        RecvTransport::close(&mut t);
        assert_eq!(clients_slot.get(), Some(EndReason::Cancelled));
    }

    /// A packet of a refused SSRC that would not fit the caller's buffer is
    /// counted and dropped like any refused packet, never reported as a
    /// buffer too small: the latched sender's next packet is handed out.
    #[test]
    fn a_refused_senders_large_packet_is_counted_not_reported() {
        fn packet(ssrc: u32, seq: u16, ts_packets: usize) -> Bytes {
            let mut pkt = vec![0u8; RTP_HEADER_LEN];
            RtpHeader::new(seq, 0, ssrc).encode_into(&mut pkt);
            for _ in 0..ts_packets {
                pkt.extend_from_slice(&[0x47; 188]);
            }
            Bytes::from(pkt)
        }
        let (tx, rx) = mpsc::channel::<Bytes>();
        let mut t = RtpRecvTransport::from_interleaved(
            rx,
            Arc::new(Mutex::new(RtcpStats::default())),
            1,
            TakenSsrc::default(),
        );
        tx.send(packet(0xA, 1, 1)).unwrap();
        tx.send(packet(0xB, 1, 7)).unwrap();
        tx.send(packet(0xA, 2, 1)).unwrap();
        let mut buf = [0u8; 376];
        for call in 0..2 {
            let r = t.recv_timeout(&mut buf, Duration::from_secs(2));
            assert!(matches!(r, Ok(Some(188))), "call {call}: got {r:?}");
        }
        assert_eq!(t.rtp_stats().ssrc_rejected, 1);
        assert_eq!(t.rtp_stats().malformed_packets, 0);
    }

    /// With no cancel, a media queue end is still the sentinel the end-of-stream
    /// consumers match on, and an oversize frame is still `Broken`.
    #[test]
    fn without_a_cancel_the_media_queue_end_and_an_oversize_frame_stay_broken() {
        let cancel = RtpCancelHandle::new();
        let mut scratch = vec![0u8; 16];

        let (tx, rx) = mpsc::channel::<Bytes>();
        drop(tx);
        let r =
            Source::Mpsc(rx).recv_raw(&mut scratch, &cancel, None, None::<(SourcePins, &mut u64)>);
        assert!(
            matches!(&r, Err(TransportError::Broken { msg, errno_code: None, .. })
                if msg == MEDIA_QUEUE_CLOSED),
            "got {r:?}"
        );

        let (tx, rx) = mpsc::channel::<Bytes>();
        tx.send(Bytes::from(vec![0u8; 64])).unwrap();
        let r =
            Source::Mpsc(rx).recv_raw(&mut scratch, &cancel, None, None::<(SourcePins, &mut u64)>);
        assert!(
            matches!(&r, Err(TransportError::Broken { msg, errno_code: None, .. })
                if msg.contains("exceeds scratch buffer")),
            "got {r:?}"
        );
    }
}

#[cfg(test)]
mod ssrc_latch_tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    /// The first SSRC is kept while it sends; another is taken only once the
    /// kept one has been quiet for `SSRC_RELATCH_IDLE`, and then the old one
    /// is refused in its turn.
    #[test]
    fn the_latch_keeps_the_first_ssrc_until_it_goes_quiet() {
        let t0 = Instant::now();
        let mut latch = SsrcLatch::default();
        assert!(latch.admit(0xA, at(t0, 0)));
        assert!(!latch.admit(0xB, at(t0, 10)));
        assert!(latch.admit(0xA, at(t0, 900)));
        assert!(!latch.admit(0xB, at(t0, 1800)), "A was seen 900 ms ago");
        assert!(latch.admit(0xB, at(t0, 1901)), "A has been quiet 1 001 ms");
        assert!(!latch.admit(0xA, at(t0, 1902)));

        // The boundary: exactly `SSRC_RELATCH_IDLE` of quiet is enough.
        let mut latch = SsrcLatch::default();
        assert!(latch.admit(0xA, at(t0, 0)));
        assert!(!latch.admit(0xB, at(t0, 999)));
        assert!(latch.admit(0xB, at(t0, 1000)), "A has been quiet 1 000 ms");
    }

    /// One switch per PLAY: at a new play count the latch keeps the SSRC it
    /// holds and arms one switch for the first `SSRC_RELATCH_IDLE` of
    /// reading time; the held SSRC is still admitted (packets queued before
    /// the PLAY), the first packet of another SSRC takes the latch at once
    /// and uses the switch up, and the one-second rule holds after it.
    #[test]
    fn a_new_play_arms_one_switch() {
        let t0 = Instant::now();
        let mut latch = SsrcLatch::default();
        // No SSRC held: nothing to switch from, the first packet takes it.
        latch.note_play_generation(1, at(t0, 0));
        assert!(latch.admit(0xA, at(t0, 0)));
        assert!(!latch.admit(0xB, at(t0, 10)), "no PLAY since A was taken");

        latch.note_play_generation(2, at(t0, 100));
        assert!(
            latch.admit(0xA, at(t0, 110)),
            "the held source is still admitted"
        );
        assert!(
            latch.admit(0xB, at(t0, 120)),
            "a new source takes the latch at once"
        );
        assert!(!latch.admit(0xA, at(t0, 130)), "the switch is used up");
        assert!(
            !latch.admit(0xC, at(t0, 140)),
            "a third source waits for B's quiet second"
        );
        assert!(latch.admit(0xC, at(t0, 1120)), "B has been quiet 1 000 ms");

        // A switch unused for its second of reading time expires.
        latch.note_play_generation(3, at(t0, 2000));
        assert!(latch.admit(0xC, at(t0, 2500)));
        assert!(
            !latch.admit(0xD, at(t0, 3000)),
            "the switch expired; C was seen 500 ms ago"
        );
        assert!(latch.admit(0xD, at(t0, 3500)), "C has been quiet 1 000 ms");

        // A pause between two receive calls is not reading time for the
        // switch either.
        latch.note_play_generation(4, at(t0, 4000));
        latch.left(at(t0, 4000));
        latch.resumed(at(t0, 6000));
        assert!(
            latch.admit(0xE, at(t0, 6100)),
            "the switch is 100 ms of reading time old"
        );
    }

    /// The time between two receive calls is not quiet time: a receiver
    /// that did not read for 1.3 s still refuses B and keeps A, and B is
    /// taken only after A's quiet second has passed inside receive calls.
    #[test]
    fn a_reading_pause_is_not_quiet() {
        let t0 = Instant::now();
        let mut latch = SsrcLatch::default();
        latch.resumed(at(t0, 0));
        assert!(latch.admit(0xA, at(t0, 0)));
        latch.left(at(t0, 0));
        latch.resumed(at(t0, 1300));
        assert!(
            !latch.admit(0xB, at(t0, 1300)),
            "the pause is not quiet time"
        );
        assert!(latch.admit(0xA, at(t0, 1301)));
        assert!(
            latch.admit(0xB, at(t0, 2400)),
            "A has been quiet 1 099 ms of reading time"
        );
    }
}
