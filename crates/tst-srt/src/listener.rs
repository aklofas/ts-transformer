//! Passive (listening) SRT socket.

use crate::addr::{from_sockaddr, to_sockaddr};
use crate::config::SrtListenerConfig;
use crate::error::{AcceptError, BindError, IoError, OptionError, last_error};
use crate::init::ensure_initialized;
use crate::socket::{
    SrtSocket, apply_listener_config, duration_to_ms, make_cancel_handle, read_bool,
    read_stream_id_bytes, set_bool, set_int, trim_stream_id_padding,
};
use crate::transport::SrtTransport;
use os_socketaddr::OsSocketAddr;
use std::ffi::c_int;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tst_core::cancel::CancelSlot;
use tst_core::transport::{BrokenCause, TransportError};

const SRT_INVALID_SOCK: srt_sys::SRTSOCKET = -1;

// SRT_EPOLL_IN = 1 per srt.h. Signals a listener fd has an incoming
// connection ready for srt_accept. The generated constant is typed as
// SRT_EPOLL_OPT (c_uint) but srt_epoll_add_usock expects *const c_int.
const SRT_EPOLL_IN: c_int = 0x1;

/// Passive socket. Created by [`SrtListenerBuilder`](crate::SrtListenerBuilder)
/// or [`SrtListener::bind_with`].
///
/// # Closing
///
/// `SrtListener` is `Send` (libsrt is internally per-handle thread-safe).
/// It supports three shutdown patterns:
///
/// 1. **Drop** — the [`Drop`] impl calls
///    `cancel.close_without_cancel()`, which fires `srt_close(fd)` exactly
///    once (idempotent with `close()`) but does NOT latch
///    `ResourceCancel::is_cancelled()` — Drop is the owner retiring the
///    listener, not a caller cancelling it. Quick on a listening socket —
///    no `SRTO_LINGER` payload to drain.
/// 2. **Explicit close** — call [`Self::close`] (consuming `self`). Same
///    `srt_close`, but it DOES latch `is_cancelled()` — a caller asked for
///    it. Returns `()` (the inner `srt_close` rc is consumed by the
///    cancel-handle closer; see method doc).
/// 3. **Cross-thread cancel** — call [`Self::cancel_handle`] to obtain a
///    [`tst_core::ResourceCancel`] (clone-able, `Send + Sync`), then
///    `cancel()` from any thread. Closes the listening socket; a peer
///    parked in [`Self::accept`] returns
///    [`AcceptError::ListenerClosed`] within one libsrt I/O cycle
///    (~3-10 ms). Use [`Self::accept_timeout`] instead of `accept()`
///    when you need a bounded wait without out-of-band cancel.
///
/// ## Per-language idiom
///
/// | Language | Idiom |
/// |----------|-------|
/// | Rust | `let _ = listener;` (Drop) or `listener.cancel_handle().cancel();` (cross-thread) |
/// | Java | Wrap as `AutoCloseable`; `try-with-resources` calls drop on exit |
/// | Kotlin | Wrap as `AutoCloseable`; `.use { }` calls drop on exit |
/// | Swift | `deinit` calls drop; `defer { handle.cancel() }` for explicit cross-thread |
/// | Python | Wrap as `__enter__`/`__exit__`; `with ... as listener:` calls drop on exit |
/// | C | Not exposed — the `tst_*_receiver_open_listener` calls bind, accept and drop it internally |
///
/// See [`docs/reference/srt-cancel-handle.md`](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/srt-cancel-handle.md) for the full cancel-handle pattern.
pub struct SrtListener {
    handle: srt_sys::SRTSOCKET,
    /// Shared close-once primitive. Cloned out via `cancel_handle()` so a
    /// thread parked in `accept` can be woken from another thread. Drop
    /// calls `cancel.close_without_cancel()` so explicit `close()` and Drop
    /// never double-close — and so Drop does not latch the caller-visible
    /// `is_cancelled()` (see the type docs).
    cancel: tst_core::ResourceCancel,
    /// The table the listen hook consults during each handshake.
    rules: crate::listen_rules::ListenRules,
    /// Stored for inheritance into accepted Sockets.
    accepted_send_timeout: Option<Duration>,
    accepted_recv_timeout: Option<Duration>,
}

impl std::fmt::Debug for SrtListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SrtListener")
            .field("handle", &self.handle)
            .field("rules", &self.rules)
            .field("accepted_send_timeout", &self.accepted_send_timeout)
            .field("accepted_recv_timeout", &self.accepted_recv_timeout)
            .finish()
    }
}

unsafe impl Send for SrtListener {}

/// What one non-blocking accept probe found.
enum Probe {
    Empty,
    ClosedMismatch,
    Accepted((SrtSocket, SocketAddr)),
}

