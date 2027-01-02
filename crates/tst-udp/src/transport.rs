//! [`UdpTransport`] — UDP sender implementing `tst_core::transport::Transport`.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tst_core::net::udp_socket::{apply_multicast_send_knobs, bind_udp_socket, set_socket_buffers};
use tst_core::net::{SendClass, classify_send_error};
use tst_core::transport::{
    BrokenCause, EndClock, SocketStats, Transport, TransportCancel, TransportError,
};

use crate::config::UdpConfig;
use crate::error::UdpError;
use crate::stats::UdpStats;
use crate::url::UdpUrl;

/// Cheap cloneable handle that unblocks a [`crate::recv::UdpRecvTransport`]
/// parked in `recv_bytes` on the 100 ms poll loop and makes the *next*
/// `send_bytes` / `recv_bytes` on the owning transport return
/// [`TransportError::ExplicitClose`], from any thread.
///
/// Obtained via [`UdpTransport::cancel_handle`] /
/// [`crate::recv::UdpRecvTransport::cancel_handle`] (inherent, non-`Option`)
/// or through `Transport::cancel_handle` / `RecvTransport::cancel_handle`
/// (the trait forms, `Some` on both UDP transports). Neither a cancel nor a
/// `close()` closes the socket: `close()` latches the transport dead, and
/// the socket closes on drop. Cancellation is cooperative, with the same
/// shape as `TcpCancelHandle` and `RtpCancelHandle`:
///
/// - a parked `recv_bytes` observes the flag at its next poll tick (≤ ~100 ms,
///   `tst_core::cancel::CANCEL_POLL_INTERVAL`) and returns
///   `ExplicitClose`;
/// - calls started after `cancel()` return `ExplicitClose` on their entry
///   check (a UDP `send_bytes` never parks — `send_to` on a datagram socket
///   returns at once — so the entry check is its only cancel point);
/// - a call already past its entry check completes its current I/O first (a
///   recv that receives a datagram in that window returns it); the *next*
///   call fails;
/// - after `cancel()` the transport's `is_alive()` reads `false`; `close()`
///   afterwards is a quiet no-op.
///
/// `close()` is a different signal: post-close calls return
/// [`TransportError::Closed`], and a handle obtained earlier does **not**
/// read `is_cancelled()` after a plain close.
/// Obtain it from the owner's `cancel_handle()`; a handle built with
/// `new()` or `Default` is read by nothing.
pub type UdpCancelHandle = tst_core::cancel::FlagCancel;

/// UDP sender.
///
/// Construct via [`UdpTransport::connect`] for the URL fast-path, or via
/// [`crate::builder::UdpTransportBuilder`] for full control over knobs.
///
/// Always sends to a single fixed peer via `send_to` on an
/// **unconnected** socket — fire-and-forget datagram semantics, matching
/// what TS-over-UDP receivers (ffmpeg, VLC, mediamtx) expect of a
/// sender. Deliberately NOT a connected socket: on Linux a connected UDP
/// socket surfaces ICMP port-unreachable as a fatal `ECONNREFUSED` on a
/// later `send`, which turns a receiver's restart/idle-rebind window
/// into a dead sender. To send to a different peer, build a new
/// transport.
pub struct UdpTransport {
    socket: UdpSocket,
    pkt_size: usize,
    peer: SocketAddr,
    stats: UdpStats,
    /// Cleared by `close()` and by a latched `Broken`; post-close/-broken
    /// sends return `Closed`.
    alive: Arc<AtomicBool>,
    /// Set by [`UdpCancelHandle::cancel`]; checked at `send_bytes` entry
    /// BEFORE `alive`, so a cancelled transport reports `ExplicitClose`
    /// rather than `Closed` (one cancel outcome).
    cancel: UdpCancelHandle,
    /// Set by `begin_end`: the sends are the sender's last.
    end: Option<EndClock>,
}

impl UdpTransport {
    /// Build a `UdpTransport` from a `udp://...` URL.
    ///
    /// For multicast destinations, applies TTL + iface knobs from the URL.
    /// An IPv6 group can be sent to on Unix only: elsewhere this fails.
    pub fn connect(url: &str) -> Result<Self, UdpError> {
        let url = UdpUrl::parse(url)?;
        let cfg = url.config.clone();
        Self::with_config(&url, &cfg)
    }

