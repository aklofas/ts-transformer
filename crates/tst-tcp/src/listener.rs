//! [`TcpListener`] — sync TCP listener that accepts new `TcpTransport` connections.

use std::io;
use std::net::TcpListener as StdTcpListener;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use socket2::SockRef;
use tst_core::cancel::{ACCEPT_POLL_INTERVAL, FlagCancel};

use crate::config::TcpConfig;
use crate::error::TcpError;
use crate::transport::{TcpCancelHandle, TcpTransport};

/// Sync TCP listener.
///
/// Construct via [`TcpListener::bind`], then call [`TcpListener::accept_blocking`] to
/// receive a fresh [`TcpTransport`] per inbound connection.
///
/// Unlike the connectionless transports (UDP, RTP, RIST), which expose a single
/// `listen(url)` one-shot factory, TCP is connection-oriented: one `TcpListener`
/// instance serves multiple peers, each accepted call returning its own
/// `TcpTransport`. `TcpListener::from_url` is the URL-style alternative to
/// `TcpListener::bind`; pass a `tcp://host:port?listen=1` URL to construct the
/// listener without a raw `SocketAddr`. See the receive-side entry-points
/// table in `docs/reference/compatibility.md` for a side-by-side comparison
/// of all transport receive-entry patterns.
pub struct TcpListener {
    inner: StdTcpListener,
    config: TcpConfig,
    /// Dropped by [`Self::close`] / [`TcpCancelHandle::cancel`]; polled by
    /// [`Self::accept_blocking`] every [`ACCEPT_POLL_INTERVAL`] (shorter than
    /// the `CANCEL_POLL_INTERVAL` the recv/send paths use — see that
    /// constant's doc for why).
    alive: Arc<AtomicBool>,
    /// Set only by [`TcpCancelHandle::cancel`] / [`Self::close`] — the cancel
    /// latch the handle reports, kept apart from `alive`.
    cancel: FlagCancel,
    #[cfg(feature = "tls")]
    tls_config: Option<Arc<rustls::ServerConfig>>,
}

impl TcpListener {
    /// Bind a TCP listener on `addr`. Returns a listener ready for `accept_blocking`.
    pub fn bind(addr: SocketAddr) -> Result<Self, TcpError> {
        let inner = StdTcpListener::bind(addr).map_err(TcpError::Io)?;
        // Non-blocking so `accept_blocking` can poll the `alive` flag between
        // `WouldBlock`s (std has no accept timeout and no way to wake a
        // parked accept(2) from another thread). Accepted streams are put
        // back into blocking mode before they are handed out (on Windows the
        // transport then makes them non-blocking again, for its own waits).
        inner.set_nonblocking(true).map_err(TcpError::Io)?;
        Ok(Self {
            inner,
            config: TcpConfig::default(),
            alive: Arc::new(AtomicBool::new(true)),
            cancel: FlagCancel::new(),
            #[cfg(feature = "tls")]
            tls_config: None,
        })
    }

    /// Bind from a `tcp://0.0.0.0:port?listen=1` URL.
    pub fn from_url(url: &str) -> Result<Self, TcpError> {
        crate::url::check_tls_built(url)?;
        let parsed = crate::url::TcpUrl::parse(url)?;
        Self::from_parsed(&parsed)
    }