impl SrtListener {
    /// Open a passive socket, apply config, bind, and start listening.
    ///
    /// Walks every address resolved from `addr` in iterator order; first
    /// successful bind+listen wins. Same rationale as
    /// [`SrtSocket::connect_with`]: on dual-stack hosts the iterator may
    /// return AAAA before A and the v6 entry may be unbindable (e.g. v6
    /// disabled on the interface), so we fall through to v4. Mirrors
    /// ffmpeg's `ai_next` walk.
    ///
    /// A config that carries a
    /// [`silent_peer_timeout`](crate::SrtSocketConfig::silent_peer_timeout)
    /// is refused with [`BindError::InvalidOption`] before the address is
    /// resolved, and so is one whose
    /// [`default_rule`](crate::SrtListenerConfig::default_rule) is a `Reject`
    /// code libsrt cannot send.
    ///
    /// Called inside a listener's [decider](crate::ListenDecider), this
    /// returns [`BindError::Other`] at once, whatever the address: a bind of
    /// the decider's own address there would never return, and the port
    /// would never receive again.
    ///
    /// # Panics
    ///
    /// On the very first libsrt-touching call in the process, this
    /// triggers `srt_startup()` and panics if libsrt fails to initialize
    /// (returns `< 0`). That is a process-fatal condition — libsrt cannot
    /// be used at all from this process — so a panic is the correct
    /// signal. Subsequent calls reuse the once-initialized state and do
    /// not re-trigger the startup path.
    pub fn bind_with(
        config: &SrtListenerConfig,
        addr: impl ToSocketAddrs,
    ) -> Result<Self, BindError> {
        if crate::listen_rules::in_decider() {
            return Err(refused_bind_in_decider());
        }
        crate::config::refuse_silent_peer_window(&config.socket)
            .map_err(BindError::InvalidOption)?;
        crate::listen_rules::validate(&config.default_rule)
            .map_err(|e| BindError::InvalidOption(OptionError::OutOfRange(e.to_string())))?;
        // Resolved before the operation starts — see `SrtSocket::connect_with`.
        let addrs: Vec<SocketAddr> = addr
            .to_socket_addrs()
            .map_err(|e| BindError::InvalidAddress(e.into()))?
            .collect();
        if addrs.is_empty() {
            return Err(BindError::InvalidAddress(crate::error::AddrError::Resolve(
                "no addresses resolved".into(),
            )));
        }

        let Some(_op) = crate::exit_guard::enter() else {
            return Err(refused_bind());
        };
        ensure_initialized();

        let mut last_err: Option<BindError> = None;
        for sa in addrs {
            // Process exit started during the walk: stop, do not bind the
            // next address.
            if crate::exit_guard::is_exiting() {
                return Err(last_err.unwrap_or_else(refused_bind));
            }
            let handle = unsafe { srt_sys::srt_create_socket() };
            if handle == SRT_INVALID_SOCK {
                last_err = Some(last_error().into());
                continue;
            }

            if let Err(e) = apply_listener_config(handle, config) {
                unsafe { srt_sys::srt_close(handle) };
                last_err = Some(BindError::InvalidOption(e));
                continue;
            }

            let os_addr = to_sockaddr(sa);
            let rc = unsafe {
                srt_sys::srt_bind(handle, os_addr.as_ptr().cast(), os_addr.len() as c_int)
            };
            if rc < 0 {
                let raw = last_error();
                unsafe { srt_sys::srt_close(handle) };
                last_err = Some(raw.into());
                continue;
            }

            // libsrt takes the listen hook only before srt_listen; the
            // decider and the default rule go in with it, so no handshake is
            // decided without them.
            let rules = match crate::listen_rules::install(
                handle,
                config.socket.passphrase.is_some(),
                config.decider.clone(),
                config.default_rule.clone(),
            ) {
                Ok(rules) => rules,
                Err(e) => {
                    crate::exit_guard::close_socket(handle);
                    last_err = Some(BindError::InvalidOption(e));
                    continue;
                }
            };

            let rc = unsafe { srt_sys::srt_listen(handle, config.backlog as c_int) };
            if rc < 0 {
                let raw = last_error();
                crate::exit_guard::close_socket(handle);
                last_err = Some(raw.into());
                continue;
            }
            #[cfg(test)]
            run_hook(&AFTER_LISTEN, handle);

            return Ok(Self {
                handle,
                cancel: make_cancel_handle(handle),
                rules,
                accepted_send_timeout: config.socket.send_timeout,
                accepted_recv_timeout: config.socket.recv_timeout,
            });
        }
        Err(last_err.expect("non-empty addrs always populates last_err on full-walk failure"))
    }

    /// Block until an incoming connection completes the SRT handshake.
    ///
    /// A socket returned here and closed at once may reach a caller that
    /// dialled in libsrt's blocking mode (a third party's `srt_connect`; this
    /// library's own dials are not affected) only at its peer idle timeout
    /// (libsrt's default: 5 s): see [`SrtSocket::close`]. Messages sent on it within
    /// a few milliseconds of the handshake (right after an `accept` that was
    /// already waiting) can be lost to such a caller when nothing follows
    /// them within about a second; a continuous stream recovers them. A
    /// connection whose stream ID differs from the one the listen rules
    /// decided on is closed here, in that window, and the wait goes on.
    ///
    /// Called inside a listener's [decider](crate::ListenDecider), this
    /// listener's or another's, it returns [`AcceptError::Other`] at once:
    /// the decider runs on the thread that delivers a port's connections,
    /// so an accept there would hold that port for as long as it waited.
    pub fn accept(&mut self) -> Result<(SrtSocket, SocketAddr), AcceptError> {
        if crate::listen_rules::in_decider() {
            return Err(refused_in_decider());
        }
        // Held to the end of the function: wrapping the accepted socket
        // reads and sets options on it.
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(AcceptError::ListenerClosed);
        };
        let mut os_addr = OsSocketAddr::new();
        let accepted = loop {
            let mut len = os_addr.capacity() as c_int;
            let accepted = unsafe {
                srt_sys::srt_accept(self.handle, os_addr.as_mut_ptr().cast(), &raw mut len)
            };
            if accepted == SRT_INVALID_SOCK {
                return Err(last_error().into());
            }
            if self.keep_admitted(accepted) {
                break accepted;
            }
            if crate::exit_guard::is_exiting() {
                return Err(AcceptError::ListenerClosed);
            }
        };