    /// Build a `UdpTransport` from an already-parsed `UdpUrl` + config.
    pub fn with_config(url: &UdpUrl, cfg: &UdpConfig) -> Result<Self, UdpError> {
        if url.recv_bind {
            return Err(UdpError::InvalidConfig(
                "URL has '@' prefix indicating recv-bind; use UdpRecvTransport".into(),
            ));
        }
        if cfg.source.is_some() {
            return Err(UdpError::Url(crate::url::send_source_rejection()));
        }

        let local: SocketAddr = match (cfg.localaddr, url.addr) {
            (Some(a), peer) => {
                // URL-sourced localaddr already passed the parse-time family
                // check; this guards direct UdpConfig users the same way —
                // a socket bound to one family cannot send to the other, and
                // failing here beats an opaque OS error at the first send.
                if a.is_ipv4() != peer.is_ipv4() {
                    return Err(UdpError::InvalidConfig(format!(
                        "localaddr {a} and peer {peer} are different IP families"
                    )));
                }
                SocketAddr::new(a, 0)
            }
            (None, IpAddr::V4(_)) => {
                SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0)
            }
            (None, IpAddr::V6(_)) => {
                SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0)
            }
        };
        let socket = bind_udp_socket(local).map_err(UdpError::Io)?;

        if url.is_multicast() {
            apply_multicast_send_knobs(&socket, url.addr, cfg.ttl, cfg.iface.as_deref())
                .map_err(UdpError::Io)?;
        }

        apply_socket2_knobs(&socket, cfg).map_err(UdpError::Io)?;

        let peer = SocketAddr::new(url.addr, url.port);

        Ok(Self {
            socket,
            pkt_size: cfg.pkt_size_or_default(),
            peer,
            stats: UdpStats::default(),
            alive: Arc::new(AtomicBool::new(true)),
            cancel: UdpCancelHandle::new(),
            end: None,
        })
    }

    /// Snapshot of UDP stats.
    pub fn stats(&self) -> UdpStats {
        self.stats
    }

    /// Destination address sends go to. The socket is deliberately
    /// UNCONNECTED (`send_to` per datagram) — see the send-path notes.
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// Cross-thread cancel handle for this sender. Cloneable; see
    /// [`UdpCancelHandle`] for the contract. The trait form
    /// [`Transport::cancel_handle`] hands back the same flag boxed as
    /// `Arc<dyn TransportCancel>`.
    pub fn cancel_handle(&self) -> UdpCancelHandle {
        self.cancel.clone()
    }
}

fn apply_socket2_knobs(socket: &UdpSocket, cfg: &UdpConfig) -> std::io::Result<()> {
    set_socket_buffers(socket, cfg.rcvbuf, cfg.sndbuf)?;
    if let Some(tos) = cfg.tos {
        // socket2 set_tos_v4 for IPv4. IPv6 traffic-class would need IPV6_TCLASS
        // via libc directly; deferred (low-priority knob).
        let _ = socket2::SockRef::from(socket).set_tos_v4(tos as u32);
    }
    Ok(())
}

/// Maps a failed `send_to` to the transport error and whether the transport
/// must be latched dead. A cancel that landed while the send was parked wins
/// over whatever the interrupted syscall reported, then a close, so the caller
/// sees why the send stopped rather than a spurious `Backpressure`/`Broken`.
fn send_error(
    e: &std::io::Error,
    cancel: &UdpCancelHandle,
    alive: &AtomicBool,
) -> (TransportError, bool) {
    if cancel.is_cancelled() {
        return (TransportError::ExplicitClose, false);
    }
    if !alive.load(Ordering::Acquire) {
        return (TransportError::Closed, false);
    }
    if classify_send_error(e) == SendClass::Transient {
        // The send deadline ticked over (`WouldBlock` on Linux/macOS,
        // `TimedOut` on Windows) or a signal interrupted the call: the
        // datagram was NOT consumed, so this is retryable Backpressure.
        return (
            TransportError::Backpressure {
                msg: format!("send deadline expired: {e}"),
                errno_code: e.raw_os_error(),
            },
            false,
        );
    }
    // Fatal (EMSGSIZE, ENETUNREACH, EPERM, ...).
    (
        TransportError::Broken {
            msg: format!("send error: {e}"),
            errno_code: e.raw_os_error(),
            cause: BrokenCause::Unspecified,
        },
        true,
    )
}

