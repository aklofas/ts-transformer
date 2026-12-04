//! [`H264Receiver`] — blocking I/O shell for the RFC 6184 H.264 depacketizer.
//!
//! Wraps a UDP socket or mpsc channel (TCP-interleaved bridge), polls
//! `Source::recv_raw` with cancel-poll cadence, decodes the RTP header,
//! filters by payload type, and feeds each packet into
//! [`H264Depacketizer`], surfacing reassembled [`H264Au`]s via
//! [`H264Receiver::recv_au`].
//!
//! # URL form
//!
//! ```text
//! rtp://127.0.0.1:0?pt=96
//! ```
//!
//! `?pt=` is **required** (range 1..=127, 33 rejected — use the MP2T
//! receiver for MPEG-TS). The MP2T constructors (`RtpTransport::connect*`
//! / `RtpRecvTransport::listen*`) conversely reject URLs carrying `?pt=`.
//!
//! A multicast host (`rtp://239.1.2.3:5004?pt=96`) joins the group, on the
//! interface `?iface=` names (an IPv4 address), as the MP2T receiver does,
//! and several receivers share the group's port. An IPv4 group's receiver
//! binds the group's address, so off Windows it takes neither unicast sent
//! to its port nor another group's traffic on it. An IPv6 group's receiver
//! binds the wildcard and takes unicast sent to its port (and, outside
//! Linux, another group's traffic on it); on Windows every multicast
//! receiver binds the wildcard and takes both.
//!
//! # Blocking / threading model
//!
//! [`H264Receiver::recv_au`] blocks the calling thread. Callers that need
//! concurrent mux/demux should run the receiver on a dedicated thread and
//! channel AUs out. A single thread must own the receiver — concurrent
//! calls to `recv_au` are not supported.
//!
//! # RTCP
//!
//! A receiver of its own ([`H264Receiver::listen`]) binds no RTCP socket
//! and sends or reads no RTCP. On an RTSP session over UDP the client's
//! thread reads the session's RTCP socket and sends receiver reports about
//! the packets this receiver feeds to the depacketizer; the receiver
//! itself reports no RTCP statistics.
//!
//! # EOS contract
//!
//! `recv_au` always drains already-assembled AUs before its terminal value:
//!
//! 1. Any queued complete AUs are returned first via `Ok(Some(au))`. Then
//!    the depacketizer is flushed once, which may yield one final AU (the
//!    open one, if it completes cleanly).
//! 2. On a cancel (the [cancel handle](H264Receiver::cancel_handle)
//!    fired), the terminal value is `Err(TransportError::ExplicitClose)`,
//!    returned on every later call. After the receiver's own `close()` it
//!    is the same, without the flush: `close()` discards an open AU.
//! 3. When the media queue of an RTSP interleaved session closes, the
//!    recorded reason decides (first writer wins). `Cancelled` (the owning
//!    `RtspClient` was dropped without an accepted TEARDOWN; a TEARDOWN was
//!    sent by `teardown` or `close` on a client whose cancel had fired,
//!    whatever the server then did; or `close` stopped the client after a
//!    TEARDOWN refused or not answered) ends the receiver as a cancel: the
//!    flush, then `Err(TransportError::ExplicitClose)` on every later call.
//!    `CleanTeardown` (the server accepted the TEARDOWN `teardown` or
//!    `close` sent on a client whose cancel was not set, or closed the
//!    connection in order) gives `Ok(None)`, returned on every later call
//!    until a cancel. Any other end is a failure, as on the MPEG-TS
//!    transport: the control connection failed, a keepalive was answered
//!    `454` before the queue closed, or a later SETUP replaced the queue
//!    (no reason recorded). The flush, then `Err(TransportError::Broken {..})`
//!    once, then `Err(TransportError::Closed)` on every later call until a
//!    cancel; [`H264Receiver::end_reason`] names the failure. The reason is
//!    the session's, and each of a client's sessions has its own; another
//!    media's receiver closing or dropping is not this one's end. A receiver
//!    on a UDP session reads its own socket and is not ended by any of this;
//!    its `end_reason` reads the session's reason.
//!
//! Any other hard I/O error surfaces as `Err(TransportError::Broken {..})`
//! once, then `Err(TransportError::Closed)`; it records `TransportFailed` as
//! the end reason (its own: another media's receiver does not read it).

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tst_core::cancel::CANCEL_POLL_INTERVAL;
use tst_core::net::udp_socket::{bind_udp_socket_multicast_group, set_socket_buffers};
use tst_core::transport::{BrokenCause, SocketStats, TransportError};

use crate::cancel::RtpCancelHandle;
use crate::h264::depacketizer::{H264Au, H264Depacketizer, H264DepayConfig, H264DepayStats};
use crate::packet::RtpHeader;
use crate::rtcp::reception::Reception;
use crate::transport::{
    MEDIA_QUEUE_CLOSED, RECV_SCRATCH_LEN, RtpConnectError, RtpStats, Source, udp_err_to_connect,
};
use crate::transport::{SourcePins, TakenSsrc, record_end};
use crate::url::RtpUrl;
use tst_core::transport::{EndReason, EndReasonHandle};

