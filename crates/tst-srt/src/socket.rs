//! Connected SRT data socket.

use crate::addr::{from_sockaddr, to_sockaddr};
use crate::config::SrtSocketConfig;
use crate::error::{
    IoError, OptionError, RecvError, RejectReason, SendError, SrtConnectError, SrtErrno,
    classify_connect_error, is_invalid_socket, last_error, last_reject,
};
use crate::init::ensure_initialized;
use crate::options::Passphrase;
use os_socketaddr::OsSocketAddr;
use std::ffi::{c_char, c_int};
use std::mem;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tst_core::cancel::CancelSlot;
use tst_core::mpegts::common::SRT_TS_BUNDLE_BYTES;

const SRT_INVALID_SOCK: srt_sys::SRTSOCKET = -1;

/// Connected, bidirectional SRT data socket.
///
/// Constructed via [`SrtSocketBuilder`](crate::SrtSocketBuilder), via
/// [`SrtSocket::connect_with`], or returned from [`SrtListener::accept`](crate::SrtListener::accept).
///
/// # Closing
///
/// `SrtSocket` is `Send` (libsrt is internally per-handle thread-safe; the
/// `SRTSOCKET` integer can move across threads). It supports three
/// shutdown patterns:
///
/// 1. **Drop** — the [`Drop`] impl calls
///    `cancel.close_without_cancel()`, which fires `srt_close(fd)` exactly
///    once (idempotent with `close()`) but does NOT latch
///    `ResourceCancel::is_cancelled()`: Drop also runs on every transport
///    error path that retires a dead socket, and a peer disconnect must not
///    read as a caller cancel. Bounded by `SRTO_LINGER` (libsrt default off,
///    sender preset 5 s, configurable via `SrtSocketBuilder::linger` before construction).
/// 2. **Explicit close** — call [`Self::close`] (consuming `self`). Same
///    `srt_close`, but it DOES latch `is_cancelled()` — a caller asked for
///    it. Returns `()` (the inner `srt_close` rc is consumed by the
///    cancel-handle closer; see method doc).
/// 3. **Cross-thread cancel** — call [`Self::cancel_handle`] to obtain a
///    [`tst_core::ResourceCancel`] (clone-able, `Send + Sync`), then
///    `cancel()` from any thread. Closes the libsrt socket on that thread;
///    a peer parked in `send` / `recv` returns
///    [`SendError::ConnectionBroken`] / [`RecvError::ConnectionBroken`]
///    within one libsrt I/O cycle (~3-10 ms). With a linger on and data the
///    peer has not acknowledged, libsrt lingers first (up to the linger, 5 s
///    in the sender preset) and wakes the parked call only then; a send
///    parked on a full buffer can end before that at its own send timeout,
///    or because room came.
///
/// When the peer closes the connection, libsrt closes this socket too, once
/// the data it received before the close has been read, or within about a
/// minute of the close if that data is never read (sooner in a process that
/// closes other SRT sockets meanwhile); [`state`](Self::state) then reads
/// `Closed`. From then on `send` and `recv` return `ConnectionBroken`,
/// [`stats`](Self::stats) and [`local_addr`](Self::local_addr) return
/// [`IoError::SocketClosed`] (`local_addr` already once the link is broken),
/// and the timeout setters return [`OptionError::InvalidState`]. After
/// `cancel_handle().cancel()`, these calls keep returning libsrt's own error.
///
/// ## Per-language idiom
///
/// | Language | Idiom |
/// |----------|-------|
/// | Rust | `drop(socket);` (Drop) or `socket.cancel_handle().cancel();` (cross-thread) |
/// | Java | Wrap as `AutoCloseable`; `try-with-resources` calls drop on exit |
/// | Kotlin | Wrap as `AutoCloseable`; `.use { }` calls drop on exit |
/// | Swift | `deinit` calls drop; `defer { handle.cancel() }` for explicit cross-thread |
/// | Python | Wrap as `__enter__`/`__exit__`; `with ... as sock:` calls drop on exit |
/// | C | (deferred — `SrtSocket` is not directly exposed at the C ABI; senders/receivers wrap it) |
///
/// See [`docs/reference/srt-cancel-handle.md`](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/srt-cancel-handle.md) for the full cancel-handle pattern.
pub struct SrtSocket {
    handle: srt_sys::SRTSOCKET,
    /// Shared close-once primitive. Cloned out via `cancel_handle()` so a
    /// thread parked in `send`/`recv` can be woken from another thread.
    /// Drop calls `cancel.close_without_cancel()` so explicit `close()` and
    /// Drop never double-close — and so Drop does not latch the
    /// caller-visible `is_cancelled()` (see the type docs).
    cancel: tst_core::ResourceCancel,
    /// Cached at construction; libsrt allows reading via getsockflag, but
    /// reading once is cheaper.
    cached_stream_id: Option<String>,
    /// `SRTO_PAYLOADSIZE` read after handshake. Used to give accurate
    /// `SendError::PayloadTooLarge { limit }` values without a per-send
    /// getsockopt round-trip. Defaults to [`SRT_TS_BUNDLE_BYTES`] (libsrt live default) if read fails.
    cached_payload_limit: usize,
}

impl std::fmt::Debug for SrtSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SrtSocket")
            .field("handle", &self.handle)
            .field(
                "stream_id",
                &self.cached_stream_id.as_ref().map(|_| "<redacted>"),
            )
            .field("payload_limit", &self.cached_payload_limit)
            .finish()
    }
}

/// What a caller can tell about an [`SrtSocket`] from [`SrtSocket::state`]:
/// whether to carry on, to read what is left and then drop the socket, or to
/// drop it now.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SrtSocketState {
    /// libsrt reports the connection up; carry on. This does not prove the
    /// peer is still there. The dials of this library see a close that
    /// follows the accept within about 10 ms. A caller that dialled in
    /// libsrt's blocking mode itself (a third party's `srt_connect`) does
    /// not: when the peer closes within about 1 ms of accepting it, its
    /// socket keeps reading `Connected` until its peer idle timeout
    /// (libsrt's default: 5 s). Right after the first `ConnectionBroken` a
    /// receive reports, the state can still read `Connected` for a moment:
    /// a raw receive loop reads on until the state reads `Closed`.
    Connected,
    /// libsrt gave up on the connection (the peer went silent past the peer
    /// idle timeout), or the peer closed it. The link is gone, but received
    /// data may still be waiting. A message that arrived within the latency
    /// before the close is handed out when it is due, and until then `recv`
    /// fails at once with `ConnectionBroken`, so the first error is not the
    /// end of the data. So keep calling `recv`, pausing a few milliseconds
    /// after each `ConnectionBroken`, until the socket reads `Closed`, which
    /// it does once everything has been read (about a second after the
    /// peer's close on a local link), and then drop it. Right after the
    /// first `ConnectionBroken` the socket can still read `Connected` for a
    /// moment: libsrt tells the receive before it updates the state. An
    /// [`SrtTransport`](crate::SrtTransport) and every pipeline shell do this
    /// for the caller. A `recv` already waiting when the close arrives
    /// returns `ConnectionBroken`: with the vendored libsrt the message it
    /// was about to hand out is kept for the next call; a system libsrt
    /// drops it, so at most one message per close is lost there. Any other
    /// state libsrt reports reads `Broken` too.
    Broken,
    /// The socket is closed or gone: the peer closed it, this side cancelled
    /// or closed it, or process exit has begun. Nothing more can be read or
    /// sent (inside a listener's decider a send can still go through until
    /// the deferred close is made); drop the socket.
    Closed,
}

/// Map one `srt_getsockstate` value. libsrt's states before a connection
/// exists (`INIT` to `CONNECTING`) cannot be seen on an [`SrtSocket`], and an
/// unknown value is not a working connection, so all of them read `Broken`.
fn socket_state_from_raw(raw: srt_sys::SRT_SOCKSTATUS) -> SrtSocketState {
    match raw {
        srt_sys::SRT_SOCKSTATUS_SRTS_CONNECTED => SrtSocketState::Connected,
        srt_sys::SRT_SOCKSTATUS_SRTS_CLOSING
        | srt_sys::SRT_SOCKSTATUS_SRTS_CLOSED
        | srt_sys::SRT_SOCKSTATUS_SRTS_NONEXIST => SrtSocketState::Closed,
        _ => SrtSocketState::Broken,
    }
}

tst_core::binding_record! {
    /// Snapshot of libsrt's per-socket performance counters (a subset of its
    /// performance monitor).
    ///
    /// Loss and drop counters are split by which side observed the event. The
    /// send-side counters are what the sender knows is lost or dropped
    /// (receiver NAKs received, too-late drops on the outgoing path); read
    /// them on a sender, where the recv-side counters are about zero. The
    /// recv-side counters are what the receiver detected (sequence-gap
    /// discoveries, too-late drops on the incoming path); read them on a
    /// receiver.
    ///
    /// For the abstract transport view shared with RTP use the socket stats.
    #[must_use]
    #[derive(Debug, Clone, Copy)]
    #[non_exhaustive]
    pub struct SrtStats {
        /// Bytes sent, cumulative.
        pub bytes_sent: u64,
        /// Bytes received, cumulative.
        pub bytes_received: u64,
        /// Bytes the receiver detected as lost.
        pub bytes_lost_recv_side: u64,
        /// Bytes the sender knows are lost.
        pub bytes_lost_send_side: u64,
        /// Packets sent, cumulative.
        pub packets_sent: u64,
        /// Packets received, cumulative.
        pub packets_received: u64,
        /// Packets the receiver detected as lost.
        pub packets_lost_recv_side: u64,
        /// Packets the sender knows are lost.
        pub packets_lost_send_side: u64,
        /// Packets retransmitted by the sender.
        pub packets_retransmitted: u64,
        /// Packets the receiver dropped as too late.
        pub packets_dropped_recv_side: u64,
        /// Packets the sender dropped as too late.
        pub packets_dropped_send_side: u64,
        /// Smoothed round-trip time in whole microseconds.
        @[java("rttUs")]
        pub rtt: Duration,
        /// Send-rate estimate in bits per second.
        pub send_bandwidth_bps: u64,
        /// Receive-rate estimate in bits per second.
        pub recv_bandwidth_bps: u64,
        /// libsrt's estimate of the link bandwidth in megabits per second; the
        /// bits-per-second view is the link bandwidth of the socket stats.
        pub mbps_estimated_bandwidth: f64,
        /// Current send-side buffer occupancy in packets.
        pub send_buffer_packets: u32,
        /// Current receive-side buffer occupancy in packets.
        pub recv_buffer_packets: u32,
    }
}

// SAFETY: a SRTSOCKET is just an integer handle; libsrt is internally
// thread-safe per-socket (concurrent operations on the same handle from two
// threads are still UB, but moving across threads is fine). Mirrors std::net.
unsafe impl Send for SrtSocket {}

impl SrtSocket {
    /// Raw libsrt socket handle. **Unstable, used for low-level interop tests.**
    #[doc(hidden)]
    pub fn raw_handle(&self) -> srt_sys::SRTSOCKET {
        self.handle
    }

    /// Open a socket, apply config, and connect to `addr`.
    ///
    /// `addr` may resolve to multiple `SocketAddr`s (e.g. `localhost` →
    /// `[::1]:N` + `127.0.0.1:N`). We walk every resolved address in the
    /// order returned by `to_socket_addrs()` and return the first
    /// successful connection. On dual-stack hosts where AAAA records
    /// resolve before A but v6 is unroutable (tethered cellular, some
    /// VPNs, some corporate networks), this lets the v4 fallback succeed
    /// instead of failing fast on `[::1]`. Mirrors ffmpeg's
    /// `getaddrinfo(AF_UNSPEC)` + `ai_next` walk in
    /// `libavformat/libsrt.c`. Sequential, no Happy Eyeballs: only one
    /// handshake is ever in flight, so a slow address can never complete
    /// late as a second connection to the same listener.
    ///
    /// `connect_timeout` (libsrt's 3 s default when unset) is the deadline
    /// for the whole connect, shared across the resolved addresses: each
    /// address gets the remaining time divided by the addresses left, and a
    /// single address gets the whole budget. A rejected handshake fails at
    /// once and leaves the rest of the budget to the next address. Each
    /// attempt ends within about 10 ms of its share.
    ///
    /// The dial runs in libsrt's non-blocking mode and waits for its outcome
    /// on an event set, so a listener's close right after it accepted, or a
    /// message it sent then, reaches the caller at once. Once the address is
    /// resolved, the dial ends when its socket is closed under it: by the
    /// process-exit guard, or, through the bindings' and the shells' opens,
    /// by a cancel. Resolving the address cannot be interrupted.
    ///
    /// A peer that accepted the connection and closed it at once is not an
    /// error: the connection was made and then lost, so the dial returns a
    /// socket that reads [`SrtSocketState::Broken`] (or
    /// [`SrtSocketState::Closed`] when libsrt has already removed it). A
    /// receive on it hands out what the peer sent before it closed and then
    /// reports the break, [`payload_limit`](Self::payload_limit) and
    /// [`stream_id`](Self::stream_id) read the configured values, and its
    /// other getters report the failure. A dial that never connected is an
    /// error: a rejection, a timeout or a cancel. When libsrt removes the
    /// socket before the dial has read its outcome (the dialling thread
    /// stalled for over a second), the result depends on what the wait had
    /// answered. If it had reported the connection, the dial returns the
    /// socket, which reads `Closed`. If the wait itself finds the socket gone,
    /// the dial fails with libsrt's "socket closed during operation" error
    /// although nothing was cancelled, and a managed sender dials again.
    ///
    /// A config that carries a
    /// [`silent_peer_timeout`](SrtSocketConfig::silent_peer_timeout) is
    /// refused with [`SrtConnectError::InvalidOption`] before the address is
    /// resolved.
    ///
    /// # Panics
    ///
    /// On the very first libsrt-touching call in the process, this
    /// triggers `srt_startup()` and panics if libsrt fails to initialize
    /// (returns `< 0`). That is a process-fatal condition — libsrt cannot
    /// be used at all from this process — so a panic is the correct
    /// signal. Subsequent calls reuse the once-initialized state and do
    /// not re-trigger the startup path.
    pub fn connect_with(
        config: &SrtSocketConfig,
        addr: impl ToSocketAddrs,
    ) -> Result<Self, SrtConnectError> {
        Self::connect_with_slot(config, addr, &CancelSlot::new())
    }

    /// [`connect_with`](Self::connect_with), with a cancel through `slot`
    /// that ends the dial: each attempt's socket is installed in the slot
    /// before its handshake starts and cleared when the attempt ends, and a
    /// slot cancelled before an attempt stops the walk. Either way the dial
    /// fails with libsrt's "socket closed during operation" error.
    pub(crate) fn connect_with_slot(
        config: &SrtSocketConfig,
        addr: impl ToSocketAddrs,
        slot: &CancelSlot,
    ) -> Result<Self, SrtConnectError> {
        crate::config::refuse_silent_peer_window(config).map_err(SrtConnectError::InvalidOption)?;
        // Resolved before the operation starts: a lookup can block for
        // seconds, makes no libsrt call, and nothing can wake it, so it
        // must not be something the process-exit guard waits for.
        #[cfg(test)]
        dial_hooks::run(&dial_hooks::BEFORE_RESOLVE, SRT_INVALID_SOCK);
        let addrs: Vec<SocketAddr> = addr
            .to_socket_addrs()
            .map_err(|e| SrtConnectError::InvalidAddress(e.into()))?
            .collect();
        if addrs.is_empty() {
            return Err(SrtConnectError::InvalidAddress(
                crate::error::AddrError::Resolve("no addresses resolved".into()),
            ));
        }

        // Held to the end of the function: the error tail below (reject
        // reason, close) calls into libsrt as well.
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(refused_connect());
        };
        ensure_initialized();

        // The budget covers the handshakes only, so the clock starts after
        // resolution. A single address keeps the configured timeout as it
        // is; several share it, so a silent first address cannot spend the
        // whole budget N times over.
        // Capped at what SRTO_CONNTIMEO can carry (`duration_to_ms`
        // saturates there anyway), so the deadline addition cannot overflow.
        let budget = config
            .connect_timeout
            .unwrap_or(LIBSRT_DEFAULT_CONNTIMEO)
            .min(Duration::from_millis(i32::MAX as u64));
        let deadline = Instant::now() + budget;
        let total = addrs.len();

