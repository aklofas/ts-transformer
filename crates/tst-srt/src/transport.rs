//! `SrtTransport` — the canonical `Transport` impl backed by a `srt::SrtSocket`.
//!
//! Wraps the safe-Rust `SrtSocket` and translates `SendError` to the
//! `Transport`-trait shape. Used as the inner of `ManagedTransport` in
//! the canonical reconnecting setup.

use crate::error::{SendError, SrtErrno};
use crate::{SrtSocket, SrtSocketState};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tst_core::transport::{
    BrokenCause, EndClock, EndReason, EndReasonHandle, RECEIVER_BEHIND, SocketStats, Transport,
    TransportCancel, TransportError,
};

/// SRT live-mode wire ceiling for a single message payload — the
/// maximum value libsrt accepts for `SRTO_PAYLOADSIZE`. The option is
/// LOCAL (not negotiated between peers), so a foreign peer configured
/// at the maximum can deliver messages of this size regardless of our
/// local setting; the recv-side deliverable ceiling can never be below
/// it.
const SRT_LIVE_MAX_PAYLOAD: usize = 1456;

/// The pause between two reads of a broken connection that libsrt still
/// holds data for: a message falls due by the clock, and nothing signals it.
const DRAIN_PAUSE: Duration = Duration::from_millis(5);

/// The pause between two looks at what the peer has not acknowledged.
const ACKNOWLEDGED_PAUSE: Duration = Duration::from_millis(10);

/// How long past one latency from the break the read of a broken
/// connection goes on. Every message libsrt holds arrived before the break
/// and falls due one latency after it was sent, on a clock libsrt sets when
/// it reads the peer's handshake. So all of it is due within one latency of
/// the break, plus the time by which the handshake was slower than the
/// later packets (a slow accept hook counts) until libsrt's drift
/// correction has taken that out. The slack covers 50 ms of it and of a
/// late wake-up; what falls due later is lost.
const DRAIN_SLACK: Duration = Duration::from_millis(50);

/// SRT-backed [`Transport`] and [`tst_core::transport::RecvTransport`] impl.
///
/// Wraps a connected [`SrtSocket`] and translates libsrt send/receive errors
/// into the scheme-neutral [`TransportError`] shape. Intended to be used as
/// the inner of `ManagedTransport` in the canonical reconnecting setup.
///
/// # `SocketStats` field mapping
///
/// When `socket_stats()` returns `Some(stats)`, fields are sourced from
/// libsrt's `CBytePerfMon` (`bstats()`) as follows:
///
/// | [`SocketStats`] field | libsrt source | Notes |
/// |---|---|---|
/// | `rtt_us` | `msRTT` × 1000 | rounded, saturated at `u32::MAX` |
/// | `send_bandwidth_bps` | `mbpsSendRate` × 1e6 | rounded, saturated |
/// | `recv_bandwidth_bps` | `mbpsRecvRate` × 1e6 | rounded, saturated |
/// | `link_bandwidth_bps` | `mbpsBandwidth` × 1e6 | rounded, saturated |
/// | `bytes_sent` | `byteSentTotal` | |
/// | `packets_sent` | `pktSentTotal` | |
/// | `bytes_received` | `byteRecvTotal` | |
/// | `packets_received` | `pktRecvTotal` | |
/// | `bytes_lost_recv` | `byteRcvLossTotal` | |
/// | `packets_lost_recv` | `pktRcvLossTotal` | |
/// | `packets_lost_send` | `pktSndLossTotal` | from NAK reports |
/// | `packets_retransmitted` | `pktRetransTotal` | sum across all retx rounds |
/// | `packets_dropped_send` | `pktSndDropTotal` | overrun / drop-late |
/// | `packets_dropped_recv` | `pktRcvDropTotal` | |
/// | `send_buffer_packets` | `pktSndBuf` | spot reading |
/// | `recv_buffer_packets` | `pktRcvBuf` | spot reading |
///
/// # Silent-peer reading and abandon
///
/// [`Transport::peer_activity`] is the wrapping sum of the ACKs, NAKs and
/// data packets received from the peer (`pktRecvACKTotal`,
/// `pktRecvNAKTotal`, `pktRecvTotal`): it moves with each of those, and not
/// with a keepalive, which none of the three counts. It is `None` once the
/// socket is gone, and when libsrt refuses statistics, which it does for a connection it has broken.
/// [`Transport::abandon`] turns `SRTO_LINGER` off and then closes, so the
/// close drops what is still unsent and does not wait; [`Transport::close`]
/// and drop keep the configured linger (5 s in the sender preset).
///
/// # A broken connection is read to its end
///
/// When the peer closes or the link breaks, libsrt can still hold messages
/// that arrived in order but are not due yet (a message is handed out one
/// latency after it was sent). A receive that meets the break reads on:
/// each due message is handed out in order, with a 5 ms pause between
/// reads, for as long as libsrt holds data in order at the head of its
/// buffer, at most one latency (the one in effect, negotiated with the
/// peer) + 50 ms from the first receive that met the break. Then the
/// receive reports `Broken` and the socket is closed, as before. libsrt can
/// hold messages past that bound, which are then lost, on a young connection
/// whose handshake took over 50 ms longer to be read than later packets (a
/// path that was slower at first, or a slow
/// [`ListenDecider`](crate::ListenDecider)). Messages behind a lost packet are never
/// due after the break, so on a lossy link the read ends at once there.
/// The bound limits the waiting, not what is delivered: a caller that
/// pauses past it still gets, at its next receives, each message libsrt
/// holds ready, and `Broken` from the first receive that finds none. So
/// does a receive whose thread did not run across the bound: it asks libsrt
/// once more before it reports `Broken`.
///
/// With a receive timeout, a receive in this read that gets no message
/// within the timeout answers `Backpressure`, as a timeout does on a live
/// connection; the next receive goes on with the same bound. The timeout
/// counts from the break for the receive that met it, and from its own
/// start for every later one. A cancel or process exit ends the read
/// within one pause.
///
/// With a system libsrt, the message a receive was waiting for when the
/// break came is lost (at most one per break); the vendored libsrt hands
/// it out.
///
/// libsrt keeps a broken connection's remaining data only until its
/// clean-up thread has run about 60 times after a peer's close (30 after a
/// link timeout). That thread runs about once a second and also each time
/// an SRT socket is closed anywhere in the process, so a process that
/// closes about 60 SRT sockets or more within one latency of a peer's close
/// can still lose the end of that stream.
///
/// On a transport used both ways, a `send_bytes` that meets the break
/// while this read is under way, or while libsrt still holds data in order
/// for the receive side, returns `Broken` and leaves the socket to the
/// receive side, which reads it to its end as above; the bound counts from
/// the first receive after the break, and until one comes nothing runs and
/// the socket stays until `close()` or drop. Every later `send_bytes`
/// answers `Closed` without calling libsrt (`ExplicitClose` once a cancel
/// has fired or process exit has begun; a message over the payload limit
/// still answers `TooLarge` first), and `is_alive` reads `false`.
/// With nothing held, the send closes the socket at once.
///
/// # The end of a sender
///
/// When a sender's end begins ([`Transport::begin_end`]), a send that finds
/// libsrt's send buffer full waits for up to 1 s for room, whatever the
/// configured send timeout, and the whole end has a budget: 5 s, or the
/// configured linger where that is longer. The close then lingers for what is
/// left of its linger, rounded up to a whole second (libsrt counts seconds),
/// so an end can take up to 1 s more than its budget. A linger that is off
/// stays off.
///
/// [`Transport::finish`] waits itself for as long as the close would linger,
/// until the peer has acknowledged everything, and then closes with the linger
/// off. It reports what was left: the bytes not acknowledged, and those libsrt
/// dropped as too late since the end began. That is `Backpressure` with the
/// connection in place, `Broken` when it was lost, `ExplicitClose` after a
/// cancel.
///
/// A connection lost before the end can be asked only until libsrt removes
/// its socket, which it does within about a second. Until then `finish`
/// returns `Ok` when everything was acknowledged and `Broken` with the count
/// when not. libsrt refuses its drop count for such a connection, so the
/// count is then the one read after the end's last send: what that send
/// dropped is reported, also when everything else was acknowledged. After
/// that, and after a send or a receive that met the loss and
/// gave the socket up, what the receiver got is not known, and `finish`
/// returns `Broken` and says so. That includes a receiver that read
/// everything and then left first.
///
/// Without a linger a close discards what is not acknowledged yet, so
/// `finish` waits by the end's own rule instead: until everything is
/// acknowledged, for 1 s without progress, for 5 s in all. A linger set to 0
/// is the same: libsrt reads both back as 0. `close` and a drop do not wait
/// for the receiver then; call `close` when no wait is wanted.
///
/// libsrt itself drops a message it could not deliver for about 1 s
/// (`SRTO_TLPKTDROP`, on by default), so a receiver that pauses for that long
/// loses data whatever an end waits for.
///
/// # `TransportError::Backpressure` / `Broken` `errno_code` mapping
///
/// For [`SrtTransport`], `errno_code` carries the libsrt `MJ_*` major
/// category from `srt_getlasterror()`:
///
/// | Value | libsrt constant |
/// |---|---|
/// | 1 | `MJ_SETUP` |
/// | 2 | `MJ_CONNECTION` |
/// | 3 | `MJ_SYSTEMRES` |
/// | 4 | `MJ_FILESYSTEM` |
/// | 5 | `MJ_NOTSUP` |
/// | 6 | `MJ_AGAIN` (async — typically `Backpressure`) |
/// | 7 | `MJ_PEERERROR` |
/// | other | raw libsrt errno value |
pub struct SrtTransport {
    socket: Option<SrtSocket>,
    max_payload: usize,
    /// The socket's one-shot closer, captured at construction so
    /// [`Self::srt_cancel_handle`] can hand it out without an `Option`
    /// and after `close()` has taken the socket. `SrtSocket::close` fires
    /// this same handle, so it reads cancelled once a close or a cancel has
    /// closed the socket. A socket retired by a lost connection leaves it
    /// clear, and a `close()` after that finds no socket to fire it with.
    ///
    /// Read after every libsrt failure so a cancel from another thread is
    /// reported as [`TransportError::ExplicitClose`] rather than the wire
    /// error `srt_close` provokes, and by `is_alive` so a fired handle
    /// reads dead at once.
    cancel: tst_core::ResourceCancel,
    /// Set by this transport's own `close()`, BEFORE the socket is
    /// dropped. `SrtSocket::close` fires `cancel` too, so the latch alone
    /// cannot tell "the caller closed this transport" from "another
    /// thread cancelled it"; this flag is what makes a post-`close()`
    /// operation report `Closed` and a post-cancel one `ExplicitClose`.
    closed: bool,
    /// Why the receive side ended, shared with every handle from
    /// [`tst_core::transport::RecvTransport::end_reason_handle`]. Written
    /// first-writer-wins through [`record_srt_end`]; a send-only user
    /// never reads it.
    end_reason: EndReasonHandle,
    /// Set while a receive reads a broken connection on (see the type's
    /// docs); `None` on a live connection.
    drain: Option<Drain>,
    /// Set when a send met the break and left the socket to the receive
    /// side: every later send answers `Closed` without calling libsrt.
    send_failed: bool,
    /// Set by `begin_end`: the sends are the sender's last.
    end: Option<End>,
}

/// The end of a sender: its clock, and the linger configured before it.
#[derive(Debug)]
struct End {
    clock: EndClock,
    linger: Duration,
    /// What libsrt had dropped as too late when the end began.
    dropped_before: u64,
    /// libsrt's last answer for that count, taken after each send of the
    /// end: it drops at a send, and refuses the count once the connection
    /// has broken.
    dropped: u64,
}