        let socket = SrtSocket::from_accepted(
            accepted,
            self.accepted_send_timeout,
            self.accepted_recv_timeout,
        )
        .map_err(|e| match e {
            IoError::Other { kind, message } => AcceptError::Other { kind, message },
            IoError::SocketClosed => AcceptError::ListenerClosed,
            IoError::System(io) => AcceptError::System(io),
        })?;

        let peer = from_sockaddr(&os_addr)
            .map_err(|e| AcceptError::System(std::io::Error::other(e.to_string())))?;
        Ok((socket, peer))
    }

    /// Accept the next incoming connection, returning
    /// [`AcceptError::TimedOut`] if no peer connects within `timeout`.
    ///
    /// **Why this exists:** libsrt's `srt_accept` does not honor the
    /// `SRTO_RCVTIMEO` socket option — [`set_recv_timeout`](Self::set_recv_timeout)
    /// on the listener inherits to accepted sockets but does *not* gate
    /// the accept call itself. This method works around that via
    /// `srt_epoll_wait`.
    ///
    /// Implementation: registers the listener fd with a per-call epoll
    /// set on `SRT_EPOLL_IN`, then loops until `timeout` has passed: a
    /// non-blocking accept probe, then `srt_epoll_wait` for the time left.
    /// It never parks in a blocking `srt_accept`, because readiness can go
    /// stale before the accept runs. The epoll set is always released
    /// before this method returns.
    ///
    /// What [`accept`](Self::accept) says about closing a returned socket at
    /// once, about messages sent on it right after the handshake, and about
    /// the close of a connection whose stream ID differs from the one the
    /// listen rules decided on holds here too, and so does the refusal
    /// inside a listener's decider.
    pub fn accept_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<(SrtSocket, SocketAddr), AcceptError> {
        if crate::listen_rules::in_decider() {
            return Err(refused_in_decider());
        }
        // Covers the epoll set and every probe with its option restore.
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(AcceptError::ListenerClosed);
        };
        // `None` when the deadline is not representable: wait without end.
        let deadline = Instant::now().checked_add(timeout);

        // Create an epoll set for this call only; released on every return.
        let eid = unsafe { srt_sys::srt_epoll_create() };
        if eid < 0 {
            return Err(AcceptError::Other {
                kind: crate::error::SrtErrno::Unknown(eid),
                message: format!("srt_epoll_create returned {eid}"),
            });
        }
        let _epoll = EpollSet(eid);

        // Register the listener fd for IN (= accept-ready) events.
        // Bind to a local binding so &raw const has a place expression.
        let events: c_int = SRT_EPOLL_IN;
        let rc = unsafe { srt_sys::srt_epoll_add_usock(eid, self.handle, &raw const events) };
        if rc < 0 {
            return Err(last_error().into());
        }

        loop {
            // The first probe drains a connection queued before the
            // subscription: srt_epoll_add_usock starts the subscription's
            // state at 0 and does not scan the accept queue
            // (vendor/srt/srtcore/epoll.cpp Wait::Wait + the
            // `wait.watch & wait.state` check in srt_epoll_update_usock), so
            // such a connection never wakes srt_epoll_wait.
            //
            // A probe after readiness accepts the connection that woke us.
            // The queue can be empty by then: libsrt's GC erases a broken
            // queued connection without clearing the listener's readiness
            // (vendor/srt/srtcore/api.cpp checkBrokenSockets). The probe's
            // own srt_accept clears that stale readiness when it finds the
            // queue empty (api.cpp CUDTUnited::accept), so the next wait
            // blocks rather than spins.
            //
            // The listener is `&mut self`, so flipping SRTO_RCVSYN around
            // the probe is exclusive: no other accept caller can observe the
            // transient non-blocking state.
            if let Some(conn) = self.try_accept_nonblocking(deadline)? {
                return Ok(conn);
            }

            let timeout_ms: i64 = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(AcceptError::TimedOut);
                    }
                    // At least 1 ms: 0 would be a non-blocking poll and spin.
                    // At most what libsrt can scale to microseconds without
                    // overflow; a longer wait just goes round again.
                    remaining.as_millis().clamp(1, (i64::MAX / 1000) as u128) as i64
                }
                // libsrt reads a negative timeout as "wait forever".
                None => -1,
            };
            let mut readfds: [srt_sys::SRTSOCKET; 1] = [SRT_INVALID_SOCK];
            let mut rnum: c_int = 1;

            #[cfg(test)]
            run_hook(&BEFORE_WAIT, self.handle);
            let n = unsafe {
                srt_sys::srt_epoll_wait(
                    eid,
                    readfds.as_mut_ptr(),
                    &raw mut rnum,
                    std::ptr::null_mut(), // writefds
                    std::ptr::null_mut(), // wnum
                    timeout_ms,
                    std::ptr::null_mut(), // lrfds (system sockets)
                    std::ptr::null_mut(), // lrnum
                    std::ptr::null_mut(), // lwfds
                    std::ptr::null_mut(), // lwnum
                )
            };

            if n == 0 {
                // Unreachable per libsrt's contract: srt_epoll_wait returns
                // either > 0 (event ready) or -1 with SRT_ETIMEOUT on
                // timeout. Treated as timeout defensively.
                return Err(AcceptError::TimedOut);
            }
            if n < 0 {
                match AcceptError::from(last_error()) {
                    // Go round once more: the final probe takes a connection
                    // that raced the timeout, then the zero remaining time
                    // returns TimedOut.
                    AcceptError::TimedOut => continue,
                    // A cancel between the probe and the wait unsubscribes
                    // the listener, and the wait fails on the emptied set.
                    _ if self.closed_by_caller_or_exit() => {
                        return Err(AcceptError::ListenerClosed);
                    }
                    e => return Err(e),
                }
            }
            #[cfg(test)]
            run_hook(&AFTER_READINESS, self.handle);
        }
    }

    /// Non-blocking accept: returns `Ok(Some(...))` if a matching
    /// connection is queued, `Ok(None)` once the queue is empty (libsrt
    /// `SRT_EASYNCRCV`), or `Err(...)` for any other libsrt failure. A
    /// queued connection whose stream ID differs from what the listen rules
    /// matched is closed and the queue probed again at once: no readiness
    /// event announces the connections still queued behind it. Once
    /// `deadline` has passed (`None`: never) a closed mismatch ends the
    /// drain with `Ok(None)` instead.
    fn try_accept_nonblocking(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<Option<(SrtSocket, SocketAddr)>, AcceptError> {
        loop {
            match self.probe_accept()? {
                Probe::Empty => return Ok(None),
                Probe::ClosedMismatch => {
                    if crate::exit_guard::is_exiting() {
                        return Err(AcceptError::ListenerClosed);
                    }
                    // A queue kept full of mismatches must not hold the
                    // call past its deadline; the caller then times out.
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        return Ok(None);
                    }
                }
                Probe::Accepted(conn) => return Ok(Some(conn)),
            }
        }
    }

    /// One non-blocking `srt_accept`. Toggles `SRTO_RCVSYN` to false for
    /// the duration of the call and restores it before returning; a failed
    /// restore is an error, and a connection the probe accepted is closed
    /// before it is reported.
    fn probe_accept(&mut self) -> Result<Probe, AcceptError> {
        let prev_rcvsyn = read_bool(self.handle, srt_sys::SRT_SOCKOPT_SRTO_RCVSYN).unwrap_or(true);
        if let Err(e) = set_bool(self.handle, srt_sys::SRT_SOCKOPT_SRTO_RCVSYN, false) {
            // No blocking fallback exists to hand over to, and a closed
            // listener lands here, so this ends the accept.
            return Err(self.option_failure("making the listener non-blocking", e));
        }

        let mut os_addr = OsSocketAddr::new();
        let mut len = os_addr.capacity() as c_int;
        let accepted =
            unsafe { srt_sys::srt_accept(self.handle, os_addr.as_mut_ptr().cast(), &raw mut len) };

        // Capture libsrt's last-error BEFORE restoring SRTO_RCVSYN, since
        // the restore is itself a libsrt call that overwrites the
        // thread-local last-error slot.
        let probe_outcome: Result<Option<srt_sys::SRTSOCKET>, AcceptError> =
            if accepted == SRT_INVALID_SOCK {
                let raw_code = unsafe { srt_sys::srt_getlasterror(std::ptr::null_mut()) };
                if raw_code == srt_sys::SRT_ERRNO_SRT_EASYNCRCV as c_int {
                    Ok(None)
                } else {
                    Err(last_error().into())
                }
            } else {
                Ok(Some(accepted))
            };

        // Always restore the original blocking mode, even on probe error.
        // Left non-blocking, a later `accept()` would return at once
        // instead of waiting, so a failed restore is reported. A probe
        // error is reported first: it is the cause (a closed listener
        // fails both).
        if let Err(e) = set_bool(self.handle, srt_sys::SRT_SOCKOPT_SRTO_RCVSYN, prev_rcvsyn) {
            let accepted = probe_outcome?;
            if let Some(accepted) = accepted {
                crate::listen_rules::take_admitted(self.handle, accepted);
                crate::exit_guard::close_socket(accepted);
            }
            return Err(self.option_failure("restoring the listener's blocking mode", e));
        }

        match probe_outcome {
            Ok(None) => Ok(Probe::Empty),
            Ok(Some(accepted)) if !self.keep_admitted(accepted) => Ok(Probe::ClosedMismatch),
            Ok(Some(accepted)) => {
                let socket = SrtSocket::from_accepted(
                    accepted,
                    self.accepted_send_timeout,
                    self.accepted_recv_timeout,
                )
                .map_err(|e| match e {
                    IoError::Other { kind, message } => AcceptError::Other { kind, message },
                    IoError::SocketClosed => AcceptError::ListenerClosed,
                    IoError::System(io) => AcceptError::System(io),
                })?;
                let peer = from_sockaddr(&os_addr)
                    .map_err(|e| AcceptError::System(std::io::Error::other(e.to_string())))?;
                Ok(Probe::Accepted((socket, peer)))
            }
            Err(e) => Err(e),
        }
    }

    /// Whether `accepted` reports the stream ID the listen hook matched for
    /// it; one that does not is closed. libsrt hands the hook the stream ID
    /// as a C string, so a NUL byte in it (or a libsrt that keeps another
    /// copy of it) lets the hook decide on one name while the socket carries
    /// another. Called with the accept's exit-guard op held.
    fn keep_admitted(&self, accepted: srt_sys::SRTSOCKET) -> bool {
        let matched = crate::listen_rules::take_admitted(self.handle, accepted);
        let actual = read_stream_id_bytes(accepted);
        if matched.is_some_and(|m| *m == *trim_stream_id_padding(&actual)) {
            return true;
        }
        crate::exit_guard::close_socket(accepted);
        tracing::warn!(
            "SRT listener: closed an accepted connection whose stream ID differs from the one its listen rules matched"
        );
        false
    }

    /// The listener was closed by a cancel or by process exit, so a libsrt
    /// failure now is that close, not a fault.
    fn closed_by_caller_or_exit(&self) -> bool {
        self.cancel.is_cancelled() || crate::exit_guard::is_exiting()
    }

    /// The accept error for a failed `SRTO_RCVSYN` flip around the probe:
    /// a listener closed by a cancel or by process exit reports
    /// `ListenerClosed`, anything else names the step that failed.
    fn option_failure(&self, step: &str, e: OptionError) -> AcceptError {
        if self.closed_by_caller_or_exit() {
            return AcceptError::ListenerClosed;
        }
        match e {
            OptionError::Other { kind, message } => AcceptError::Other {
                kind,
                message: format!("{step}: {message}"),
            },
            other => AcceptError::Other {
                kind: crate::error::SrtErrno::Unknown(0),
                message: format!("{step}: {other}"),
            },
        }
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
            return Err(last_error().into());
        }
        from_sockaddr(&os_addr).map_err(|e| IoError::System(std::io::Error::other(e.to_string())))
    }

    /// Set the receive timeout that will be inherited by accepted [`SrtSocket`]s.
    ///
    /// **Important:** this does *not* gate the [`accept`](Self::accept) call
    /// itself — libsrt's `srt_accept` does not honor `SRTO_RCVTIMEO`. To
    /// time-bound the accept call, use [`accept_timeout`](Self::accept_timeout)
    /// instead.
    pub fn set_recv_timeout(&mut self, timeout: Option<Duration>) -> Result<(), OptionError> {
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(OptionError::InvalidState);
        };
        let ms = timeout.map(duration_to_ms).unwrap_or(-1);
        set_int(self.handle, srt_sys::SRT_SOCKOPT_SRTO_RCVTIMEO, ms)?;
        self.accepted_recv_timeout = timeout;
        Ok(())
    }

    /// Explicit close, consuming the listener. Idempotent (Drop also calls
    /// cancel).
    ///
    /// **Single-owner contract.** Because `close` takes `self` by value, it is
    /// inherently the owning thread's operation — it cannot be called while this
    /// thread holds the `&mut self` borrow that `accept()` requires. To wake a
    /// thread parked in `accept()` from *another* thread, use the independent
    /// handle from [`cancel_handle`](Self::cancel_handle): `cancel()` closes the
    /// underlying SRT socket (the parked `accept()` returns
    /// `AcceptError::ListenerClosed`) without consuming or freeing the listener,
    /// so the owning thread still drops/`close()`s it afterwards.
    ///
    /// (Bindings that expose the listener over a raw handle must uphold the same
    /// contract: free the listener only on the owning thread once `accept()` has
    /// returned, and use `cancel_handle()` — never a free-then-wake — for the
    /// cross-thread wake.)
    ///
    /// Infallible: the underlying `srt_close` return code is consumed by the
    /// cancel-handle closer.
    pub fn close(self) {
        self.cancel.cancel();
    }

    /// Clone-able cancel handle — the sanctioned cross-thread wake for a parked
    /// `accept()`. Calling `cancel()` from any thread closes the underlying SRT
    /// listener socket without freeing the listener itself. Idempotent.
    pub fn cancel_handle(&self) -> tst_core::ResourceCancel {
        self.cancel.clone()
    }

    /// The per-stream-ID rules this listener consults during each
    /// handshake. Clone-able and usable from any thread; obtain it before
    /// parking in [`accept`](Self::accept) to edit rules while the accept
    /// waits. See [`ListenRules`](crate::ListenRules).
    pub fn rules(&self) -> crate::listen_rules::ListenRules {
        self.rules.clone()
    }

    /// Bind `addr`, accept **one** connection, and return it as an
    /// [`SrtTransport`] — with the accept reachable by `slot.cancel()` from
    /// another thread.
    ///
    /// This is the single home of the bind → install → accept → clear →
    /// classify sequence every managed listener-mode factory needs. A
    /// managed receiver in listener mode re-runs its factory after a peer
    /// disconnects, and that factory parks in [`accept`](Self::accept)
    /// until the next peer shows up; without a published cancel target the
    /// caller's `cancel` cannot reach it. So the listener's
    /// [`cancel_handle`](Self::cancel_handle) goes into `slot` around the
    /// accept: firing the slot closes the listening socket, the accept
    /// returns, and this reports [`TransportError::ExplicitClose`] so the
    /// caller surfaces a caller-initiated close rather than a fault.
    ///
    /// Order of checks: bail before binding if the slot is already
    /// cancelled (no socket for a cancelled caller); after the accept, any
    /// error while the slot is cancelled is the cancel
    /// ([`AcceptError::ListenerClosed`] today — not depended on), not a
    /// transport fault. The listener is dropped on return — single-accept
    /// semantics, matching the connection-oriented shape of the binding
    /// entry points that call this.
    ///
    /// # Errors
    ///
    /// - [`TransportError::ExplicitClose`] — the slot was cancelled before
    ///   or during the accept.
    /// - [`TransportError::Broken`] — bind or accept fault. `errno_code` is
    ///   `None`: these are not libsrt `MJ_*` errnos in the typed sense, so
    ///   the message carries the detail. A `cfg` that carries a
    ///   [`silent_peer_timeout`](crate::SrtSocketConfig::silent_peer_timeout)
    ///   is refused this way too, `Broken { "bind: …" }`, before anything is
    ///   bound: this function has no configuration error to give
    ///   ([`SrtUrl::accept_one`](crate::SrtUrl::accept_one) refuses that key
    ///   as an option error first). So is one whose
    ///   [`default_rule`](crate::SrtListenerConfig::default_rule) is a
    ///   `Reject` code libsrt cannot send, and so is every call made inside
    ///   a listener's [decider](crate::ListenDecider).
    pub fn accept_one_cancellable(
        cfg: &SrtListenerConfig,
        addr: &str,
        slot: &CancelSlot,
    ) -> Result<SrtTransport, TransportError> {
        if slot.is_cancelled() {
            return Err(TransportError::ExplicitClose);
        }
        // One operation for bind, accept and the listener's close on the
        // way out. Refused once process exit has started: a reconnecting
        // transport calls this again after every peer loss, and it must
        // stop then, not bind again.
        let Some(_op) = crate::exit_guard::enter() else {
            return Err(TransportError::ExplicitClose);
        };
        let mut listener = Self::bind_with(cfg, addr).map_err(|e| {
            if crate::exit_guard::is_exiting() {
                return TransportError::ExplicitClose;
            }
            TransportError::Broken {
                msg: format!("bind: {e}"),
                errno_code: None,
                cause: BrokenCause::Unspecified,
            }
        })?;
        slot.install(Arc::new(listener.cancel_handle()));
        let accepted = listener.accept();
        slot.clear();
        match accepted {
            Ok((socket, _peer)) => Ok(SrtTransport::new(socket)),
            // The listener never leaves this function, so its own latch can
            // only have been set by the process-exit guard: report that as
            // a close too, or a reconnecting transport would re-bind and
            // park again while the process is on its way out. The flag
            // itself covers an accept the guard refused before it reached
            // this listener.
            Err(_)
                if slot.is_cancelled()
                    || listener.cancel.is_cancelled()
                    || crate::exit_guard::is_exiting() =>
            {
                Err(TransportError::ExplicitClose)
            }
            Err(e) => Err(TransportError::Broken {
                msg: format!("accept: {e}"),
                errno_code: None,
                cause: BrokenCause::Unspecified,
            }),
        }
    }
}