/// Blocking H.264-over-RTP receive shell.
///
/// # Constructing
///
/// - [`Self::listen`] — parse `rtp://host:port?pt=N`, bind, and return a
///   ready receiver. `?pt=` is required; value 33 is rejected.
/// - [`Self::listen_with`] — same, but from an already-parsed [`RtpUrl`].
/// - `from_udp_socket_with` (`pub(crate)`) — wrap an already-bound socket;
///   used by the RTSP session bridge.
/// - `from_mpsc` (`pub(crate)`) — wrap a TCP-interleaved mpsc channel;
///   used by the RTSP session bridge.
///
/// # recv_au loop contract
///
/// 1. Drain `depay.next_au()` first — the depacketizer may have queued
///    AUs from a prior `feed` call.
/// 2. If the cancel flag is set: record `Cancelled`; unless the EOS flag
///    is already set, set it, flush the depacketizer and return the
///    flushed AU if there is one; otherwise return `Err(ExplicitClose)`.
///    Else, if the EOS flag is set, return `Ok(None)`; else, if a failure
///    is pending, return it.
/// 3. Call `source.recv_raw(scratch, cancel, deadline)` (with no source
///    left, return `Err(Closed)`):
///    - `Ok(n)` — tick counters, decode RTP header (malformed → tick +
///      continue), check payload type (wrong PT → tick + continue), drop
///      everything before an RTSP session's first PLAY (tick
///      `ssrc_rejected` + continue), check the SSRC an RTSP session's
///      SETUP reply named, if any (another → tick `ssrc_rejected` +
///      continue), feed depacketizer, go to step 1.
///    - `Err(ExplicitClose)` — a cancel fired mid-recv (also a source end
///      or failure with the cancel latched): go to step 1.
///    - `Err(Broken)` carrying the `MEDIA_QUEUE_CLOSED` sentinel
///      (`pub(crate)` const in `transport.rs`) — the media queue closed and
///      the recorded reason decides: `Cancelled` (recorded by the owning
///      `RtspClient`'s `Drop`, by a TEARDOWN on a cancelled client, or by
///      its thread when stopped) latches the cancel and goes to step 1;
///      `CleanTeardown` sets EOS, flushes the depacketizer and returns the
///      flushed AU if any, else `Ok(None)`; any other reason, or none,
///      clears the source and flushes: the flushed AU is returned and the
///      `Broken` is left pending for the next call, or with no AU the
///      `Broken` is returned now.
///    - `Err(Broken)` otherwise — record `TransportFailed`, clear source,
///      propagate.
///
/// # Stats
///
/// Three complementary views, mirroring `RtpRecvTransport`'s split:
///
/// - [`Self::socket_stats`] — **throughput**: wire-level
///   `bytes_received` / `packets_received`, counted before RTP-header or
///   PT validation.
/// - [`Self::rtp_stats`] — **protocol anomalies**: the malformed-packet
///   counter (bad RTP header, or PT mismatch against the configured
///   `?pt=`), the datagrams the source pin dropped and the packets of
///   another SSRC than the one an RTSP session's SETUP reply named.
/// - [`Self::depay_stats`] — **RFC 6184 depacketizer internals**: AU
///   counts, sequence gaps, parameter-set updates.
///
/// # RTCP
///
/// A receiver of its own binds no RTCP socket. On an RTSP session over
/// UDP the client's thread reads the session's RTCP and sends receiver
/// reports about the packets this receiver feeds to the depacketizer.
///
/// # Send
///
/// This type is `Send`: moving it to a dedicated receive/watchdog thread
/// is a supported, documented use — a regression here is a breaking
/// change.
pub struct H264Receiver {
    source: Option<Source>,
    scratch: Vec<u8>,
    cancel: Arc<RtpCancelHandle>,
    depay: H264Depacketizer,
    pt: u8,
    bytes_received: u64,
    packets_received: u64,
    malformed_packets: u64,
    /// The addresses datagrams are taken from (`?source=`, or an RTSP
    /// session's); `None` keeps the receive loop on plain `recv`.
    source_pin: Option<SourcePins>,
    /// Datagrams dropped because their peer IP did not match `source_pin`.
    source_rejected: u64,
    /// The one SSRC taken (an RTSP session's SETUP reply named it); `None`
    /// takes every SSRC.
    only_ssrc: Option<u32>,
    /// The owning RTSP client's PLAY count and its value at the session's
    /// SETUP: while it has not moved (an RTSP session over UDP the client
    /// has not played), every packet is dropped. `None` once it has, and
    /// for a receiver of no such session.
    before_play: Option<(Arc<AtomicU64>, u64)>,
    /// Packets dropped because they were of another SSRC than `only_ssrc`,
    /// or came before the session's first PLAY.
    ssrc_rejected: u64,
    local_addr: Option<SocketAddr>,
    eos: bool,
    /// The failure of a closed media queue, held while the AU the flush
    /// completed is handed out; the next call returns it.
    pending_failure: Option<TransportError>,
    /// Persistent deadline for [`Self::recv_au`], set via
    /// [`Self::set_recv_timeout`]. `None` (the default) blocks
    /// indefinitely. [`Self::recv_au_timeout`] ignores this field — its
    /// explicit argument always wins for that call.
    recv_timeout: Option<Duration>,
    /// Structured record of why the session ended — see
    /// `RtpRecvTransport::end_reason`'s doc for the same split between
    /// an RTSP session's slot (set via [`Self::set_end_reason_slot`]) and a
    /// fresh slot for a plain `rtp://` receiver, written only by
    /// [`Self::close`] / an explicit [`Self::cancel_handle`] fire and by a
    /// hard receive error (`TransportFailed`).
    end_reason: EndReasonHandle,
    /// The reception statistics of the packets fed to the depacketizer,
    /// which the RTSP client's thread sends receiver reports from; `None`
    /// but on an RTSP session over UDP ([`Self::set_reception`]).
    reception: Option<Reception>,
    /// Where the source `reception` is about is published, for the RTSP
    /// client's thread: its sender-report anchor follows it.
    taken: Option<TakenSsrc>,
}

impl H264Receiver {
    /// Bind to `url`'s host:port and return a ready receiver.
    ///
    /// `url` must carry `?pt=N` (1..=127, 33 rejected). The default
    /// [`H264DepayConfig`] is constructed from the URL's `pt` value.
    ///
    /// # Errors
    ///
    /// Returns [`RtpConnectError::MissingPayloadTypeParam`] when `?pt=` is
    /// absent, [`RtpConnectError::Url`] on parse failure (including a `?pt=`
    /// outside 1..=127 or equal to 33, and a receive-side `?pkt_size=` or
    /// `?sndbuf=`),
    /// [`RtpConnectError::HostNotLiteral`] when the host is not a literal IP,
    /// [`RtpConnectError::IfaceUnsupported`] when a multicast host's
    /// `?iface=` is not an IPv4 address (or is given for an IPv6 group),
    /// or [`RtpConnectError::Io`] on a bind or join failure.
    pub fn listen(url: &str) -> Result<Self, RtpConnectError> {
        let parsed = RtpUrl::parse(url).map_err(RtpConnectError::Url)?;
        Self::listen_with(&parsed, H264DepayConfig::default())
    }

    /// Bind using an already-parsed URL with an explicit depacketizer
    /// config. `url.pt` must be `Some(_)`.
    ///
    /// # Errors
    ///
    /// Returns [`RtpConnectError::MissingPayloadTypeParam`] when `url.pt` is
    /// `None`, [`RtpConnectError::Url`] when `url.pkt_size` or `url.sndbuf` is
    /// set (send-side knobs), [`RtpConnectError::HostNotLiteral`] when the host
    /// is not a literal IP, [`RtpConnectError::IfaceUnsupported`] when a
    /// multicast host's `url.iface` is not an IPv4 address (or is given for
    /// an IPv6 group), or [`RtpConnectError::Io`] on a bind or join failure.
    ///
    /// `url.rcvbuf` sizes the socket's `SO_RCVBUF`; `url.source` pins the
    /// accepted peer IP (mismatches are counted in
    /// [`RtpStats::source_rejected`]).
    pub fn listen_with(url: &RtpUrl, mut config: H264DepayConfig) -> Result<Self, RtpConnectError> {
        if url.pkt_size.is_some() {
            return Err(RtpConnectError::Url(crate::url::RtpUrlError::RecvPktSize));
        }
        if url.sndbuf.is_some() {
            return Err(RtpConnectError::Url(crate::url::RtpUrlError::RecvSndbuf));
        }
        let pt = url.pt.ok_or(RtpConnectError::MissingPayloadTypeParam)?;
        config.payload_type = pt;
        let ip: std::net::IpAddr = url.host.parse().map_err(|e: std::net::AddrParseError| {
            RtpConnectError::HostNotLiteral {
                host: "<redacted>".to_string(),
                detail: e.to_string(),
            }
        })?;
        // A multicast receiver binds its IPv4 group (the wildcard for an IPv6
        // group, and on Windows) and joins it on `iface`, as the MPEG-TS
        // receiver does.
        let sock = if ip.is_multicast() {
            bind_udp_socket_multicast_group(ip, url.port, url.iface.as_deref())
                .map_err(udp_err_to_connect)?
        } else {
            UdpSocket::bind(SocketAddr::new(ip, url.port)).map_err(RtpConnectError::Io)?
        };
        set_socket_buffers(&sock, url.rcvbuf, None).map_err(RtpConnectError::Io)?;
        let mut receiver = Self::from_udp_socket_with(sock, config)?;
        receiver.set_recv_timeout(url.recv_timeout);
        receiver.source_pin = url.source.map(SourcePins::one);
        Ok(receiver)
    }

    /// Wrap an already-bound socket. Sets the cancel-poll read timeout to
    /// match the rest of the recv-side machinery.
    ///
    /// Used by the RTSP session bridge.
    pub(crate) fn from_udp_socket_with(
        sock: UdpSocket,
        config: H264DepayConfig,
    ) -> Result<Self, RtpConnectError> {
        sock.set_read_timeout(Some(CANCEL_POLL_INTERVAL))
            .map_err(RtpConnectError::Io)?;
        let local_addr = sock.local_addr().ok();
        let pt = config.payload_type;
        Ok(Self {
            source: Some(Source::Udp(sock)),
            scratch: vec![0u8; RECV_SCRATCH_LEN],
            cancel: RtpCancelHandle::new(),
            depay: H264Depacketizer::new(config),
            pt,
            bytes_received: 0,
            packets_received: 0,
            malformed_packets: 0,
            source_pin: None,
            source_rejected: 0,
            only_ssrc: None,
            before_play: None,
            ssrc_rejected: 0,
            local_addr,
            eos: false,
            pending_failure: None,
            recv_timeout: None,
            end_reason: EndReasonHandle::default(),
            reception: None,
            taken: None,
        })
    }