impl End {
    /// Before the close: the linger is cut to what the end has left.
    fn shorten_linger(&self, socket: &mut SrtSocket) {
        let left = self.linger_left();
        if left < self.linger {
            // Refused only on a socket libsrt has already broken, which
            // does not linger anyway.
            let _ = socket.set_linger(left);
        }
    }

    /// How long the close may still linger, in whole seconds rounded up: at
    /// least one, because libsrt reads 0 as off.
    fn linger_left(&self) -> Duration {
        let left = self.clock.left();
        let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
        self.linger.min(Duration::from_secs(secs.max(1)))
    }
}

/// The read of a broken connection: until when, and the receive timeout
/// read when it began.
#[derive(Clone, Copy)]
struct Drain {
    until: Instant,
    recv_timeout: Option<Duration>,
}

/// What a receive in the drain does after libsrt answered "connection
/// broken".
enum DrainStep {
    /// Read again after this pause.
    Pause(Duration),
    /// The receive timeout passed without a message.
    TimedOut,
    /// Nothing more comes: report the break.
    End,
}

/// The reasons an SRT receive stream can end with: a cancel or close, or a
/// libsrt failure. libsrt reports a peer's orderly close as a broken link,
/// so no `CleanTeardown` is recorded. Every recording site goes through
/// [`record_srt_end`].
fn srt_receiver_can_end_with(r: &EndReason) -> bool {
    matches!(r, EndReason::Cancelled | EndReason::TransportFailed { .. })
}

/// Record why an SRT receive stream ended (first writer wins).
fn record_srt_end(h: &EndReasonHandle, r: EndReason) {
    debug_assert!(
        srt_receiver_can_end_with(&r),
        "an SRT receiver cannot end with {r:?}"
    );
    h.record(r);
}

impl SrtTransport {
    /// Default SRT live-mode payload size (libsrt's `SRTO_PAYLOADSIZE` default).
    ///
    /// Derived from [`tst_core::mpegts::common::SRT_TS_BUNDLE_BYTES`] — the
    /// standard 7-packet × 188-byte TS bundle libsrt uses for live mode.
    /// Used as a fallback only — [`Self::new`] queries the socket directly.
    pub const DEFAULT_PAYLOAD: usize = tst_core::mpegts::common::SRT_TS_BUNDLE_BYTES;

    /// Wrap an already-connected `SrtSocket`. Caller is responsible for
    /// configuring it (passphrase, latency, etc.) before passing in.
    ///
    /// `max_payload` is this side's local send budget: the `SRTO_PAYLOADSIZE`
    /// read back after the handshake, or the configured value when libsrt
    /// has already dropped the socket (via [`SrtSocket::payload_limit`]). It
    /// is not negotiated with the peer. It is libsrt's default of 1316 bytes for
    /// unconfigured sockets, or the configured value (for example 1456) when
    /// the `payloadsize=` URL key (or [`SrtSocketConfig::payload_size`]) was
    /// set on this side.
    ///
    /// To send smaller messages, configure a smaller `payload_size` before
    /// connecting.
    ///
    /// [`SrtSocket::payload_limit`]: crate::SrtSocket::payload_limit
    /// [`SrtSocketConfig::payload_size`]: crate::config::SrtSocketConfig::payload_size
    pub fn new(socket: SrtSocket) -> Self {
        let max_payload = socket.payload_limit();
        let cancel = socket.cancel_handle();
        Self {
            socket: Some(socket),
            max_payload,
            cancel,
            closed: false,
            end_reason: EndReasonHandle::default(),
            drain: None,
            send_failed: false,
            end: None,
        }
    }

    /// The cross-thread wake for this transport's socket — the same
    /// [`ResourceCancel`](tst_core::ResourceCancel) the trait method
    /// [`Transport::cancel_handle`] wraps, without the `Option`: it is
    /// captured at construction, so it exists for the transport's whole
    /// life and keeps answering after `close()`: as cancelled, unless a lost
    /// connection had already taken the socket when `close()` came. Obtain it
    /// BEFORE moving the transport into a shell. Idempotent; a `cancel()`
    /// closes the socket on the calling thread, and a receive or send parked
    /// on it returns with an error: within a few milliseconds, or, with a
    /// linger on and data the peer has not acknowledged, once libsrt has
    /// lingered (a send also at its own timeout, if that comes first).
    ///
    /// [`Transport::cancel_handle`]: tst_core::transport::Transport::cancel_handle
    #[must_use]
    pub fn srt_cancel_handle(&self) -> tst_core::ResourceCancel {
        self.cancel.clone()
    }

    /// The socket's local address; `None` once the socket is gone or when
    /// libsrt cannot report it. For an accepted connection it is the
    /// listener's address.
    pub(crate) fn local_addr(&self) -> Option<std::net::SocketAddr> {
        self.socket.as_ref()?.local_addr().ok()
    }

    /// Snapshot the libsrt-flavored 17-field [`SrtStats`] for the underlying
    /// socket. Returns `Err(IoError::SocketClosed)` once the transport
    /// has been closed (either explicitly via [`Transport::close`] or
    /// implicitly after a `Broken` send/recv tore the socket down) and
    /// once libsrt has removed the socket. While the socket is kept after
    /// the break (a receive reading the broken connection to its end, or a
    /// `Broken` send that left it to the receive side), libsrt refuses
    /// statistics for the broken connection and this returns its error,
    /// `Err(IoError::Other { kind: SrtErrno::Connection, .. })` ("Connection
    /// was broken").
    ///
    /// Use [`Transport::socket_stats`] / [`tst_core::transport::RecvTransport::socket_stats`]
    /// for the scheme-neutral 16-field projection; this accessor exposes
    /// the SRT-specific extras (`mbps_estimated_bandwidth`, the
    /// `rtt: Duration`, the symmetric send/recv-side byte-loss split).
    ///
    /// [`SrtStats`]: crate::SrtStats
    pub fn stats(&self) -> Result<crate::SrtStats, crate::error::IoError> {
        let socket = self
            .socket
            .as_ref()
            .ok_or(crate::error::IoError::SocketClosed)?;
        socket.stats()
    }

    /// Post-error check shared by `send_bytes` / `recv_bytes` (normative
    /// table in [`tst_core::transport`]: "cancel during a parked op →
    /// `ExplicitClose`"). Runs only AFTER libsrt reported a failure, so a
    /// cancel that lands after a successful op never turns that success
    /// into an error — the NEXT op reports it.
    ///
    /// A genuine wire break that raced the cancel is reported as the
    /// cancel (the caller asked for the close, and the managed
    /// decorator treats both as terminal).
    ///
    /// Process exit counts as the cancel: the exit guard refuses the op
    /// before it closes (and latches) this socket, and a reconnecting
    /// decorator must see the terminal reason either way.
    fn cancelled_or(&mut self, e: TransportError) -> TransportError {
        if self.cancel.is_cancelled() || crate::exit_guard::is_exiting() {
            self.socket = None;
            TransportError::ExplicitClose
        } else {
            e
        }
    }

    /// Pre-op check. Reports the terminal reason and never enters libsrt once
    /// one has landed:
    ///
    /// - the transport's own `close()` wins, whatever the latch says — it
    ///   fires the same handle, and `closed` is what disambiguates;
    /// - a cancel from another thread answers `ExplicitClose`, whether or not
    ///   an op has already retired the socket. Checking the latch BEFORE
    ///   `socket.as_mut()` (the shape `TcpTransport::send_bytes` uses) makes
    ///   cancel-before-op deterministic: the first op after a cancel reports
    ///   the cancel directly instead of calling into a socket libsrt has
    ///   already closed and mapping whatever error that provokes;
    /// - otherwise a retired socket is a plain `Closed`.
    ///
    /// Together with `cancelled_or` this makes the reason STICKY: every later
    /// op keeps reporting it, as the normative table requires.
    fn slot(&mut self) -> Result<&mut SrtSocket, TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        // Process exit reads as the cancel, before the exit guard has
        // reached this socket's latch too — see `cancelled_or`.
        if self.cancel.is_cancelled() || crate::exit_guard::is_exiting() {
            self.socket = None;
            return Err(TransportError::ExplicitClose);
        }
        match self.socket.as_mut() {
            Some(s) => Ok(s),
            None => Err(TransportError::Closed),
        }
    }

    /// Waits until the peer has acknowledged everything, as long as the close
    /// would linger or, without a linger, by the end's own rule, and reports
    /// what is left (see the type's docs, "The end of a sender").
    fn wait_until_acknowledged(&self) -> Result<(), TransportError> {
        // Our own close fires the cancel too and leaves no socket: it comes
        // first.
        if self.closed {
            return Ok(());
        }
        let count = self
            .socket
            .as_ref()
            .and_then(|s| Some((s, s.unacknowledged()?)));
        let Some((socket, mut held)) = count else {
            // A cancel closes the socket. Otherwise the connection was lost,
            // and libsrt has removed the socket or a call that met the loss
            // gave it up.
            if self.cancel.is_cancelled() || crate::exit_guard::is_exiting() {
                return Err(TransportError::ExplicitClose);
            }
            return Err(TransportError::Broken {
                msg: "the connection was lost before the end, and what the receiver got is \
                      not known"
                    .into(),
                errno_code: Some(SrtErrno::Connection.raw_code()),
                cause: BrokenCause::Unspecified,
            });
        };
        let last = self.end.as_ref().map_or(0, |end| end.dropped);
        let mut dropped = socket.dropped_too_late().unwrap_or(last);
        let (linger, left, dropped_before) = match &self.end {
            Some(end) => (end.linger, end.clock.left(), end.dropped_before),
            None => (
                socket.linger().unwrap_or(Duration::ZERO),
                Duration::MAX,
                dropped,
            ),
        };
        // Without a linger the wait is an end's own: it stops after 1 s in
        // which nothing was acknowledged.
        let (bound, idle) = if linger.is_zero() {
            (EndClock::BUDGET.min(left), EndClock::IDLE)
        } else {
            (linger.min(left), Duration::MAX)
        };
        let began = Instant::now();
        let mut moved = began;
        let mut connected = true;
        while held > 0 && connected && began.elapsed() < bound && moved.elapsed() < idle {
            std::thread::sleep(ACKNOWLEDGED_PAUSE);
            // Read before the count: what is acknowledged before the
            // connection ends is not reported as lost.
            connected = socket.state() == SrtSocketState::Connected;
            let Some(now) = socket.unacknowledged() else {
                break;
            };
            if now != held {
                moved = Instant::now();
            }
            held = now;
            dropped = socket.dropped_too_late().unwrap_or(dropped);
        }
        let left = held + dropped.saturating_sub(dropped_before);
        if left == 0 {
            return Ok(());
        }
        // Read before the latch: a cancel closes the socket, and a state
        // read after it would call the cancel a lost connection.
        let state = socket.state();
        #[cfg(test)]
        let state = end_hooks::state(state);
        if self.cancel.is_cancelled() || crate::exit_guard::is_exiting() {
            return Err(TransportError::ExplicitClose);
        }
        if state == SrtSocketState::Connected {
            return Err(TransportError::Backpressure {
                msg: format!(
                    "{RECEIVER_BEHIND}: {left} bytes were not acknowledged before the \
                     connection closed"
                ),
                errno_code: Some(SrtErrno::Async.raw_code()),
            });
        }
        Err(TransportError::Broken {
            msg: format!("connection broken; {left} bytes were not acknowledged"),
            errno_code: Some(SrtErrno::Connection.raw_code()),
            cause: BrokenCause::Unspecified,
        })
    }

    /// In an end, bounds the next send by what the end has left. The timeout
    /// `begin_end` set holds until less than that is left.
    fn arm_a_send_of_an_end(&mut self) -> Result<(), TransportError> {
        let Some(end) = &mut self.end else {
            return Ok(());
        };
        match (end.clock.next_wait(), self.socket.as_mut()) {
            (Some(wait), Some(socket)) if wait < EndClock::IDLE => {
                #[cfg(test)]
                end_hooks::arming();
                // Refused only on a socket a cancel has closed or libsrt has
                // broken: no refusal of the end, the send that follows meets
                // the same and reports it.
                let _ = socket.set_send_timeout(Some(wait));
                Ok(())
            }
            (Some(_), _) => Ok(()),
            (None, _) => Err(end.clock.refuse(Some(SrtErrno::Async.raw_code()))),
        }
    }

    /// After a send of an end: keeps libsrt's count of what it has dropped
    /// as too late, for a `finish` that can no longer read it.
    fn keep_the_dropped_count(&mut self) {
        if let (Some(end), Some(socket)) = (&mut self.end, &self.socket)
            && !self.cancel.is_cancelled()
            && let Some(dropped) = socket.dropped_too_late()
        {
            end.dropped = dropped;
        }
    }
}