/// Releases a per-call epoll set on every return path.
pub(crate) struct EpollSet(pub(crate) c_int);

impl Drop for EpollSet {
    fn drop(&mut self) {
        unsafe { srt_sys::srt_epoll_release(self.0) };
    }
}

/// What `bind_with` answers once process exit has started. `BindError` has
/// no closed variant.
fn refused_bind() -> BindError {
    BindError::Other {
        kind: crate::error::SrtErrno::Unknown(0),
        message: crate::exit_guard::REFUSED.into(),
    }
}

/// What `bind_with` answers inside a decider, before the address is
/// resolved. A listener bound there on the decider's own address joins the
/// port libsrt's receive thread is serving, and that thread, the one
/// making the call, then waits for itself for ever. One rule for every
/// address.
fn refused_bind_in_decider() -> BindError {
    BindError::Other {
        kind: crate::error::SrtErrno::Unknown(0),
        message: "bind called inside a listener's decider".into(),
    }
}

/// What `accept` and `accept_timeout` answer inside a decider, before any
/// libsrt call. The decider's thread is libsrt's receive thread for its
/// listener's port: a blocking accept on that listener could never return
/// there, and any other accept would stall the port for as long as it
/// waited.
fn refused_in_decider() -> AcceptError {
    AcceptError::Other {
        kind: crate::error::SrtErrno::Unknown(0),
        message: "accept called inside a listener's decider".into(),
    }
}