    /// Wrap an mpsc channel fed by the RTSP client's thread on a
    /// TCP-interleaved session. That thread counts the session's RTCP
    /// channel itself; no RTCP processing is done on the H.264 path (a
    /// recorded deferral; see `docs/project/deferred-features.md`).
    ///
    /// Used by the RTSP session bridge.
    pub(crate) fn from_mpsc(
        rx: std::sync::mpsc::Receiver<bytes::Bytes>,
        config: H264DepayConfig,
    ) -> Self {
        let pt = config.payload_type;
        Self {
            source: Some(Source::Mpsc(rx)),
            scratch: vec![0u8; RECV_SCRATCH_LEN],
            cancel: RtpCancelHandle::new(),
            depay: H264Depacketizer::new(config),
            pt,
            bytes_received: 0,
            packets_received: 0,
            malformed_packets: 0,
            source_pin: None,
            source_rejected: 0,
            only_ssrc: None,
            before_play: None,
            ssrc_rejected: 0,
            local_addr: None,
            eos: false,
            pending_failure: None,
            recv_timeout: None,
            end_reason: EndReasonHandle::default(),
            reception: None,
            taken: None,
        }
    }

    /// Receive the next reassembled H.264 Access Unit.
    ///
    /// Returns `Ok(Some(au))` when a complete AU is available,
    /// `Err(TransportError::ExplicitClose)` once cancelled or closed, once
    /// the owning `RtspClient` was dropped without an accepted TEARDOWN, or
    /// after a TEARDOWN sent on a client whose cancel had fired (after the
    /// drain described in the
    /// [EOS contract](crate::h264::receiver#eos-contract)), `Ok(None)` at
    /// end of stream (the server ended the session in order, or accepted
    /// the TEARDOWN `teardown` or `close` sent on a client whose cancel was
    /// not set), and `Err(TransportError::Broken {..})` once when the
    /// session failed (a failed control connection, a session that had
    /// already ended for another reason, which [`Self::end_reason`] names)
    /// or on a hard I/O error, then `Err(TransportError::Closed)`. The
    /// session's end reaches this receiver on a TCP-interleaved session
    /// only: on a UDP session it reads its own socket, and
    /// [`Self::end_reason`] names the session's end while it waits.
    ///
    /// Blocks the calling thread. See the [struct-level doc](Self) for the
    /// full loop contract. Honors a persistent deadline configured via
    /// [`Self::set_recv_timeout`] — see that method for the full contract.
    pub fn recv_au(&mut self) -> Result<Option<H264Au>, TransportError> {
        // checked_add mirrors `RtpRecvTransport::recv_bytes`'s saturation:
        // a configured timeout too large to represent as an `Instant`
        // (e.g. `Duration::MAX`) means "no deadline" rather than a panic
        // on a public input.
        let deadline = self
            .recv_timeout
            .and_then(|t| Instant::now().checked_add(t));
        self.recv_au_inner(deadline)
    }

    /// Configure a persistent receive deadline for [`Self::recv_au`].
    ///
    /// With `Some(timeout)`, a `recv_au` call that assembles no complete
    /// AU within `timeout` returns [`TransportError::Backpressure`]; the
    /// session stays valid — no eos latch, no depacketizer flush, exactly
    /// as [`Self::recv_au_timeout`]'s expiry behaves — and the next call
    /// starts a fresh deadline. This is the configured-knob mirror of
    /// [`Self::recv_au_timeout`]'s one-shot deadline, aligned with
    /// `RtpRecvTransport::set_recv_timeout`: it makes a deadline-driven
    /// stall watchdog possible with no cancel thread — a stalled-but-
    /// healthy session (peer stops sending; no error, no EOS) hands
    /// control back to the caller every `timeout`.
    ///
    /// `None` (the default) restores the indefinite-block behavior.
    ///
    /// Deadline granularity is the internal cancel-poll interval
    /// (~100 ms). A `timeout` too large to represent as a deadline (e.g.
    /// `Duration::MAX`) saturates to "no deadline". [`Self::recv_au_timeout`]
    /// ignores this setting — its explicit argument always wins for that
    /// call.
    pub fn set_recv_timeout(&mut self, timeout: Option<Duration>) {
        self.recv_timeout = timeout;
    }

    /// The recorded [`EndReason`], or `None` if the session hasn't
    /// ended yet (or ended through a path that records no reason —
    /// see the field doc on `end_reason` for the plain-`rtp://` case).
    pub fn end_reason(&self) -> Option<EndReason> {
        self.end_reason.get()
    }

    /// Replace this receiver's end-reason slot with `slot`. Used by
    /// [`crate::rtsp::client::session::RtspSession::into_h264_receiver`]
    /// to swap in this media's slot in its session's life — mirrors
    /// `RtpRecvTransport::set_end_reason_slot`.
    pub(crate) fn set_end_reason_slot(&mut self, slot: EndReasonHandle) {
        self.end_reason = slot;
    }

    /// Take datagrams only from `pins`, or from any sender with `None`.
    /// Used by
    /// [`crate::rtsp::client::session::RtspSession::into_h264_receiver`].
    pub(crate) fn set_source_pin(&mut self, pins: Option<SourcePins>) {
        self.source_pin = pins;
    }

    /// Take only packets of `ssrc` (the one an RTSP session's SETUP reply
    /// named), or of every SSRC with `None`; the others are counted in
    /// [`RtpStats::ssrc_rejected`]. Used by
    /// [`crate::rtsp::client::session::RtspSession::into_h264_receiver`].
    pub(crate) fn take_only_ssrc(&mut self, ssrc: Option<u32>) {
        self.only_ssrc = ssrc;
    }

    /// Take nothing while the owning RTSP client's PLAY count `plays` is
    /// still `start` (its value at the session's SETUP: the session has not
    /// been played); those packets are counted in
    /// [`RtpStats::ssrc_rejected`]. Used by
    /// [`crate::rtsp::client::session::RtspSession::into_h264_receiver`].
    pub(crate) fn take_media_after_play(&mut self, plays: Arc<AtomicU64>, start: u64) {
        self.before_play = Some((plays, start));
    }

    /// Count each packet fed to the depacketizer into `reception`, which
    /// the RTSP client's thread makes the session's receiver reports from,
    /// and publish the source the statistics are about into `taken`, which
    /// that thread's sender-report anchor follows (RFC 3550 section 6.4.1:
    /// a report's LSR and DLSR are about the reported source's last sender
    /// report).
    /// Used by
    /// [`crate::rtsp::client::session::RtspSession::into_h264_receiver`]
    /// on a UDP session.
    pub(crate) fn set_reception(&mut self, reception: Reception, taken: TakenSsrc) {
        self.reception = Some(reception);
        self.taken = Some(taken);
    }

    /// [`Self::recv_au`] with a deadline. Returns
    /// `Err(TransportError::Backpressure)` if no complete AU arrives within
    /// `timeout` — the session stays valid, call again to keep waiting.
    /// Deadline granularity is the internal cancel-poll interval (~100 ms).
    /// Never panics on extreme inputs: a `timeout` too large to represent
    /// as an [`Instant`] (e.g. [`Duration::MAX`]) behaves as "no deadline";
    /// `Duration::ZERO` expires at the first poll.
    /// This is the intended primitive for stall watchdogs (a healthy RTSP
    /// session whose server stops sending produces no error and no EOS —
    /// without a deadline the caller blocks forever).
    pub fn recv_au_timeout(&mut self, timeout: Duration) -> Result<Option<H264Au>, TransportError> {
        // checked_add: a timeout too large to represent as an `Instant`
        // (e.g. `Duration::MAX`) saturates to "no deadline" — semantically
        // indistinguishable from a bound that outlives the process — rather
        // than panicking on a public input.
        self.recv_au_inner(Instant::now().checked_add(timeout))
    }