    /// Bind from an already-parsed `TcpUrl`. Skips a format-then-reparse
    /// round trip, in which a field the formatter forgets to re-emit would
    /// silently vanish on `build()`.
    pub(crate) fn from_parsed(parsed: &crate::url::TcpUrl) -> Result<Self, TcpError> {
        // Before the bind: a build without `tls` opens no socket for `tcps://`.
        #[cfg(not(feature = "tls"))]
        if parsed.tls {
            return Err(TcpError::TlsDisabled);
        }
        if !parsed.listen {
            return Err(TcpError::InvalidConfig(
                "URL does not have ?listen=1 — use TcpTransport::connect for caller-side".into(),
            ));
        }

        // TcpUrl::parse already rejected a non-literal host for a
        // ?listen=1 URL (the listener-host rejection), so this can't-happen path
        // guards a hand-built TcpUrl that skipped that check (TcpUrl's
        // fields are public and the struct isn't marked non-exhaustive)
        // instead of panicking if `from_parsed` is ever promoted to a
        // public API.
        let ip: IpAddr = parsed
            .host
            .parse()
            .map_err(|_| TcpError::Url(crate::url::listener_host_rejection()))?;
        let bind_addr = SocketAddr::new(ip, parsed.port);

        // Before the bind: a `tcps://` listener that cannot serve opens no socket.
        #[cfg(feature = "tls")]
        let tls_config = if parsed.tls {
            let cert = parsed.config.cert.as_deref().ok_or_else(|| {
                TcpError::InvalidConfig("tcps:// listener requires ?cert=path".into())
            })?;
            let key = parsed.config.key.as_deref().ok_or_else(|| {
                TcpError::InvalidConfig("tcps:// listener requires ?key=path".into())
            })?;
            let server_cfg = tst_core::net::tls::load_server_config(cert, key)
                .map_err(crate::tls::tls_load_error)?;
            Some(Arc::new(server_cfg))
        } else {
            None
        };

        let mut listener = Self::bind(bind_addr)?;
        listener.config = parsed.config.clone();
        #[cfg(feature = "tls")]
        {
            listener.tls_config = tls_config;
        }

        Ok(listener)
    }

    /// Local address the listener bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    /// Set the TcpConfig that will be applied to accepted connections.
    pub fn config_mut(&mut self) -> &mut TcpConfig {
        &mut self.config
    }

    /// Block until a connection arrives. Returns a fully-configured TcpTransport.
    ///
    /// Cancellable: [`Self::cancel_handle`] / [`Self::close`] drop the alive
    /// flag and a parked accept returns [`TcpError::Closed`] at its next
    /// [`ACCEPT_POLL_INTERVAL`] poll (~5 ms); every later call returns it at
    /// the entry check. A close that lands while `accept()` runs, after the
    /// loop's last flag check, is caught by one re-check right after
    /// `accept()` returns a connection: the accepted socket is dropped and
    /// this returns [`TcpError::Closed`]. That re-check is not a barrier. A `close()` or
    /// `cancel()` that lands after it, while the accepted stream is being
    /// configured, does not stop this call from returning the stream: it is
    /// a result already in flight, and the next `accept_blocking` returns
    /// `Closed`. An `accept()` or a setup step that fails after a close or
    /// cancel reports `Closed` too, not the failure.
    ///
    /// A connection its peer reset before this call took it is returned,
    /// and its first read fails; on macOS it comes from an IPv6 listener
    /// without an address, and this call passes it over and waits for the
    /// next one. On an IPv4 listener there it fails this call with
    /// [`TcpError::Io`]; the listener stays usable.
    ///
    /// A cancelled or closed listener's parked or later `accept_blocking`
    /// returns [`TcpError::Closed`]: the `TcpError` layer carries no cancel
    /// variant and a listener is not a `Transport`. `close()` latches the
    /// handle's `is_cancelled()` exactly as `cancel()` does (a listener's
    /// only terminal event is the caller stopping it), so the two cannot be
    /// told apart.
    ///
    /// **Accept latency ceiling:** unlike `recv_bytes`/`send_bytes`, whose
    /// `SO_RCVTIMEO`/`SO_SNDTIMEO` (on Windows a `WSAPoll` wait) wake the
    /// thread the instant data or buffer space is available (the timeout
    /// only bounds the *cancel* check, not the I/O itself), a non-blocking
    /// `accept()` loop has no such wakeup — every pending connection waits
    /// out the current sleep before the next attempt notices it. So a
    /// connection can sit for up to one [`ACCEPT_POLL_INTERVAL`] tick (~5 ms
    /// worst case) before this call returns it, even though the peer's SYN
    /// completed instantly.
    pub fn accept_blocking(&self) -> Result<TcpTransport, TcpError> {
        // A closed listener reports `Closed` before anything about its config.
        if !self.alive.load(Ordering::Acquire) {
            return Err(TcpError::Closed);
        }
        // `config_mut` may have set it after the bind.
        self.config.check_values()?;
        let (sock, peer) = loop {
            if !self.alive.load(Ordering::Acquire) {
                return Err(TcpError::Closed);
            }
            // Through `socket2`, which zeroes the address before the call:
            // std's `accept` reads what nobody wrote there, and answers an
            // error or panics by what it finds.
            match SockRef::from(&self.inner).accept() {
                Ok((sock, peer)) => match peer.as_socket() {
                    Some(peer) => break (std::net::TcpStream::from(sock), peer),
                    // Already gone: macOS hands out a connection that was
                    // reset in an IPv6 listener's queue without an address.
                    None => continue,
                },
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // Nothing pending: sleep one short poll tick, then
                    // re-check the flag. ACCEPT_POLL_INTERVAL (5 ms), not
                    // CANCEL_POLL_INTERVAL (100 ms): a parked recv/send
                    // wakes on its own via SO_RCVTIMEO/SO_SNDTIMEO (on
                    // Windows `WSAPoll`) the instant something arrives, but
                    // this loop's own sleep
                    // IS the only thing standing between an already-landed
                    // connection and this call noticing it, so it has to be
                    // short enough that the added latency doesn't eat into
                    // a caller's own I/O deadline on the freshly accepted
                    // connection (a TLS handshake's first write can race
                    // past its ~100 ms deadline at a 100 ms interval).
                    std::thread::sleep(ACCEPT_POLL_INTERVAL);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => { /* EINTR: retry */ }
                Err(e) => return Err(self.accept_error(e)),
            }
        };
        // A close()/cancel() can land in the gap between the loop's `alive`
        // check and `accept()` returning a connection that was already
        // sitting in the kernel's backlog — `accept()` never blocks on a
        // pending connection, so that gap is real, not just theoretical.
        // Re-check here so a close that raced the `accept()` call itself is
        // honoured; one that lands after this line is not (see the method
        // doc). `sock`'s drop closes the fd.
        if !self.alive.load(Ordering::Acquire) {
            return Err(TcpError::Closed);
        }
        // The listening socket is non-blocking only so the loop above can
        // observe `alive`. The accepted stream must NOT be: `apply_knobs`'
        // read/write timeouts are meaningless on a non-blocking socket and
        // every recv/send would spin on WouldBlock. Linux does not inherit
        // O_NONBLOCK across accept(2); BSD/macOS and Windows do — so set it
        // explicitly rather than rely on the platform. (On Windows the
        // transport makes it non-blocking again and waits with `WSAPoll`.)
        sock.set_nonblocking(false)
            .map_err(|e| self.accept_error(e))?;

        #[cfg(feature = "tls")]
        if let Some(tls_cfg) = &self.tls_config {
            return crate::tls::accept_tls(sock, peer, &self.config, tls_cfg.clone())
                .map_err(|e| self.accept_error(e));
        }

        TcpTransport::from_accepted_plain(sock, peer, &self.config)
            .map_err(|e| self.accept_error(e))
    }