        let mut last_err: Option<SrtConnectError> = None;
        for (index, sa) in addrs.into_iter().enumerate() {
            // Process exit started during the walk (it cancelled the
            // attempt before this one): stop, do not dial the next address.
            if crate::exit_guard::is_exiting() {
                return Err(last_err.unwrap_or_else(refused_connect));
            }
            if slot.is_cancelled() {
                return Err(closed_during_dial());
            }
            let started = Instant::now();
            let share = if total == 1 {
                None
            } else {
                let left = u32::try_from(total - index).unwrap_or(u32::MAX);
                // The next share comes from the time actually left, so an
                // attempt that overran its share a little costs the later
                // ones, not the budget.
                let share = deadline.saturating_duration_since(started) / left;
                // The first address is always dialled, with whatever is left.
                // A later address with nothing left is not: a spent budget
                // ends the walk. A sub-round-trip budget does not make the
                // dial succeed (libsrt fails it after the induction reply,
                // srtcore/core.cpp).
                if index > 0 && duration_to_ms(share) == 0 {
                    return Err(last_err.unwrap_or(SrtConnectError::TimedOut));
                }
                Some(share)
            };
            #[cfg(test)]
            dial_hooks::run(&dial_hooks::ATTEMPT_START, SRT_INVALID_SOCK);
            // Each iteration starts on a fresh handle. libsrt PRE options
            // must be set before srt_connect; once a handle has been
            // through a failed srt_connect we can't reuse it cleanly.
            let handle = unsafe { srt_sys::srt_create_socket() };
            if handle == SRT_INVALID_SOCK {
                last_err = Some(last_error().into());
                continue;
            }

            let configured = apply_socket_config(handle, config).and_then(|()| match share {
                Some(share) => set_int(
                    handle,
                    srt_sys::SRT_SOCKOPT_SRTO_CONNTIMEO,
                    duration_to_ms(share),
                ),
                None => Ok(()),
            });
            if let Err(e) = configured {
                unsafe { srt_sys::srt_close(handle) };
                last_err = Some(SrtConnectError::InvalidOption(e));
                continue;
            }

            // Built BEFORE the dial: the process-exit guard and the slot end
            // a dial by closing its socket, so both must know the socket
            // before its handshake starts.
            let cancel = make_cancel_handle(handle);
            let os_addr = to_sockaddr(sa);
            slot.install(Arc::new(cancel.clone()));
            // The attempt ends at its share, never past the whole deadline,
            // whenever libsrt's receive thread notices its own timeout.
            let until = share.map_or(deadline, |share| started + share);
            let outcome = dial(handle, &os_addr, &cancel, slot, until);
            slot.clear();
            crate::exit_guard::checkpoint(crate::exit_guard::Checkpoint::AfterBlockingCall);
            if let Err(e) = outcome {
                cancel.close_without_cancel();
                last_err = Some(e);
                continue;
            }

            // libsrt may already have dropped the socket (the peer closed
            // right after the handshake); a caller's stream ID and payload
            // size are then its configured ones.
            let cached_stream_id = read_stream_id(handle)
                .or_else(|| config.stream_id.as_ref().map(|s| s.as_str().to_owned()));
            let cached_payload_limit = read_payload_size(handle).unwrap_or_else(|| {
                config
                    .payload_size
                    .map(usize::from)
                    .filter(|&n| n > 0)
                    .unwrap_or(SRT_TS_BUNDLE_BYTES)
            });

            return Ok(Self {
                handle,
                cancel,
                cached_stream_id,
                cached_payload_limit,
            });
        }
        Err(last_err.expect("non-empty addrs always populates last_err on full-walk failure"))
    }

    /// Internal: wrap an already-accepted handle (called from `SrtListener::accept`).
    ///
    /// **Leak safety:** the raw accepted `handle` is wrapped in the owning
    /// `SrtSocket` (Drop active → `srt_close`) BEFORE any fallible option is
    /// applied. A failed `set_int` therefore early-returns through `?` and the
    /// constructed `SrtSocket` is dropped, closing the descriptor — never leaking
    /// the accepted SRT socket. (Previously options were applied to the bare
    /// `handle` before any owner existed, so an early return leaked the fd.)
    pub(crate) fn from_accepted(
        handle: srt_sys::SRTSOCKET,
        send_timeout: Option<Duration>,
        recv_timeout: Option<Duration>,
    ) -> Result<Self, IoError> {
        let cached_stream_id = read_stream_id(handle);
        let cached_payload_limit = read_payload_size(handle).unwrap_or(SRT_TS_BUNDLE_BYTES);
        // Construct the owner first so its Drop closes `handle` on any early
        // return below. Option application now goes through the owned socket.
        let socket = Self {
            handle,
            cancel: make_cancel_handle(handle),
            cached_stream_id,
            cached_payload_limit,
        };
        // Force blocking mode (`SRTO_SNDSYN`/`SRTO_RCVSYN` = true) on every
        // accepted socket, regardless of whatever those POST options may
        // have inherited from the listener at accept time. libsrt builds a
        // newly accepted socket as a copy of the listener's live state
        // (`CUDTUnited::newConnection`, `srtcore/api.cpp`: `new
        // CUDTSocket(*ls)`) at the moment its OWN internal handshake-
        // processing thread completes the connection — asynchronously and
        // independently of when the application calls `srt_accept`. A
        // caller that transiently toggles `SRTO_RCVSYN` false on the
        // listener (`SrtListener::accept_timeout`'s non-blocking probe,
        // `try_accept_nonblocking`) can therefore have a real, concurrent
        // handshake complete while that toggle is in effect, and the
        // resulting accepted socket inherits `RCVSYN=false` PERMANENTLY —
        // `set_bool`/`read_bool` on the listener only ever affects the
        // listener's own future `accept()` calls, never a socket that's
        // already been split off. Every socket this crate hands out is
        // designed to be blocking-with-timeout (`SRTO_RCVTIMEO`/
        // `SRTO_SNDTIMEO`, applied below, gate how long that block lasts);
        // a non-blocking accepted socket breaks that invariant silently:
        // `srt_recv()` on it returns `SRT_EASYNCRCV` ("no data available
        // for reading") the instant nothing happens to be ready yet,
        // instead of blocking — `is_timeout` matches the exact
        // `SRT_ETIMEOUT` errno, so it doesn't recognize that error, so it's
        // classified as `RecvError::Other` and
        // `SrtTransport::recv_bytes`'s catch-all treats that as a fatal
        // `TransportError::Broken`, killing an otherwise-healthy
        // connection the moment its first read has no data ready yet.
        set_bool(socket.handle, srt_sys::SRT_SOCKOPT_SRTO_SNDSYN, true)
            .map_err(io_from_option_error)?;
        set_bool(socket.handle, srt_sys::SRT_SOCKOPT_SRTO_RCVSYN, true)
            .map_err(io_from_option_error)?;
        if let Some(t) = send_timeout {
            set_int(
                socket.handle,
                srt_sys::SRT_SOCKOPT_SRTO_SNDTIMEO,
                duration_to_ms(t),
            )
            .map_err(io_from_option_error)?;
        }
        if let Some(t) = recv_timeout {
            set_int(
                socket.handle,
                srt_sys::SRT_SOCKOPT_SRTO_RCVTIMEO,
                duration_to_ms(t),
            )
            .map_err(io_from_option_error)?;
        }
        Ok(socket)
    }

    /// Send a buffer. Returns bytes sent. Live mode requires `buf.len() ≤ payload_size`.
    pub fn send(&mut self, buf: &[u8]) -> Result<usize, SendError> {
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(SendError::ConnectionBroken);
        };
        let n = unsafe {
            srt_sys::srt_send(
                self.handle,
                buf.as_ptr().cast::<c_char>(),
                buf.len() as c_int,
            )
        };
        if n >= 0 {
            return Ok(n as usize);
        }
        let raw = last_error();
        let closed_by_libsrt = self.closed_by_libsrt(&raw);
        Err(classify_send_error(
            raw,
            buf.len(),
            self.cached_payload_limit,
            closed_by_libsrt,
        ))
    }

    /// Receive into a buffer. Returns bytes received (one libsrt message).
    ///
    /// A receive in progress when this socket's cancel handle fires reports
    /// libsrt's error; when a message was due at that moment it can be
    /// `RecvError::Other` of kind `SrtErrno::Connection` ("Connection does
    /// not exist") rather than `ConnectionBroken`.
    pub fn recv(&mut self, buf: &mut [u8]) -> Result<usize, RecvError> {
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(RecvError::ConnectionBroken);
        };
        let n = unsafe {
            srt_sys::srt_recv(
                self.handle,
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len() as c_int,
            )
        };
        if n >= 0 {
            return Ok(n as usize);
        }
        let raw = last_error();
        if self.closed_by_libsrt(&raw) {
            return Err(RecvError::ConnectionBroken);
        }
        Err(classify_recv_error(raw, buf.len()))
    }

    pub fn peer_addr(&self) -> Result<SocketAddr, IoError> {
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(IoError::SocketClosed);
        };
        let mut os_addr = OsSocketAddr::new();
        let mut len = os_addr.capacity() as c_int;
        let rc = unsafe {
            srt_sys::srt_getpeername(self.handle, os_addr.as_mut_ptr().cast(), &raw mut len)
        };
        if rc < 0 {
            return Err(last_error().into());
        }
        from_sockaddr(&os_addr).map_err(|e| IoError::System(std::io::Error::other(e.to_string())))
    }

    pub fn local_addr(&self) -> Result<SocketAddr, IoError> {
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(IoError::SocketClosed);
        };
        let mut os_addr = OsSocketAddr::new();
        let mut len = os_addr.capacity() as c_int;
        let rc = unsafe {
            srt_sys::srt_getsockname(self.handle, os_addr.as_mut_ptr().cast(), &raw mut len)
        };
        if rc < 0 {
            let raw = last_error();
            if self.closed_by_libsrt(&raw) {
                return Err(IoError::SocketClosed);
            }
            return Err(raw.into());
        }
        from_sockaddr(&os_addr).map_err(|e| IoError::System(std::io::Error::other(e.to_string())))
    }

    /// Stream ID negotiated during handshake. Cached at construction.
    pub fn stream_id(&self) -> Option<&str> {
        self.cached_stream_id.as_deref()
    }

    /// Post-handshake `SRTO_PAYLOADSIZE`, cached at construction.
    ///
    /// Returned in bytes. This is this side's local send budget: the
    /// `SRTO_PAYLOADSIZE` option read back after the handshake, or the
    /// configured value when libsrt has already dropped the socket. It is
    /// not negotiated with the peer. It is the upper bound on the per-message
    /// length passed to [`Self::send`] in live mode — exceeding it causes
    /// [`SendError::PayloadTooLarge`]. The receive ceiling is documented on
    /// `RecvTransport::max_payload` for `SrtRecvTransport`.
    ///
    /// Defaults to libsrt's `SRT_LIVE_DEF_PLSIZE` (1316 bytes — i.e.
    /// [`tst_core::mpegts::common::SRT_TS_BUNDLE_BYTES`]) when neither the
    /// read-back nor a configured value gives a positive size (an accepted
    /// socket has no configured value of its own).
    ///
    /// Used by [`SrtTransport::new`] to derive its `max_payload`; callers
    /// that build their own transport wrappers should query the same way.
    ///
    /// [`SendError::PayloadTooLarge`]: crate::error::SendError::PayloadTooLarge
    /// [`SrtTransport::new`]: crate::SrtTransport::new
    pub fn payload_limit(&self) -> usize {
        self.cached_payload_limit
    }

    /// Snapshot of libsrt's per-socket performance counters.
    pub fn stats(&self) -> Result<SrtStats, IoError> {
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(IoError::SocketClosed);
        };
        let mut perf: srt_sys::CBytePerfMon = unsafe { mem::zeroed() };
        let rc = unsafe { srt_sys::srt_bistats(self.handle, &raw mut perf, 0, 0) };
        if rc < 0 {
            let raw = last_error();
            if self.closed_by_libsrt(&raw) {
                return Err(IoError::SocketClosed);
            }
            return Err(raw.into());
        }
        Ok(perf_to_stats(&perf))
    }

    /// The connection's state as libsrt reports it: [`SrtSocketState`].
    ///
    /// Returns at once: it is one local query to libsrt and no packet is
    /// exchanged. Reads `Closed`, without calling libsrt, once this socket's
    /// own cancel has fired (also where another thread makes the close
    /// later: a cancel fired inside a listener's decider) or process exit
    /// has begun.
    ///
    /// `Connected` does not prove the peer is still there: when the peer
    /// closes within about 1 ms of accepting a caller that dialled in
    /// libsrt's blocking mode (this library's dials do not, and see such a
    /// close within about 10 ms), the caller's socket keeps reading
    /// `Connected` until its peer idle timeout (libsrt's default: 5 s). After a
    /// close, libsrt may reuse the socket's id (see
    /// [`cancel_handle`](Self::cancel_handle)), so the answer is about this
    /// `SrtSocket` only while it is alive.
    pub fn state(&self) -> SrtSocketState {
        // The close a cancel asks for is made by another thread when the
        // cancel is fired inside a listener's decider.
        if self.cancel.is_cancelled() {
            return SrtSocketState::Closed;
        }
        let Some(_op) = crate::exit_guard::enter() else {
            return SrtSocketState::Closed;
        };
        socket_state_from_raw(unsafe { srt_sys::srt_getsockstate(self.handle) })
    }

    pub fn set_send_timeout(&mut self, timeout: Option<Duration>) -> Result<(), OptionError> {
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(OptionError::InvalidState);
        };
        let ms = timeout.map(duration_to_ms).unwrap_or(-1);
        set_int_raw(self.handle, srt_sys::SRT_SOCKOPT_SRTO_SNDTIMEO, ms)
            .map_err(|raw| self.option_error(raw))
    }

    /// Set `SRTO_RCVTIMEO`: how long [`recv`](Self::recv) waits for a
    /// message before it fails with [`RecvError::TimedOut`]; `None` waits
    /// without one. With the vendored libsrt no message is handed out
    /// before its play time, whatever the timeout; a system libsrt hands
    /// one out early when a timeout shorter than the latency ends the wait.
    pub fn set_recv_timeout(&mut self, timeout: Option<Duration>) -> Result<(), OptionError> {
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(OptionError::InvalidState);
        };
        let ms = timeout.map(duration_to_ms).unwrap_or(-1);
        set_int_raw(self.handle, srt_sys::SRT_SOCKOPT_SRTO_RCVTIMEO, ms)
            .map_err(|raw| self.option_error(raw))
    }

    /// Whether libsrt refused a call because it has closed this socket
    /// itself (the peer closed the connection, or libsrt gave up on it) or,
    /// for `srt_getsockname`, already because the link is broken. After
    /// `cancel_handle().cancel()`, libsrt's refusal is reported as it comes.
    fn closed_by_libsrt(&self, raw: &crate::error::RawError) -> bool {
        is_invalid_socket(raw) && !self.cancel.is_cancelled()
    }

    /// Whether libsrt still holds data in order at the head of its receive
    /// buffer, due or not (`SRTO_RCVDATA`, in packets). `None` once the
    /// socket's cancel has fired or process exit has started, or when
    /// libsrt refuses the read.
    pub(crate) fn held_in_order(&self) -> Option<i32> {
        self.get_option(srt_sys::SRT_SOCKOPT_SRTO_RCVDATA)
    }

    /// The receive latency in effect (`SRTO_RCVLATENCY`): the negotiated
    /// one while connected, and still after the peer's close until libsrt
    /// closes the socket. `None` as for [`held_in_order`](Self::held_in_order).
    pub(crate) fn recv_latency(&self) -> Option<Duration> {
        let ms = self.get_option(srt_sys::SRT_SOCKOPT_SRTO_RCVLATENCY)?;
        Some(Duration::from_millis(u64::try_from(ms).ok()?))
    }

    /// The receive timeout (`SRTO_RCVTIMEO`): `Some(None)` when a receive
    /// waits without one. `None` as for [`held_in_order`](Self::held_in_order).
    pub(crate) fn recv_timeout(&self) -> Option<Option<Duration>> {
        let ms = self.get_option(srt_sys::SRT_SOCKOPT_SRTO_RCVTIMEO)?;
        Some(u64::try_from(ms).ok().map(Duration::from_millis))
    }

    fn get_option(&self, opt: srt_sys::SRT_SOCKOPT) -> Option<i32> {
        if self.cancel.is_cancelled() {
            return None;
        }
        let _op = crate::exit_guard::enter()?;
        get_int(self.handle, opt).ok()
    }

    /// A refused option set: [`OptionError::InvalidState`] on a socket
    /// libsrt has closed, libsrt's own error otherwise.
    fn option_error(&self, raw: crate::error::RawError) -> OptionError {
        if self.closed_by_libsrt(&raw) {
            return OptionError::InvalidState;
        }
        raw.into()
    }

    /// The acknowledgements, loss reports and data packets received from the
    /// peer so far, as one number that moves with each of them, not with a
    /// keepalive (see [`peer_activity_of`]). `None` once process exit has started, or
    /// when libsrt cannot report: it refuses statistics on a socket it has
    /// broken or closed.
    pub(crate) fn peer_activity(&self) -> Option<u64> {
        let _op = crate::exit_guard::enter()?;
        let mut perf: srt_sys::CBytePerfMon = unsafe { mem::zeroed() };
        let rc = unsafe { srt_sys::srt_bistats(self.handle, &raw mut perf, 0, 0) };
        if rc < 0 {
            return None;
        }
        Some(peer_activity_of(&perf))
    }

    /// The payload bytes libsrt still holds of what was sent, not yet
    /// acknowledged. Answers on a broken connection too, until libsrt removes
    /// the socket. `None` as for [`held_in_order`](Self::held_in_order).
    pub(crate) fn unacknowledged(&self) -> Option<u64> {
        if self.cancel.is_cancelled() {
            return None;
        }
        let _op = crate::exit_guard::enter()?;
        let mut bytes = 0usize;
        let rc =
            unsafe { srt_sys::srt_getsndbuffer(self.handle, std::ptr::null_mut(), &raw mut bytes) };
        (rc >= 0).then_some(bytes as u64)
    }

    /// The payload bytes libsrt has dropped unsent as too late since the
    /// connection began. `None` as for [`peer_activity`](Self::peer_activity).
    pub(crate) fn dropped_too_late(&self) -> Option<u64> {
        /// libsrt counts the SRT, UDP and IP headers with every packet.
        const HEADERS: u64 = 44;
        let _op = crate::exit_guard::enter()?;
        let mut perf: srt_sys::CBytePerfMon = unsafe { mem::zeroed() };
        if unsafe { srt_sys::srt_bistats(self.handle, &raw mut perf, 0, 0) } < 0 {
            return None;
        }
        let packets = u64::try_from(perf.pktSndDropTotal).unwrap_or(0);
        Some(perf.byteSndDropTotal.saturating_sub(HEADERS * packets))
    }

    /// Turn linger off, so the close that follows returns at once and
    /// discards what is still unsent.
    pub(crate) fn disable_linger(&mut self) -> Result<(), OptionError> {
        self.set_linger(Duration::ZERO)
    }

    /// Set the linger of the close that follows, in whole seconds; under one
    /// second turns it off.
    pub(crate) fn set_linger(&mut self, linger: Duration) -> Result<(), OptionError> {
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(OptionError::InvalidState);
        };
        set_linger_raw(self.handle, linger).map_err(|raw| self.option_error(raw))
    }

    /// The linger in effect; `ZERO` when it is off. `None` as for
    /// [`held_in_order`](Self::held_in_order).
    pub(crate) fn linger(&self) -> Option<Duration> {
        if self.cancel.is_cancelled() {
            return None;
        }
        let _op = crate::exit_guard::enter()?;
        let mut lin = LingerOpt {
            l_onoff: 0,
            l_linger: 0,
        };
        let mut len = mem::size_of::<LingerOpt>() as c_int;
        let rc = unsafe {
            srt_sys::srt_getsockopt(
                self.handle,
                0,
                srt_sys::SRT_SOCKOPT_SRTO_LINGER,
                (&raw mut lin).cast(),
                &raw mut len,
            )
        };
        if rc < 0 {
            return None;
        }
        let secs = if lin.l_onoff == 0 { 0 } else { lin.l_linger };
        // `l_linger` is a `u16` on Windows and a `c_int` elsewhere.
        Some(Duration::from_secs(
            u64::try_from(i64::from(secs)).unwrap_or(0),
        ))
    }

    /// Explicit close; rare. Drop handles the normal path.
    ///
    /// Infallible: the underlying `srt_close` return code is consumed by the
    /// cancel-handle closer. After `close()` returns, any other thread parked
    /// in `send`/`recv` on a clone of this socket's `cancel_handle()`
    /// observes `SendError::ConnectionBroken` / `RecvError::ConnectionBroken`.
    ///
    /// A close within about 1 ms of the connection's handshake (on an
    /// accepted socket: right after an [`accept`](crate::SrtListener::accept)
    /// that was already waiting) may reach a caller that connected in
    /// libsrt's blocking mode only at its peer idle timeout (libsrt's
    /// default: 5 s): the close sends one shutdown packet, and a blocking
    /// connect that is completing when it arrives discards it. The dials of
    /// this library run in non-blocking mode and are not affected; a
    /// third-party caller's `srt_connect` is. The same holds for the
    /// close a drop makes. Refuse such a caller at the handshake with a listen
    /// rule instead, or close after its first message has arrived. A caller
    /// that only receives sends no first message: refuse it at the handshake,
    /// or close no sooner than about 10 ms after the accept.
    pub fn close(self) {
        // ResourceCancel::cancel does the srt_close and is idempotent.
        self.cancel.cancel();
    }

    /// Clone-able close handle. Calling `cancel()` from any thread
    /// closes the underlying SRT socket — wakes a peer thread parked in
    /// `send` or `recv` with a Broken-class error. Idempotent.
    ///
    /// # Post-cancel fd-reuse note
    ///
    /// After `cancel()` fires, this `SrtSocket` still holds the integer
    /// libsrt handle. `&self` methods (`stats`, `peer_addr`, `local_addr`)
    /// called on the still-live `SrtSocket` after cross-thread cancel may
    /// operate on a reused fd if libsrt has reassigned that integer to a
    /// new socket in the interim. The transport layer guards against this
    /// by nulling the socket on `Broken`, but callers that retain bare
    /// `SrtSocket` values past a cancel should treat any post-cancel `&self`
    /// results as advisory. No memory unsafety results; libsrt validates
    /// handles internally.
    pub fn cancel_handle(&self) -> tst_core::ResourceCancel {
        self.cancel.clone()
    }
}