impl Drop for SrtListener {
    fn drop(&mut self) {
        // No-op if explicit close() / cancel() already fired.
        //
        // `close_without_cancel`: Drop is the owner retiring the listener,
        // not a caller cancelling it. See `SrtSocket`'s Drop for the full
        // reasoning — `is_cancelled()` is the caller's intent, never
        // "this resource is gone".
        self.cancel.close_without_cancel();
    }
}

#[cfg(test)]
type ListenerHook = std::cell::Cell<Option<fn(srt_sys::SRTSOCKET)>>;

// Test hooks, called with the listener handle on the thread running
// `accept_timeout` (`AFTER_LISTEN`: `bind_with`). One-shot: each is taken
// before it runs, so it fires at its first opportunity only.
#[cfg(test)]
thread_local! {
    /// Just before `srt_epoll_wait`, so after the first probe.
    static BEFORE_WAIT: ListenerHook = const { std::cell::Cell::new(None) };
    /// Right after `srt_epoll_wait` reports readiness.
    static AFTER_READINESS: ListenerHook = const { std::cell::Cell::new(None) };
    /// In `bind_with`, on the binding thread, right after `srt_listen`
    /// succeeded and before `bind_with` returns.
    static AFTER_LISTEN: ListenerHook = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn run_hook(hook: &'static std::thread::LocalKey<ListenerHook>, handle: srt_sys::SRTSOCKET) {
    if let Some(hook) = hook.with(std::cell::Cell::take) {
        hook(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SrtListenerBuilder, SrtSocketBuilder};
    use std::sync::Mutex;
    use std::sync::mpsc;
    use tst_test_helpers::timing::scaled;

    fn watchdog() -> Duration {
        scaled(Duration::from_secs(20))
    }

    fn loopback_available() -> bool {
        std::env::var_os("SKIP_LOOPBACK").is_none()
            && std::net::TcpListener::bind("127.0.0.1:0").is_ok()
    }

    /// Accept the connection readiness announced and close it, so the queue
    /// is empty by the time `accept_timeout` acts on the readiness. The
    /// queue holds an entry here, so this blocking accept returns at once.
    fn steal_queued(listener: srt_sys::SRTSOCKET) {
        let mut os_addr = OsSocketAddr::new();
        let mut len = os_addr.capacity() as c_int;
        let stolen =
            unsafe { srt_sys::srt_accept(listener, os_addr.as_mut_ptr().cast(), &raw mut len) };
        if stolen != SRT_INVALID_SOCK {
            unsafe { srt_sys::srt_close(stolen) };
        }
    }

    type Go = Mutex<Option<mpsc::Sender<()>>>;

    fn send_go(go: &Go) {
        if let Some(go) = go.lock().unwrap().take() {
            let _ = go.send(());
        }
    }

    fn arm(go: &Go) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        *go.lock().unwrap() = Some(tx);
        rx
    }

    // Each test has its own signals: `cargo test` runs them in one process.
    static STALE_FIRST_GO: Go = Mutex::new(None);
    static REWAIT_FIRST_GO: Go = Mutex::new(None);
    static REWAIT_SECOND_GO: Go = Mutex::new(None);

    // The first peer connects only once the call is past its first probe,
    // so its connection always arrives through the wait and the
    // after-readiness hook sees it; never through the probe.
    fn release_stale_first_peer(_: srt_sys::SRTSOCKET) {
        send_go(&STALE_FIRST_GO);
    }

    fn release_rewait_first_peer(_: srt_sys::SRTSOCKET) {
        send_go(&REWAIT_FIRST_GO);
    }

    fn steal_queued_then_release_second_peer(listener: srt_sys::SRTSOCKET) {
        steal_queued(listener);
        send_go(&REWAIT_SECOND_GO);
    }

    /// Once `go` fires, connect to `port` and hold the socket until
    /// `release` fires (each wait bounded by the watchdog), so the
    /// listener-side connection is never reaped while a test still expects
    /// it queued. Only a peer the test will accept reads its local address
    /// (right after connecting): libsrt's GC may free a broken socket while a
    /// getter runs, so a peer the hook closes must never be queried.
    fn hold_peer(
        port: u16,
        capture_local: bool,
        go: mpsc::Receiver<()>,
        release: mpsc::Receiver<()>,
    ) -> std::thread::JoinHandle<Option<SocketAddr>> {
        std::thread::spawn(move || {
            go.recv_timeout(watchdog()).ok()?;
            let socket = SrtSocketBuilder::new()
                .connect(format!("127.0.0.1:{port}"))
                .ok()?;
            let local = if capture_local {
                socket.local_addr().ok()
            } else {
                None
            };
            let _ = release.recv_timeout(watchdog());
            local
        })
    }

    /// Run `accept_timeout(timeout)` with the hooks installed on a worker; wait
    /// for it up to the watchdog, and on expiry fire the pre-obtained cancel
    /// handle and panic.
    fn accept_with_hook(
        listener: SrtListener,
        timeout: Duration,
        before_wait: fn(srt_sys::SRTSOCKET),
        after_readiness: fn(srt_sys::SRTSOCKET),
    ) -> Result<(SrtSocket, SocketAddr), AcceptError> {
        let cancel = listener.cancel_handle();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut listener = listener;
            BEFORE_WAIT.with(|h| h.set(Some(before_wait)));
            AFTER_READINESS.with(|h| h.set(Some(after_readiness)));
            let _ = done_tx.send(listener.accept_timeout(timeout));
        });
        match done_rx.recv_timeout(watchdog()) {
            Ok(result) => {
                worker.join().expect("join the accept worker");
                result
            }
            Err(_) => {
                cancel.cancel();
                panic!("accept_timeout still parked after {:?}", watchdog());
            }
        }
    }

    /// libsrt's GC (api.cpp `checkBrokenSockets`) erases a queued socket
    /// independently of an epoll waiter, so readiness can be stale by the
    /// time we accept. The hook empties the queue between readiness and
    /// accept, deterministically. Its own `srt_accept` also clears the
    /// readiness bit, so that the probe clears a bit the GC left set is
    /// covered by reading libsrt, not by this test.
    #[test]
    fn accept_timeout_returns_timed_out_when_readiness_goes_stale() {
        if !loopback_available() {
            eprintln!("SKIP: loopback unavailable");
            return;
        }
        let listener = SrtListenerBuilder::new().bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("local_addr").port();
        let go = arm(&STALE_FIRST_GO);
        let (release_tx, release_rx) = mpsc::channel();
        let peer = hold_peer(port, false, go, release_rx);

        let result = accept_with_hook(
            listener,
            scaled(Duration::from_secs(2)),
            release_stale_first_peer,
            steal_queued,
        );
        let _ = release_tx.send(());
        let _ = peer.join();
        assert!(
            matches!(result, Err(AcceptError::TimedOut)),
            "expected TimedOut; got {:?}",
            result.map(|(_, peer)| peer)
        );
    }

    /// After a stale readiness the same call waits again and accepts the
    /// next peer.
    #[test]
    fn accept_timeout_rewaits_after_stale_readiness_and_accepts_the_next_peer() {
        if !loopback_available() {
            eprintln!("SKIP: loopback unavailable");
            return;
        }
        let listener = SrtListenerBuilder::new().bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("local_addr").port();
        let first_go = arm(&REWAIT_FIRST_GO);
        let second_go = arm(&REWAIT_SECOND_GO);
        let (release_tx, release_rx) = mpsc::channel();
        let first = hold_peer(port, false, first_go, release_rx);
        let (release2_tx, release2_rx) = mpsc::channel();
        let second = hold_peer(port, true, second_go, release2_rx);

        let result = accept_with_hook(
            listener,
            scaled(Duration::from_secs(5)),
            release_rewait_first_peer,
            steal_queued_then_release_second_peer,
        );
        let accepted_port = result.as_ref().map(|(_, peer)| peer.port()).ok();
        let _ = release_tx.send(());
        let _ = release2_tx.send(());
        let _ = first.join();
        let second_local = second.join().expect("join the second connector");
        assert!(result.is_ok(), "expected Ok; got {:?}", result.err());
        // Ports only: the connector's socket may be bound to the wildcard.
        assert_eq!(
            accepted_port,
            second_local.map(|a| a.port()),
            "the accepted connection must be the second peer"
        );
    }

    type Dialled = (Result<(), crate::SrtConnectError>, Duration);

    std::thread_local! {
        /// What the caller dialled by `dial_the_moment_listen_returns` read,
        /// and how long its connect took.
        static DIALLED_AT_LISTEN: std::cell::RefCell<Option<Dialled>> =
            const { std::cell::RefCell::new(None) };
    }

    /// The `AFTER_LISTEN` hook: dial the listener from another thread and
    /// wait for that caller's answer, so `bind_with` cannot return before
    /// the caller is decided.
    fn dial_the_moment_listen_returns(listener: srt_sys::SRTSOCKET) {
        let mut os_addr = OsSocketAddr::new();
        let mut len = os_addr.capacity() as c_int;
        // SAFETY: a live listener; libsrt writes at most `len` bytes.
        let rc = unsafe {
            srt_sys::srt_getsockname(listener, os_addr.as_mut_ptr().cast(), &raw mut len)
        };
        assert!(rc >= 0, "srt_getsockname");
        let port = from_sockaddr(&os_addr).expect("an IP address").port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut b = SrtSocketBuilder::new();
            b.connect_timeout(Duration::from_secs(3));
            let started = std::time::Instant::now();
            let read = b.connect(("127.0.0.1", port)).map(drop);
            let _ = tx.send((read, started.elapsed()));
        });
        let read = rx
            .recv_timeout(watchdog())
            .expect("the caller's dial ended");
        DIALLED_AT_LISTEN.with(|r| *r.borrow_mut() = Some(read));
    }

    /// Bind with `builder` while a caller dials from inside `bind_with`,
    /// right after `srt_listen`: what that caller read, and how long its
    /// connect took.
    fn dial_at_listen(builder: &SrtListenerBuilder) -> Dialled {
        AFTER_LISTEN.with(|h| h.set(Some(dial_the_moment_listen_returns)));
        let listener = builder.bind("127.0.0.1:0").expect("bind");
        drop(listener);
        DIALLED_AT_LISTEN
            .with(|r| r.borrow_mut().take())
            .expect("the AFTER_LISTEN hook ran")
    }

    #[test]
    fn the_decider_decides_a_caller_that_dials_the_moment_listen_returns() {
        if !loopback_available() {
            eprintln!("SKIP: loopback unavailable");
            return;
        }
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut b = SrtListenerBuilder::new();
        {
            let calls = calls.clone();
            b.decider(move |_| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(crate::ListenRule::Reject(
                    crate::error::RejectReason::Forbidden,
                ))
            });
        }
        let (read, took) = dial_at_listen(&b);
        assert!(
            matches!(
                read,
                Err(crate::SrtConnectError::Rejected {
                    reason: crate::error::RejectReason::Forbidden,
                    ..
                })
            ),
            "{read:?}"
        );
        // A caller sends its handshake again every 250 ms until answered,
        // and each copy that reaches a refused caller is decided again.
        let n = calls.load(std::sync::atomic::Ordering::SeqCst);
        if took < Duration::from_millis(250) {
            assert_eq!(n, 1, "refused in {took:?}");
        } else {
            assert!(n >= 1, "refused in {took:?}, decided {n} times");
        }
    }

    #[test]
    fn an_initial_default_rule_decides_a_caller_that_dials_the_moment_listen_returns() {
        if !loopback_available() {
            eprintln!("SKIP: loopback unavailable");
            return;
        }
        let mut b = SrtListenerBuilder::new();
        b.default_rule(crate::ListenRule::Reject(
            crate::error::RejectReason::Forbidden,
        ));
        let (read, _) = dial_at_listen(&b);
        assert!(
            matches!(
                read,
                Err(crate::SrtConnectError::Rejected {
                    reason: crate::error::RejectReason::Forbidden,
                    ..
                })
            ),
            "{read:?}"
        );
    }
}