    /// [`accept_failure`] with this listener's flags, liveness read first.
    fn accept_error(&self, e: impl Into<TcpError>) -> TcpError {
        let alive = self.alive.load(Ordering::Acquire);
        accept_failure(e, alive, self.cancel.is_cancelled())
    }

    /// Cloneable handle that unblocks a parked [`Self::accept_blocking`] from
    /// another thread. Obtain it BEFORE moving the listener into the accept
    /// thread. See [`TcpCancelHandle`] for the cooperative-cancel contract.
    pub fn cancel_handle(&self) -> TcpCancelHandle {
        TcpCancelHandle::from_flags(self.alive.clone(), self.cancel.clone(), Arc::default())
    }

    /// Close the listener from any thread: a parked `accept_blocking` returns
    /// [`TcpError::Closed`] within ~5 ms ([`ACCEPT_POLL_INTERVAL`]) and every
    /// later call returns it immediately. Idempotent. The OS socket stays
    /// bound until `self` is dropped (std cannot shut a listener down
    /// explicitly), so bind the next listener on a fresh port or drop this
    /// one first.
    pub fn close(&self) {
        // A listener has no peer-EOF path: its only terminal event IS the
        // caller asking it to stop, so close() latches the cancel flag too
        // (matching `TcpCancelHandle::cancel`, which is the same operation
        // reached from another thread).
        self.cancel.cancel();
        self.alive.store(false, Ordering::Release);
    }
}

/// An accept that fails once the listener is closed or cancelled reports that
/// (`Closed`), not the failure the teardown provoked. Callers read liveness
/// before the latch, as the transport's read and write loops do: the
/// canceller stores the latch first, so either one set means the caller
/// stopped the listener.
fn accept_failure(e: impl Into<TcpError>, alive: bool, cancelled: bool) -> TcpError {
    if alive && !cancelled {
        e.into()
    } else {
        TcpError::Closed
    }
}