impl Drop for SrtSocket {
    fn drop(&mut self) {
        // No-op if explicit close() / cancel() already fired.
        //
        // `close_without_cancel`, NOT `cancel`: Drop runs on every transport
        // error path that retires a dead socket (`SrtTransport` nulls its
        // `Option<SrtSocket>` on a peer break), and a peer disconnect must not
        // latch the caller-visible `is_cancelled()`. The socket is still
        // closed and any parked call still woken — only the latch differs.
        self.cancel.close_without_cancel();
    }
}

// ============================================================================
// Helpers (private to crate; shared by socket.rs and listener.rs)
// ============================================================================

/// libsrt's `SRTO_CONNTIMEO` default (`CSrtConfig::DEF_CONNTIMEO_S` in
/// `srtcore/socketconfig.h`): the connect budget when the config leaves
/// `connect_timeout` unset.
const LIBSRT_DEFAULT_CONNTIMEO: Duration = Duration::from_secs(3);

/// Largest `SRTO_PEERIDLETIMEO` (ms) libsrt can carry: it multiplies the
/// value by 1000 into an `int`.
pub(crate) const MAX_PEER_IDLE_TIMEOUT_MS: u32 = (i32::MAX / 1000) as u32;

pub(crate) fn duration_to_ms(d: Duration) -> i32 {
    d.as_millis().min(i32::MAX as u128) as i32
}

/// `SRTO_RCVBUF`/`SRTO_SNDBUF` take an `i32`; a `u32` above `i32::MAX` would
/// wrap negative through `as` and misconfigure libsrt, so reject it instead.
fn buf_bytes_to_i32(name: &str, n: u32) -> Result<i32, OptionError> {
    i32::try_from(n).map_err(|_| {
        OptionError::OutOfRange(format!("{name} must be at most {}, got {n}", i32::MAX))
    })
}

/// `SRTO_INPUTBW` takes an `i64`; a `u64` above `i64::MAX` would wrap negative
/// through `as`, which libsrt reads as a different rate, so reject it instead.
fn bw_to_i64(name: &str, n: u64) -> Result<i64, OptionError> {
    i64::try_from(n).map_err(|_| {
        OptionError::OutOfRange(format!("{name} must be at most {}, got {n}", i64::MAX))
    })
}

/// Set `SRTO_RCVBUF` and warn if libsrt silently clamped it.
///
/// libsrt accepts any positive value but stores
/// `min(bytes / (MSS - 28), SRTO_FC)` packets and still returns success
/// (socketconfig.cpp, `RcvBufferSizeOptionToValue`) — at the default
/// flow-control window of 25600 packets and default MSS that's a hard
/// ceiling of ~37.7 MB, hit silently by anything larger. Read the
/// effective value back and warn on a shortfall beyond the benign
/// one-packet floor-division rounding, naming the knob that actually
/// lifts the ceiling. Callers must apply `SRTO_MSS` and `SRTO_FC` BEFORE
/// calling this — both feed the conversion above.
fn set_rcvbuf_checked(
    handle: srt_sys::SRTSOCKET,
    requested: u32,
    mss: Option<u16>,
) -> Result<(), OptionError> {
    let bytes = buf_bytes_to_i32("recv_buf_bytes", requested)?;
    set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_RCVBUF, bytes)?;
    // Everything below is diagnostics: a readback failure must not fail
    // a config apply whose set already succeeded — skip the warn instead.
    let Ok(effective) = get_int(handle, srt_sys::SRT_SOCKOPT_SRTO_RCVBUF) else {
        return Ok(());
    };
    // Rounding allowance from the MSS actually in effect on the socket
    // (libsrt may adjust the requested MSS); fall back to the configured
    // value / libsrt default only if that readback fails too.
    let mss_effective = get_int(handle, srt_sys::SRT_SOCKOPT_SRTO_MSS)
        .unwrap_or_else(|_| i32::from(mss.unwrap_or(1500)));
    let payload_per_pkt = i64::from(mss_effective) - 28;
    if i64::from(effective) + payload_per_pkt < i64::from(bytes) {
        tracing::warn!(
            requested_bytes = bytes,
            effective_bytes = effective,
            "SRTO_RCVBUF silently clamped to the flow-control window; raise \
             flow_window_packets (SRTO_FC, default 25600 packets) to lift \
             the ceiling"
        );
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_SET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Make the next `set_int` on this thread fail, then disarm.
#[cfg(test)]
fn fail_next_option_set() {
    FAIL_NEXT_SET.with(|f| f.set(true));
}

pub(crate) fn set_int(
    handle: srt_sys::SRTSOCKET,
    opt: srt_sys::SRT_SOCKOPT,
    value: i32,
) -> Result<(), OptionError> {
    #[cfg(test)]
    if FAIL_NEXT_SET.with(|f| f.replace(false)) {
        return Err(OptionError::OutOfRange("injected".into()));
    }
    set_int_raw(handle, opt, value).map_err(Into::into)
}

/// [`set_int`] with libsrt's error as it came, for a caller that tells its
/// codes apart.
fn set_int_raw(
    handle: srt_sys::SRTSOCKET,
    opt: srt_sys::SRT_SOCKOPT,
    value: i32,
) -> Result<(), crate::error::RawError> {
    let rc = unsafe {
        srt_sys::srt_setsockflag(
            handle,
            opt,
            (&raw const value).cast(),
            mem::size_of::<i32>() as c_int,
        )
    };
    if rc < 0 {
        return Err(last_error());
    }
    Ok(())
}

/// Read an `int` socket option back from libsrt. Used to detect the
/// silent adjustments libsrt applies at set time (e.g. `SRTO_RCVBUF`'s
/// flow-control-window clamp) — the setter returns success in those
/// cases, so a readback is the only way to see the effective value.
pub(crate) fn get_int(
    handle: srt_sys::SRTSOCKET,
    opt: srt_sys::SRT_SOCKOPT,
) -> Result<i32, OptionError> {
    let mut value: i32 = 0;
    let mut len = mem::size_of::<i32>() as c_int;
    let rc =
        unsafe { srt_sys::srt_getsockflag(handle, opt, (&raw mut value).cast(), &raw mut len) };
    if rc < 0 {
        return Err(last_error().into());
    }
    Ok(value)
}

pub(crate) fn set_i64(
    handle: srt_sys::SRTSOCKET,
    opt: srt_sys::SRT_SOCKOPT,
    value: i64,
) -> Result<(), OptionError> {
    let rc = unsafe {
        srt_sys::srt_setsockflag(
            handle,
            opt,
            (&raw const value).cast(),
            mem::size_of::<i64>() as c_int,
        )
    };
    if rc < 0 {
        return Err(last_error().into());
    }
    Ok(())
}

pub(crate) fn set_bool(
    handle: srt_sys::SRTSOCKET,
    opt: srt_sys::SRT_SOCKOPT,
    value: bool,
) -> Result<(), OptionError> {
    let v: i32 = if value { 1 } else { 0 };
    set_int(handle, opt, v)
}

pub(crate) fn read_bool(
    handle: srt_sys::SRTSOCKET,
    opt: srt_sys::SRT_SOCKOPT,
) -> Result<bool, OptionError> {
    get_int(handle, opt).map(|v| v != 0)
}

pub(crate) fn set_string(
    handle: srt_sys::SRTSOCKET,
    opt: srt_sys::SRT_SOCKOPT,
    value: &str,
) -> Result<(), OptionError> {
    let rc = unsafe {
        srt_sys::srt_setsockflag(handle, opt, value.as_ptr().cast(), value.len() as c_int)
    };
    if rc < 0 {
        return Err(last_error().into());
    }
    Ok(())
}

/// `struct linger` for `SRTO_LINGER`, hand-rolled because the `libc` crate
/// doesn't expose `linger` on `*-pc-windows-msvc`.
///
/// The ABI is NOT the same across platforms, and libsrt uses each platform's
/// native definition: POSIX `struct linger` is two `int` (8 bytes), but
/// Win32/Winsock `LINGER` is two `u_short` (4 bytes). libsrt validates the
/// option length with `cast_optval<linger>` which throws `MJ_NOTSUP/MN_INVAL`
/// ("Operation not supported: Bad parameters") when `optlen != sizeof(linger)`
/// (socketconfig.h:368-371) — so a POSIX-sized 8-byte struct is rejected on
/// Windows, breaking every sender connect (sender_defaults sets `linger`).
/// Match the field widths per platform so `size_of::<LingerOpt>()` equals the
/// `sizeof(linger)` libsrt expects.
#[cfg(windows)]
#[repr(C)]
struct LingerOpt {
    l_onoff: core::ffi::c_ushort,
    l_linger: core::ffi::c_ushort,
}
#[cfg(not(windows))]
#[repr(C)]
struct LingerOpt {
    l_onoff: c_int,
    l_linger: c_int,
}

/// Set `SRTO_LINGER`. Unlike most SRT options it takes a `struct linger`
/// (not an `int`), so we can't go through `set_int`. `Duration::ZERO` (or
/// any sub-second duration) disables linger entirely (`l_onoff = 0`),
/// causing `srt_close` to return immediately and discard any unsent
/// payload. Non-zero seconds are clamped into `i32` range.
pub(crate) fn set_linger(handle: srt_sys::SRTSOCKET, d: Duration) -> Result<(), OptionError> {
    set_linger_raw(handle, d).map_err(Into::into)
}

/// [`set_linger`] with libsrt's error as it came.
fn set_linger_raw(handle: srt_sys::SRTSOCKET, d: Duration) -> Result<(), crate::error::RawError> {
    // Field types differ per platform (see `LingerOpt`): Win32 LINGER fields
    // are `u_short` (cap at u16::MAX seconds), POSIX `int`.
    #[cfg(windows)]
    let lin = {
        let secs = d.as_secs().min(u16::MAX as u64) as core::ffi::c_ushort;
        LingerOpt {
            l_onoff: if secs > 0 { 1 } else { 0 },
            l_linger: secs,
        }
    };
    #[cfg(not(windows))]
    let lin = {
        let secs = d.as_secs().min(i32::MAX as u64) as c_int;
        LingerOpt {
            l_onoff: if secs > 0 { 1 } else { 0 },
            l_linger: secs,
        }
    };
    let rc = unsafe {
        srt_sys::srt_setsockopt(
            handle,
            0,
            srt_sys::SRT_SOCKOPT_SRTO_LINGER,
            (&raw const lin).cast(),
            std::mem::size_of::<LingerOpt>() as c_int,
        )
    };
    if rc < 0 {
        return Err(last_error());
    }
    Ok(())
}

pub(crate) fn set_passphrase(
    handle: srt_sys::SRTSOCKET,
    p: &Passphrase,
) -> Result<(), OptionError> {
    let bytes = p.as_bytes();
    let rc = unsafe {
        srt_sys::srt_setsockflag(
            handle,
            srt_sys::SRT_SOCKOPT_SRTO_PASSPHRASE,
            bytes.as_ptr().cast(),
            bytes.len() as c_int,
        )
    };
    if rc < 0 {
        return Err(last_error().into());
    }
    Ok(())
}

/// Apply the option set shared by `apply_socket_config` and
/// `apply_listener_config`: the fields of a `SrtSocketConfig` that mean
/// something on both a caller and a passive socket.
fn apply_common_options(
    handle: srt_sys::SRTSOCKET,
    opts: &SrtSocketConfig,
) -> Result<(), OptionError> {
    // Only an explicit key length is applied: left at 0, libsrt adopts the
    // peer's advertised length (AES-128 when neither side sets one). Set it
    // BEFORE the passphrase.
    if let Some(kl) = opts.key_length {
        set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_PBKEYLEN, kl.as_bytes())?;
    }
    if let Some(p) = opts.passphrase.as_ref() {
        set_passphrase(handle, p)?;
    }
    if let Some(d) = opts.latency {
        set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_LATENCY, duration_to_ms(d))?;
    }
    if let Some(d) = opts.recv_latency {
        set_int(
            handle,
            srt_sys::SRT_SOCKOPT_SRTO_RCVLATENCY,
            duration_to_ms(d),
        )?;
    }
    // MSS and the flow-control window MUST be applied before the SRT
    // buffer sizes: libsrt converts SRTO_RCVBUF/SRTO_SNDBUF to packets
    // using the MSS in effect at set time, and clamps SRTO_RCVBUF to the
    // SRTO_FC window in effect at set time (socketconfig.cpp,
    // RcvBufferSizeOptionToValue). With the old order — buffers first —
    // a config that raised both `flow_window_packets` and
    // `recv_buf_bytes` still had its receive buffer silently clamped to
    // the DEFAULT window (25600 packets ≈ 37.7 MB at default MSS),
    // making the FC raise a no-op for buffer sizing.
    if let Some(mss) = opts.mss {
        set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_MSS, mss as i32)?;
    }
    if let Some(n) = opts.flow_window_packets {
        set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_FC, n as i32)?;
    }
    if let Some(n) = opts.recv_buf_bytes {
        set_rcvbuf_checked(handle, n, opts.mss)?;
    }
    if let Some(bw) = opts.max_bandwidth {
        set_i64(handle, srt_sys::SRT_SOCKOPT_SRTO_MAXBW, bw.as_libsrt_i64())?;
    }
    if let Some(pct) = opts.overhead_bandwidth_pct {
        crate::options::validate_overhead_bandwidth_pct(pct as u32)
            .map_err(OptionError::OutOfRange)?;
        set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_OHEADBW, pct as i32)?;
    }
    if let Some(n) = opts.payload_size {
        set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_PAYLOADSIZE, n as i32)?;
    }
    if let Some(n) = opts.udp_recv_buffer_bytes {
        let bytes = buf_bytes_to_i32("udp_recv_buffer_bytes", n)?;
        set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_UDP_RCVBUF, bytes)?;
    }
    if let Some(n) = opts.loss_max_ttl {
        set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_LOSSMAXTTL, n as i32)?;
    }
    if let Some(on) = opts.too_late_packet_drop {
        set_bool(handle, srt_sys::SRT_SOCKOPT_SRTO_TLPKTDROP, on)?;
    }
    if let Some(pf) = opts.packet_filter.as_ref() {
        set_string(handle, srt_sys::SRT_SOCKOPT_SRTO_PACKETFILTER, pf.as_str())?;
    }
    if let Some(c) = opts.congestion {
        set_string(handle, srt_sys::SRT_SOCKOPT_SRTO_CONGESTION, c.as_str())?;
    }
    if let Some(t) = opts.recv_timeout {
        set_int(
            handle,
            srt_sys::SRT_SOCKOPT_SRTO_RCVTIMEO,
            duration_to_ms(t),
        )?;
    }
    if let Some(d) = opts.linger {
        set_linger(handle, d)?;
    }
    if let Some(d) = opts.peer_idle_timeout {
        // SRTO_PEERIDLETIMEO is a PRE option: set before connect or on the
        // listening socket, and accepted sockets inherit it. libsrt accepts
        // 0, which silently means "the floor": with no time condition left a
        // silent connection breaks once more than 16 expiry timers (about
        // 5 s) have fired. 0 is refused for that reason, not because it
        // breaks at once. libsrt stores milliseconds in an int and multiplies
        // by 1000, so larger values overflow and are refused too.
        // Checked on the millisecond value libsrt receives, so a positive
        // sub-millisecond duration cannot truncate to the 0 refused here.
        if d.as_millis() > u128::from(MAX_PEER_IDLE_TIMEOUT_MS) {
            return Err(OptionError::OutOfRange(format!(
                "peer_idle_timeout must be between 1 ms and {MAX_PEER_IDLE_TIMEOUT_MS} ms, got {} ms",
                d.as_millis()
            )));
        }
        let ms = duration_to_ms(d);
        if ms == 0 {
            return Err(OptionError::OutOfRange(format!(
                "peer_idle_timeout must be between 1 ms and {MAX_PEER_IDLE_TIMEOUT_MS} ms, got under 1 ms"
            )));
        }
        set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_PEERIDLETIMEO, ms)?;
    }
    if let Some(d) = opts.peer_latency {
        set_int(
            handle,
            srt_sys::SRT_SOCKOPT_SRTO_PEERLATENCY,
            duration_to_ms(d),
        )?;
    }
    if let Some(n) = opts.send_buf_bytes {
        let bytes = buf_bytes_to_i32("send_buf_bytes", n)?;
        set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_SNDBUF, bytes)?;
    }
    if let Some(bw) = opts.input_bandwidth {
        let bw = bw_to_i64("input_bandwidth", bw)?;
        set_i64(handle, srt_sys::SRT_SOCKOPT_SRTO_INPUTBW, bw)?;
    }
    if let Some(n) = opts.udp_send_buffer_bytes {
        let bytes = buf_bytes_to_i32("udp_send_buffer_bytes", n)?;
        set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_UDP_SNDBUF, bytes)?;
    }
    Ok(())
}