impl Transport for SrtTransport {
    fn send_bytes(&mut self, msg: &[u8]) -> Result<(), TransportError> {
        if msg.len() > self.max_payload {
            return Err(TransportError::TooLarge {
                len: msg.len(),
                max: self.max_payload,
            });
        }
        // Read before `slot()` borrows the socket.
        let (draining, send_failed) = (self.drain.is_some(), self.send_failed);
        if self.end.is_some() {
            self.slot()?;
            self.arm_a_send_of_an_end()?;
        }
        let socket = self.slot()?;
        if send_failed {
            return Err(TransportError::Closed);
        }
        let result = match socket.send(msg) {
            Ok(_) => Ok(()),
            Err(SendError::TimedOut) => Err(TransportError::Backpressure {
                msg: "send timed out".into(),
                // libsrt SRT_ETIMEOUT — typed as SrtErrno::Async major
                // category (6) by From<RawError>; recorded here so JNI/
                // UniFFI bindings can discriminate on the wire-level
                // code without parsing the message.
                errno_code: Some(SrtErrno::Async.raw_code()),
            }),
            Err(SendError::QueueFull) => Err(TransportError::Backpressure {
                msg: "send queue full".into(),
                errno_code: Some(SrtErrno::Async.raw_code()),
            }),
            Err(SendError::PayloadTooLarge { actual, .. }) => Err(TransportError::TooLarge {
                len: actual,
                max: self.max_payload,
            }),
            Err(SendError::ConnectionBroken) => {
                // What libsrt still holds in order is the receive side's to
                // read (see the type's docs): leave it the socket and fail
                // this side only. A read that fails holds nothing. The
                // state can still read `Connected` here: libsrt reports
                // the break to a call a moment before its state shows it.
                // A socket that reads `Closed` also reads `None` from
                // `held_in_order()` today; the state check holds if that ends.
                let state = socket.state();
                #[cfg(test)]
                let state = drain_hooks::state(state);
                if draining
                    || (state != SrtSocketState::Closed
                        && socket.held_in_order().is_some_and(|held| held > 0))
                {
                    self.send_failed = true;
                } else {
                    self.socket = None;
                }
                Err(TransportError::Broken {
                    msg: "connection broken".into(),
                    errno_code: Some(SrtErrno::Connection.raw_code()),
                    cause: BrokenCause::Unspecified,
                })
            }
            Err(SendError::System(e)) => {
                self.socket = None;
                Err(TransportError::Broken {
                    msg: format!("system error: {e}"),
                    // OS-level IO error — not a libsrt MJ_* code. None
                    // is the honest signal; bindings should treat
                    // None+Broken as "wire-level cause not exposed."
                    errno_code: None,
                    cause: BrokenCause::Unspecified,
                })
            }
            Err(SendError::Other { kind, message }) => {
                // SrtErrno::Async coarsens libsrt's async-class category. The only
                // sub-code that can reach this arm on a send is SRT_EASYNCSND
                // (send-buffer-full in non-blocking mode) — SRT_ETIMEOUT is
                // pre-consumed into SendError::TimedOut by From<RawError>, and
                // SRT_EASYNCRCV / SRT_EASYNCFAIL don't fire on srt_sendmsg2.
                // Everything else → broken (rebuild the transport).
                let errno_code = Some(kind.raw_code());
                if matches!(kind, SrtErrno::Async) {
                    Err(TransportError::Backpressure {
                        msg: message,
                        errno_code,
                    })
                } else {
                    self.socket = None;
                    Err(TransportError::Broken {
                        msg: message,
                        errno_code,
                        cause: BrokenCause::Unspecified,
                    })
                }
            }
        };
        self.keep_the_dropped_count();
        let e = match result {
            Ok(()) => return Ok(()),
            Err(e) => self.cancelled_or(e),
        };
        Err(match (e, &mut self.end) {
            (TransportError::Backpressure { errno_code, .. }, Some(end)) => {
                end.clock.refuse(errno_code)
            }
            (e, _) => e,
        })
    }

    fn max_payload(&self) -> usize {
        self.max_payload
    }

    fn is_alive(&self) -> bool {
        self.socket.is_some() && !self.send_failed && !self.cancel.is_cancelled()
    }

    /// See the type's docs, "The end of a sender". A cancel wakes a waiting
    /// send only once the close it runs has lingered; before that the send
    /// ends by its own wait, at most 1 s, and reports the cancel.
    fn begin_end(&mut self, left: Option<Duration>) -> bool {
        let Some(socket) = self.socket.as_mut() else {
            return false;
        };
        let linger = socket.linger().unwrap_or(Duration::ZERO);
        let own = EndClock::BUDGET.max(linger);
        let clock = EndClock::new(left.map_or(own, |left| left.min(own)));
        let wait = clock.next_wait().unwrap_or(Duration::ZERO);
        if socket.set_send_timeout(Some(wait)).is_err() {
            return false;
        }
        let dropped_before = socket.dropped_too_late().unwrap_or(0);
        self.end = Some(End {
            clock,
            linger,
            dropped_before,
            dropped: dropped_before,
        });
        true
    }

    fn finish(&mut self) -> Result<(), TransportError> {
        let r = self.wait_until_acknowledged();
        self.end = None;
        // The wait was the linger: a close with bytes left must not wait
        // again. After a cancel the socket is another thread's to close.
        if matches!(r, Err(TransportError::Backpressure { .. }))
            && let Some(socket) = self.socket.as_mut()
        {
            // Refused only where the close does not linger anyway.
            let _ = socket.disable_linger();
        }
        self.close();
        r
    }

    fn close(&mut self) {
        // Set BEFORE the socket goes: `SrtSocket::close` fires the same
        // cancel handle, so without this flag every later op would read
        // the latch and report `ExplicitClose` for our own close.
        self.closed = true;
        record_srt_end(&self.end_reason, EndReason::Cancelled);
        if let Some(mut socket) = self.socket.take() {
            if let Some(end) = &self.end {
                end.shorten_linger(&mut socket);
            }
            // SrtSocket::close consumes self and is infallible; the cancel handle consumes the srt_close rc.
            socket.close();
        }
    }

    /// Always `Some`: the handle is captured at construction and is
    /// independent of the socket slot, so it outlives every path that
    /// retires that slot (a cancel, a peer break, our own `close()`) and
    /// keeps reading the shared latch — the normative table's "a handle
    /// obtained after the cancel agrees". Gating it on `socket.is_some()`
    /// would hand a watchdog `None` exactly when it asks whether the
    /// transport it was watching was cancelled, and would contradict the
    /// inherent [`Self::srt_cancel_handle`], which never had an `Option`.
    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        Some(Arc::new(self.cancel.clone()) as Arc<dyn TransportCancel + Send + Sync>)
    }

    fn as_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }

    fn socket_stats(&self) -> Option<SocketStats> {
        let socket = self.socket.as_ref()?;
        let s = socket.stats().ok()?;
        Some(map_stats(&s))
    }

    fn peer_activity(&self) -> Option<u64> {
        self.socket.as_ref()?.peer_activity()
    }

    fn abandon(&mut self) {
        // This close does not linger, whatever an end had left.
        self.end = None;
        // A cancelled socket is closed by whoever cancelled it; `close()`
        // below then finds nothing to close and returns at once.
        if !self.cancel.is_cancelled()
            && let Some(socket) = self.socket.as_mut()
        {
            // Refused only on a socket libsrt has already broken, which
            // does not linger anyway.
            let _ = socket.disable_linger();
        }
        self.close();
    }
}

impl SrtTransport {
    /// Record the receive-side end a failed `recv_bytes` reports: a cancel
    /// (including the process-exit guard) is `Cancelled`, a broken link is
    /// `TransportFailed`. A timeout, a closed transport and the other
    /// non-terminal answers record nothing.
    fn record_recv_failure(&self, e: &TransportError) {
        match e {
            TransportError::ExplicitClose => {
                record_srt_end(&self.end_reason, EndReason::Cancelled);
            }
            TransportError::Broken { msg, .. } => record_srt_end(
                &self.end_reason,
                EndReason::TransportFailed { msg: msg.clone() },
            ),
            _ => {}
        }
    }

    fn recv_once(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        use crate::error::RecvError;
        // An empty destination is a no-op. libsrt rejects a
        // zero-length receive (`MJ_NOTSUP`, core.cpp `if (len <= 0)`), which
        // the catch-all arm below would report as Broken and tear the socket
        // down — for a call that asked for nothing. Same guard tst-tcp
        // carries; the conformance kit's `empty_recv_is_noop` row pins it.
        if buf.is_empty() {
            return Ok(0);
        }
        // A receive that finds the drain under way counts its timeout from
        // here; on a live connection no clock is read.
        let mut entered = self.drain.is_some().then(Instant::now);
        // When the receive below began, in the drain: its bound is judged
        // by that, not by a clock read after libsrt answered.
        let mut probed = entered;
        loop {
            let socket = self.slot()?;
            let result = match socket.recv(buf) {
                Ok(n) => Ok(n),
                Err(RecvError::TimedOut) => Err(TransportError::Backpressure {
                    msg: "recv timed out".into(),
                    errno_code: Some(SrtErrno::Async.raw_code()),
                }),
                Err(RecvError::ConnectionBroken) => {
                    // Peer hung up or mid-stream abort: first read what libsrt
                    // still holds in order. Broken then drives the managed
                    // decorator's reconnect; a caller-initiated close never
                    // reaches the end as Broken — `slot()` and `cancelled_or`
                    // turn it into ExplicitClose, which the decorator already
                    // treats as terminal.
                    if self.drain.is_none() {
                        entered = self.start_drain();
                        probed = entered;
                    }
                    match entered.zip(probed).map(|(at, p)| self.drain_step(at, p)) {
                        Some(DrainStep::Pause(pause)) => {
                            // Outside any libsrt operation, so an exit does
                            // not wait for it; `slot()` reads the cancel next.
                            #[cfg(test)]
                            drain_hooks::pause();
                            std::thread::sleep(pause);
                            probed = Some(Instant::now());
                            continue;
                        }
                        Some(DrainStep::TimedOut) => Err(TransportError::Backpressure {
                            msg: "recv timed out".into(),
                            errno_code: Some(SrtErrno::Async.raw_code()),
                        }),
                        Some(DrainStep::End) | None => {
                            self.drain = None;
                            self.socket = None;
                            Err(TransportError::Broken {
                                msg: "connection broken".into(),
                                errno_code: Some(SrtErrno::Connection.raw_code()),
                                cause: BrokenCause::Unspecified,
                            })
                        }
                    }
                }
                Err(RecvError::BufferTooSmall {
                    buf_len,
                    message_len,
                }) => {
                    // The caller passed a buf smaller than the incoming message.
                    // Surface as Broken — the receive shell is misconfigured (it
                    // should have sized buf to at least max_payload()).
                    self.socket = None;
                    Err(TransportError::Broken {
                        msg: format!("recv buf too small: {buf_len} < {message_len}"),
                        // Caller-misconfiguration shape, not a libsrt errno;
                        // pass None to keep the signal honest.
                        errno_code: None,
                        cause: BrokenCause::Unspecified,
                    })
                }
                Err(other) => {
                    // Catch-all for the remaining RecvError variants
                    // (`System(io::Error)`, `Other { kind, message }`, and
                    // any future #[non_exhaustive] additions). Carries the
                    // raw libsrt errno when the underlying typed variant
                    // exposes one; otherwise None.
                    let errno_code = match &other {
                        RecvError::Other { kind, .. } => Some(kind.raw_code()),
                        _ => None,
                    };
                    self.socket = None;
                    Err(TransportError::Broken {
                        msg: other.to_string(),
                        errno_code,
                        cause: BrokenCause::Unspecified,
                    })
                }
            };
            return result.map_err(|e| self.cancelled_or(e));
        }
    }