#[cfg(test)]
mod tests {
    use super::{TcpListener, accept_failure};
    use crate::error::TcpError;

    /// A build without `tls` refuses a `tcps://` listener before it binds:
    /// a port in use does not hide the refusal behind its bind error.
    #[cfg(not(feature = "tls"))]
    #[test]
    fn a_tcps_listener_is_tls_disabled_before_any_bind_loopback() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        let url = format!("tcps://127.0.0.1:{port}?listen=1");
        let r = crate::TcpListenerBuilder::from_url(&url).unwrap().build();
        assert!(matches!(r, Err(TcpError::TlsDisabled)), "{:?}", r.map(drop));
    }

    /// A `tcps://` listener without a usable certificate and key is refused
    /// before it binds: on a port in use the caller reads the refusal, not
    /// the bind's error, so no socket was opened for it.
    #[cfg(feature = "tls")]
    #[test]
    fn a_tcps_listener_without_its_certificate_is_refused_before_any_bind_loopback() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent.pem");
        let absent = absent.display();
        let build = |query: &str| {
            let url = format!("tcps://127.0.0.1:{port}?listen=1{query}");
            crate::TcpListenerBuilder::from_url(&url).unwrap().build()
        };

        match build("") {
            Err(TcpError::InvalidConfig(m)) => {
                assert_eq!(m, "tcps:// listener requires ?cert=path");
            }
            r => panic!("no cert on a port in use: {:?}", r.map(drop)),
        }
        match build(&format!("&cert={absent}")) {
            Err(TcpError::InvalidConfig(m)) => {
                assert_eq!(m, "tcps:// listener requires ?key=path");
            }
            r => panic!("no key on a port in use: {:?}", r.map(drop)),
        }
        match build(&format!("&cert={absent}&key={absent}")) {
            Err(TcpError::Io(e)) => assert_eq!(
                e.kind(),
                std::io::ErrorKind::NotFound,
                "an absent cert file on a port in use: {e:?}"
            ),
            r => panic!("an absent cert file on a port in use: {:?}", r.map(drop)),
        }
    }

    #[test]
    fn accept_refuses_an_end_timeout_set_out_of_range_after_the_bind_loopback() {
        let mut l = TcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        l.config_mut().end_timeout = Some(std::time::Duration::ZERO);
        // A caller waits, so an accept that does not check returns too.
        let _caller = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        match l.accept_blocking() {
            Err(TcpError::InvalidConfig(m)) => assert!(m.contains("end_timeout"), "{m}"),
            r => panic!("{:?}", r.map(drop)),
        }
    }

    #[test]
    fn accept_failure_reports_closed_when_not_alive_or_cancelled_else_the_error() {
        let e = || std::io::Error::from(std::io::ErrorKind::ConnectionAborted);
        assert!(matches!(
            accept_failure(e(), false, false),
            TcpError::Closed
        ));
        assert!(matches!(accept_failure(e(), false, true), TcpError::Closed));
        // A cancel caught between its two stores: latched, still live.
        let r = accept_failure(e(), true, true);
        assert!(matches!(r, TcpError::Closed), "got {r:?}");
        assert!(matches!(accept_failure(e(), true, false), TcpError::Io(_)));
    }

    /// A closed listener answers `Closed`, whatever its config says since.
    #[test]
    fn closed_listener_reports_closed_before_config() {
        let mut listener = TcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        listener.close();
        listener.config_mut().pkt_size = Some(0);
        match listener.accept_blocking() {
            Err(TcpError::Closed) => {}
            Err(e) => panic!("expected Closed, got {e:?}"),
            Ok(_) => panic!("a closed listener must not accept"),
        }
    }
}

#[cfg(all(test, unix))]
mod accepted_stream_mode_tests {
    use super::TcpListener;
    use crate::transport::InnerStream;
    use std::io;
    use std::os::fd::{AsRawFd, RawFd};