/// Apply every set field of a `SrtSocketConfig` to the handle.
pub(crate) fn apply_socket_config(
    handle: srt_sys::SRTSOCKET,
    cfg: &SrtSocketConfig,
) -> Result<(), OptionError> {
    apply_common_options(handle, cfg)?;
    if let Some(t) = cfg.send_timeout {
        set_int(
            handle,
            srt_sys::SRT_SOCKOPT_SRTO_SNDTIMEO,
            duration_to_ms(t),
        )?;
    }
    if let Some(t) = cfg.connect_timeout {
        // SRTO_CONNTIMEO is a PRE option (set before srt_connect); this
        // function is called between srt_create_socket and srt_connect, so
        // ordering is satisfied.
        set_int(
            handle,
            srt_sys::SRT_SOCKOPT_SRTO_CONNTIMEO,
            duration_to_ms(t),
        )?;
    }
    if let Some(id) = &cfg.stream_id {
        set_string(handle, srt_sys::SRT_SOCKOPT_SRTO_STREAMID, id.as_str())?;
    }
    if matches!(cfg.role, crate::options::Role::Sender) {
        set_bool(handle, srt_sys::SRT_SOCKOPT_SRTO_SENDER, true)?;
    }
    Ok(())
}

pub(crate) fn apply_listener_config(
    handle: srt_sys::SRTSOCKET,
    cfg: &crate::config::SrtListenerConfig,
) -> Result<(), OptionError> {
    apply_common_options(handle, &cfg.socket)?;
    set_bool(handle, srt_sys::SRT_SOCKOPT_SRTO_REUSEADDR, cfg.reuse_addr)?;
    Ok(())
}