    /// Begin reading a broken connection on, unless a cancel is latched or
    /// exit has begun: the bound is one latency + [`DRAIN_SLACK`] from now,
    /// and the receive timeout is read once, here. Returns the drain's
    /// start, or `None` when there is no drain (a getter that fails counts
    /// as holding nothing).
    fn start_drain(&mut self) -> Option<Instant> {
        if self.cancel.is_cancelled() || crate::exit_guard::is_exiting() {
            return None;
        }
        let socket = self.socket.as_ref()?;
        let latency = socket.recv_latency()?;
        #[cfg(test)]
        let latency = drain_hooks::latency(latency);
        let recv_timeout = socket.recv_timeout()?;
        let now = Instant::now();
        self.drain = Some(Drain {
            until: now + latency + DRAIN_SLACK,
            recv_timeout,
        });
        Some(now)
    }

    /// The drain's next step after a "connection broken" answer, for a
    /// receive that entered the drain at `entered` and whose last read of
    /// libsrt began at `probed`. Only `Closed` ends it
    /// on the state: libsrt reports the break to a receive a moment before
    /// its state reads `Broken`, so a step in that moment reads `Connected`.
    ///
    /// The bound ends the drain only for a read that began at or after it:
    /// one that began before says nothing of a message that fell due while
    /// this thread did not run, so one more read follows, without a pause.
    fn drain_step(&self, entered: Instant, probed: Instant) -> DrainStep {
        let (Some(drain), Some(socket)) = (self.drain, self.socket.as_ref()) else {
            return DrainStep::End;
        };
        #[cfg(test)]
        drain_hooks::probed();
        let now = Instant::now();
        let state = socket.state();
        #[cfg(test)]
        let state = drain_hooks::state(state);
        // A socket that reads `Closed` also reads `None` from
        // `held_in_order()` today; the `Closed` check holds if that ends.
        if probed >= drain.until
            || state == SrtSocketState::Closed
            || socket.held_in_order().is_none_or(|held| held <= 0)
        {
            return DrainStep::End;
        }
        let mut pause = DRAIN_PAUSE.min(drain.until.saturating_duration_since(now));
        if let Some(timeout) = drain.recv_timeout {
            let left = (entered + timeout).saturating_duration_since(now);
            if left.is_zero() {
                return DrainStep::TimedOut;
            }
            // A receive never answers `Backpressure` before its timeout.
            pause = pause.min(left);
        }
        DrainStep::Pause(pause)
    }
}

impl tst_core::transport::RecvTransport for SrtTransport {
    fn recv_bytes(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        let r = self.recv_once(buf);
        if let Err(e) = &r {
            self.record_recv_failure(e);
        }
        r
    }

    fn max_payload(&self) -> usize {
        // Recv-side deliverable ceiling (see RecvTransport::max_payload
        // in tst-core). SRTO_PAYLOADSIZE is a local option — a foreign
        // peer at the live-mode max delivers 1456-byte messages
        // regardless of our local value, and on vendored libsrt 1.5.7
        // srt_recvmsg SILENTLY TRUNCATES to the caller's buffer (the
        // BufferTooSmall→Broken mapping appears unreachable; kept as
        // defence). The max() keeps an explicitly-configured larger
        // value honored. The send-side Transport::max_payload keeps
        // returning the local budget.
        self.max_payload.max(SRT_LIVE_MAX_PAYLOAD)
    }

    fn is_alive(&self) -> bool {
        <Self as Transport>::is_alive(self)
    }

    fn close(&mut self) {
        <Self as tst_core::transport::Transport>::close(self);
    }

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        <Self as tst_core::transport::Transport>::cancel_handle(self)
    }

    fn as_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }

    fn socket_stats(&self) -> Option<SocketStats> {
        <Self as tst_core::transport::Transport>::socket_stats(self)
    }

    fn end_reason_handle(&self) -> Option<EndReasonHandle> {
        Some(self.end_reason.clone())
    }
}

impl Drop for SrtTransport {
    fn drop(&mut self) {
        self.close();
    }
}

/// Test hooks inside a sender's end, on the pattern of [`drain_hooks`].
#[cfg(test)]
pub(crate) mod end_hooks {
    use crate::SrtSocketState;
    use std::cell::Cell;

    type StateHook = fn(SrtSocketState) -> SrtSocketState;

    std::thread_local! {
        /// At the state read that ends `finish`'s wait with bytes left:
        /// gets the state read and returns the one used.
        pub(crate) static STATE: Cell<Option<StateHook>> = const { Cell::new(None) };
        /// Right before a send of an end sets its timeout.
        pub(crate) static ARMING: Cell<Option<fn()>> = const { Cell::new(None) };
    }

    pub(crate) fn state(read: SrtSocketState) -> SrtSocketState {
        match STATE.with(Cell::take) {
            Some(hook) => hook(read),
            None => read,
        }
    }

    pub(crate) fn arming() {
        if let Some(hook) = ARMING.with(Cell::take) {
            hook();
        }
    }
}

/// Test hooks inside the drain, on the `dial_hooks` pattern: each runs on
/// the thread that armed it, at its first chance only (it is taken before
/// it runs).
#[cfg(test)]
pub(crate) mod drain_hooks {
    use crate::SrtSocketState;
    use std::cell::Cell;
    use std::time::Duration;

    type LatencyHook = fn(Duration) -> Duration;
    type StateHook = fn(SrtSocketState) -> SrtSocketState;

    std::thread_local! {
        /// At the drain's start: gets the latency read and returns the one
        /// the drain uses.
        pub(crate) static LATENCY: Cell<Option<LatencyHook>> = const { Cell::new(None) };
        /// Right before a pause.
        pub(crate) static PAUSE: Cell<Option<fn()>> = const { Cell::new(None) };
        /// After a receive read the break, before the drain step reads its
        /// clock.
        pub(crate) static PROBED: Cell<Option<fn()>> = const { Cell::new(None) };
        /// At a state read after libsrt reported the break (a drain step,
        /// or a send that met the break): gets the state read and returns
        /// the one used.
        pub(crate) static STATE: Cell<Option<StateHook>> = const { Cell::new(None) };
    }

    pub(crate) fn latency(read: Duration) -> Duration {
        match LATENCY.with(Cell::take) {
            Some(hook) => hook(read),
            None => read,
        }
    }

    pub(crate) fn state(read: SrtSocketState) -> SrtSocketState {
        match STATE.with(Cell::take) {
            Some(hook) => hook(read),
            None => read,
        }
    }

    pub(crate) fn pause() {
        if let Some(hook) = PAUSE.with(Cell::take) {
            hook();
        }
    }

    pub(crate) fn probed() {
        if let Some(hook) = PROBED.with(Cell::take) {
            hook();
        }
    }
}