    fn recv_au_inner(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<Option<H264Au>, TransportError> {
        loop {
            // ── Step 1: drain the depacketizer's ready queue ──────────────
            if let Some(au) = self.depay.next_au() {
                return Ok(Some(au));
            }

            // ── Step 2: cancel, then EOS ──────────────────────────────────
            // The sticky cancel flag is the latch: once it is set every call
            // ends with the cancel, after the queued AUs above and one flush
            // (skipped when `eos` is already set: `close()` does not flush
            // and a peer end already did).
            if self.cancel.is_cancelled() {
                record_end(&self.end_reason, EndReason::Cancelled);
                if !self.eos {
                    self.eos = true;
                    if let Some(au) = self.depay.flush() {
                        return Ok(Some(au));
                    }
                }
                return Err(TransportError::ExplicitClose);
            }
            if self.eos {
                return Ok(None);
            }
            if let Some(e) = self.pending_failure.take() {
                return Err(e);
            }

            // ── Step 3: recv_raw ──────────────────────────────────────────
            let source = match self.source.as_ref() {
                Some(s) => s,
                None => return Err(TransportError::Closed),
            };
            let raw_result = source.recv_raw(
                &mut self.scratch,
                &self.cancel,
                deadline,
                self.source_pin
                    .map(|pins| (pins, &mut self.source_rejected)),
            );
            let n = match raw_result {
                Ok(n) => n,
                // A cancel fired mid-recv: step 2 drains and answers it.
                Err(TransportError::ExplicitClose) => continue,
                Err(TransportError::Broken { ref msg, .. }) if msg == MEDIA_QUEUE_CLOSED => {
                    match self.end_reason.get() {
                        Some(EndReason::Cancelled) => {
                            // `Cancelled` was recorded before the queue
                            // closed: by the owning `RtspClient`'s `Drop`,
                            // by a TEARDOWN on a cancelled client, or by its
                            // thread when stopped. Latch it as this
                            // receiver's cancel so step 2 answers: the
                            // flush, then `ExplicitClose` on every later call.
                            self.cancel.cancel();
                            continue;
                        }
                        Some(EndReason::CleanTeardown) => {
                            // The server ended the session in order.
                            self.eos = true;
                            return Ok(self.depay.flush());
                        }
                        _ => {
                            // Any other reason, or none (a later SETUP
                            // replaced the queue), is a failure: the open AU
                            // first, then the failure once, then `Closed`.
                            // The client's thread records its own reason, so
                            // nothing is recorded here.
                            self.source = None;
                            let failure = TransportError::Broken {
                                msg: MEDIA_QUEUE_CLOSED.to_string(),
                                errno_code: None,
                                cause: BrokenCause::Unspecified,
                            };
                            return match self.depay.flush() {
                                Some(au) => {
                                    self.pending_failure = Some(failure);
                                    Ok(Some(au))
                                }
                                None => Err(failure),
                            };
                        }
                    }
                }
                Err(e @ TransportError::Broken { .. }) => {
                    if let TransportError::Broken { msg, .. } = &e {
                        record_end(
                            &self.end_reason,
                            EndReason::TransportFailed { msg: msg.clone() },
                        );
                    }
                    self.source = None;
                    return Err(e);
                }
                Err(e @ TransportError::Backpressure { .. }) => {
                    // Deadline elapsed with no complete AU. Session stays
                    // valid — no eos, no depacketizer flush — so the caller
                    // can call recv_au_timeout again to keep waiting.
                    return Err(e);
                }
                Err(e) => return Err(e),
            };

            // ── Count at wire-level, before validation ────────────────────
            self.bytes_received = self.bytes_received.saturating_add(n as u64);
            self.packets_received = self.packets_received.saturating_add(1);

            // ── Decode RTP header ─────────────────────────────────────────
            let parsed = match RtpHeader::decode(&self.scratch[..n]) {
                Ok(p) => p,
                Err(_) => {
                    self.malformed_packets = self.malformed_packets.saturating_add(1);
                    continue;
                }
            };

            // ── PT filter ────────────────────────────────────────────────
            if parsed.header.payload_type != self.pt {
                self.malformed_packets = self.malformed_packets.saturating_add(1);
                continue;
            }

            // ── Nothing before an RTSP session's first PLAY ──────────────
            match self
                .before_play
                .as_ref()
                .map(|(plays, start)| plays.load(Ordering::Acquire) == *start)
            {
                Some(true) => {
                    self.ssrc_rejected = self.ssrc_rejected.saturating_add(1);
                    continue;
                }
                Some(false) => self.before_play = None,
                None => {}
            }

            // ── SSRC filter (an RTSP session's named SSRC) ───────────────
            if self
                .only_ssrc
                .is_some_and(|ssrc| ssrc != parsed.header.ssrc)
            {
                self.ssrc_rejected = self.ssrc_rejected.saturating_add(1);
                continue;
            }

            // ── Reception statistics (RFC 3550 A.1, A.8) ─────────────────
            if let Some(reception) = self.reception.as_mut() {
                let h = &parsed.header;
                if reception.on_packet(h.ssrc, h.seq, h.timestamp, Instant::now())
                    && let Some(taken) = &self.taken
                {
                    taken.publish(h.ssrc);
                }
            }

            // ── Feed depacketizer ─────────────────────────────────────────
            let payload = &self.scratch[parsed.payload_offset..parsed.payload_end];
            self.depay.feed(&parsed.header, payload);
            // Go back to step 1 to drain next_au.
        }
    }

    /// Statistics from the RFC 6184 depacketizer (AU counts, seq gaps,
    /// parameter-set updates, etc.).
    pub fn depay_stats(&self) -> H264DepayStats {
        self.depay.stats()
    }

    /// RTP-protocol-level statistics (malformed packet counter).
    /// `ssrc_rejected` counts, on an RTSP session over UDP pinned to its
    /// media source, the packets that came before the client's first PLAY
    /// (none is taken then) and those of another SSRC than the one its
    /// SETUP reply's `ssrc=` named (that SSRC alone is taken); otherwise it
    /// is 0: this receiver takes every SSRC, and its depacketizer treats a
    /// new SSRC as a restart.
    pub fn rtp_stats(&self) -> RtpStats {
        RtpStats {
            malformed_packets: self.malformed_packets,
            source_rejected: self.source_rejected,
            ssrc_rejected: self.ssrc_rejected,
        }
    }

    /// Throughput counters projected into [`SocketStats`], mirroring
    /// `RtpRecvTransport::socket_stats`'s field mapping:
    ///
    /// | [`SocketStats`] field | Source |
    /// |---|---|
    /// | `bytes_received` / `packets_received` | Local counters; incremented on every received datagram/chunk before RTP-header or PT validation. Malformed-but-received packets are counted here; their drops are separately tracked in [`RtpStats::malformed_packets`] via [`Self::rtp_stats`]. |
    /// | `rtt_us` / `packets_lost_send` | Always 0 — RTCP is not implemented on this path (see the struct-level RTCP section). |
    /// | `bytes_sent` / `packets_sent` | 0 (this is the receive half) |
    /// | All other fields | 0 |
    pub fn socket_stats(&self) -> SocketStats {
        #[allow(clippy::field_reassign_with_default)]
        // SocketStats is non_exhaustive in tst-core, so the
        // default-and-assign pattern is the only way to construct one
        // from outside that crate. (Spelled without the attribute
        // syntax to keep the CI non_exhaustive line-grep honest.)
        let mut s = SocketStats::default();
        s.bytes_received = self.bytes_received;
        s.packets_received = self.packets_received;
        s
    }

    /// The local address the UDP socket is bound to, or `None` for the
    /// mpsc (TCP-interleaved) path.
    ///
    /// Tests use this to discover the ephemeral port assigned by the kernel
    /// when `port=0` was specified in the URL.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// Return a clone of the cancel handle. Setting the flag causes
    /// [`recv_au`](Self::recv_au) to stop blocking on I/O; it will not
    /// initiate any new reads. Already-assembled AUs and any AU produced
    /// by the flush are still returned before the terminal
    /// `Err(TransportError::ExplicitClose)` — see the
    /// [EOS contract](crate::h264::receiver#eos-contract).
    ///
    /// The returned value is an `Arc<RtpCancelHandle>`-compatible clone —
    /// callers hold a shared reference and set it from any thread.
    pub fn cancel_handle(&self) -> Arc<RtpCancelHandle> {
        self.cancel.clone()
    }

    /// Cancel any in-progress [`recv_au`](Self::recv_au) and drop the
    /// underlying source. Idempotent. Does not flush: later calls return
    /// any queued complete AUs, then `Err(TransportError::ExplicitClose)`.
    pub fn close(&mut self) {
        self.cancel.cancel();
        self.source = None;
        self.eos = true;
        record_end(&self.end_reason, EndReason::Cancelled);
    }
}

impl Drop for H264Receiver {
    fn drop(&mut self) {
        // Mirrors `RtpRecvTransport::drop`, which calls its own `close()`
        // — records `Cancelled` on drop, not just a bare cancel-flag set,
        // so the two mirrored receive shells have symmetric drop
        // semantics. `close()` is documented idempotent, so this is safe
        // even if the caller already called it explicitly.
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h264::depacketizer::H264DepayConfig;

    /// Minimal UDP loopback: bind an `H264Receiver` on an ephemeral port,
    /// send one well-formed IDR NALU packet (single-NALU mode, M=1, PT=96),
    /// verify the reassembled AU has the expected Annex B framing and the
    /// `key_frame` flag set.
    ///
    /// Packet layout (RFC 3550 §5.1 + RFC 6184 §5.6):
    ///   Byte 0:  0x80  (V=2, P=0, X=0, CC=0)
    ///   Byte 1:  0x80 | 96  (M=1, PT=96)
    ///   Bytes 2..4: seq=1
    ///   Bytes 4..8: ts=0x00002328 (9000 ticks)
    ///   Bytes 8..12: ssrc=9
    ///   Byte 12: 0x65 (NALU type 5 = IDR)
    ///   Bytes 13..: payload bytes
    #[test]
    fn h264_receiver_udp_loopback_single_au() {
        let mut rx = H264Receiver::listen("rtp://127.0.0.1:0?pt=96").unwrap();
        let dst = rx.local_addr().unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        // Hand-built per RFC 3550 §5.1: V=2, M=1, PT=96, seq=1, ts=9000,
        // ssrc=9; payload = type-5 IDR bytes 0x65 0xAB 0xCD.
        let pkt = [
            0x80u8,
            0x80 | 96,
            0,
            1,
            0,
            0,
            0x23,
            0x28,
            0,
            0,
            0,
            9,
            0x65,
            0xAB,
            0xCD,
        ];
        tx.send_to(&pkt, dst).unwrap();
        let au = rx.recv_au().unwrap().expect("AU expected");
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x65, 0xAB, 0xCD]);
        assert!(au.key_frame);
        // Throughput counters: exactly one wire packet of pkt.len() bytes.
        let stats = rx.socket_stats();
        assert_eq!(stats.packets_received, 1);
        assert_eq!(stats.bytes_received, pkt.len() as u64);
        rx.close();
    }