pub(crate) fn read_stream_id(handle: srt_sys::SRTSOCKET) -> Option<String> {
    let bytes = read_stream_id_bytes(handle);
    let s = std::str::from_utf8(trim_stream_id_padding(&bytes)).ok()?;
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// `bytes` without its trailing NULs. libsrt's padding trim never inspects
/// the first byte, so a one-byte stream ID reads back with its three NUL pad
/// bytes; trailing NULs are always padding, never part of the stream ID.
pub(crate) fn trim_stream_id_padding(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    &bytes[..end]
}

/// The raw `SRTO_STREAMID` bytes, by length (a NUL byte included); empty on
/// error or when the socket has none.
pub(crate) fn read_stream_id_bytes(handle: srt_sys::SRTSOCKET) -> Vec<u8> {
    let mut buf = [0u8; 513];
    let mut len = buf.len() as c_int;
    let rc = unsafe {
        srt_sys::srt_getsockflag(
            handle,
            srt_sys::SRT_SOCKOPT_SRTO_STREAMID,
            buf.as_mut_ptr().cast(),
            &raw mut len,
        )
    };
    if rc < 0 || len <= 0 {
        return Vec::new();
    }
    buf[..len as usize].to_vec()
}

/// `SRTO_PAYLOADSIZE`; `None` when libsrt refuses the read or reports a
/// value that is not positive.
pub(crate) fn read_payload_size(handle: srt_sys::SRTSOCKET) -> Option<usize> {
    let mut value: c_int = 0;
    let mut len = std::mem::size_of::<c_int>() as c_int;
    let rc = unsafe {
        srt_sys::srt_getsockflag(
            handle,
            srt_sys::SRT_SOCKOPT_SRTO_PAYLOADSIZE,
            (&raw mut value).cast(),
            &raw mut len,
        )
    };
    if rc < 0 || value <= 0 {
        return None;
    }
    Some(value as usize)
}

/// The silent-peer reading of one statistics snapshot: the wrapping sum of
/// the ACKs, NAKs and data packets received in the socket's lifetime, each
/// widened through its unsigned twin first. Every one of them only grows
/// while the peer answers. The buffer gauges are left out: libsrt reads
/// them 0 whenever it cannot take its connection lock, so they go back and
/// forth with no packet from the peer.
fn peer_activity_of(p: &srt_sys::CBytePerfMon) -> u64 {
    u64::from(p.pktRecvACKTotal as u32)
        .wrapping_add(u64::from(p.pktRecvNAKTotal as u32))
        .wrapping_add(p.pktRecvTotal as u64)
}

pub(crate) fn perf_to_stats(p: &srt_sys::CBytePerfMon) -> SrtStats {
    SrtStats {
        bytes_sent: p.byteSentTotal,
        bytes_received: p.byteRecvTotal,
        bytes_lost_recv_side: p.byteRcvLossTotal,
        // CBytePerfMon doesn't expose byteSndLossTotal — sender-side loss is
        // only reported as packet count (pktSndLossTotal). We surface 0 for
        // bytes-lost-send-side; consumers should use packets_lost_send_side.
        bytes_lost_send_side: 0,
        packets_sent: p.pktSentTotal as u64,
        packets_received: p.pktRecvTotal as u64,
        packets_lost_recv_side: p.pktRcvLossTotal as u64,
        packets_lost_send_side: p.pktSndLossTotal as u64,
        packets_retransmitted: p.pktRetransTotal as u64,
        packets_dropped_recv_side: p.pktRcvDropTotal as u64,
        packets_dropped_send_side: p.pktSndDropTotal as u64,
        rtt: Duration::from_micros((p.msRTT.max(0.0) * 1000.0) as u64),
        send_bandwidth_bps: (p.mbpsSendRate * 1_000_000.0).max(0.0) as u64,
        recv_bandwidth_bps: (p.mbpsRecvRate * 1_000_000.0).max(0.0) as u64,
        mbps_estimated_bandwidth: p.mbpsBandwidth,
        send_buffer_packets: p.pktSndBuf as u32,
        recv_buffer_packets: p.pktRcvBuf as u32,
    }
}

fn io_from_option_error(e: OptionError) -> IoError {
    match e {
        OptionError::Other { kind, message } => IoError::Other { kind, message },
        other => IoError::Other {
            kind: SrtErrno::Unknown(0),
            message: other.to_string(),
        },
    }
}

fn classify_send_error(
    raw: crate::error::RawError,
    payload_len: usize,
    limit: usize,
    closed_by_libsrt: bool,
) -> SendError {
    // Deterministic check: if the caller's buffer obviously exceeds the
    // configured payload size, classify regardless of libsrt's specific
    // error wording (which has shifted across versions).
    if payload_len > limit {
        return SendError::PayloadTooLarge {
            actual: payload_len,
            limit,
        };
    }
    // After the size check: an oversized buffer is refused for its size,
    // whatever state the socket is in.
    if closed_by_libsrt {
        return SendError::ConnectionBroken;
    }
    if raw.message.contains("Message has no destination address")
        || raw.message.contains("payload size")
        || raw.message.contains("Invalid argument")
        || raw
            .message
            .contains("Incorrect use of Message API (sendmsg/recvmsg)")
    {
        return SendError::PayloadTooLarge {
            actual: payload_len,
            limit,
        };
    }
    raw.into()
}

fn classify_recv_error(raw: crate::error::RawError, buf_len: usize) -> RecvError {
    if raw.message.contains("Message size exceeds buffer") {
        return RecvError::BufferTooSmall {
            buf_len,
            message_len: 0,
        };
    }
    raw.into()
}

/// What `connect_with` answers once process exit has started.
/// `SrtConnectError` has no closed variant; `Other` is also what a connect
/// cancelled by a close reports.
fn refused_connect() -> SrtConnectError {
    SrtConnectError::Other {
        kind: SrtErrno::Unknown(0),
        message: crate::exit_guard::REFUSED.into(),
    }
}

/// libsrt's error for an operation whose socket was closed under it,
/// built from its code: what a dial ended by a cancel or an exit reports.
fn closed_during_dial() -> SrtConnectError {
    classify_connect_error(
        raw_error_of(srt_sys::SRT_ERRNO_SRT_ESCLOSED as c_int),
        RejectReason::Unknown,
    )
}

/// The error libsrt reports for `code`, with its text.
fn raw_error_of(code: c_int) -> crate::error::RawError {
    let ptr = unsafe { srt_sys::srt_strerror(code, 0) };
    let message = if ptr.is_null() {
        String::new()
    } else {
        unsafe { std::ffi::CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    };
    crate::error::RawError {
        kind: SrtErrno::from_raw(code),
        code,
        message,
    }
}

/// One attempt of a dial: `handle` connects to `addr` in libsrt's
/// non-blocking mode and the outcome is read off a one-call event set, which
/// libsrt wakes within about 10 ms of the handshake's end. A blocking
/// `srt_connect` would hand out a connection the listener had already
/// closed (libsrt notices only about 5 s later) and look at its deadline
/// only once a second.
///
/// The socket is subscribed BEFORE `srt_connect`: libsrt posts the
/// handshake's failure, or a fresh connection's break, once, to the event
/// sets subscribed at that moment, and a subscription made after either
/// never sees it (`CUDT::addEPoll`, srtcore/core.cpp).
///
/// The wait ends at `until`, the attempt's deadline. libsrt's own connect
/// timeout is set on the socket to the same time, but libsrt notices it
/// only on its receive thread's next pass, so the wait does not count on
/// it. A cancel of `cancel`, through `slot` or the process-exit guard,
/// closes the socket, which ends the wait.
fn dial(
    handle: srt_sys::SRTSOCKET,
    addr: &OsSocketAddr,
    cancel: &tst_core::ResourceCancel,
    slot: &CancelSlot,
    until: Instant,
) -> Result<(), SrtConnectError> {
    let ended = || slot.is_cancelled() || cancel.is_cancelled() || crate::exit_guard::is_exiting();
    #[cfg(test)]
    dial_hooks::run(&dial_hooks::BEFORE_OPTION, handle);
    if let Err(e) = set_bool(handle, srt_sys::SRT_SOCKOPT_SRTO_RCVSYN, false) {
        return Err(if ended() {
            closed_during_dial()
        } else {
            SrtConnectError::InvalidOption(e)
        });
    }
    let eid = unsafe { srt_sys::srt_epoll_create() };
    if eid < 0 {
        return Err(failed_before_the_handshake(ended()));
    }
    let set = crate::listener::EpollSet(eid);
    let events =
        (srt_sys::SRT_EPOLL_OPT_SRT_EPOLL_OUT | srt_sys::SRT_EPOLL_OPT_SRT_EPOLL_ERR) as c_int;
    #[cfg(test)]
    dial_hooks::run(&dial_hooks::BEFORE_SUBSCRIBE, handle);
    if unsafe { srt_sys::srt_epoll_add_usock(set.0, handle, &raw const events) } < 0 {
        return Err(failed_before_the_handshake(ended()));
    }
    // A cancel latches before its close runs, and a close made inside a
    // listener's decider runs on another thread: a dial whose cancel has
    // latched sends no handshake. This narrows the window, it cannot close
    // it: a cancel that latches after this check still lets the handshake
    // go out, and the rules after the wait decide.
    if ended() {
        return Err(closed_during_dial());
    }
    #[cfg(test)]
    dial_hooks::run(&dial_hooks::BEFORE_CONNECT, handle);
    let rc = unsafe { srt_sys::srt_connect(handle, addr.as_ptr().cast(), addr.len() as c_int) };
    if rc < 0 {
        let raw = last_error();
        // MUST read the reject reason from the live handle BEFORE
        // srt_close: once closed, libsrt's locateSocket returns null
        // and srt_getrejectreason always yields SRT_REJ_UNKNOWN.
        let reason = last_reject(handle);
        return Err(if ended() {
            closed_during_dial()
        } else {
            classify_connect_error(raw, reason)
        });
    }
    #[cfg(test)]
    dial_hooks::run(&dial_hooks::AFTER_CONNECT, handle);

    // At most what libsrt can scale to microseconds without overflow.
    let wait = until.saturating_duration_since(Instant::now());
    let wait_ms = wait.as_millis().min((i64::MAX / 1000) as u128) as i64;
    let mut ready = [srt_sys::SRT_EPOLL_EVENT { fd: 0, events: 0 }; 1];
    #[cfg(test)]
    dial_hooks::run(&dial_hooks::BEFORE_WAIT, handle);
    let n = unsafe { srt_sys::srt_epoll_uwait(set.0, ready.as_mut_ptr(), 1, wait_ms) };
    drop(set);
    #[cfg(test)]
    dial_hooks::run(&dial_hooks::AFTER_WAIT, handle);

    // Connected: a success wins, even over a cancel that latched meanwhile.
    // libsrt refuses the switch back to blocking on a connection that has
    // broken since; the rules below then decide.
    if unsafe { srt_sys::srt_getsockstate(handle) } == srt_sys::SRT_SOCKSTATUS_SRTS_CONNECTED {
        #[cfg(test)]
        dial_hooks::run(&dial_hooks::AFTER_CONNECTED_READ, handle);
        if set_bool(handle, srt_sys::SRT_SOCKOPT_SRTO_RCVSYN, true).is_ok() {
            #[cfg(test)]
            dial_hooks::run(&dial_hooks::AFTER_SWITCH, handle);
            return Ok(());
        }
    }
    // A close under the wait: by a cancel, the exit guard, or anyone else.
    if n < 0 || ended() {
        return Err(closed_during_dial());
    }
    // Whether the socket connected is the statistics call's answer, not the
    // reject reason's: a socket that connected and then broke reads reason
    // 0, and libsrt also stores a reason on a connected socket after the
    // fact (`Close` when any packet from the peer reaches it once broken,
    // srtcore/queue.cpp; a handshake error that reaches it while still
    // connected). NOCONN: the socket never connected. CONNLOST: connected,
    // then broken. EINVSOCK: the socket is gone from libsrt's table, and
    // with our own close ruled out above (and again below), libsrt dropped
    // it on its own, which it does only to a socket that has broken
    // (`checkBrokenSockets`, srtcore/api.cpp), and only a connected socket
    // breaks (a rejected or timed-out dial never does). Any close in the
    // process wakes the collector that drops it, so whether it is still
    // there is timing: one input, one outcome. It held no unread data (the
    // collector keeps such a socket), and every call on it reads broken.
    // A connection that completed and broke after a wait with no event
    // (n == 0) still reads as a timeout, as before.
    if n > 0
        && matches!(
            stats_error(handle),
            srt_sys::SRT_ERRNO_SRT_ECONNLOST | srt_sys::SRT_ERRNO_SRT_EINVSOCK
        )
    {
        #[cfg(test)]
        dial_hooks::run(&dial_hooks::AFTER_STATS, handle);
        if ended() {
            return Err(closed_during_dial());
        }
        // Refused on a broken socket; the first call on it reports the
        // break in either mode.
        let _ = set_bool(handle, srt_sys::SRT_SOCKOPT_SRTO_RCVSYN, true);
        return Ok(());
    }
    // Read on the live handle, before any close.
    let reason = last_reject(handle);
    #[cfg(test)]
    let reason = dial_hooks::reason(reason);
    match reason {
        // A rejection code this libsrt does not know.
        RejectReason::Unknown if n > 0 => Err(classify_connect_error(
            raw_error_of(srt_sys::SRT_ERRNO_SRT_ECONNREJ as c_int),
            reason,
        )),
        // libsrt's own connect timeout, or the wait's bound with no reason.
        RejectReason::Timeout | RejectReason::Unknown => Err(SrtConnectError::TimedOut),
        _ => Err(classify_connect_error(
            raw_error_of(srt_sys::SRT_ERRNO_SRT_ECONNREJ as c_int),
            reason,
        )),
    }
}

/// A failed event-set create or subscribe: nothing was sent.
fn failed_before_the_handshake(ended: bool) -> SrtConnectError {
    if ended {
        return closed_during_dial();
    }
    let raw = last_error();
    SrtConnectError::Other {
        kind: raw.kind,
        message: raw.message,
    }
}

/// The error code `srt_bistats` fails with on `handle`, or 0.
fn stats_error(handle: srt_sys::SRTSOCKET) -> c_int {
    let mut perf: srt_sys::CBytePerfMon = unsafe { mem::zeroed() };
    if unsafe { srt_sys::srt_bistats(handle, &raw mut perf, 0, 0) } < 0 {
        last_error().code
    } else {
        0
    }
}

/// Test hooks on a dial, run on the dialling thread with the socket (the
/// resolve and attempt-start hooks, before any socket exists, with
/// `SRT_INVALID_SOCK`).
/// One-shot: each is taken before it runs; a hook that must run again
/// re-arms itself.
#[cfg(test)]
pub(crate) mod dial_hooks {
    use crate::error::RejectReason;

    pub(crate) type Hook = std::cell::Cell<Option<fn(srt_sys::SRTSOCKET)>>;
    type ReasonHook = std::cell::Cell<Option<fn(RejectReason) -> RejectReason>>;

    std::thread_local! {
        /// Before the address is resolved.
        pub(crate) static BEFORE_RESOLVE: Hook = const { std::cell::Cell::new(None) };
        /// At an attempt's start, after the walk's checks.
        pub(crate) static ATTEMPT_START: Hook = const { std::cell::Cell::new(None) };
        /// Before the socket's first option is set.
        pub(crate) static BEFORE_OPTION: Hook = const { std::cell::Cell::new(None) };
        /// After the event set is created, before the socket is subscribed.
        pub(crate) static BEFORE_SUBSCRIBE: Hook = const { std::cell::Cell::new(None) };
        /// After the subscribe, before `srt_connect`.
        pub(crate) static BEFORE_CONNECT: Hook = const { std::cell::Cell::new(None) };
        /// Right after `srt_connect` returned.
        pub(crate) static AFTER_CONNECT: Hook = const { std::cell::Cell::new(None) };
        /// Right before the wait.
        pub(crate) static BEFORE_WAIT: Hook = const { std::cell::Cell::new(None) };
        /// Right after the wait.
        pub(crate) static AFTER_WAIT: Hook = const { std::cell::Cell::new(None) };
        /// After the state read `CONNECTED`, before the switch to blocking.
        pub(crate) static AFTER_CONNECTED_READ: Hook = const { std::cell::Cell::new(None) };
        /// After the switch to blocking succeeded.
        pub(crate) static AFTER_SWITCH: Hook = const { std::cell::Cell::new(None) };
        /// After the statistics call found a ready socket broken or gone,
        /// before the latch is read again.
        pub(crate) static AFTER_STATS: Hook = const { std::cell::Cell::new(None) };
        /// At the reject reason's read after the wait: gets the reason read
        /// and returns the one used.
        pub(crate) static REASON: ReasonHook = const { std::cell::Cell::new(None) };
    }

    pub(crate) fn reason(read: RejectReason) -> RejectReason {
        match REASON.with(std::cell::Cell::take) {
            Some(hook) => hook(read),
            None => read,
        }
    }

    pub(crate) fn run(hook: &'static std::thread::LocalKey<Hook>, handle: srt_sys::SRTSOCKET) {
        if let Some(hook) = hook.with(std::cell::Cell::take) {
            hook(handle);
        }
    }

    pub(crate) fn arm(hook: &'static std::thread::LocalKey<Hook>, f: fn(srt_sys::SRTSOCKET)) {
        hook.with(|h| h.set(Some(f)));
    }
}

/// Build a ResourceCancel that closes the SRTSOCKET on first cancel, and
/// make the socket reachable by the process-exit guard until then.
pub(crate) fn make_cancel_handle(handle: srt_sys::SRTSOCKET) -> tst_core::ResourceCancel {
    crate::exit_guard::tracked_cancel_handle(handle)
}

#[cfg(test)]
mod tests {
    use super::{SrtSocketState, socket_state_from_raw};

    /// Every value libsrt can return, and the ones around them.
    #[test]
    fn socket_state_from_raw_maps_every_libsrt_value() {
        use SrtSocketState::{Broken, Closed, Connected};
        let want = [
            (-1_i64, Broken), // out of range, not a libsrt state
            (0, Broken),
            (1, Broken),
            (2, Broken),
            (3, Broken),
            (4, Broken),
            (5, Connected),
            (6, Broken),
            (7, Closed),
            (8, Closed),
            (9, Closed),
            (10, Broken),
        ];
        for (raw, state) in want {
            assert_eq!(
                socket_state_from_raw(raw as srt_sys::SRT_SOCKSTATUS),
                state,
                "libsrt value {raw}"
            );
        }
    }

    fn get_i64(handle: srt_sys::SRTSOCKET, opt: srt_sys::SRT_SOCKOPT) -> i64 {
        let mut value: i64 = 0;
        let mut len = std::mem::size_of::<i64>() as std::ffi::c_int;
        let rc =
            unsafe { srt_sys::srt_getsockflag(handle, opt, (&raw mut value).cast(), &raw mut len) };
        assert!(rc >= 0, "srt_getsockflag failed");
        value
    }

    /// Peer latency, the send-side buffers and the input bandwidth mean
    /// something on a passive socket too: accepted sockets inherit them.
    #[test]
    fn listener_applies_peer_latency_and_send_side_buffers() {
        super::ensure_initialized();
        let lcfg = crate::config::SrtListenerConfig {
            socket: super::SrtSocketConfig {
                peer_latency: Some(std::time::Duration::from_millis(500)),
                udp_send_buffer_bytes: Some(2_000_000),
                input_bandwidth: Some(1_000_000),
                ..Default::default()
            },
            ..Default::default()
        };
        let h = unsafe { srt_sys::srt_create_socket() };
        super::apply_listener_config(h, &lcfg).unwrap();
        assert_eq!(
            super::get_int(h, srt_sys::SRT_SOCKOPT_SRTO_PEERLATENCY).unwrap(),
            500
        );
        assert_eq!(
            super::get_int(h, srt_sys::SRT_SOCKOPT_SRTO_UDP_SNDBUF).unwrap(),
            2_000_000
        );
        assert_eq!(get_i64(h, srt_sys::SRT_SOCKOPT_SRTO_INPUTBW), 1_000_000);
        unsafe { srt_sys::srt_close(h) };
    }

    /// A socket's `Debug` never prints the stream ID it carries.
    #[test]
    fn debug_hides_the_stream_id() {
        super::ensure_initialized();
        let handle = unsafe { srt_sys::srt_create_socket() };
        let sock = super::SrtSocket {
            handle,
            cancel: super::make_cancel_handle(handle),
            cached_stream_id: Some("hunter2-stream".to_string()),
            cached_payload_limit: 1316,
        };
        let text = format!("{sock:?}");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
    }

    /// An unset key length leaves SRTO_PBKEYLEN at libsrt's 0 (negotiate),
    /// on a caller and on a listener; an explicit one is applied even with no
    /// passphrase.
    #[test]
    #[cfg(feature = "mbedtls")]
    fn unset_key_length_leaves_pbkeylen_native() {
        super::ensure_initialized();
        let cfg = super::SrtSocketConfig {
            passphrase: Some(crate::options::Passphrase::new("secretsecretsecret").unwrap()),
            ..Default::default()
        };
        let h = unsafe { srt_sys::srt_create_socket() };
        super::apply_socket_config(h, &cfg).unwrap();
        assert_eq!(
            super::get_int(h, srt_sys::SRT_SOCKOPT_SRTO_PBKEYLEN).unwrap(),
            0
        );
        unsafe { srt_sys::srt_close(h) };

        let lcfg = crate::config::SrtListenerConfig {
            socket: cfg,
            ..Default::default()
        };
        let h = unsafe { srt_sys::srt_create_socket() };
        super::apply_listener_config(h, &lcfg).unwrap();
        assert_eq!(
            super::get_int(h, srt_sys::SRT_SOCKOPT_SRTO_PBKEYLEN).unwrap(),
            0
        );
        unsafe { srt_sys::srt_close(h) };

        let explicit = super::SrtSocketConfig {
            key_length: Some(crate::options::KeyLength::Aes256),
            ..Default::default()
        };
        let h = unsafe { srt_sys::srt_create_socket() };
        super::apply_socket_config(h, &explicit).unwrap();
        assert_eq!(
            super::get_int(h, srt_sys::SRT_SOCKOPT_SRTO_PBKEYLEN).unwrap(),
            32
        );
        unsafe { srt_sys::srt_close(h) };
    }

    /// libsrt silently clamps `SRTO_RCVBUF` to the flow-control window
    /// (default 25600 packets ≈ 37.7 MB at default MSS) — the setter
    /// still returns success. `set_rcvbuf_checked` must surface that as
    /// a warn naming the lifting knob. Empirically pins the clamp
    /// mechanism against the vendored libsrt, not just our wrapper.
    #[test]
    #[tracing_test::traced_test]
    fn rcvbuf_over_fc_window_clamps_and_warns() {
        super::ensure_initialized();
        let h = unsafe { srt_sys::srt_create_socket() };
        assert_ne!(h, super::SRT_INVALID_SOCK);
        let cfg = super::SrtSocketConfig {
            recv_buf_bytes: Some(60_000_000), // > default ceiling ~37.7 MB
            ..Default::default()
        };
        super::apply_socket_config(h, &cfg).unwrap();
        let effective = super::get_int(h, srt_sys::SRT_SOCKOPT_SRTO_RCVBUF).unwrap();
        unsafe { srt_sys::srt_close(h) };
        assert!(
            effective < 60_000_000,
            "expected libsrt to clamp 60 MB below the FC window, got {effective}"
        );
        assert!(logs_contain("SRTO_RCVBUF silently clamped"));
    }

    /// Raising `flow_window_packets` must actually lift the receive
    /// buffer ceiling — which requires SRTO_FC to be applied BEFORE
    /// SRTO_RCVBUF (libsrt clamps against the window in effect at set
    /// time). With the old buffers-first ordering this request came
    /// back clamped to the DEFAULT window and the FC raise was a no-op
    /// for buffer sizing.
    #[test]
    #[tracing_test::traced_test]
    fn rcvbuf_with_raised_fc_window_honors_request() {
        super::ensure_initialized();
        let h = unsafe { srt_sys::srt_create_socket() };
        assert_ne!(h, super::SRT_INVALID_SOCK);
        let cfg = super::SrtSocketConfig {
            flow_window_packets: Some(51_200), // 2x default → ceiling ~75 MB
            recv_buf_bytes: Some(60_000_000),
            ..Default::default()
        };
        super::apply_socket_config(h, &cfg).unwrap();
        let effective = super::get_int(h, srt_sys::SRT_SOCKOPT_SRTO_RCVBUF).unwrap();
        unsafe { srt_sys::srt_close(h) };
        // Allow the one-packet floor-division rounding, nothing more.
        assert!(
            i64::from(effective) + (1500 - 28) >= 60_000_000,
            "raised FC window did not lift the rcvbuf ceiling: effective {effective}"
        );
        assert!(!logs_contain("SRTO_RCVBUF silently clamped"));
    }

    /// Live accepted-handle test scaffold. Binds a raw libsrt listener on
    /// `127.0.0.1:0`, connects a peer from a daemon thread, and blocks until
    /// one connection is accepted. Returns `None` if loopback is unavailable
    /// (caller should SKIP). On `Some`, the caller owns the raw `accepted`
    /// handle and MUST eventually close it (or hand it to a `SrtSocket` that
    /// will); the returned `Cleanup` closes the listener and joins the peer
    /// thread on drop.
    ///
    /// Shared by the two `from_accepted` tests below so they don't duplicate
    /// the ~40 lines of raw libsrt listen/connect/accept boilerplate.
    fn accept_one_live() -> Option<(srt_sys::SRTSOCKET, Cleanup)> {
        use os_socketaddr::OsSocketAddr;
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        // Loopback gate (mirrors the integration harness's require_loopback!).
        if std::env::var_os("SKIP_LOOPBACK").is_some() || TcpListener::bind("127.0.0.1:0").is_err()
        {
            return None;
        }

        super::ensure_initialized();

        // Bind a raw libsrt listener and capture its port.
        let listener = unsafe { srt_sys::srt_create_socket() };
        assert_ne!(listener, super::SRT_INVALID_SOCK);
        let bind_addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        let os_bind = super::to_sockaddr(bind_addr);
        let rc = unsafe {
            srt_sys::srt_bind(
                listener,
                os_bind.as_ptr().cast(),
                os_bind.len() as super::c_int,
            )
        };
        assert!(rc >= 0, "srt_bind failed");
        assert!(
            unsafe { srt_sys::srt_listen(listener, 1) } >= 0,
            "srt_listen failed"
        );
        let mut name = OsSocketAddr::new();
        let mut nlen = name.capacity() as super::c_int;
        assert!(
            unsafe { srt_sys::srt_getsockname(listener, name.as_mut_ptr().cast(), &raw mut nlen) }
                >= 0
        );
        let port = super::from_sockaddr(&name).unwrap().port();

        // Connect a peer from a separate thread so the listener can accept.
        let ready = Arc::new(AtomicBool::new(false));
        let r = ready.clone();
        let peer = std::thread::spawn(move || {
            // Wait until the main thread has reached accept readiness.
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !r.load(Ordering::SeqCst) {
                if std::time::Instant::now() > deadline {
                    panic!("accept-ready signal never set");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            super::ensure_initialized();
            let s = unsafe { srt_sys::srt_create_socket() };
            let dst: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            let os_dst = super::to_sockaddr(dst);
            let rc = unsafe {
                srt_sys::srt_connect(s, os_dst.as_ptr().cast(), os_dst.len() as super::c_int)
            };
            assert!(rc >= 0, "peer srt_connect failed");
            // Keep the peer alive briefly so the accepted handle stays live.
            std::thread::sleep(Duration::from_millis(200));
            unsafe { srt_sys::srt_close(s) };
        });

        ready.store(true, Ordering::SeqCst);
        let mut acc_name = OsSocketAddr::new();
        let mut acc_len = acc_name.capacity() as super::c_int;
        let accepted = unsafe {
            srt_sys::srt_accept(listener, acc_name.as_mut_ptr().cast(), &raw mut acc_len)
        };
        assert_ne!(accepted, super::SRT_INVALID_SOCK, "srt_accept failed");

        Some((
            accepted,
            Cleanup {
                listener,
                peer: Some(peer),
            },
        ))
    }

    /// RAII cleanup for [`accept_one_live`]: closes the listener and joins the
    /// peer daemon thread when the test body ends (even on panic).
    struct Cleanup {
        listener: srt_sys::SRTSOCKET,
        peer: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(peer) = self.peer.take() {
                let _ = peer.join();
            }
            unsafe { srt_sys::srt_close(self.listener) };
        }
    }

    /// Accepted-handle cleanup on the failure path, through the real constructor:
    /// the first option set fails, and the handle must be closed, not leaked.
    #[test]
    fn from_accepted_closes_the_handle_when_an_option_fails() {
        let Some((accepted, _cleanup)) = accept_one_live() else {
            eprintln!("SKIP: loopback unavailable");
            return;
        };
        super::fail_next_option_set();
        let r = super::SrtSocket::from_accepted(accepted, None, None);
        assert!(r.is_err(), "the injected option failure must surface");
        let mut v: i32 = 0;
        let mut len = std::mem::size_of::<i32>() as super::c_int;
        let rc = unsafe {
            srt_sys::srt_getsockflag(
                accepted,
                srt_sys::SRT_SOCKOPT_SRTO_RCVTIMEO,
                (&raw mut v).cast(),
                &raw mut len,
            )
        };
        assert!(
            rc < 0,
            "accepted handle still valid after a failed from_accepted: leaked"
        );
    }

    // Leak regression, happy path and drift guard. Calls the REAL
    // `from_accepted` on a genuinely-live accepted handle and asserts it
    // returns a usable `SrtSocket`. This keeps `from_accepted` referenced by a
    // test (signature/field drift breaks compilation) and exercises its happy
    // path against live libsrt — so a regression in the FUNCTION (not just the
    // RAII property the failure-path test reconstructs) is caught.
    #[test]
    fn from_accepted_happy_path_yields_usable_socket() {
        use std::time::Duration;

        let Some((accepted, _cleanup)) = accept_one_live() else {
            eprintln!("SKIP: loopback unavailable");
            return;
        };

        // The real function, both with default (None) and explicit timeouts.
        let socket = super::SrtSocket::from_accepted(
            accepted,
            Some(Duration::from_secs(5)),
            Some(Duration::from_secs(5)),
        )
        .expect("from_accepted should succeed on a freshly-accepted live socket");

        // The returned SrtSocket owns the accepted handle and is usable: a
        // local_addr round-trip proves libsrt still recognizes the handle
        // (it was NOT closed by a spurious early return) and that the owner
        // wraps the same descriptor we handed in.
        assert_eq!(
            socket.raw_handle(),
            accepted,
            "from_accepted must own the handle it was given"
        );
        let local = socket
            .local_addr()
            .expect("local_addr on the accepted socket should succeed");
        assert!(local.ip().is_loopback(), "expected a loopback local addr");

        // Dropping the SrtSocket closes the accepted handle (no leak on the
        // success path either).
        drop(socket);
    }

    // Regression for the bug `SrtListener::accept_timeout`'s non-blocking probe
    // exposed: libsrt builds a newly-accepted socket as a live copy of the
    // listener's own socket state at the moment its internal
    // handshake-processing thread completes the connection
    // (`srtcore/api.cpp`'s `newConnection`: `new CUDTSocket(*ls)`) —
    // asynchronously and independently of when the application calls
    // `srt_accept`. `try_accept_nonblocking` transiently sets
    // `SRTO_RCVSYN=false` on the *listener* around one non-blocking probe
    // call; a connection whose handshake completion races that toggle used
    // to inherit `RCVSYN=false` PERMANENTLY, because `from_accepted` never
    // reset it. A non-blocking accepted socket's `recv()` returns
    // `SRT_EASYNCRCV` instead of blocking for `SRTO_RCVTIMEO`, which
    // `tst-interop`'s CI hit as a total-zero-delivery regression: the raw
    // error doesn't match `is_timeout`'s exact `SRT_ETIMEOUT` errno check,
    // so it gets classified as a fatal broken connection the instant
    // there's nothing to read yet.
    //
    // Can't reliably force the real race (it's a TOCTOU against libsrt's
    // own internal thread, not something this test can synchronize
    // against), so this instead tests `from_accepted`'s own contract
    // directly: feed it a handle that already has `RCVSYN=false` (simulating
    // exactly what an unlucky inherited-copy would look like) and assert it
    // normalizes the result back to blocking mode regardless.
    #[test]
    fn from_accepted_forces_blocking_mode_regardless_of_inherited_rcvsyn() {
        use std::time::Duration;

        let Some((accepted, _cleanup)) = accept_one_live() else {
            eprintln!("SKIP: loopback unavailable");
            return;
        };

        // Simulate an accepted handle that inherited non-blocking mode from
        // the listener (the exact state a raced accept_timeout probe can
        // leave behind).
        super::set_bool(accepted, srt_sys::SRT_SOCKOPT_SRTO_RCVSYN, false)
            .expect("set_bool RCVSYN=false on a live accepted handle");
        super::set_bool(accepted, srt_sys::SRT_SOCKOPT_SRTO_SNDSYN, false)
            .expect("set_bool SNDSYN=false on a live accepted handle");

        let socket = super::SrtSocket::from_accepted(
            accepted,
            Some(Duration::from_secs(5)),
            Some(Duration::from_secs(5)),
        )
        .expect("from_accepted should succeed on a freshly-accepted live socket");

        assert!(
            super::read_bool(socket.handle, srt_sys::SRT_SOCKOPT_SRTO_RCVSYN)
                .expect("read back RCVSYN"),
            "from_accepted must force RCVSYN back to blocking mode, not leave an inherited false"
        );
        assert!(
            super::read_bool(socket.handle, srt_sys::SRT_SOCKOPT_SRTO_SNDSYN)
                .expect("read back SNDSYN"),
            "from_accepted must force SNDSYN back to blocking mode, not leave an inherited false"
        );

        drop(socket);
    }

    // perf_to_stats must preserve sub-millisecond RTT precision.
    // libsrt's CBytePerfMon.msRTT is a float in milliseconds (e.g. 1.5 ms).
    // Duration::from_millis(1.5 as u64) truncates to 1ms;
    // Duration::from_micros((1.5 * 1000.0) as u64) keeps 1500µs.
    #[test]
    fn perf_to_stats_preserves_sub_ms_rtt() {
        let mut p: srt_sys::CBytePerfMon = unsafe { std::mem::zeroed() };
        p.msRTT = 1.5; // 1.5 ms — has a sub-millisecond component
        let stats = super::perf_to_stats(&p);
        assert_eq!(
            stats.rtt,
            std::time::Duration::from_micros(1500),
            "1.5 ms should map to 1500µs; got {:?}",
            stats.rtt
        );

        // Edge case: exactly 2 ms should also be exact.
        p.msRTT = 2.0;
        let stats2 = super::perf_to_stats(&p);
        assert_eq!(stats2.rtt, std::time::Duration::from_millis(2));

        // Negative values (should not happen but libsrt docs say > 0 on connected
        // socket) clamp to zero via max(0.0).
        p.msRTT = -1.0;
        let stats3 = super::perf_to_stats(&p);
        assert_eq!(stats3.rtt, std::time::Duration::ZERO);
    }

    #[test]
    fn udp_buffers_and_inputbw_above_signed_max_are_out_of_range() {
        super::ensure_initialized();
        for cfg in [
            super::SrtSocketConfig {
                udp_recv_buffer_bytes: Some(i32::MAX as u32 + 1),
                ..Default::default()
            },
            super::SrtSocketConfig {
                udp_send_buffer_bytes: Some(i32::MAX as u32 + 1),
                ..Default::default()
            },
            super::SrtSocketConfig {
                input_bandwidth: Some(i64::MAX as u64 + 1),
                ..Default::default()
            },
        ] {
            let h = unsafe { srt_sys::srt_create_socket() };
            let r = super::apply_socket_config(h, &cfg);
            unsafe { srt_sys::srt_close(h) };
            assert!(
                matches!(r, Err(crate::error::OptionError::OutOfRange(_))),
                "{r:?}"
            );
        }
    }

    // SRTO_RCVBUF/SNDBUF take an i32: a byte count above i32::MAX must be
    // rejected as OutOfRange, not wrapped negative by an `as` cast.
    #[test]
    fn buf_bytes_above_i32_max_is_out_of_range() {
        assert_eq!(super::buf_bytes_to_i32("recv_buf_bytes", 0).unwrap(), 0);
        assert_eq!(
            super::buf_bytes_to_i32("recv_buf_bytes", i32::MAX as u32).unwrap(),
            i32::MAX
        );
        let err = super::buf_bytes_to_i32("send_buf_bytes", i32::MAX as u32 + 1).unwrap_err();
        match err {
            crate::error::OptionError::OutOfRange(msg) => {
                assert!(
                    msg.contains("send_buf_bytes"),
                    "message names the field: {msg}"
                );
            }
            other => panic!("expected OutOfRange, got {other:?}"),
        }
    }

    /// `SRTO_LINGER` as libsrt reads it back: `(l_onoff, l_linger)`.
    fn linger_of(handle: srt_sys::SRTSOCKET) -> (i64, i64) {
        let mut lin = super::LingerOpt {
            l_onoff: 0,
            l_linger: 0,
        };
        let mut len = std::mem::size_of::<super::LingerOpt>() as super::c_int;
        let rc = unsafe {
            srt_sys::srt_getsockopt(
                handle,
                0,
                srt_sys::SRT_SOCKOPT_SRTO_LINGER,
                (&raw mut lin).cast(),
                &raw mut len,
            )
        };
        assert!(rc >= 0, "srt_getsockopt(SRTO_LINGER) failed");
        (i64::from(lin.l_onoff), i64::from(lin.l_linger))
    }

    /// A sender with the preset (5 s linger), connected to a loopback
    /// listener whose peer thread has accepted the connection and holds it
    /// until the returned sender is dropped; join the returned thread after
    /// that. `None` when loopback is unavailable.
    fn connected_preset_sender() -> Option<(
        super::SrtSocket,
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<()>,
    )> {
        if std::env::var_os("SKIP_LOOPBACK").is_some()
            || std::net::TcpListener::bind("127.0.0.1:0").is_err()
        {
            eprintln!("SKIP: loopback unavailable");
            return None;
        }
        let mut listener = crate::SrtListener::bind_with(
            &crate::config::SrtListenerConfig::default(),
            "127.0.0.1:0",
        )
        .expect("bind");
        let addr = listener.local_addr().expect("listener address");
        let wake = listener.cancel_handle();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel::<bool>();
        let peer = std::thread::spawn(move || {
            // Held until the test is done with the caller, so the
            // connection stays CONNECTED while the test works on it.
            let accepted = listener.accept();
            let _ = accepted_tx.send(accepted.is_ok());
            let _ = released.recv_timeout(std::time::Duration::from_secs(10));
            drop(accepted);
        });
        let connected =
            super::SrtSocket::connect_with(&super::SrtSocketConfig::sender_defaults(), addr);
        let socket = match connected {
            Ok(socket) => socket,
            Err(e) => {
                wake.cancel();
                let _ = peer.join();
                panic!("connect: {e}");
            }
        };
        // Handed out only once the peer holds the connection: libsrt drops a
        // connection whose caller closed before an accept took it off the
        // listener's queue, and that accept then waits for another for ever.
        let accepted = accepted_rx.recv_timeout(std::time::Duration::from_secs(5));
        if accepted != Ok(true) {
            wake.cancel();
            drop(socket);
            drop(release);
            let _ = peer.join();
            panic!("the peer did not accept the connection: {accepted:?}");
        }
        Some((socket, release, peer))
    }

    #[test]
    fn disable_linger_turns_linger_off_on_a_connected_socket_loopback() {
        let Some((mut socket, release, peer)) = connected_preset_sender() else {
            return;
        };

        assert_eq!(
            linger_of(socket.handle),
            (1, 5),
            "the sender preset lingers 5 s"
        );
        socket.disable_linger().expect("disable_linger");
        assert_eq!(linger_of(socket.handle).0, 0, "linger is off");

        drop(socket);
        drop(release);
        peer.join().expect("peer thread");
    }

    /// Once process exit has started nothing new enters libsrt: the set is
    /// refused and the socket keeps its linger.
    #[test]
    fn disable_linger_is_refused_once_process_exit_has_started_on_loopback() {
        if !crate::exit_guard::tests::in_own_process(
            "socket::tests::disable_linger_is_refused_once_process_exit_has_started_on_loopback",
        ) {
            return;
        }
        let Some((mut socket, release, peer)) = connected_preset_sender() else {
            return;
        };
        crate::exit_guard::set_exiting_for_test();

        assert!(
            matches!(
                socket.disable_linger(),
                Err(crate::error::OptionError::InvalidState)
            ),
            "disable_linger reached libsrt after exit had started"
        );
        assert_eq!(linger_of(socket.handle), (1, 5), "linger is unchanged");

        drop(socket);
        drop(release);
        peer.join().expect("peer thread");
    }

    /// Once process exit has started the reading does not enter libsrt: it
    /// is `None` where the connected socket read `Some` just before.
    #[test]
    fn peer_activity_is_none_once_process_exit_has_started_on_loopback() {
        if !crate::exit_guard::tests::in_own_process(
            "socket::tests::peer_activity_is_none_once_process_exit_has_started_on_loopback",
        ) {
            return;
        }
        let Some((socket, release, peer)) = connected_preset_sender() else {
            return;
        };
        assert!(
            socket.peer_activity().is_some(),
            "a connected socket has a reading"
        );
        assert_eq!(socket.state(), SrtSocketState::Connected);
        crate::exit_guard::set_exiting_for_test();

        assert_eq!(
            socket.peer_activity(),
            None,
            "the reading entered libsrt after exit had started"
        );
        assert_eq!(socket.state(), SrtSocketState::Closed, "state after exit");

        drop(socket);
        drop(release);
        peer.join().expect("peer thread");
    }

    /// `state()` reads `Closed` from the socket's own cancel, before libsrt
    /// is asked: here the cancel is latched while libsrt still reports the
    /// connection up, as when the close is made later on another thread.
    #[test]
    fn state_reads_closed_once_the_cancel_has_fired_before_libsrt_closes_on_loopback() {
        let Some((mut socket, release, peer)) = connected_preset_sender() else {
            return;
        };
        // A cancel that latches and closes nothing; the real one closes the
        // socket when it is dropped below.
        let real = std::mem::replace(
            &mut socket.cancel,
            tst_core::ResourceCancel::new(i64::from(socket.handle), |_| {}),
        );
        socket.cancel.cancel();
        assert_eq!(
            unsafe { srt_sys::srt_getsockstate(socket.handle) },
            srt_sys::SRT_SOCKSTATUS_SRTS_CONNECTED,
            "libsrt still reports the connection up"
        );
        assert_eq!(socket.state(), SrtSocketState::Closed);

        socket.cancel = real;
        drop(socket);
        drop(release);
        peer.join().expect("peer thread");
    }

    #[test]
    fn peer_activity_sums_acks_naks_and_packets_received() {
        let mut p: srt_sys::CBytePerfMon = unsafe { std::mem::zeroed() };
        p.pktRecvACKTotal = 3;
        p.pktRecvNAKTotal = 5;
        p.pktRecvTotal = 7;
        assert_eq!(super::peer_activity_of(&p), 15);

        // A counter libsrt has wrapped negative is read as its unsigned
        // twin, and the sum wraps instead of panicking.
        p.pktRecvACKTotal = -1;
        p.pktRecvNAKTotal = 0;
        p.pktRecvTotal = -1;
        assert_eq!(
            super::peer_activity_of(&p),
            u64::MAX.wrapping_add(u64::from(u32::MAX))
        );
    }
}

/// The dial's outcome rules, each driven through a hook at the point where
/// its race lands.
#[cfg(test)]
mod dial_tests {
    use super::dial_hooks::{self, arm};
    use super::{SrtSocket, SrtSocketConfig, SrtSocketState, closed_during_dial};
    use crate::config::SrtListenerConfig;
    use crate::error::{
        OptionError, RecvError, RejectReason, SendError, SrtConnectError, SrtErrno,
    };
    use crate::options::StreamId;
    use crate::{SrtListener, SrtListenerBuilder};
    use std::cell::{Cell, RefCell};
    use std::net::{SocketAddr, UdpSocket};
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};
    use tst_core::cancel::CancelSlot;
    use tst_test_helpers::timing::scaled;

    fn loopback() -> bool {
        if std::env::var_os("SKIP_LOOPBACK").is_some()
            || std::net::TcpListener::bind("127.0.0.1:0").is_err()
        {
            eprintln!("SKIP: loopback unavailable");
            return false;
        }
        true
    }

    /// A UDP socket that never answers, and its address.
    fn silent() -> (UdpSocket, SocketAddr) {
        let s = UdpSocket::bind("127.0.0.1:0").expect("bind a silent socket");
        let a = s.local_addr().expect("silent address");
        (s, a)
    }

    fn assert_closed_during_dial(r: Result<SrtSocket, SrtConnectError>) {
        let want = closed_during_dial();
        match (r, &want) {
            (
                Err(SrtConnectError::Other { kind, message }),
                SrtConnectError::Other {
                    kind: want_kind,
                    message: want_message,
                },
            ) if kind == *want_kind && message == *want_message => {}
            (other, _) => panic!("expected {want:?}, got {other:?}"),
        }
    }

    thread_local! {
        static ATTEMPTS: Cell<usize> = const { Cell::new(0) };
        static SLOT: RefCell<Option<Arc<CancelSlot>>> = const { RefCell::new(None) };
        /// Asked by a hook: the peer closes its accepted connection.
        static CLOSE_PEER: RefCell<Option<mpsc::Sender<()>>> = const { RefCell::new(None) };
        /// Whether a hook saw the state it waited for.
        static SAW: Cell<bool> = const { Cell::new(false) };
        static HOOK_RETURNED: Cell<Option<Instant>> = const { Cell::new(None) };
        static LEFT_CONNECTING: Cell<bool> = const { Cell::new(false) };
        /// Whether the peer's rejection was in when a hook latched a cancel.
        static REJECTED_FIRST: Cell<bool> = const { Cell::new(false) };
        /// A closer a hook started and holds before its `srt_close`, and
        /// the sender that lets it go on.
        static HELD_CLOSE: RefCell<Option<(mpsc::Sender<()>, thread::JoinHandle<()>)>> =
            const { RefCell::new(None) };
    }

    fn count_attempt(_: srt_sys::SRTSOCKET) {
        ATTEMPTS.with(|n| n.set(n.get() + 1));
        arm(&dial_hooks::ATTEMPT_START, count_attempt);
    }

    /// Polls `handle`'s state every millisecond until `done` holds or
    /// `limit` has passed; whether it held.
    fn wait_for_state(
        handle: srt_sys::SRTSOCKET,
        limit: Duration,
        done: impl Fn(srt_sys::SRT_SOCKSTATUS) -> bool,
    ) -> bool {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            if done(unsafe { srt_sys::srt_getsockstate(handle) }) {
                return true;
            }
            thread::sleep(Duration::from_millis(1));
        }
        false
    }

    fn ask_the_peer_to_close() {
        CLOSE_PEER.with(|c| {
            if let Some(tx) = c.borrow_mut().take() {
                let _ = tx.send(());
            }
        });
    }

    /// Waits (at most 1 s) until the peer's one message has reached the
    /// dialling socket, asks the peer to close, then waits (at most 1 s)
    /// until the socket reads BROKEN. The unread message keeps libsrt's
    /// collector from dropping the broken socket meanwhile.
    fn close_peer_after_its_message_then_wait_for_broken(handle: srt_sys::SRTSOCKET) {
        let until = Instant::now() + Duration::from_secs(1);
        loop {
            let mut perf: srt_sys::CBytePerfMon = unsafe { std::mem::zeroed() };
            let rc = unsafe { srt_sys::srt_bistats(handle, &raw mut perf, 0, 0) };
            if rc == 0 && perf.pktRecvTotal >= 1 {
                break;
            }
            if Instant::now() >= until {
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        ask_the_peer_to_close();
        let broken = wait_for_state(handle, Duration::from_secs(1), |s| {
            s == srt_sys::SRT_SOCKSTATUS_SRTS_BROKEN
        });
        SAW.with(|b| b.set(broken));
    }

    /// Asks the peer to close, then waits until libsrt has dropped the
    /// dialling socket (it reads CLOSED or NONEXIST). The deadline covers
    /// the collector's one-second sleep; here the peer's close in this
    /// process wakes it at once.
    fn close_peer_then_wait_until_gone(handle: srt_sys::SRTSOCKET) {
        ask_the_peer_to_close();
        let gone = wait_for_state(handle, Duration::from_secs(2), |s| {
            s == srt_sys::SRT_SOCKSTATUS_SRTS_CLOSED || s == srt_sys::SRT_SOCKSTATUS_SRTS_NONEXIST
        });
        SAW.with(|b| b.set(gone));
    }

    /// A listener on loopback whose peer thread accepts one connection,
    /// sends `message` on it if there is one, and holds it until asked
    /// (through the returned sender) to close it.
    fn closing_peer(
        message: Option<&'static [u8]>,
    ) -> (SocketAddr, mpsc::Sender<()>, thread::JoinHandle<bool>) {
        let mut listener = SrtListener::bind_with(&SrtListenerConfig::default(), "127.0.0.1:0")
            .expect("bind a listener");
        let addr = listener.local_addr().expect("listener address");
        let (close_tx, close_rx) = mpsc::channel::<()>();
        let peer = thread::spawn(move || {
            let mut accepted = listener.accept_timeout(scaled(Duration::from_secs(5)));
            let mut ok = accepted.is_ok();
            if let (Ok((socket, _)), Some(message)) = (accepted.as_mut(), message) {
                ok &= socket.send(message).is_ok();
            }
            let _ = close_rx.recv_timeout(Duration::from_secs(10));
            drop(accepted);
            ok
        });
        (addr, close_tx, peer)
    }

    fn config(timeout: Duration) -> SrtSocketConfig {
        SrtSocketConfig {
            connect_timeout: Some(timeout),
            ..SrtSocketConfig::default()
        }
    }

    /// Sends until the first failure (at most 200 ms) and returns it.
    fn first_send_error(socket: &mut SrtSocket) -> (Option<SendError>, Duration) {
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(200) {
            if let Err(e) = socket.send(&[0x47; 188]) {
                return (Some(e), started.elapsed());
            }
            thread::sleep(Duration::from_millis(1));
        }
        (None, started.elapsed())
    }

    #[test]
    fn the_walk_stops_at_a_cancelled_slot() {
        if !loopback() {
            return;
        }
        let (silent_a, a) = silent();
        let (silent_b, b) = silent();
        let slot = Arc::new(CancelSlot::new());
        let canceller = {
            let slot = Arc::clone(&slot);
            thread::spawn(move || {
                silent_a
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut buf = [0u8; 2048];
                silent_a
                    .recv_from(&mut buf)
                    .expect("the first address was dialled");
                slot.cancel();
                Instant::now()
            })
        };
        ATTEMPTS.with(|n| n.set(0));
        arm(&dial_hooks::ATTEMPT_START, count_attempt);
        let r = SrtSocket::connect_with_slot(
            &config(scaled(Duration::from_secs(4))),
            &[a, b][..],
            &slot,
        );
        let ended = Instant::now();
        let cancelled = canceller.join().expect("canceller");
        dial_hooks::ATTEMPT_START.with(Cell::take);
        assert_closed_during_dial(r);
        let after = ended.saturating_duration_since(cancelled);
        assert!(
            after < Duration::from_millis(250),
            "the dial ended {after:?} after the cancel"
        );
        silent_b
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut buf = [0u8; 2048];
        assert!(
            silent_b.recv_from(&mut buf).is_err(),
            "the second address was dialled after the cancel"
        );
        assert_eq!(ATTEMPTS.with(Cell::get), 1, "attempts begun");
    }

    const MESSAGE: &[u8] = b"sent before the close";

    /// The peer sends one message and closes; `hook` sees the socket
    /// BROKEN. The dial hands the socket out, the message is delivered on
    /// it once due, and a send reports the break.
    fn handed_out_broken_with_its_message(hook: &'static std::thread::LocalKey<dial_hooks::Hook>) {
        let (addr, close_tx, peer) = closing_peer(Some(MESSAGE));
        CLOSE_PEER.with(|c| *c.borrow_mut() = Some(close_tx));
        SAW.with(|b| b.set(false));
        arm(hook, close_peer_after_its_message_then_wait_for_broken);
        let r = SrtSocket::connect_with(&config(Duration::from_secs(3)), addr);
        let ran = hook.with(Cell::take).is_none();
        CLOSE_PEER.with(|c| c.borrow_mut().take());
        assert!(ran, "the hook never ran");
        assert!(SAW.with(Cell::get), "the socket never read BROKEN");
        let mut socket = r.expect("a connection the peer closed is handed out");
        assert_eq!(socket.state(), SrtSocketState::Broken);
        // A broken socket hands out a message only once it is due (the
        // latency after it was sent) and reads CONNLOST until then.
        let until = Instant::now() + scaled(Duration::from_secs(2));
        let mut buf = [0u8; 1500];
        let got = loop {
            match socket.recv(&mut buf) {
                Ok(n) => break &buf[..n],
                Err(RecvError::ConnectionBroken) if Instant::now() < until => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("the message was not delivered: {e:?}"),
            }
        };
        assert_eq!(got, MESSAGE);
        let (e, took) = first_send_error(&mut socket);
        assert!(
            matches!(e, Some(SendError::ConnectionBroken)),
            "the first send gave {e:?} after {took:?}"
        );
        drop(socket);
        assert!(peer.join().expect("peer"), "the peer accepted and sent");
    }

    #[test]
    fn a_dial_whose_peer_closed_before_the_state_read_is_handed_out() {
        if !loopback() {
            return;
        }
        handed_out_broken_with_its_message(&dial_hooks::AFTER_WAIT);
    }

    #[test]
    fn a_refused_switch_on_a_socket_closed_at_once_is_handed_out() {
        if !loopback() {
            return;
        }
        handed_out_broken_with_its_message(&dial_hooks::AFTER_CONNECTED_READ);
    }

    fn close(_: RejectReason) -> RejectReason {
        RejectReason::Close
    }

    fn rogue(_: RejectReason) -> RejectReason {
        RejectReason::Rogue
    }

    /// libsrt stores `Close` as the reason of a socket that connected and
    /// broke when any packet from the peer reaches it afterwards. The
    /// connection is still handed out, with the message the peer sent.
    #[test]
    fn a_close_reason_stored_after_the_break_is_handed_out() {
        if !loopback() {
            return;
        }
        dial_hooks::REASON.with(|h| h.set(Some(close)));
        handed_out_broken_with_its_message(&dial_hooks::AFTER_CONNECTED_READ);
        let armed = dial_hooks::REASON.with(Cell::take).is_some();
        assert!(armed, "the reason was read for a connection");
    }

    /// The statistics call decides before any reason is read, also for a
    /// connection libsrt has already dropped: whatever the reason would
    /// read, the connection is handed out.
    #[test]
    fn a_reason_on_a_connection_libsrt_already_dropped_is_handed_out() {
        if !loopback() {
            return;
        }
        dial_hooks::REASON.with(|h| h.set(Some(rogue)));
        let (socket, peer) = removed_hand_out(&config(Duration::from_secs(3)));
        let armed = dial_hooks::REASON.with(Cell::take).is_some();
        drop(socket);
        assert!(peer.join().expect("peer"), "the peer accepted");
        assert!(armed, "the reason was read for a connection");
    }

    /// A dial that never connected stays a rejection whatever its reason,
    /// `Close` included (what a closing listener answers).
    #[test]
    fn a_close_reason_on_a_dial_that_never_connected_is_a_rejection() {
        if !loopback() {
            return;
        }
        let (listener, addr, cfg) = refusing_listener();
        dial_hooks::REASON.with(|h| h.set(Some(close)));
        let r = SrtSocket::connect_with(&cfg, addr);
        let read = dial_hooks::REASON.with(Cell::take).is_none();
        assert!(read, "the reason was never read");
        match r {
            Err(SrtConnectError::Rejected {
                reason: RejectReason::Close,
                ..
            }) => {}
            other => panic!("expected Rejected(Close), got {other:?}"),
        }
        drop(listener);
    }

    /// The peer closes with nothing sent, and libsrt drops the dialling
    /// socket before the dial reads it: still a connection, handed out
    /// broken, with its configured payload size and stream ID.
    #[test]
    fn a_dial_whose_socket_libsrt_already_dropped_is_handed_out_broken() {
        if !loopback() {
            return;
        }
        let config = SrtSocketConfig {
            payload_size: Some(1000),
            stream_id: Some(StreamId::new("handed-out").expect("stream id")),
            ..config(Duration::from_secs(3))
        };
        let (mut socket, peer) = removed_hand_out(&config);
        assert_eq!(socket.payload_limit(), 1000, "the configured payload size");
        assert_eq!(
            socket.stream_id(),
            Some("handed-out"),
            "the configured stream id"
        );
        let mut buf = [0u8; 1500];
        let got = socket.recv(&mut buf);
        assert!(
            matches!(got, Err(RecvError::ConnectionBroken)),
            "the first recv gave {got:?}"
        );
        let sent = socket.send(&[0x47; 188]);
        assert!(
            matches!(sent, Err(SendError::ConnectionBroken)),
            "the first send gave {sent:?}"
        );
        drop(socket);
        assert!(peer.join().expect("peer"), "the peer accepted");
    }

    /// A dial that libsrt drops between its wait and its reads, handed out
    /// with the socket already removed, and the peer's thread.
    fn removed_hand_out(config: &SrtSocketConfig) -> (SrtSocket, thread::JoinHandle<bool>) {
        let (addr, close_tx, peer) = closing_peer(None);
        CLOSE_PEER.with(|c| *c.borrow_mut() = Some(close_tx));
        SAW.with(|b| b.set(false));
        arm(&dial_hooks::AFTER_WAIT, close_peer_then_wait_until_gone);
        let r = SrtSocket::connect_with(config, addr);
        let ran = dial_hooks::AFTER_WAIT.with(Cell::take).is_none();
        CLOSE_PEER.with(|c| c.borrow_mut().take());
        assert!(ran, "the hook never ran");
        assert!(SAW.with(Cell::get), "libsrt never dropped the socket");
        let socket = r.expect("a connection libsrt dropped is handed out");
        assert_eq!(socket.state(), SrtSocketState::Closed);
        (socket, peer)
    }

    /// A timeout set on a socket libsrt has removed reads as on a closed
    /// socket, not as a misuse of the API.
    #[test]
    fn set_send_timeout_on_a_removed_hand_out_reads_invalid_state() {
        if !loopback() {
            return;
        }
        let (mut socket, peer) = removed_hand_out(&config(Duration::from_secs(3)));
        let got = socket.set_send_timeout(Some(Duration::from_millis(100)));
        assert!(
            matches!(got, Err(OptionError::InvalidState)),
            "set_send_timeout gave {got:?}"
        );
        drop(socket);
        assert!(peer.join().expect("peer"), "the peer accepted");
    }

    #[test]
    fn set_recv_timeout_on_a_removed_hand_out_reads_invalid_state() {
        if !loopback() {
            return;
        }
        let (mut socket, peer) = removed_hand_out(&config(Duration::from_secs(3)));
        let got = socket.set_recv_timeout(Some(Duration::from_millis(100)));
        assert!(
            matches!(got, Err(OptionError::InvalidState)),
            "set_recv_timeout gave {got:?}"
        );
        drop(socket);
        assert!(peer.join().expect("peer"), "the peer accepted");
    }

    #[test]
    fn disable_linger_on_a_removed_hand_out_reads_invalid_state() {
        if !loopback() {
            return;
        }
        let (mut socket, peer) = removed_hand_out(&config(Duration::from_secs(3)));
        let got = socket.disable_linger();
        assert!(
            matches!(got, Err(OptionError::InvalidState)),
            "disable_linger gave {got:?}"
        );
        drop(socket);
        assert!(peer.join().expect("peer"), "the peer accepted");
    }

    /// A managed sender configured below libsrt's default payload size
    /// whose first connection is handed out after libsrt dropped it sizes
    /// its messages for the configured limit from the start: the bundle
    /// that meets the dead connection is sent again on the next one
    /// without a refusal, and nothing is lost.
    #[test]
    fn a_managed_sender_whose_first_dial_was_dropped_keeps_the_configured_limit_on_loopback() {
        use crate::shells::managed_sender_from_url;
        use crate::url::SrtUrl;
        use tst_core::transport::Transport;
        use tst_pipeline::{BackoffStrategy, ReconnectPolicy, SenderConfig};

        const PACKETS: u8 = 21;
        if !loopback() {
            return;
        }
        let mut listener = SrtListener::bind_with(&SrtListenerConfig::default(), "127.0.0.1:0")
            .expect("bind a listener");
        let port = listener.local_addr().expect("listener address").port();
        let (close_tx, close_rx) = mpsc::channel::<()>();
        let peer = thread::spawn(move || {
            let first = listener.accept_timeout(scaled(Duration::from_secs(5)));
            let _ = close_rx.recv_timeout(Duration::from_secs(10));
            drop(first);
            let (mut second, _) = listener
                .accept_timeout(scaled(Duration::from_secs(10)))
                .map_err(|e| format!("the second accept: {e:?}"))?;
            second
                .set_recv_timeout(Some(scaled(Duration::from_secs(5))))
                .map_err(|e| format!("the receive timeout: {e:?}"))?;
            let mut numbers = Vec::new();
            let mut buf = [0u8; 1500];
            while numbers.len() < usize::from(PACKETS) {
                let n = second
                    .recv(&mut buf)
                    .map_err(|e| format!("after {numbers:?}: {e:?}"))?;
                numbers.extend(buf[..n].chunks(188).map(|p| p[4]));
            }
            Ok::<_, String>(numbers)
        });

        CLOSE_PEER.with(|c| *c.borrow_mut() = Some(close_tx));
        SAW.with(|b| b.set(false));
        arm(&dial_hooks::AFTER_WAIT, close_peer_then_wait_until_gone);
        let url = SrtUrl::parse(&format!(
            "srt://127.0.0.1:{port}?mode=caller&payloadsize=1000&conntimeo=3000"
        ))
        .expect("url");
        let mut policy = ReconnectPolicy::default();
        policy.max_attempts = Some(3);
        policy.backoff = BackoffStrategy::Constant(Duration::from_millis(50));
        let opened = managed_sender_from_url(&url, policy, SenderConfig::default());
        let ran = dial_hooks::AFTER_WAIT.with(Cell::take).is_none();
        CLOSE_PEER.with(|c| c.borrow_mut().take());
        assert!(ran, "the hook never ran");
        assert!(SAW.with(Cell::get), "libsrt never dropped the socket");
        let (mut sender, _handles, _stats) = opened.expect("the first dial is handed out");

        let mut limits = vec![sender.transport().max_payload()];
        for i in 0..PACKETS {
            let mut packet = [0u8; 188];
            packet[..4].copy_from_slice(&[0x47, 0x01, 0x00, 0x10]);
            packet[4] = i;
            if let Err(e) = sender.send_ts(&packet) {
                panic!("packet {i} was refused: {e:?}");
            }
            limits.push(sender.transport().max_payload());
        }
        sender.flush().expect("flush");
        limits.push(sender.transport().max_payload());
        let numbers = peer.join().expect("peer").expect("the peer");
        drop(sender);
        assert!(
            limits.iter().all(|&l| l == 1000),
            "the limits the sender reported: {limits:?}"
        );
        assert_eq!(
            numbers,
            (0..PACKETS).collect::<Vec<_>>(),
            "the packets received"
        );
    }

    /// A cancel that lands after the statistics call has read the
    /// connection, before the dial hands it out, still wins.
    #[test]
    fn a_cancel_after_the_statistics_read_wins_over_the_hand_out() {
        if !loopback() {
            return;
        }
        let (addr, close_tx, peer) = closing_peer(None);
        let slot = Arc::new(CancelSlot::new());
        CLOSE_PEER.with(|c| *c.borrow_mut() = Some(close_tx));
        SLOT.with(|s| *s.borrow_mut() = Some(Arc::clone(&slot)));
        SAW.with(|b| b.set(false));
        arm(&dial_hooks::AFTER_WAIT, close_peer_then_wait_until_gone);
        arm(&dial_hooks::AFTER_STATS, cancel_the_slot);
        let r = SrtSocket::connect_with_slot(&config(Duration::from_secs(3)), addr, &slot);
        let ran = dial_hooks::AFTER_STATS.with(Cell::take).is_none();
        dial_hooks::AFTER_WAIT.with(Cell::take);
        CLOSE_PEER.with(|c| c.borrow_mut().take());
        SLOT.with(|s| s.borrow_mut().take());
        assert!(SAW.with(Cell::get), "libsrt never dropped the socket");
        assert!(ran, "the hook never ran");
        assert_closed_during_dial(r);
        assert!(peer.join().expect("peer"), "the peer accepted");
    }

    fn cancel_the_slot(_: srt_sys::SRTSOCKET) {
        SLOT.with(|s| {
            if let Some(slot) = s.borrow().as_ref() {
                slot.cancel();
            }
        });
    }

    #[test]
    fn a_cancel_after_the_dial_connected_still_returns_the_connection() {
        if !loopback() {
            return;
        }
        let (addr, close_tx, peer) = closing_peer(None);
        let slot = Arc::new(CancelSlot::new());
        SLOT.with(|s| *s.borrow_mut() = Some(Arc::clone(&slot)));
        arm(&dial_hooks::AFTER_SWITCH, cancel_the_slot);
        let r = SrtSocket::connect_with_slot(&config(Duration::from_secs(3)), addr, &slot);
        let ran = dial_hooks::AFTER_SWITCH.with(Cell::take).is_none();
        SLOT.with(|s| s.borrow_mut().take());
        assert!(ran, "the hook never ran");
        assert!(slot.is_cancelled());
        let socket = r.expect("a dial that connected before the cancel succeeds");
        assert_eq!(socket.state(), SrtSocketState::Closed);
        drop(socket);
        let _ = close_tx.send(());
        let _ = peer.join();
    }

    fn close_raw(handle: srt_sys::SRTSOCKET) {
        unsafe { srt_sys::srt_close(handle) };
    }

    #[test]
    fn a_close_without_a_cancel_during_the_wait_reads_socket_closed() {
        if !loopback() {
            return;
        }
        let (_silent, dead) = silent();
        arm(&dial_hooks::BEFORE_WAIT, close_raw);
        let started = Instant::now();
        let r = SrtSocket::connect_with(&config(scaled(Duration::from_secs(3))), dead);
        let took = started.elapsed();
        let ran = dial_hooks::BEFORE_WAIT.with(Cell::take).is_none();
        assert!(ran, "the hook never ran");
        assert_closed_during_dial(r);
        assert!(took < Duration::from_millis(500), "the dial took {took:?}");
    }

    fn wait_until_not_connecting(handle: srt_sys::SRTSOCKET) {
        let left = wait_for_state(handle, Duration::from_secs(2), |s| {
            s != srt_sys::SRT_SOCKSTATUS_SRTS_CONNECTING
        });
        LEFT_CONNECTING.with(|l| l.set(left));
        HOOK_RETURNED.with(|t| t.set(Some(Instant::now())));
    }

    #[test]
    fn a_rejection_that_lands_before_the_wait_is_still_a_rejection() {
        if !loopback() {
            return;
        }
        let (listener, addr, cfg) = refusing_listener();
        LEFT_CONNECTING.with(|l| l.set(false));
        HOOK_RETURNED.with(|t| t.set(None));
        arm(&dial_hooks::AFTER_CONNECT, wait_until_not_connecting);
        let r = SrtSocket::connect_with(&cfg, addr);
        let ended = Instant::now();
        let returned = HOOK_RETURNED.with(Cell::get).expect("the hook never ran");
        assert!(
            LEFT_CONNECTING.with(Cell::get),
            "the rejection did not land within 2 s"
        );
        match r {
            Err(SrtConnectError::Rejected {
                reason: RejectReason::Forbidden,
                ..
            }) => {}
            other => panic!("expected Rejected(Forbidden), got {other:?}"),
        }
        let after = ended.saturating_duration_since(returned);
        assert!(
            after < Duration::from_millis(500),
            "the dial ended {after:?} after the rejection had landed"
        );
        drop(listener);
    }

    /// A listener whose default rule refuses every caller with
    /// `Forbidden`, and a caller config for it. No passphrase: a build
    /// without encryption refuses one.
    fn refusing_listener() -> (SrtListener, SocketAddr, SrtSocketConfig) {
        let mut b = SrtListenerBuilder::new();
        b.default_rule(crate::ListenRule::Reject(RejectReason::Forbidden));
        let listener = b.bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("listener address");
        (listener, addr, config(Duration::from_secs(3)))
    }

    /// Runs `fire` on a thread of its own whose close of the socket stops
    /// before `srt_close`: when this returns the cancel is latched and the
    /// socket, with its reject reason, is still there. The test lets the
    /// close go on with [`release_the_close`].
    fn fire_with_the_close_held(fire: impl FnOnce() + Send + 'static) {
        let (held_tx, held_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let closer = thread::spawn(move || {
            crate::exit_guard::set_checkpoint_hook(move |at| {
                if at == crate::exit_guard::Checkpoint::InClose {
                    let _ = held_tx.send(());
                    // Never held past this, whatever the test does.
                    let _ = release_rx.recv_timeout(Duration::from_secs(10));
                }
            });
            fire();
        });
        let held = held_rx.recv_timeout(Duration::from_secs(5)).is_ok();
        SAW.with(|b| b.set(held));
        HELD_CLOSE.with(|h| *h.borrow_mut() = Some((release_tx, closer)));
    }

    fn release_the_close() {
        if let Some((release, closer)) = HELD_CLOSE.with(|h| h.borrow_mut().take()) {
            let _ = release.send(());
            closer.join().expect("the closer");
        }
    }

    fn note_the_rejection(handle: srt_sys::SRTSOCKET) {
        let reason = crate::error::last_reject(handle);
        REJECTED_FIRST.with(|r| r.set(reason == RejectReason::Forbidden));
    }

    fn after_the_rejection_cancel_the_slot(handle: srt_sys::SRTSOCKET) {
        note_the_rejection(handle);
        let slot = SLOT.with(|s| s.borrow().clone()).expect("the test's slot");
        fire_with_the_close_held(move || slot.cancel());
    }

    fn after_the_rejection_cancel_the_socket(handle: srt_sys::SRTSOCKET) {
        note_the_rejection(handle);
        let cancel =
            crate::exit_guard::registered_cancel(handle).expect("the dial's socket is registered");
        fire_with_the_close_held(move || cancel.cancel());
    }

    fn after_the_rejection_start_the_exit(handle: srt_sys::SRTSOCKET) {
        note_the_rejection(handle);
        crate::exit_guard::set_exiting_for_test();
    }

    /// Dials the refusing listener with `hook` after the wait; asserts the
    /// hook saw the rejection and the dial reported the close.
    fn dial_refused_with_after_the_wait(
        slot: &Arc<CancelSlot>,
        hook: fn(srt_sys::SRTSOCKET),
        close_held: bool,
    ) {
        let (listener, addr, cfg) = refusing_listener();
        SLOT.with(|s| *s.borrow_mut() = Some(Arc::clone(slot)));
        REJECTED_FIRST.with(|r| r.set(false));
        SAW.with(|b| b.set(false));
        arm(&dial_hooks::AFTER_WAIT, hook);
        let r = SrtSocket::connect_with_slot(&cfg, addr, slot);
        let ran = dial_hooks::AFTER_WAIT.with(Cell::take).is_none();
        release_the_close();
        SLOT.with(|s| s.borrow_mut().take());
        assert!(ran, "the hook never ran");
        assert!(
            REJECTED_FIRST.with(Cell::get),
            "the peer's rejection was not in when the wait returned"
        );
        if close_held {
            assert!(SAW.with(Cell::get), "the close never reached srt_close");
        }
        assert_closed_during_dial(r);
        drop(listener);
    }

    /// A cancel through the slot that latches after the wait, with the
    /// peer's rejection in and the socket not yet closed, is the cancel.
    #[test]
    fn a_cancel_through_the_slot_after_a_rejection_reads_the_cancel() {
        if !loopback() {
            return;
        }
        let slot = Arc::new(CancelSlot::new());
        dial_refused_with_after_the_wait(&slot, after_the_rejection_cancel_the_slot, true);
        assert!(slot.is_cancelled());
    }

    /// The socket's own cancel, with the slot untouched, reads the same.
    #[test]
    fn a_cancel_of_the_socket_after_a_rejection_reads_the_cancel() {
        if !loopback() {
            return;
        }
        let slot = Arc::new(CancelSlot::new());
        dial_refused_with_after_the_wait(&slot, after_the_rejection_cancel_the_socket, true);
        assert!(!slot.is_cancelled(), "the slot was cancelled too");
    }

    /// Process exit starting after the wait, before the guard closes
    /// anything, reads the same.
    #[test]
    fn an_exit_after_a_rejection_reads_the_close() {
        if !crate::exit_guard::tests::in_own_process(
            "socket::dial_tests::an_exit_after_a_rejection_reads_the_close",
        ) {
            return;
        }
        if !loopback() {
            return;
        }
        let slot = Arc::new(CancelSlot::new());
        dial_refused_with_after_the_wait(&slot, after_the_rejection_start_the_exit, false);
    }

    /// A slot cancelled at `hook` (the socket closed there) makes the dial
    /// report the cancel, whichever libsrt call then fails.
    fn assert_a_cancel_at(hook: &'static std::thread::LocalKey<dial_hooks::Hook>) {
        let (_silent, dead) = silent();
        let slot = Arc::new(CancelSlot::new());
        SLOT.with(|s| *s.borrow_mut() = Some(Arc::clone(&slot)));
        arm(hook, cancel_the_slot);
        let r = SrtSocket::connect_with_slot(&config(Duration::from_secs(3)), dead, &slot);
        let ran = hook.with(Cell::take).is_none();
        SLOT.with(|s| s.borrow_mut().take());
        assert!(ran, "the hook never ran");
        assert_closed_during_dial(r);
    }

    /// The first option is refused on the closed socket.
    #[test]
    fn a_cancel_before_the_first_option_reads_the_cancel() {
        if !loopback() {
            return;
        }
        assert_a_cancel_at(&dial_hooks::BEFORE_OPTION);
    }

    /// The subscribe is refused on the closed socket.
    #[test]
    fn a_cancel_before_the_subscribe_reads_the_cancel() {
        if !loopback() {
            return;
        }
        assert_a_cancel_at(&dial_hooks::BEFORE_SUBSCRIBE);
    }

    /// `srt_connect` itself fails on the closed socket.
    #[test]
    fn a_cancel_before_srt_connect_reads_the_cancel() {
        if !loopback() {
            return;
        }
        assert_a_cancel_at(&dial_hooks::BEFORE_CONNECT);
    }

    fn latch_the_cancel_with_the_close_held(_: srt_sys::SRTSOCKET) {
        let slot = SLOT.with(|s| s.borrow().clone()).expect("the test's slot");
        fire_with_the_close_held(move || slot.cancel());
    }

    /// A cancel that has latched with its close still to run (a close made
    /// inside a listener's decider runs on another thread) sends no
    /// handshake.
    #[test]
    fn a_latched_cancel_whose_close_has_not_run_sends_no_handshake() {
        if !loopback() {
            return;
        }
        let (peer, addr) = silent();
        let slot = Arc::new(CancelSlot::new());
        SLOT.with(|s| *s.borrow_mut() = Some(Arc::clone(&slot)));
        SAW.with(|b| b.set(false));
        arm(
            &dial_hooks::BEFORE_SUBSCRIBE,
            latch_the_cancel_with_the_close_held,
        );
        let r = SrtSocket::connect_with_slot(&config(Duration::from_millis(300)), addr, &slot);
        release_the_close();
        SLOT.with(|s| s.borrow_mut().take());
        assert!(SAW.with(Cell::get), "the close never reached srt_close");
        assert_closed_during_dial(r);
        peer.set_read_timeout(Some(Duration::from_millis(200)))
            .expect("read timeout");
        let mut buf = [0u8; 1500];
        let sent = peer.recv_from(&mut buf);
        assert!(
            sent.is_err(),
            "the dial sent a handshake after its cancel had latched: {sent:?}"
        );
    }

    /// Sets libsrt's own connect timeout far past the dial's budget, as if
    /// its receive thread noticed the timeout late, on this attempt and
    /// every later one of the test's thread.
    fn a_late_libsrt_timeout(handle: srt_sys::SRTSOCKET) {
        super::set_int(handle, srt_sys::SRT_SOCKOPT_SRTO_CONNTIMEO, 5_000)
            .expect("set SRTO_CONNTIMEO");
        arm(&dial_hooks::BEFORE_OPTION, a_late_libsrt_timeout);
    }

    /// An attempt ends at its share whatever libsrt's own connect timeout
    /// does: the next address is still dialled and the dial ends at its
    /// budget.
    #[test]
    fn an_attempt_ends_at_its_share_whatever_libsrts_own_timeout() {
        if !loopback() {
            return;
        }
        let (first, a) = silent();
        let (second, b) = silent();
        // Both attempts: the last one must end at the dial's deadline too.
        arm(&dial_hooks::BEFORE_OPTION, a_late_libsrt_timeout);
        let budget = Duration::from_millis(600);
        let started = Instant::now();
        let r = SrtSocket::connect_with(&config(budget), &[a, b][..]);
        let took = started.elapsed();
        assert!(
            matches!(r, Err(SrtConnectError::TimedOut)),
            "expected TimedOut, got {r:?}"
        );
        assert!(
            took < budget + Duration::from_millis(250),
            "the dial took {took:?}, its budget is {budget:?}"
        );
        second
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("read timeout");
        let mut buf = [0u8; 1500];
        assert!(
            second.recv_from(&mut buf).is_ok(),
            "the second address was never dialled"
        );
        drop(first);
    }

    /// What a cancelled or exited dial reports is libsrt's own error for an
    /// operation whose socket was closed under it.
    #[test]
    fn the_closed_during_dial_error_is_libsrts_socket_closed() {
        match closed_during_dial() {
            SrtConnectError::Other { kind, message } => {
                assert_eq!(kind, SrtErrno::Setup);
                assert_eq!(
                    message,
                    "Connection setup failure: socket closed during operation"
                );
            }
            other => panic!("expected libsrt's socket-closed error, got {other:?}"),
        }
    }
}