    /// `fcntl(F_GETFL)` returns -1 on error (with `errno` set) — and -1 has
    /// every bit set, `O_NONBLOCK` included, so a caller that only checks
    /// `flags & O_NONBLOCK` without first ruling out -1 can read an fcntl
    /// failure as "non-blocking" (a false pass) or, for an `== 0` assertion,
    /// as "not non-blocking" (a false fail) — either way the wrong signal.
    /// Fail loudly on the error case instead of trusting -1 as data.
    fn get_flags(fd: RawFd) -> libc::c_int {
        // SAFETY: F_GETFL takes no argument and only reads the descriptor's
        // status flags; the caller owns `fd` for the duration of this call.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_ne!(
            flags,
            -1,
            "fcntl(F_GETFL) failed: {}",
            io::Error::last_os_error()
        );
        flags
    }

    /// The listening socket is non-blocking (the cancel poll needs it); the
    /// accepted stream must be blocking or the transports' 100 ms socket
    /// timeouts stop meaning anything. Linux happens not to inherit
    /// O_NONBLOCK across accept(2) — this pins the explicit reset so the
    /// BSD/macOS/Windows inheritance cannot regress silently.
    #[test]
    fn accepted_stream_is_blocking_even_though_listener_is_not() {
        let listener = TcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = listener.local_addr().unwrap().port();
        let _peer = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let accepted = listener.accept_blocking().unwrap();

        let listen_flags = get_flags(listener.inner.as_raw_fd());
        assert!(
            listen_flags & libc::O_NONBLOCK != 0,
            "listener must poll non-blocking"
        );

        let InnerStream::Plain(stream) = &accepted.inner else {
            panic!("plain listener must hand back a plain stream");
        };
        let flags = get_flags(stream.get_ref().as_raw_fd());
        assert_eq!(
            flags & libc::O_NONBLOCK,
            0,
            "accepted stream must be blocking"
        );
    }

    /// A child process does not inherit an accepted connection.
    #[test]
    fn accepted_stream_is_closed_on_exec_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let _peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let accepted = listener.accept_blocking().unwrap();
        let InnerStream::Plain(stream) = &accepted.inner else {
            panic!("plain listener must hand back a plain stream");
        };
        // SAFETY: F_GETFD takes no argument and only reads the descriptor's
        // flags; `accepted` owns it for the duration of this call.
        let flags = unsafe { libc::fcntl(stream.get_ref().as_raw_fd(), libc::F_GETFD) };
        assert_ne!(
            flags,
            -1,
            "fcntl(F_GETFD) failed: {}",
            io::Error::last_os_error()
        );
        assert_ne!(
            flags & libc::FD_CLOEXEC,
            0,
            "accepted stream must be closed on exec"
        );
    }
}

#[cfg(all(test, unix))]
mod without_an_address_tests {
    use super::{StdTcpListener, TcpListener};
    use crate::error::TcpError;
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::{Duration, Instant};
    use tst_test_helpers::timing::scaled;

    /// Connections without an address are closed with no wait between them,
    /// and the accept goes on. A Unix-domain listener behind the TCP type
    /// stands in for macOS, which hands out such a connection when it was
    /// reset in an IPv6 listener's queue: its connections have no IP address
    /// either.
    #[test]
    fn accept_passes_over_connections_without_an_address_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let queue = UnixListener::bind(&path).unwrap();
        queue.set_nonblocking(true).unwrap();
        let mut listener = TcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        listener.inner = StdTcpListener::from(OwnedFd::from(queue));
        // The timeout is set before the accept can close the other end: macOS
        // refuses a socket option after that.
        let clients = [(); 2].map(|()| {
            let client = UnixStream::connect(&path).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            client
        });

        let cancel = listener.cancel_handle();
        let bound = scaled(Duration::from_millis(500));
        let begun = Instant::now();
        let accept = std::thread::spawn(move || listener.accept_blocking().map(drop));
        // An accept that fails for the first drops the listener, which
        // resets the second: the accept's result below tells of it.
        for mut client in clients {
            let end = client.read(&mut [0u8; 1]);
            let closed = match &end {
                Ok(n) => *n == 0,
                Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
            };
            let after = begun.elapsed();
            assert!(
                closed && after < bound,
                "the connection is not closed within {bound:?}: {end:?} after {after:?}"
            );
        }
        cancel.cancel();
        let r = accept.join().unwrap();
        assert!(matches!(r, Err(TcpError::Closed)), "{r:?}");
    }
}