/// Map the libsrt-flavored `crate::socket::SrtStats` into the abstract
/// `tst_core::transport::SocketStats`. Unit conversions:
/// * RTT: `Duration` → microseconds, saturating at `u32::MAX`.
/// * Bandwidth: libsrt-side u64 bps is passed through; the redundant
///   `mbps_estimated_bandwidth` f64 field is multiplied by 1e6 and
///   saturated into `link_bandwidth_bps`.
/// * Send-side byte loss: libsrt doesn't export `byteSndLossTotal`, so
///   the abstract struct has no `bytes_lost_send` field. The local
///   `SrtStats::bytes_lost_send_side` is always 0 today and is dropped.
fn map_stats(s: &crate::socket::SrtStats) -> SocketStats {
    let rtt_us = u32::try_from(s.rtt.as_micros()).unwrap_or(u32::MAX);
    let link_bandwidth_bps =
        if s.mbps_estimated_bandwidth.is_finite() && s.mbps_estimated_bandwidth >= 0.0 {
            let scaled = s.mbps_estimated_bandwidth * 1e6;
            if scaled >= u64::MAX as f64 {
                u64::MAX
            } else {
                scaled.round() as u64
            }
        } else {
            0
        };
    // `#[non_exhaustive]` blocks the `SocketStats { ... }` struct-literal
    // form from outside tst-core (Rust E0639), and `..Default::default()`
    // doesn't lift the restriction outside the defining crate. Default-
    // and-assign is the only pattern that preserves the #[non_exhaustive]
    // forward-compatibility guarantee.
    let mut out = SocketStats::default();
    out.rtt_us = rtt_us;
    out.send_bandwidth_bps = s.send_bandwidth_bps;
    out.recv_bandwidth_bps = s.recv_bandwidth_bps;
    out.link_bandwidth_bps = link_bandwidth_bps;
    out.bytes_sent = s.bytes_sent;
    out.packets_sent = s.packets_sent;
    out.bytes_received = s.bytes_received;
    out.packets_received = s.packets_received;
    out.bytes_lost_recv = s.bytes_lost_recv_side;
    out.packets_lost_recv = s.packets_lost_recv_side;
    out.packets_lost_send = s.packets_lost_send_side;
    out.packets_retransmitted = s.packets_retransmitted;
    out.packets_dropped_send = s.packets_dropped_send_side;
    out.packets_dropped_recv = s.packets_dropped_recv_side;
    out.send_buffer_packets = s.send_buffer_packets;
    out.recv_buffer_packets = s.recv_buffer_packets;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt_transport_max_payload_matches_default() {
        // Without an actual connected SrtSocket, just verify the constant.
        // SrtTransport::DEFAULT_PAYLOAD == 1316 (libsrt default).
        assert_eq!(
            SrtTransport::DEFAULT_PAYLOAD,
            tst_core::mpegts::common::SRT_TS_BUNDLE_BYTES
        );
        // Cross-check the literal value to catch unrelated regressions.
        assert_eq!(SrtTransport::DEFAULT_PAYLOAD, 1316);
    }

    /// `SrtErrno::raw_code()` produces the libsrt
    /// MJ_* major-category integers the `errno_code` field on
    /// `TransportError::{Backpressure, Broken}` carries. Bindings that
    /// pattern-match on these codes need them stable across releases —
    /// the return value is always in the `0..=7` range (or the major
    /// component of an unknown errno).
    #[test]
    fn srt_errno_raw_code_maps_to_libsrt_major() {
        assert_eq!(SrtErrno::Setup.raw_code(), 1);
        assert_eq!(SrtErrno::Connection.raw_code(), 2);
        assert_eq!(SrtErrno::SystemRes.raw_code(), 3);
        assert_eq!(SrtErrno::FileSystem.raw_code(), 4);
        assert_eq!(SrtErrno::Notsup.raw_code(), 5);
        assert_eq!(SrtErrno::Async.raw_code(), 6);
        assert_eq!(SrtErrno::PeerError.raw_code(), 7);
        // Unknown(raw) folds back to the major category
        // via `raw / 1000`. Bindings that match on `code <= 7` should
        // see 6 here, not the full encoded 6002. Callers that need the
        // raw sub-code can match `SrtErrno::Unknown(raw)` directly.
        assert_eq!(SrtErrno::Unknown(6002).raw_code(), 6);
        // Sub-code 0 (i.e., raw == major exactly) still produces major.
        assert_eq!(SrtErrno::Unknown(5000).raw_code(), 5);
        // Defensive: out-of-range major still folds (caller decides
        // what to do with an unrecognized major).
        assert_eq!(SrtErrno::Unknown(99999).raw_code(), 99);
    }

    /// The end of a sender whose receiver reads nothing.
    mod end {
        use super::*;
        use crate::config::SrtSocketConfig;
        use crate::options::MaxBandwidth;
        use crate::{SrtListener, SrtListenerBuilder};
        use std::sync::mpsc;
        use tst_pipeline::{Sender, SenderConfig, ShellErrorKind};
        use tst_test_helpers::timing::scaled;

        /// A sender connected to a listener that never accepts it and so
        /// never reads; `None` when loopback is unavailable.
        fn unread(linger: Option<Duration>) -> Option<(SrtTransport, SrtListener)> {
            unread_with(linger, false)
        }

        /// `too_late_drop` is the receiver's setting: libsrt's sender drops by
        /// what the peer asks for.
        fn unread_with(
            linger: Option<Duration>,
            too_late_drop: bool,
        ) -> Option<(SrtTransport, SrtListener)> {
            if std::env::var_os("SKIP_LOOPBACK").is_some() {
                eprintln!("SKIP: loopback unavailable");
                return None;
            }
            let listener = SrtListenerBuilder::new()
                .recv_buf_bytes(1 << 20)
                .too_late_packet_drop(too_late_drop)
                .bind("127.0.0.1:0")
                .expect("bind");
            let config = SrtSocketConfig {
                linger,
                send_buf_bytes: Some(1 << 20),
                send_timeout: Some(Duration::from_millis(100)),
                ..SrtSocketConfig::default()
            };
            let socket = SrtSocket::connect_with(&config, listener.local_addr().expect("address"))
                .expect("connect");
            Some((SrtTransport::new(socket), listener))
        }

        fn fill(t: &mut SrtTransport) {
            let e = (0..1_000_000)
                .find_map(|_| t.send_bytes(&[0x47; 1316]).err())
                .expect("the send buffer fills");
            assert!(matches!(e, TransportError::Backpressure { .. }), "{e:?}");
        }

        #[test]
        fn an_srt_finish_without_a_send_timeout_is_bounded_loopback() {
            let Some((mut t, _listener)) = unread(Some(Duration::ZERO)) else {
                return;
            };
            fill(&mut t);
            t.socket
                .as_mut()
                .expect("connected")
                .set_send_timeout(None)
                .expect("no send timeout");
            // A finish without a bound would hold the test for ever.
            let cancel = t.srt_cancel_handle();
            let (over, still_running) = mpsc::channel::<()>();
            let watchdog = std::thread::spawn(move || {
                if still_running.recv_timeout(Duration::from_secs(20)).is_err() {
                    cancel.cancel();
                }
            });

            let mut sender = Sender::new(t, SenderConfig::default());
            // One packet: the sender holds it until the end.
            let mut ts = [0xff; 188];
            ts[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
            sender.send_ts(&ts).expect("held");
            let began = Instant::now();
            let e = sender.finish().expect_err("nobody reads");
            let took = began.elapsed();
            let _ = over.send(());
            watchdog.join().expect("watchdog");
            assert_eq!(e.kind, ShellErrorKind::Backpressure, "{e}");
            assert!(e.to_string().contains("1 bundle was not sent"), "{e}");
            // 1 s for the refused send, 1 s for what was sent before it.
            assert!(
                (2 * EndClock::IDLE..scaled(Duration::from_secs(3))).contains(&took),
                "{took:?}"
            );
        }

        #[test]
        fn a_refused_send_of_an_end_is_final_loopback() {
            let Some((mut t, _listener)) = unread(None) else {
                return;
            };
            fill(&mut t);
            // The send may wait for what is left, not for the full second.
            assert!(t.begin_end(Some(Duration::from_millis(1_200))));
            std::thread::sleep(Duration::from_millis(900));
            let began = Instant::now();
            let first = t.send_bytes(&[0x47; 1316]).unwrap_err();
            let waited = began.elapsed();
            assert!(
                matches!(first, TransportError::Backpressure { .. }),
                "{first:?}"
            );
            assert!(waited < scaled(Duration::from_millis(800)), "{waited:?}");
            let began = Instant::now();
            let second = t.send_bytes(&[0x47; 1316]).unwrap_err();
            assert!(
                matches!(second, TransportError::Backpressure { .. }),
                "{second:?}"
            );
            assert!(
                began.elapsed() < scaled(Duration::from_millis(100)),
                "it waited again"
            );
        }

        /// The bytes a report names.
        fn reported(e: &TransportError) -> usize {
            e.to_string()
                .split(|c: char| !c.is_ascii_digit())
                .find_map(|n| n.parse().ok())
                .unwrap_or_else(|| panic!("no count in {e}"))
        }

        #[test]
        fn srt_finish_reports_what_the_receiver_has_not_acknowledged_loopback() {
            let linger = Duration::from_secs(1);
            let Some((mut t, _listener)) = unread(Some(linger)) else {
                return;
            };
            fill(&mut t);
            assert!(t.begin_end(None));
            let began = Instant::now();
            let e = t.finish().expect_err("nobody reads");
            let took = began.elapsed();
            assert!(
                matches!(&e, TransportError::Backpressure { msg, .. }
                    if msg.starts_with(RECEIVER_BEHIND)
                        && msg.ends_with("bytes were not acknowledged before the connection closed")),
                "{e:?}"
            );
            let left = reported(&e);
            assert!(left > 0 && left.is_multiple_of(1316), "{left}");
            // As long as the linger, and the close does not linger again.
            assert!(
                (linger..scaled(Duration::from_millis(1_900))).contains(&took),
                "{took:?}"
            );
        }

        /// Set to 0 or never set: libsrt reads both back as 0.
        #[test]
        fn srt_finish_without_a_linger_waits_1_s_for_a_receiver_that_stopped_loopback() {
            for linger in [None, Some(Duration::ZERO)] {
                let Some((mut t, _listener)) = unread(linger) else {
                    return;
                };
                fill(&mut t);
                assert!(t.begin_end(None));
                let began = Instant::now();
                let e = t.finish().expect_err("nobody reads");
                let took = began.elapsed();
                assert!(matches!(e, TransportError::Backpressure { .. }), "{e:?}");
                assert!(reported(&e) > 0, "{e}");
                assert!(
                    (EndClock::IDLE..scaled(Duration::from_millis(1_900))).contains(&took),
                    "{linger:?}: {took:?}"
                );
            }
        }

        /// Everything is acknowledged steadily, over a link too slow for what
        /// is queued.
        #[test]
        fn srt_finish_without_a_linger_takes_5_s_at_most_loopback() {
            if std::env::var_os("SKIP_LOOPBACK").is_some() {
                eprintln!("SKIP: loopback unavailable");
                return;
            }
            let mut listener = SrtListenerBuilder::new()
                .too_late_packet_drop(false)
                .bind("127.0.0.1:0")
                .expect("bind");
            let addr = listener.local_addr().expect("address");
            let reader = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().expect("accept");
                let mut buf = [0; 1500];
                while socket.recv(&mut buf).is_ok() {}
            });
            let config = SrtSocketConfig {
                max_bandwidth: Some(MaxBandwidth::Limited(50_000)),
                ..SrtSocketConfig::default()
            };
            let mut t = SrtTransport::new(SrtSocket::connect_with(&config, addr).expect("connect"));
            // About 13 s of sending.
            for _ in 0..500 {
                t.send_bytes(&[0x47; 1316])
                    .expect("the send buffer has room");
            }
            assert!(t.begin_end(None));
            let began = Instant::now();
            let e = t.finish().expect_err("the link is too slow");
            let took = began.elapsed();
            reader.join().expect("reader");
            assert!(matches!(e, TransportError::Backpressure { .. }), "{e:?}");
            assert!(
                (EndClock::BUDGET - ACKNOWLEDGED_PAUSE..scaled(Duration::from_secs(7)))
                    .contains(&took),
                "{took:?}"
            );
        }

        /// Only `finish` waits for the receiver without a linger.
        #[test]
        fn an_srt_close_without_a_linger_does_not_wait_loopback() {
            type End = fn(Sender<SrtTransport>);
            let ends: [(&str, End); 2] = [("close", |mut s| s.close()), ("drop", drop)];
            for (name, end) in ends {
                for linger in [None, Some(Duration::ZERO)] {
                    let Some((mut t, _listener)) = unread(linger) else {
                        return;
                    };
                    fill(&mut t);
                    let sender = Sender::new(t, SenderConfig::default());
                    let began = Instant::now();
                    end(sender);
                    let took = began.elapsed();
                    assert!(
                        took < scaled(Duration::from_millis(500)),
                        "{name}, {linger:?}: {took:?}"
                    );
                }
            }
        }

        #[test]
        fn a_cancel_during_srt_finish_reads_the_cancel_loopback() {
            let Some((mut t, _listener)) = unread(Some(Duration::from_secs(5))) else {
                return;
            };
            fill(&mut t);
            assert!(t.begin_end(None));
            let cancel = t.srt_cancel_handle();
            let watchdog = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                cancel.cancel();
            });
            let began = Instant::now();
            let e = t.finish().expect_err("cancelled");
            let took = began.elapsed();
            assert!(matches!(e, TransportError::ExplicitClose), "{e:?}");
            assert!(took < scaled(Duration::from_millis(1_500)), "{took:?}");
            watchdog.join().expect("watchdog");
        }

        std::thread_local! {
            /// The cancel a hook of the end fires.
            static CANCEL: std::cell::RefCell<Option<tst_core::ResourceCancel>> =
                const { std::cell::RefCell::new(None) };
        }

        fn cancel_now() {
            CANCEL
                .with(|c| c.borrow_mut().take())
                .expect("a cancel to fire")
                .cancel();
        }

        /// A cancel that lands as the wait ends, with bytes left: the socket's
        /// state then reads `Closed`, and that is the cancel, not a lost
        /// connection.
        #[test]
        fn a_cancel_as_srt_finish_reads_the_state_reads_the_cancel_loopback() {
            fn cancel_at_the_state_read(_read: SrtSocketState) -> SrtSocketState {
                cancel_now();
                // What a read after the cancel gives.
                SrtSocketState::Closed
            }
            let Some((mut t, _listener)) = unread(None) else {
                return;
            };
            fill(&mut t);
            assert!(t.begin_end(None));
            CANCEL.with(|c| *c.borrow_mut() = Some(t.srt_cancel_handle()));
            super::super::end_hooks::STATE.with(|h| h.set(Some(cancel_at_the_state_read)));
            let r = t.finish();
            assert!(
                super::super::end_hooks::STATE
                    .with(std::cell::Cell::get)
                    .is_none(),
                "the wait did not end with bytes left"
            );
            assert!(matches!(r, Err(TransportError::ExplicitClose)), "{r:?}");
        }

        /// A cancel that lands as a send of the end sets its timeout (under
        /// 1 s of the end is left): the send reads the cancel, not a receiver
        /// that did not keep up.
        #[test]
        fn a_cancel_as_a_send_of_an_srt_end_is_armed_reads_the_cancel_loopback() {
            let Some((mut t, _listener)) = unread(None) else {
                return;
            };
            assert!(t.begin_end(Some(Duration::from_millis(999))));
            CANCEL.with(|c| *c.borrow_mut() = Some(t.srt_cancel_handle()));
            super::super::end_hooks::ARMING.with(|h| h.set(Some(cancel_now)));
            let r = t.send_bytes(&[0x47; 1316]);
            assert!(
                super::super::end_hooks::ARMING
                    .with(std::cell::Cell::get)
                    .is_none(),
                "the row's precondition is not met: the send set no timeout"
            );
            assert!(matches!(r, Err(TransportError::ExplicitClose)), "{r:?}");
        }

        /// A connection lost before such a send: the send reports the loss,
        /// as a send outside an end does.
        #[test]
        fn a_send_of_an_srt_end_on_a_lost_connection_reads_broken_loopback() {
            let Some((mut t, mut listener)) = unread(None) else {
                return;
            };
            let (peer, _) = listener.accept().expect("accept");
            assert!(t.begin_end(Some(Duration::from_millis(999))));
            peer.close();
            let socket = t.socket.as_ref().expect("connected");
            let deadline = Instant::now() + scaled(Duration::from_secs(10));
            while socket.state() == SrtSocketState::Connected {
                assert!(Instant::now() < deadline, "the close never showed");
                std::thread::sleep(Duration::from_millis(1));
            }
            let left = t.end.as_ref().expect("begun").clock.left();
            assert!(
                !left.is_zero(),
                "the row's precondition is not met: the end's time ran out before the send"
            );
            let r = t.send_bytes(&[0x47; 1316]);
            assert!(matches!(r, Err(TransportError::Broken { .. })), "{r:?}");
        }

        /// What was left is not known after the cancel closed the socket.
        #[test]
        fn srt_finish_after_a_cancel_reads_the_cancel_loopback() {
            type Fire = fn(&dyn TransportCancel);
            let fires: [(&str, Fire); 2] = [("cancel", |c| c.cancel()), ("wake", |c| c.wake())];
            for (name, fire) in fires {
                for linger in [None, Some(Duration::from_secs(1))] {
                    let Some((mut t, _listener)) = unread(linger) else {
                        return;
                    };
                    fill(&mut t);
                    fire(&*Transport::cancel_handle(&t).expect("a cancel handle"));
                    let r = t.finish();
                    assert!(
                        matches!(r, Err(TransportError::ExplicitClose)),
                        "{name}, {linger:?}: {r:?}"
                    );
                    assert!(t.finish().is_ok(), "{name}: it has ended");
                }
            }
        }

        #[test]
        fn srt_finish_on_a_lost_connection_reads_broken_loopback() {
            let Some((mut t, listener)) = unread(Some(Duration::from_secs(5))) else {
                return;
            };
            fill(&mut t);
            assert!(t.begin_end(None));
            // The unaccepted connection goes with its listener.
            drop(listener);
            let began = Instant::now();
            let e = t.finish().expect_err("the connection is gone");
            // The end of the connection ends the wait, not the 5 s linger.
            assert!(began.elapsed() < scaled(Duration::from_secs(3)));
            assert!(
                matches!(&e, TransportError::Broken { msg, .. }
                    if msg.contains("bytes were not acknowledged")),
                "{e:?}"
            );
        }

        /// Waits until libsrt has removed the socket of a lost connection.
        fn wait_until_removed(t: &SrtTransport) {
            let socket = t.socket.as_ref().expect("not closed by us");
            let deadline = Instant::now() + scaled(Duration::from_secs(20));
            while socket.unacknowledged().is_some() {
                assert!(Instant::now() < deadline, "libsrt kept the socket");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// A connection that was lost and removed with `read`: whether the
        /// receiver had read and acknowledged everything first.
        fn removed(read: bool) -> Option<SrtTransport> {
            let (mut t, mut listener) = unread(None)?;
            if read {
                let (mut peer, _) = listener.accept().expect("accept");
                t.send_bytes(&[0x47; 1316]).expect("sent");
                peer.recv(&mut [0; 1500]).expect("the receiver reads it");
                let deadline = Instant::now() + scaled(Duration::from_secs(20));
                while t.socket.as_ref().expect("connected").unacknowledged() != Some(0) {
                    assert!(Instant::now() < deadline, "never acknowledged");
                    std::thread::sleep(Duration::from_millis(5));
                }
                peer.close();
            } else {
                fill(&mut t);
            }
            drop(listener);
            wait_until_removed(&t);
            Some(t)
        }

        fn assert_not_known(r: Result<(), TransportError>, case: &str) {
            assert!(
                matches!(&r, Err(TransportError::Broken { msg, .. })
                    if msg.contains("what the receiver got is not known")),
                "{case}: {r:?}"
            );
        }

        #[test]
        fn srt_finish_on_a_removed_connection_reads_broken_loopback() {
            for read in [false, true] {
                for begun in [false, true] {
                    let Some(mut t) = removed(read) else {
                        return;
                    };
                    if begun {
                        t.begin_end(None);
                    }
                    let case = format!("read {read}, begun {begun}");
                    assert_not_known(t.finish(), &case);
                    assert!(t.finish().is_ok(), "{case}: it has ended");
                }
            }
        }

        /// The send reported the loss; `finish` does not take it back.
        #[test]
        fn srt_finish_after_a_send_met_the_loss_reads_broken_loopback() {
            let Some(mut t) = removed(true) else {
                return;
            };
            let e = t.send_bytes(&[0x47; 1316]).expect_err("no connection");
            assert!(matches!(e, TransportError::Broken { .. }), "{e:?}");
            assert_not_known(t.finish(), "after the send");
        }

        #[test]
        fn a_cancel_of_a_removed_srt_connection_reads_the_cancel_loopback() {
            for sent in [false, true] {
                let Some(mut t) = removed(true) else {
                    return;
                };
                t.srt_cancel_handle().cancel();
                if sent {
                    let e = t.send_bytes(&[0x47; 1316]).expect_err("cancelled");
                    assert!(matches!(e, TransportError::ExplicitClose), "{e:?}");
                }
                let r = t.finish();
                assert!(
                    matches!(r, Err(TransportError::ExplicitClose)),
                    "sent {sent}: {r:?}"
                );
            }
        }

        /// The close fires the socket's cancel and leaves no socket either.
        #[test]
        fn srt_finish_after_our_own_close_is_quiet_loopback() {
            type End = fn(&mut SrtTransport);
            let ends: [(&str, End); 2] = [("close", |t| t.close()), ("abandon", |t| t.abandon())];
            for (name, end) in ends {
                let Some((mut live, _listener)) = unread(None) else {
                    return;
                };
                end(&mut live);
                assert_eq!(live.finish(), Ok(()), "{name}");
                let mut lost = removed(true).expect("loopback is available");
                end(&mut lost);
                assert_eq!(lost.finish(), Ok(()), "{name}, removed");
            }
        }

        /// libsrt drops at a send what it could not deliver for about 1 s: the
        /// report counts what it dropped since the end began, and not what it
        /// dropped before.
        #[test]
        fn srt_finish_reports_what_libsrt_dropped_loopback() {
            for drops_in_the_end in [true, false] {
                let Some((mut t, _listener)) = unread_with(Some(Duration::ZERO), true) else {
                    return;
                };
                fill(&mut t);
                std::thread::sleep(Duration::from_millis(1_300));
                if drops_in_the_end {
                    assert!(t.begin_end(None));
                }
                t.send_bytes(&[0x47; 1316]).expect("the drop makes room");
                if !drops_in_the_end {
                    assert!(t.begin_end(None));
                }
                let socket = t.socket.as_ref().expect("connected");
                let held = socket.unacknowledged().expect("held");
                let dropped = socket.dropped_too_late().expect("dropped");
                assert!(held > 0 && held.is_multiple_of(1316), "{held}");
                assert!(dropped > 0 && dropped.is_multiple_of(1316), "{dropped}");

                let e = t.finish().expect_err("nobody reads");
                assert!(matches!(e, TransportError::Backpressure { .. }), "{e:?}");
                let expected = held + if drops_in_the_end { dropped } else { 0 };
                assert_eq!(reported(&e) as u64, expected, "{drops_in_the_end}");
            }
        }

        /// The caller's address and its SRT socket id, as the listener's
        /// packets name it.
        type RelayCaller = (std::net::SocketAddr, [u8; 4]);

        /// A UDP relay in front of a listener, standing for the network
        /// between two hosts: it forwards both ways, and [`Relay::shutdown`]
        /// sends the caller the SHUTDOWN packet a peer's close sends. A close
        /// of the peer in this process would also wake libsrt's clean-up
        /// thread, which removes a broken socket at once.
        struct Relay {
            addr: std::net::SocketAddr,
            near: std::net::UdpSocket,
            caller: Arc<std::sync::Mutex<Option<RelayCaller>>>,
            done: Arc<std::sync::atomic::AtomicBool>,
        }

        impl Relay {
            fn to(listener: std::net::SocketAddr) -> Self {
                use std::net::UdpSocket;
                use std::sync::atomic::Ordering;
                let near = UdpSocket::bind("127.0.0.1:0").expect("bind");
                let far = UdpSocket::bind("127.0.0.1:0").expect("bind");
                far.connect(listener).expect("connect");
                for socket in [&near, &far] {
                    socket
                        .set_read_timeout(Some(Duration::from_millis(50)))
                        .expect("a read timeout");
                }
                let relay = Self {
                    addr: near.local_addr().expect("address"),
                    near: near.try_clone().expect("clone"),
                    caller: Arc::default(),
                    done: Arc::default(),
                };
                let (up_far, up_caller, up_done) = (
                    far.try_clone().expect("clone"),
                    Arc::clone(&relay.caller),
                    Arc::clone(&relay.done),
                );
                let up_near = near.try_clone().expect("clone");
                std::thread::spawn(move || {
                    let mut buf = [0; 2048];
                    while !up_done.load(Ordering::SeqCst) {
                        if let Ok((n, from)) = up_near.recv_from(&mut buf) {
                            up_caller.lock().unwrap().get_or_insert((from, [0; 4])).0 = from;
                            let _ = up_far.send(&buf[..n]);
                        }
                    }
                });
                let (caller, done) = (Arc::clone(&relay.caller), Arc::clone(&relay.done));
                std::thread::spawn(move || {
                    let mut buf = [0; 2048];
                    while !done.load(Ordering::SeqCst) {
                        let Ok(n) = far.recv(&mut buf) else { continue };
                        let to = caller.lock().unwrap().as_mut().map(|c| {
                            if n >= 16 {
                                c.1.copy_from_slice(&buf[12..16]);
                            }
                            c.0
                        });
                        if let Some(to) = to {
                            let _ = near.send_to(&buf[..n], to);
                        }
                    }
                });
                relay
            }

            /// What the caller gets when its peer closes: a SHUTDOWN control
            /// packet for its socket.
            fn shutdown(&self) {
                let (to, id) = self.caller.lock().unwrap().expect("a caller");
                let mut packet = [0u8; 20];
                packet[..2].copy_from_slice(&[0x80, 0x05]);
                packet[12..16].copy_from_slice(&id);
                self.near.send_to(&packet, to).expect("sent");
            }
        }

        impl Drop for Relay {
            fn drop(&mut self) {
                self.done.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        /// A send of the end made libsrt drop; the receiver then took and
        /// acknowledged the rest and left. libsrt refuses its statistics for
        /// the broken connection while it still answers 0 bytes held: the
        /// drop is counted from the last answer it gave. Without a drop the
        /// same end is a success.
        #[test]
        fn srt_finish_counts_a_drop_of_the_end_after_the_receiver_left_loopback() {
            if std::env::var_os("SKIP_LOOPBACK").is_some() {
                eprintln!("SKIP: loopback unavailable");
                return;
            }
            for drops in [true, false] {
                let mut listener = SrtListenerBuilder::new()
                    .too_late_packet_drop(true)
                    .bind("127.0.0.1:0")
                    .expect("bind");
                let relay = Relay::to(listener.local_addr().expect("address"));
                let (leave, stay) = mpsc::channel::<()>();
                let reader = std::thread::spawn(move || {
                    let (mut peer, _) = listener.accept().expect("accept");
                    peer.set_recv_timeout(Some(Duration::from_millis(20)))
                        .expect("a receive timeout");
                    while stay.try_recv().is_err() {
                        let _ = peer.recv(&mut [0; 1500]);
                    }
                });
                // A link slower than what is queued keeps a backlog in
                // libsrt's send buffer while the receiver reads all it gets.
                let config = SrtSocketConfig {
                    linger: Some(Duration::ZERO),
                    max_bandwidth: Some(MaxBandwidth::Limited(50_000)),
                    ..SrtSocketConfig::default()
                };
                let socket = SrtSocket::connect_with(&config, relay.addr).expect("connect");
                let mut t = SrtTransport::new(socket);
                if drops {
                    // About 5 s of sending.
                    for _ in 0..200 {
                        t.send_bytes(&[0x47; 1316]).expect("room");
                    }
                    // libsrt drops at a send what it has held for over 1 s.
                    std::thread::sleep(Duration::from_millis(1_300));
                }
                assert!(t.begin_end(None));
                t.send_bytes(&[0x47; 1316]).expect("sent");
                let socket = t.socket.as_ref().expect("connected");
                let dropped = socket.dropped_too_late().expect("dropped");
                assert_eq!(
                    dropped > 0,
                    drops,
                    "the row's precondition is not met: libsrt dropped {dropped} bytes, drops {drops}"
                );

                let deadline = Instant::now() + scaled(Duration::from_secs(10));
                while socket.unacknowledged() != Some(0) {
                    assert!(Instant::now() < deadline, "never acknowledged");
                    std::thread::sleep(Duration::from_millis(5));
                }
                relay.shutdown();
                // No pause: libsrt's clean-up thread removes the socket at
                // its next pass, within a second.
                while socket.state() == SrtSocketState::Connected {
                    assert!(Instant::now() < deadline, "the close never showed");
                    std::thread::yield_now();
                }
                assert_eq!(
                    (socket.unacknowledged(), socket.dropped_too_late()),
                    (Some(0), None),
                    "the row's precondition is not met: a broken connection that libsrt \
                     still holds answers for its bytes and refuses its statistics"
                );

                let r = t.finish();
                leave.send(()).expect("the reader runs");
                reader.join().expect("reader");
                if drops {
                    let e = r.expect_err("libsrt dropped data of this end");
                    assert!(
                        matches!(&e, TransportError::Broken { msg, .. }
                            if msg.contains("bytes were not acknowledged")),
                        "{e:?}"
                    );
                    assert_eq!(reported(&e) as u64, dropped);
                } else {
                    assert_eq!(r, Ok(()));
                }
            }
        }

        #[test]
        fn abandoning_an_srt_end_does_not_linger_loopback() {
            let Some((mut t, _listener)) = unread(Some(Duration::from_secs(5))) else {
                return;
            };
            fill(&mut t);
            assert!(t.begin_end(Some(Duration::from_secs(2))));
            let began = Instant::now();
            t.abandon();
            assert!(began.elapsed() < scaled(Duration::from_millis(900)));
        }

        /// The linger of the close after an end that has `left` to go.
        fn linger_of_the_close(linger: Duration, left: Option<Duration>) -> Option<Duration> {
            let (mut t, _listener) = unread(Some(linger))?;
            assert!(t.begin_end(left));
            let mut socket = t.socket.take().expect("connected");
            t.end.as_ref().expect("begun").shorten_linger(&mut socket);
            let after = socket.linger().expect("read back");
            socket.disable_linger().expect("a prompt close");
            Some(after)
        }

        #[test]
        fn the_drain_shortens_the_srt_linger_loopback() {
            const SEC: Duration = Duration::from_secs(1);
            // Rounded up, and never to 0, which libsrt reads as off.
            for (left, close) in [(2_500, 3), (300, 1), (0, 1)] {
                let left = Some(Duration::from_millis(left));
                let Some(after) = linger_of_the_close(5 * SEC, left) else {
                    return;
                };
                assert_eq!(after, close * SEC, "{left:?} left");
            }
            assert_eq!(
                linger_of_the_close(Duration::ZERO, None),
                Some(Duration::ZERO),
                "a linger that is off stays off"
            );
        }

        #[test]
        fn a_longer_linger_the_caller_set_is_kept_loopback() {
            let linger = Duration::from_secs(20);
            if let Some(after) = linger_of_the_close(linger, None) {
                assert_eq!(after, linger);
            }
        }
    }

    /// The drain's bound and its pause, driven through the hooks over a
    /// loopback connection.
    mod drain {
        use super::super::drain_hooks;
        use crate::{SrtListenerBuilder, SrtSocket, SrtSocketConfig, SrtSocketState, SrtTransport};
        use std::cell::{Cell, RefCell};
        use std::time::{Duration, Instant};
        use tst_core::transport::{RecvTransport, Transport, TransportError};

        fn loopback() -> bool {
            if std::env::var_os("SKIP_LOOPBACK").is_some()
                || std::net::TcpListener::bind("127.0.0.1:0").is_err()
            {
                eprintln!("SKIP: loopback unavailable");
                return false;
            }
            true
        }

        thread_local! {
            /// When the latency hook ran: the drain's start.
            static DRAIN_STARTED: Cell<Option<Instant>> = const { Cell::new(None) };
            /// The cancel the pause hook fires, and when it fired it.
            static CANCEL: RefCell<Option<tst_core::ResourceCancel>> =
                const { RefCell::new(None) };
            static CANCELLED_AT: Cell<Option<Instant>> = const { Cell::new(None) };
        }

        fn latency_zero(_read: Duration) -> Duration {
            DRAIN_STARTED.with(|at| at.set(Some(Instant::now())));
            Duration::ZERO
        }

        fn cancel_at_the_pause() {
            if let Some(cancel) = CANCEL.with(|c| c.borrow_mut().take()) {
                cancel.cancel();
                CANCELLED_AT.with(|at| at.set(Some(Instant::now())));
            }
        }

        /// A receive transport whose sender (1 000 ms latency) sent ten
        /// messages 10 ms apart and closed: libsrt holds all ten, none due.
        fn a_closed_link_holding_ten_messages() -> SrtTransport {
            let latency = Duration::from_millis(1_000);
            let mut listener = SrtListenerBuilder::new()
                .latency(latency)
                .bind("127.0.0.1:0")
                .expect("bind");
            let port = listener.local_addr().expect("local_addr").port();
            let mut config = SrtSocketConfig::sender_defaults();
            config.latency = Some(latency);
            let mut sender =
                SrtSocket::connect_with(&config, ("127.0.0.1", port)).expect("connect");
            let (socket, _) = listener
                .accept_timeout(Duration::from_secs(10))
                .expect("accept");
            for n in 0..10u8 {
                std::thread::sleep(Duration::from_millis(10));
                sender.send(&[0x47, n, 0, 0x10]).expect("send");
            }
            sender.close();
            SrtTransport::new(socket)
        }

        /// Reads until the first error: how many messages came out, the
        /// error and when it came.
        fn read_to_the_end(transport: &mut SrtTransport) -> (usize, TransportError, Instant) {
            let mut buf = [0u8; 1500];
            let mut delivered = 0;
            loop {
                match transport.recv_bytes(&mut buf) {
                    Ok(_) => delivered += 1,
                    Err(e) => return (delivered, e, Instant::now()),
                }
            }
        }

        /// The drain ends at its bound (the latency read + 50 ms; the hook
        /// makes the latency 0) with libsrt still holding the messages.
        #[test]
        fn the_drain_ends_at_its_bound_with_data_held_on_loopback() {
            if !loopback() {
                return;
            }
            let mut transport = a_closed_link_holding_ten_messages();
            drain_hooks::LATENCY.with(|h| h.set(Some(latency_zero)));
            let (delivered, end, ended_at) = read_to_the_end(&mut transport);
            let started = DRAIN_STARTED
                .with(Cell::get)
                .expect("the drain started (the latency hook ran)");
            let took = ended_at.saturating_duration_since(started);
            assert!(
                matches!(end, TransportError::Broken { .. }),
                "the end: {end:?}"
            );
            assert!(
                delivered < 10,
                "{delivered} of 10 messages came out: the drain ran to their play time"
            );
            assert!(
                took >= Duration::from_millis(40) && took <= Duration::from_millis(600),
                "the drain ended {took:?} after its start; its bound is 50 ms"
            );
        }

        /// A socket libsrt has already removed (its peer closed with nothing
        /// sent, and libsrt's collector dropped it) holds nothing to read:
        /// the receive reports `Broken` at once, then `Closed`, with no
        /// drain on a latency or timeout read from a dead socket.
        #[test]
        fn a_socket_libsrt_removed_reads_broken_at_once_then_closed_on_loopback() {
            if !loopback() {
                return;
            }
            let mut listener = SrtListenerBuilder::new().bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("local_addr").port();
            let sender =
                SrtSocket::connect_with(&SrtSocketConfig::sender_defaults(), ("127.0.0.1", port))
                    .expect("connect");
            let (socket, _) = listener
                .accept_timeout(Duration::from_secs(10))
                .expect("accept");
            sender.close();
            let until = Instant::now() + Duration::from_secs(5);
            while socket.state() != SrtSocketState::Closed {
                assert!(Instant::now() < until, "libsrt never dropped the socket");
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(socket.recv_latency().is_none() && socket.held_in_order().is_none());
            let mut transport = SrtTransport::new(socket);
            let mut buf = [0u8; 1500];
            let started = Instant::now();
            let first = transport.recv_bytes(&mut buf);
            let took = started.elapsed();
            let second = transport.recv_bytes(&mut buf);
            assert!(
                matches!(first, Err(TransportError::Broken { .. })),
                "the first receive: {first:?}"
            );
            assert!(
                took < Duration::from_millis(40),
                "the first receive took {took:?}: nothing is held to wait for"
            );
            assert!(
                matches!(second, Err(TransportError::Closed)),
                "the receive after the end: {second:?}"
            );
        }

        /// A cancel fired at the drain's first pause ends the drain within
        /// one pause: the next call reads `ExplicitClose`.
        #[test]
        fn a_cancel_during_the_drains_pause_ends_it_within_a_pause_on_loopback() {
            if !loopback() {
                return;
            }
            let mut transport = a_closed_link_holding_ten_messages();
            CANCEL.with(|c| *c.borrow_mut() = Some(transport.srt_cancel_handle()));
            drain_hooks::PAUSE.with(|h| h.set(Some(cancel_at_the_pause)));
            let (_, end, ended_at) = read_to_the_end(&mut transport);
            let cancelled = CANCELLED_AT
                .with(Cell::get)
                .expect("the pause hook fired the cancel");
            let took = ended_at.saturating_duration_since(cancelled);
            assert!(
                matches!(end, TransportError::ExplicitClose),
                "the end after the cancel: {end:?}"
            );
            assert!(
                took <= Duration::from_millis(250),
                "the drain ended {took:?} after the cancel; one pause is 5 ms"
            );
        }

        thread_local! {
            /// The read-on's pauses: each follows one receive that read the
            /// break.
            static PAUSES: Cell<usize> = const { Cell::new(0) };
        }

        fn count_the_pause() {
            PAUSES.with(|n| n.set(n.get() + 1));
            drain_hooks::PAUSE.with(|h| h.set(Some(count_the_pause)));
        }

        fn latency_150_ms(_read: Duration) -> Duration {
            DRAIN_STARTED.with(|at| at.set(Some(Instant::now())));
            Duration::from_millis(150)
        }

        /// The read-on pauses between its receives: over its bound (the
        /// hook's 150 ms + 50 ms) with every message held and not due, a
        /// 5 ms pause allows about 40 receives.
        #[test]
        fn the_drain_pauses_between_its_receives_on_loopback() {
            if !loopback() {
                return;
            }
            let mut transport = a_closed_link_holding_ten_messages();
            PAUSES.with(|n| n.set(0));
            drain_hooks::LATENCY.with(|h| h.set(Some(latency_150_ms)));
            drain_hooks::PAUSE.with(|h| h.set(Some(count_the_pause)));
            let (delivered, end, ended_at) = read_to_the_end(&mut transport);
            drain_hooks::PAUSE.with(Cell::take);
            let started = DRAIN_STARTED
                .with(Cell::get)
                .expect("the drain started (the latency hook ran)");
            let took = ended_at.saturating_duration_since(started);
            let pauses = PAUSES.with(Cell::get);
            eprintln!("{pauses} receives in a read-on of {took:?}");
            assert!(
                matches!(end, TransportError::Broken { .. }),
                "the end: {end:?}"
            );
            assert!(delivered < 10, "{delivered} of 10 messages came out");
            assert!(
                took >= Duration::from_millis(150),
                "the read-on lasted {took:?}; its bound is 200 ms"
            );
            assert!(
                pauses > 0 && pauses <= 200,
                "{pauses} receives in a read-on of {took:?}; the pause is 5 ms"
            );
        }

        fn latency_as_read(read: Duration) -> Duration {
            DRAIN_STARTED.with(|at| at.set(Some(Instant::now())));
            read
        }

        /// The receiving thread does not run from a receive that read the
        /// break until 100 ms after the drain's bound (the fixture's
        /// 1 000 ms latency + 50 ms from its start).
        fn stall_past_the_bound() {
            let started = DRAIN_STARTED
                .with(Cell::get)
                .expect("the drain started (the latency hook ran)");
            let resume = started + Duration::from_millis(1_150);
            std::thread::sleep(resume.saturating_duration_since(Instant::now()));
        }

        /// The bound is judged by when a receive began: one that read the
        /// break before the bound says nothing of the messages that fell
        /// due while the thread did not run, so the read-on asks libsrt once
        /// more and hands out all ten.
        #[test]
        fn a_stall_across_the_drains_bound_loses_no_due_message_on_loopback() {
            if !loopback() {
                return;
            }
            let mut transport = a_closed_link_holding_ten_messages();
            drain_hooks::LATENCY.with(|h| h.set(Some(latency_as_read)));
            drain_hooks::PROBED.with(|h| h.set(Some(stall_past_the_bound)));
            let (delivered, end, _) = read_to_the_end(&mut transport);
            assert!(
                drain_hooks::PROBED.with(Cell::get).is_none(),
                "no drain step ran"
            );
            assert_eq!(delivered, 10, "messages read after the stall");
            assert!(
                matches!(end, TransportError::Broken { .. }),
                "the end: {end:?}"
            );
        }

        /// The state libsrt reports in the moment after it has told a call
        /// that the peer closed and before it marks the connection broken.
        fn connected(_read: SrtSocketState) -> SrtSocketState {
            SrtSocketState::Connected
        }

        /// libsrt reports the peer's close to a receive a moment before its
        /// state reads `Broken`. A drain step in that moment reads
        /// `Connected` and reads on: all ten messages come out at their
        /// play time, then `Broken`.
        #[test]
        fn a_drain_step_that_reads_connected_reads_on_on_loopback() {
            if !loopback() {
                return;
            }
            let mut transport = a_closed_link_holding_ten_messages();
            drain_hooks::STATE.with(|h| h.set(Some(connected)));
            let (delivered, end, _) = read_to_the_end(&mut transport);
            assert!(
                drain_hooks::STATE.with(Cell::get).is_none(),
                "no drain step read the state"
            );
            assert_eq!(delivered, 10, "messages read after a step read Connected");
            assert!(
                matches!(end, TransportError::Broken { .. }),
                "the end: {end:?}"
            );
        }

        /// One small message, for a transport that also sends.
        const PROBE: [u8; 4] = [0x47, 0x1f, 0xff, 0x10];

        /// Sends until a send fails and returns that error. Fails the test
        /// if no send fails within 5 s.
        fn send_until_the_break(transport: &mut SrtTransport) -> TransportError {
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                match transport.send_bytes(&PROBE) {
                    Ok(()) => {
                        assert!(Instant::now() < until, "no send met the break");
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(e) => return e,
                }
            }
        }

        /// A send that meets the break leaves the socket to the receive
        /// side: the send reads `Broken`, every later send `Closed`, and the
        /// receive side still hands out all ten messages, then `Broken`
        /// once, then `Closed`.
        #[test]
        fn a_send_that_meets_the_break_leaves_the_tail_to_the_receive_side_on_loopback() {
            if !loopback() {
                return;
            }
            let mut transport = a_closed_link_holding_ten_messages();
            let at_the_break = send_until_the_break(&mut transport);
            assert!(
                matches!(at_the_break, TransportError::Broken { .. }),
                "the send that met the break: {at_the_break:?}"
            );
            assert!(
                !Transport::is_alive(&transport),
                "alive after a send read Broken"
            );
            let next = transport.send_bytes(&PROBE);
            assert!(
                matches!(next, Err(TransportError::Closed)),
                "the send after the break: {next:?}"
            );
            let (delivered, end, _) = read_to_the_end(&mut transport);
            assert_eq!(delivered, 10, "messages read after the send's break");
            assert!(
                matches!(end, TransportError::Broken { .. }),
                "the receive's end: {end:?}"
            );
            let mut buf = [0u8; 1500];
            let after = transport.recv_bytes(&mut buf);
            assert!(
                matches!(after, Err(TransportError::Closed)),
                "the receive after the end: {after:?}"
            );
            let last = transport.send_bytes(&PROBE);
            assert!(
                matches!(last, Err(TransportError::Closed)),
                "the send after the end: {last:?}"
            );
        }

        /// A send that meets the break in the moment before libsrt's state
        /// reads `Broken` reads `Connected`, and still leaves the socket to
        /// the receive side, which hands out all ten messages.
        #[test]
        fn a_send_break_that_reads_connected_leaves_the_tail_to_the_receive_side_on_loopback() {
            if !loopback() {
                return;
            }
            let mut transport = a_closed_link_holding_ten_messages();
            drain_hooks::STATE.with(|h| h.set(Some(connected)));
            let at_the_break = send_until_the_break(&mut transport);
            assert!(
                drain_hooks::STATE.with(Cell::get).is_none(),
                "the send that met the break did not read the state"
            );
            assert!(
                matches!(at_the_break, TransportError::Broken { .. }),
                "the send that met the break: {at_the_break:?}"
            );
            let (delivered, end, _) = read_to_the_end(&mut transport);
            assert_eq!(delivered, 10, "messages read after the send's break");
            assert!(
                matches!(end, TransportError::Broken { .. }),
                "the receive's end: {end:?}"
            );
        }

        /// A send made while the drain is under way but libsrt holds nothing
        /// more (the receive has taken the last held message, the next
        /// receive has not yet ended the drain) keeps the socket too: the
        /// next receive reads `Broken` once, then `Closed`, and the end
        /// reason is `TransportFailed`.
        #[test]
        fn a_send_after_the_last_held_message_leaves_the_break_to_the_receive_side_on_loopback() {
            if !loopback() {
                return;
            }
            let mut transport = a_closed_link_holding_ten_messages();
            let until = Instant::now() + Duration::from_secs(5);
            while transport.socket.as_ref().map(SrtSocket::state) != Some(SrtSocketState::Broken) {
                assert!(Instant::now() < until, "the link never broke");
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut buf = [0u8; 1500];
            for n in 0..10 {
                let read = transport.recv_bytes(&mut buf);
                assert!(read.is_ok(), "message {n} of 10: {read:?}");
            }
            let held = transport.socket.as_ref().and_then(SrtSocket::held_in_order);
            assert!(
                transport.drain.is_some() && held.is_none_or(|held| held <= 0),
                "after the tenth message: the drain under way and nothing held (held {held:?})"
            );
            let at_the_break = transport.send_bytes(&PROBE);
            assert!(
                matches!(at_the_break, Err(TransportError::Broken { .. })),
                "the send after the last held message: {at_the_break:?}"
            );
            let end = transport.recv_bytes(&mut buf);
            assert!(
                matches!(end, Err(TransportError::Broken { .. })),
                "the receive after the send: {end:?}"
            );
            let after = transport.recv_bytes(&mut buf);
            assert!(
                matches!(after, Err(TransportError::Closed)),
                "the receive after the end: {after:?}"
            );
            let reason = RecvTransport::end_reason_handle(&transport)
                .expect("an SRT transport records its end")
                .get();
            assert!(
                matches!(
                    reason,
                    Some(tst_core::transport::EndReason::TransportFailed { .. })
                ),
                "the end reason: {reason:?}"
            );
        }

        /// A send on a socket libsrt has already removed (its peer closed
        /// with nothing sent) closes the socket there, as before: nothing
        /// is kept for a receive, which then reads `Closed` at once.
        #[test]
        fn a_send_on_a_socket_libsrt_removed_closes_it_on_loopback() {
            if !loopback() {
                return;
            }
            let mut listener = SrtListenerBuilder::new().bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("local_addr").port();
            let peer =
                SrtSocket::connect_with(&SrtSocketConfig::sender_defaults(), ("127.0.0.1", port))
                    .expect("connect");
            let (socket, _) = listener
                .accept_timeout(Duration::from_secs(10))
                .expect("accept");
            peer.close();
            let until = Instant::now() + Duration::from_secs(5);
            while socket.state() != SrtSocketState::Closed {
                assert!(Instant::now() < until, "libsrt never dropped the socket");
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut transport = SrtTransport::new(socket);
            let at_the_break = transport.send_bytes(&PROBE);
            assert!(
                matches!(at_the_break, Err(TransportError::Broken { .. })),
                "the send on the removed socket: {at_the_break:?}"
            );
            assert!(
                transport.socket.is_none(),
                "the send kept a socket libsrt had removed"
            );
            let mut buf = [0u8; 1500];
            let after = transport.recv_bytes(&mut buf);
            assert!(
                matches!(after, Err(TransportError::Closed)),
                "the receive after the send's break: {after:?}"
            );
        }

        /// A cancel fired after a send met the break, before the receive
        /// side has read the tail: a send and a receive both read the
        /// cancel, not `Closed` or the tail.
        #[test]
        fn a_cancel_after_a_sends_break_is_read_by_both_sides_on_loopback() {
            if !loopback() {
                return;
            }
            let mut transport = a_closed_link_holding_ten_messages();
            let at_the_break = send_until_the_break(&mut transport);
            assert!(
                matches!(at_the_break, TransportError::Broken { .. }),
                "the send that met the break: {at_the_break:?}"
            );
            transport.srt_cancel_handle().cancel();
            let send = transport.send_bytes(&PROBE);
            assert!(
                matches!(send, Err(TransportError::ExplicitClose)),
                "the send after the cancel: {send:?}"
            );
            let mut buf = [0u8; 1500];
            let recv = transport.recv_bytes(&mut buf);
            assert!(
                matches!(recv, Err(TransportError::ExplicitClose)),
                "the receive after the cancel: {recv:?}"
            );
        }
    }
}