    /// The `?recv_timeout=<ms>` URL knob must arm the receiver on the
    /// direct `rtp://...?pt=...` listen path — not just the RTSP-session
    /// conversions in `session.rs`. Mirrors `transport.rs`'s
    /// `url_recv_timeout_arms_transport_without_explicit_setter`: a silent
    /// UDP source (nothing ever sent) must return
    /// `Err(TransportError::Backpressure)` from `recv_au()` within a
    /// bounded wait, with NO explicit `set_recv_timeout` call. Asserts the
    /// error kind, not timing — same hang-proof + unblock-lever pattern as
    /// the transport.rs sibling test (no local-addr getter issue here since
    /// `local_addr()` exists, but the lever still guards against a
    /// regression to infinite block).
    #[test]
    fn url_recv_timeout_arms_h264_receiver_without_explicit_setter() {
        let mut rx = H264Receiver::listen("rtp://127.0.0.1:0?pt=96&recv_timeout=200").unwrap();
        let dst = rx.local_addr().unwrap();

        let worker = std::thread::spawn(move || {
            let r = rx.recv_au();
            (r, rx)
        });
        let hang_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !worker.is_finished() && std::time::Instant::now() < hang_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if !worker.is_finished() {
            // Unblock lever: a valid RTP+H264 packet makes a hung recv
            // return data so the test FAILS instead of wedging.
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            let pkt = [0x80u8, 0x80 | 96, 0, 1, 0, 0, 0x23, 0x28, 0, 0, 0, 9, 0x65];
            let _ = s.send_to(&pkt, dst);
            let _ = worker.join();
            panic!("?recv_timeout= URL knob did not arm the H264Receiver (blocked >= 5 s)");
        }
        let (result, _rx) = worker.join().unwrap();
        match result {
            Err(TransportError::Backpressure { .. }) => {}
            other => panic!("expected Backpressure on expiry, got {other:?}"),
        }
    }

    /// `listen` without `?pt=` must return `MissingPayloadTypeParam`.
    #[test]
    fn listen_without_pt_errors() {
        let result = H264Receiver::listen("rtp://127.0.0.1:0").map(|_| ());
        let err = result.expect_err("listen without ?pt= must fail");
        assert!(
            matches!(err, RtpConnectError::MissingPayloadTypeParam),
            "expected MissingPayloadTypeParam, got {err:?}"
        );
    }

    /// `?pt=33` is rejected at the URL-parse level (`BadQuery`),
    /// BEFORE the missing-pt check ever runs — distinct from
    /// `MissingPayloadTypeParam` (absent `?pt=`, previous test).
    #[test]
    fn listen_with_pt_33_rejected_at_url_level() {
        let err = H264Receiver::listen("rtp://127.0.0.1:0?pt=33")
            .map(|_| ())
            .expect_err("?pt=33 must fail at URL parse");
        assert!(
            matches!(
                err,
                RtpConnectError::Url(crate::url::RtpUrlError::BadQuery { ref key, .. })
                    if key == "pt"
            ),
            "expected Url(BadQuery), got {err:?}"
        );
    }