impl Transport for UdpTransport {
    fn send_bytes(&mut self, msg: &[u8]) -> Result<(), TransportError> {
        // Cancel wins over close: a caller who fired the handle sees the
        // cancel outcome even if a close() raced in afterwards.
        if self.cancel.is_cancelled() {
            return Err(TransportError::ExplicitClose);
        }
        if !self.alive.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        if msg.len() > self.pkt_size {
            self.stats.send_errors = self.stats.send_errors.saturating_add(1);
            return Err(TransportError::TooLarge {
                len: msg.len(),
                max: self.pkt_size,
            });
        }
        if let Some(end) = &mut self.end {
            // The socket waits, so no datagram is offered twice: whether a
            // timed-out send was taken is not the same on every platform.
            let armed = end
                .next_wait()
                .is_some_and(|wait| self.socket.set_write_timeout(Some(wait)).is_ok());
            if !armed {
                return Err(end.refuse(None));
            }
        }
        match self.socket.send_to(msg, self.peer) {
            Ok(_n) => {
                self.stats.datagrams_sent = self.stats.datagrams_sent.saturating_add(1);
                self.stats.bytes_sent = self.stats.bytes_sent.saturating_add(msg.len() as u64);
                Ok(())
            }
            Err(e) => {
                let (err, mark_dead) = send_error(&e, &self.cancel, &self.alive);
                if mark_dead {
                    // Per the `Transport` contract the state is undefined
                    // after any non-Backpressure error — latch dead so
                    // `is_alive()` tells the truth and later sends are
                    // `Closed`, the same as the TCP/RIST fatal arms.
                    self.stats.send_errors = self.stats.send_errors.saturating_add(1);
                    self.alive.store(false, Ordering::Release);
                }
                if let (TransportError::Backpressure { errno_code, .. }, Some(end)) =
                    (&err, &mut self.end)
                {
                    return Err(end.refuse(*errno_code));
                }
                Err(err)
            }
        }
    }

    fn max_payload(&self) -> usize {
        self.pkt_size
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.cancel.is_cancelled()
    }

    /// A send that finds the socket's buffer full waits for up to 1 s, 5 s
    /// (or `left`) for the whole end. Such a send ends with its wait, not
    /// with a cancel. That is Linux; a system that refuses a send into a full
    /// buffer with an error at once fails the end at once.
    fn begin_end(&mut self, left: Option<Duration>) -> bool {
        let budget = left.map_or(EndClock::BUDGET, |left| left.min(EndClock::BUDGET));
        self.end = Some(EndClock::new(budget));
        true
    }

    fn close(&mut self) {
        self.alive.store(false, Ordering::Release);
    }

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        Some(Arc::new(self.cancel_handle()))
    }

    fn socket_stats(&self) -> Option<SocketStats> {
        Some(self.stats.to_socket_stats())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[test]
    fn send_error_after_cancel_is_explicit_close() {
        let cancel = UdpCancelHandle::new();
        cancel.cancel();
        let alive = AtomicBool::new(false);
        for kind in [ErrorKind::WouldBlock, ErrorKind::ConnectionRefused] {
            let (e, dead) = send_error(&Error::from(kind), &cancel, &alive);
            assert!(
                matches!(e, TransportError::ExplicitClose),
                "{kind:?}: {e:?}"
            );
            assert!(!dead);
        }
    }

    #[test]
    fn an_end_bounds_a_sends_wait_for_room() {
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut t =
            UdpTransport::connect(&format!("udp://{}", peer.local_addr().unwrap())).unwrap();
        t.send_bytes(&[1]).unwrap();
        let before = t.socket.write_timeout().unwrap();
        assert_eq!(
            before,
            Some(Duration::from_millis(100)),
            "a send before the end"
        );

        assert!(t.begin_end(None));
        t.send_bytes(&[2]).unwrap();
        assert_eq!(t.socket.write_timeout().unwrap(), Some(EndClock::IDLE));

        assert!(t.begin_end(Some(Duration::from_millis(500))));
        t.send_bytes(&[3]).unwrap();
        let left = t.socket.write_timeout().unwrap().unwrap();
        assert!(left <= Duration::from_millis(501), "{left:?}");

        assert!(t.begin_end(Some(Duration::ZERO)));
        for _ in 0..2 {
            let e = t.send_bytes(&[4]).unwrap_err();
            assert!(matches!(e, TransportError::Backpressure { .. }), "{e:?}");
        }
        assert_eq!(t.stats().datagrams_sent, 3);
    }

    #[test]
    fn send_error_after_close_is_closed() {
        let alive = AtomicBool::new(false);
        let (e, dead) = send_error(
            &Error::from(ErrorKind::WouldBlock),
            &UdpCancelHandle::new(),
            &alive,
        );
        assert!(matches!(e, TransportError::Closed), "{e:?}");
        assert!(!dead);
    }

    #[test]
    fn send_error_without_cancel_keeps_its_mapping() {
        let cancel = UdpCancelHandle::new();
        let alive = AtomicBool::new(true);
        let (e, dead) = send_error(&Error::from(ErrorKind::WouldBlock), &cancel, &alive);
        assert!(matches!(e, TransportError::Backpressure { .. }), "{e:?}");
        assert!(!dead);
        let (e, dead) = send_error(&Error::from(ErrorKind::PermissionDenied), &cancel, &alive);
        assert!(matches!(e, TransportError::Broken { .. }), "{e:?}");
        assert!(dead);
    }
}