    /// `from_mpsc(rx, config)` + send a single IDR packet via the channel.
    #[test]
    fn h264_receiver_mpsc_single_au() {
        use crate::packet::RTP_HEADER_LEN;
        use bytes::Bytes;

        let (tx, rx) = std::sync::mpsc::channel::<Bytes>();
        let config = H264DepayConfig {
            payload_type: 96,
            ..H264DepayConfig::default()
        };
        let mut receiver = H264Receiver::from_mpsc(rx, config);

        // Build a whole RTP packet (header + payload).
        let mut pkt = vec![0u8; RTP_HEADER_LEN];
        let mut hdr = crate::packet::RtpHeader::new(1, 9000, 0xABCD);
        hdr.marker = true;
        hdr.payload_type = 96;
        hdr.encode_into(&mut pkt);
        pkt.extend_from_slice(&[0x65u8, 0xEF]); // IDR slice bytes
        tx.send(Bytes::from(pkt)).unwrap();

        let au = receiver.recv_au().unwrap().expect("AU expected");
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x65, 0xEF]);
        assert!(au.key_frame);
    }

    /// An end-reason slot holding `reason`, as the owning `RtspClient`'s
    /// thread leaves it before it closes the media queue.
    fn slot_with(reason: EndReason) -> EndReasonHandle {
        let slot = EndReasonHandle::default();
        slot.record(reason);
        slot
    }

    /// EOS via mpsc disconnect — dropping the sender after the server's
    /// orderly end (`CleanTeardown` recorded) yields `Ok(None)`.
    #[test]
    fn mpsc_disconnect_yields_eos() {
        use bytes::Bytes;
        let (tx, rx) = std::sync::mpsc::channel::<Bytes>();
        let config = H264DepayConfig {
            payload_type: 96,
            ..H264DepayConfig::default()
        };
        let mut receiver = H264Receiver::from_mpsc(rx, config);
        receiver.set_end_reason_slot(slot_with(EndReason::CleanTeardown));
        drop(tx); // causes Disconnected on recv_raw
        let result = receiver.recv_au().unwrap();
        assert!(result.is_none(), "expected Ok(None) at EOS, got {result:?}");
        // A peer end with no cancel stays end of stream on every call.
        let again = receiver.recv_au();
        assert!(
            matches!(again, Ok(None)),
            "expected Ok(None) again, got {again:?}"
        );
    }

    /// A cancel that lands together with the media queue's end is the cancel, not
    /// the peer's end: every call reports `ExplicitClose`. The cancel is set
    /// from the sender's side while `recv_au` is (normally) parked on the
    /// channel; if it lands before the call instead, step 2 answers it, so
    /// both orders give the same result.
    #[test]
    fn a_cancel_landing_with_the_media_queue_end_is_the_cancel() {
        let (tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        let cancel = r.cancel_handle();
        let ender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            cancel.cancel();
            drop(tx);
        });
        let first = r.recv_au();
        assert!(
            matches!(first, Err(TransportError::ExplicitClose)),
            "got {first:?}"
        );
        let again = r.recv_au();
        assert!(
            matches!(again, Err(TransportError::ExplicitClose)),
            "got {again:?}"
        );
        ender.join().unwrap();
    }

    /// A stalled source (no packets, no disconnect) must not block
    /// `recv_au_timeout` past its deadline — the stall-watchdog case.
    /// The session must stay usable afterward: a
    /// second timed wait still works, and a subsequent disconnect after an
    /// orderly end still surfaces as clean EOS (not swallowed by the
    /// deadline path).
    #[test]
    fn recv_au_timeout_returns_backpressure_on_stalled_source() {
        use std::time::{Duration, Instant};
        let (tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        r.set_end_reason_slot(slot_with(EndReason::CleanTeardown));
        let start = Instant::now();
        let res = r.recv_au_timeout(Duration::from_millis(300));
        assert!(
            matches!(res, Err(TransportError::Backpressure { .. })),
            "got {res:?}"
        );
        let dt = start.elapsed();
        assert!(
            dt >= Duration::from_millis(250) && dt < Duration::from_secs(5),
            "elapsed {dt:?}"
        );
        // Session stays valid: a second wait works, and EOS still surfaces.
        let res2 = r.recv_au_timeout(Duration::from_millis(100));
        assert!(matches!(res2, Err(TransportError::Backpressure { .. })));
        drop(tx);
        assert!(matches!(
            r.recv_au_timeout(Duration::from_secs(2)),
            Ok(None)
        ));
    }

    /// Extreme timeout inputs are specified, not panics: `Duration::ZERO`
    /// expires at the first poll; `Duration::MAX` (unrepresentable as an
    /// `Instant`) saturates to "no deadline" via `checked_add` — the old
    /// unchecked `Instant::now() + timeout` panicked on it.
    #[test]
    fn recv_au_timeout_extreme_durations_never_panic() {
        let (tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        r.set_end_reason_slot(slot_with(EndReason::CleanTeardown));
        let res = r.recv_au_timeout(std::time::Duration::ZERO);
        assert!(
            matches!(res, Err(TransportError::Backpressure { .. })),
            "ZERO must expire promptly, got {res:?}"
        );
        // MAX: with the source disconnected, the no-deadline wait still
        // terminates via clean EOS — proving the call neither panicked
        // nor treated saturation as an instant expiry.
        drop(tx);
        assert!(matches!(
            r.recv_au_timeout(std::time::Duration::MAX),
            Ok(None)
        ));
    }

    /// The persistent `set_recv_timeout` knob applies to `recv_au()`: a
    /// silent source expires with `Backpressure` (no eos, no depacketizer
    /// flush), and the session stays usable afterward — a subsequent
    /// `recv_au_timeout` against a now-sending source still yields the AU.
    #[test]
    fn recv_au_honors_knob_then_session_recovers() {
        use crate::packet::RTP_HEADER_LEN;
        use bytes::Bytes;

        let (tx, rx) = std::sync::mpsc::channel::<Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        r.set_recv_timeout(Some(Duration::from_millis(150)));

        // Silent source: recv_au() (no explicit timeout arg) must honor
        // the configured knob and expire, not block forever.
        let res = r.recv_au();
        assert!(
            matches!(res, Err(TransportError::Backpressure { .. })),
            "got {res:?}"
        );

        // Session stayed valid: send an AU and confirm the one-shot
        // recv_au_timeout still receives it normally.
        let mut pkt = vec![0u8; RTP_HEADER_LEN];
        let mut hdr = crate::packet::RtpHeader::new(1, 9000, 0xABCD);
        hdr.marker = true;
        hdr.payload_type = 96;
        hdr.encode_into(&mut pkt);
        pkt.extend_from_slice(&[0x65u8, 0xEF]);
        tx.send(Bytes::from(pkt)).unwrap();
        let au = r
            .recv_au_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("AU expected after knob expiry");
        assert_eq!(au.annexb, [0, 0, 0, 1, 0x65, 0xEF]);
    }

    /// `set_recv_timeout(Some(Duration::MAX))` must not panic (the
    /// `checked_add` saturation idiom), and must not be mistaken for an
    /// instant expiry: a disconnect-driven `recv_au()` call under the MAX
    /// knob still resolves via clean EOS (not a hang, not a panic). The
    /// one-shot `recv_au_timeout` with a short duration still expires
    /// promptly — proving the MAX knob didn't leak into its own deadline.
    #[test]
    fn set_recv_timeout_max_saturates_no_deadline() {
        let (tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        r.set_end_reason_slot(slot_with(EndReason::CleanTeardown));
        r.set_recv_timeout(Some(Duration::MAX));

        // Per-call still ignores the knob and expires on its own short
        // duration.
        let res = r.recv_au_timeout(Duration::from_millis(50));
        assert!(
            matches!(res, Err(TransportError::Backpressure { .. })),
            "got {res:?}"
        );

        // recv_au() under the MAX (no-deadline) knob doesn't hang or
        // panic — a clean disconnect still resolves it via EOS.
        drop(tx);
        assert!(matches!(r.recv_au(), Ok(None)));
    }

    /// `recv_au_timeout`'s explicit argument always wins over a configured
    /// knob — a long knob does not stretch a short one-shot call.
    #[test]
    fn recv_au_timeout_ignores_knob() {
        let (tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        r.set_recv_timeout(Some(Duration::from_secs(10)));
        let res = r.recv_au_timeout(Duration::from_millis(50));
        assert!(
            matches!(res, Err(TransportError::Backpressure { .. })),
            "got {res:?}"
        );
        drop(tx);
    }

    // ── EndReason: plain rtp:// receiver (no owning RtspClient) ───

    /// A fresh, never-touched receiver reports `None`.
    #[test]
    fn end_reason_none_on_fresh_receiver() {
        let (_tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        assert!(r.end_reason().is_none());
    }

    /// `close()` is the ONLY writer for a plain (non-RTSP) receiver — it
    /// must record `Cancelled`.
    #[test]
    fn close_records_cancelled_on_plain_receiver() {
        let (_tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        r.close();
        assert!(
            matches!(r.end_reason(), Some(EndReason::Cancelled)),
            "close() must record Cancelled, got {:?}",
            r.end_reason()
        );
    }

    /// One single-NAL-unit RTP packet (PT 96) carrying `nal`.
    fn single_nal_packet(seq: u16, ts: u32, marker: bool, nal: &[u8]) -> bytes::Bytes {
        let mut pkt = vec![0u8; crate::packet::RTP_HEADER_LEN];
        let mut hdr = crate::packet::RtpHeader::new(seq, ts, 0xABCD);
        hdr.marker = marker;
        hdr.payload_type = 96;
        hdr.encode_into(&mut pkt);
        pkt.extend_from_slice(nal);
        bytes::Bytes::from(pkt)
    }

    #[track_caller]
    fn assert_explicit_close(result: Result<Option<H264Au>, TransportError>, what: &str) {
        assert!(
            matches!(result, Err(TransportError::ExplicitClose)),
            "{what}: expected Err(ExplicitClose), got {result:?}"
        );
    }

    /// Firing the cancel handle (without calling `close()`) with nothing
    /// buffered ends every later `recv_au()` with the cancel and records
    /// `Cancelled`.
    #[test]
    fn cancel_handle_fire_ends_explicit_close_and_records_cancelled() {
        let (_tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        r.cancel_handle().cancel();
        for call in 1..=3 {
            assert_explicit_close(r.recv_au(), &format!("call {call}"));
        }
        assert!(
            matches!(r.end_reason(), Some(EndReason::Cancelled)),
            "a cancel-handle fire observed at recv must record Cancelled, got {:?}",
            r.end_reason()
        );
    }

    /// An open, clean AU is flushed and handed out before the cancel.
    /// Packet B's timestamp change completes A's AU and leaves B's open;
    /// reading A's AU proves B was fed before the cancel.
    #[test]
    fn cancel_hands_out_flushed_au_then_explicit_close() {
        let (tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        tx.send(single_nal_packet(1, 0, false, &[0x65, 0x01]))
            .unwrap();
        tx.send(single_nal_packet(2, 3000, false, &[0x41, 0x02]))
            .unwrap();
        let first = r.recv_au().unwrap().expect("AU at ts 0");
        assert_eq!(first.rtp_timestamp, 0);

        r.cancel_handle().cancel();
        let flushed = r.recv_au().unwrap().expect("flushed AU at ts 3000");
        assert_eq!(flushed.rtp_timestamp, 3000);
        assert_eq!(flushed.annexb, [0, 0, 0, 1, 0x41, 0x02]);
        assert_explicit_close(r.recv_au(), "after the flushed AU");
        assert_explicit_close(r.recv_au(), "every later call");
    }

    /// A complete AU already queued when the cancel lands is delivered
    /// before the cancel.
    #[test]
    fn cancel_keeps_queued_complete_au_then_explicit_close() {
        let (tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        tx.send(single_nal_packet(1, 0, false, &[0x65, 0x01]))
            .unwrap();
        // Completes A's AU (timestamp change) and its own (marker).
        tx.send(single_nal_packet(2, 3000, true, &[0x41, 0x02]))
            .unwrap();
        let first = r.recv_au().unwrap().expect("AU at ts 0");
        assert_eq!(first.rtp_timestamp, 0);

        r.cancel_handle().cancel();
        let queued = r.recv_au().unwrap().expect("queued AU at ts 3000");
        assert_eq!(queued.rtp_timestamp, 3000);
        assert_explicit_close(r.recv_au(), "after the queued AU");
    }

    /// A cancel wins over a deadline that is already due.
    #[test]
    fn cancel_beats_due_deadline() {
        let (_tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        r.cancel_handle().cancel();
        assert_explicit_close(r.recv_au_timeout(Duration::ZERO), "cancel + ZERO deadline");
    }

    /// The receiver's own `close()` ends later calls with the cancel too.
    /// `close()` does not flush: an open AU is discarded.
    #[test]
    fn recv_after_close_ends_explicit_close() {
        let (tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        tx.send(single_nal_packet(1, 0, false, &[0x65, 0x01]))
            .unwrap();
        tx.send(single_nal_packet(2, 3000, false, &[0x41, 0x02]))
            .unwrap();
        r.recv_au().unwrap().expect("AU at ts 0");
        r.close();
        assert_explicit_close(r.recv_au(), "after close()");
        assert_explicit_close(r.recv_au(), "every later call");
    }

    /// A cancel that follows an already-reported peer end ends later calls
    /// with the cancel; the peer end's reason is kept (first writer wins).
    #[test]
    fn cancel_after_peer_end_ends_explicit_close() {
        let (tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        r.set_end_reason_slot(slot_with(EndReason::CleanTeardown));
        drop(tx);
        assert!(matches!(r.recv_au(), Ok(None)));
        r.cancel_handle().cancel();
        assert_explicit_close(r.recv_au(), "cancel after peer end");
        assert_eq!(r.end_reason(), Some(EndReason::CleanTeardown));
    }

    /// Feed `packets` into a fresh mpsc receiver whose slot holds `reason`
    /// (or nothing), then close the media queue.
    fn receiver_fed_then_closed(
        reason: Option<EndReason>,
        packets: &[bytes::Bytes],
    ) -> H264Receiver {
        let (tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        if let Some(reason) = reason {
            r.set_end_reason_slot(slot_with(reason));
        }
        for p in packets {
            tx.send(p.clone()).unwrap();
        }
        drop(tx);
        r
    }

    /// An IDR at ts 0, then a slice at ts 3000 whose AU stays open (no
    /// marker): the second packet completes the first AU.
    fn two_packets_one_au_open() -> [bytes::Bytes; 2] {
        [
            single_nal_packet(1, 0, false, &[0x65, 0x01]),
            single_nal_packet(2, 3000, false, &[0x41, 0x02]),
        ]
    }

    #[track_caller]
    fn assert_queue_closed_broken(result: Result<Option<H264Au>, TransportError>, what: &str) {
        assert!(
            matches!(&result, Err(TransportError::Broken { msg, .. }) if msg == MEDIA_QUEUE_CLOSED),
            "{what}: expected Err(Broken) for the closed media queue, got {result:?}"
        );
    }

    #[track_caller]
    fn assert_closed(result: Result<Option<H264Au>, TransportError>, what: &str) {
        assert!(
            matches!(result, Err(TransportError::Closed)),
            "{what}: expected Err(Closed), got {result:?}"
        );
    }

    /// A media queue that closes with no reason recorded (a later SETUP
    /// replaced it) is a failure: the complete AU, the open one the flush
    /// completes, then `Broken` once, then `Closed` on every later call.
    #[test]
    fn a_queue_closed_without_a_reason_hands_out_the_open_au_then_broken_once() {
        let mut r = receiver_fed_then_closed(None, &two_packets_one_au_open());
        assert_eq!(
            r.recv_au().unwrap().expect("the complete AU").rtp_timestamp,
            0
        );
        let flushed = r.recv_au().unwrap().expect("the flushed AU");
        assert_eq!(flushed.rtp_timestamp, 3000);
        assert_eq!(flushed.annexb, [0, 0, 0, 1, 0x41, 0x02]);
        assert_queue_closed_broken(r.recv_au(), "after the flushed AU");
        assert_closed(r.recv_au(), "after the failure");
        assert_closed(r.recv_au(), "every later call");
        assert_eq!(
            r.end_reason(),
            None,
            "the receiver records nothing for the queue"
        );
    }

    /// Every recorded reason other than `CleanTeardown` and `Cancelled` is a
    /// failure, with an AU open and without one: the AUs, then `Broken`
    /// once, then `Closed`; the reason the client recorded is kept.
    #[test]
    fn every_failure_reason_ends_the_queue_with_broken_once() {
        let reasons = [
            None,
            Some(EndReason::TransportFailed {
                msg: "TCP read failed".into(),
            }),
            Some(EndReason::ProtocolError {
                msg: "bad framing".into(),
            }),
            Some(EndReason::KeepaliveFailed {
                msg: "stalled".into(),
            }),
            Some(EndReason::SessionExpired),
        ];
        for reason in reasons {
            let what = format!("{reason:?}");
            let mut r = receiver_fed_then_closed(reason.clone(), &two_packets_one_au_open());
            assert_eq!(r.recv_au().unwrap().expect(&what).rtp_timestamp, 0);
            assert_eq!(r.recv_au().unwrap().expect(&what).rtp_timestamp, 3000);
            assert_queue_closed_broken(r.recv_au(), &what);
            assert_closed(r.recv_au(), &what);
            assert_eq!(r.end_reason(), reason, "{what}");

            let mut r = receiver_fed_then_closed(reason.clone(), &[]);
            assert_queue_closed_broken(r.recv_au(), &format!("{what}, no AU"));
            assert_closed(r.recv_au(), &format!("{what}, no AU"));
            assert_eq!(r.end_reason(), reason, "{what}, no AU");
        }
    }

    /// `CleanTeardown` (the server ended the session in order) stays the
    /// end of stream: the AUs, then `Ok(None)` on every later call.
    #[test]
    fn a_queue_closed_after_clean_teardown_is_the_end_of_stream() {
        let mut r =
            receiver_fed_then_closed(Some(EndReason::CleanTeardown), &two_packets_one_au_open());
        assert_eq!(
            r.recv_au().unwrap().expect("the complete AU").rtp_timestamp,
            0
        );
        assert_eq!(
            r.recv_au().unwrap().expect("the flushed AU").rtp_timestamp,
            3000
        );
        for call in 0..3 {
            let result = r.recv_au();
            assert!(matches!(result, Ok(None)), "call {call}: got {result:?}");
        }
    }

    /// `Cancelled` stays the cancel: the AUs, then `ExplicitClose` on every
    /// later call.
    #[test]
    fn a_queue_closed_after_a_cancel_is_explicit_close() {
        let mut r =
            receiver_fed_then_closed(Some(EndReason::Cancelled), &two_packets_one_au_open());
        assert_eq!(
            r.recv_au().unwrap().expect("the complete AU").rtp_timestamp,
            0
        );
        assert_eq!(
            r.recv_au().unwrap().expect("the flushed AU").rtp_timestamp,
            3000
        );
        assert_explicit_close(r.recv_au(), "after the flushed AU");
        assert_explicit_close(r.recv_au(), "every later call");
    }

    /// A cancel fired while the failure is pending (the flushed AU handed
    /// out, the `Broken` not yet returned) wins: the next call reads
    /// `ExplicitClose`, and so does every later one.
    #[test]
    fn a_cancel_fired_while_the_failure_is_pending_reads_explicit_close() {
        let mut r = receiver_fed_then_closed(None, &two_packets_one_au_open());
        assert_eq!(
            r.recv_au().unwrap().expect("the complete AU").rtp_timestamp,
            0
        );
        assert_eq!(
            r.recv_au().unwrap().expect("the flushed AU").rtp_timestamp,
            3000
        );
        r.cancel_handle().cancel();
        assert_explicit_close(r.recv_au(), "the cancel while the failure is pending");
        assert_explicit_close(r.recv_au(), "every later call");
    }

    /// A cancel fired after the failure was returned reads `ExplicitClose`,
    /// as after a clean end.
    #[test]
    fn a_cancel_after_the_failure_was_returned_reads_explicit_close() {
        let mut r = receiver_fed_then_closed(None, &[]);
        assert_queue_closed_broken(r.recv_au(), "the failure");
        r.cancel_handle().cancel();
        assert_explicit_close(r.recv_au(), "the cancel after the failure");
        assert_explicit_close(r.recv_au(), "every later call");
    }

    /// The H.264 receiver takes every SSRC (its depacketizer treats a new
    /// one as a restart) and so reports no SSRC rejections.
    #[test]
    fn an_h264_receiver_reports_no_ssrc_rejections() {
        let (tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        for (seq, ssrc, tag) in [(1u16, 0xAu32, 0xA1u8), (2, 0xB, 0xB1), (3, 0xA, 0xA2)] {
            let mut pkt = vec![0u8; crate::packet::RTP_HEADER_LEN];
            let mut hdr = crate::packet::RtpHeader::new(seq, u32::from(seq) * 3000, ssrc);
            hdr.marker = true;
            hdr.payload_type = 96;
            hdr.encode_into(&mut pkt);
            pkt.extend_from_slice(&[0x65, tag]);
            tx.send(bytes::Bytes::from(pkt)).unwrap();
        }
        for tag in [0xA1, 0xB1, 0xA2] {
            let au = r
                .recv_au_timeout(Duration::from_secs(2))
                .unwrap()
                .expect("an AU");
            assert_eq!(au.annexb.last(), Some(&tag));
        }
        assert_eq!(r.rtp_stats().ssrc_rejected, 0);
    }

    /// A frame larger than the receive scratch is a hard receive error: it
    /// records `TransportFailed`, and dropping the receiver keeps it (Drop's
    /// `Cancelled` comes second).
    #[test]
    fn an_oversize_frame_on_the_h264_path_records_transport_failed() {
        let (tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let mut r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        tx.send(bytes::Bytes::from(vec![0u8; 70_000])).unwrap();
        let result = r.recv_au();
        assert!(
            matches!(&result, Err(TransportError::Broken { msg, .. }) if msg.contains("exceeds scratch buffer")),
            "got {result:?}"
        );
        assert!(
            matches!(&r.end_reason(), Some(EndReason::TransportFailed { msg }) if msg.contains("exceeds scratch buffer")),
            "got {:?}",
            r.end_reason()
        );
        assert_closed(r.recv_au(), "after the failure");
        let slot = r.end_reason.clone();
        drop(r);
        assert!(
            matches!(slot.get(), Some(EndReason::TransportFailed { .. })),
            "Drop must not replace the failure, got {:?}",
            slot.get()
        );
    }

    /// A cancel fired from another thread ends a `recv_au()` on a UDP
    /// source with the cancel, whether it lands before the call starts or
    /// while the call is parked: both orders give the same answer.
    #[test]
    fn cross_thread_cancel_ends_parked_udp_recv_with_explicit_close() {
        let mut r = H264Receiver::listen("rtp://127.0.0.1:0?pt=96").unwrap();
        let cancel = r.cancel_handle();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = done_tx.send(r.recv_au());
        });
        cancel.cancel();
        let result = done_rx
            .recv_timeout(tst_test_helpers::timing::scaled(Duration::from_secs(5)))
            .expect("recv_au did not return after the cancel");
        worker.join().unwrap();
        assert_explicit_close(result, "cross-thread cancel");
    }

    /// `Drop` must record `Cancelled` too, mirroring
    /// `RtpRecvTransport::drop` (which calls its own `close()`) —
    /// otherwise a caller who just drops the receiver without an
    /// explicit `close()` call gets no end-reason record at all.
    /// `H264Receiver` has no post-drop accessor (no
    /// `end_reason_handle()`), so this clones the private `end_reason`
    /// slot before dropping the receiver — the slot's underlying cell is
    /// shared by clone, so it still observes whatever `Drop` records.
    #[test]
    fn drop_records_cancelled() {
        let (_tx, rx) = std::sync::mpsc::channel::<bytes::Bytes>();
        let r = H264Receiver::from_mpsc(rx, H264DepayConfig::default());
        let slot = r.end_reason.clone();
        assert!(slot.get().is_none(), "fresh receiver must start unrecorded");
        drop(r);
        assert!(
            matches!(slot.get(), Some(EndReason::Cancelled)),
            "Drop must record Cancelled, got {:?}",
            slot.get()
        );
    }
}
