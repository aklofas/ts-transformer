//! Network primitives shared across transport crates.
//!
//! **Stability: Stable** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
//!
//! This module hosts low-level helpers used by `tst-rtp`, `tst-udp`, and
//! future transport crates. Public for binding-crate use; not part of
//! the user-facing API.

pub mod dial;
#[doc(hidden)]
pub mod ended;
pub mod io_classify;
mod source;
pub mod udp_socket;
#[cfg(feature = "tls")]
pub mod tls;

pub use io_classify::{RecvAction, SendClass, classify_recv_error, classify_send_error};
#[doc(hidden)]
pub use source::Source;

/// The bytes a connected TCP socket's kernel holds and has not sent at all
/// (bytes sent and not yet acknowledged are not counted): `SIOCOUTQNSD` on
/// Linux and Android. `None` on every other system, which gives no such
/// count, and when the call fails.
///
/// **Stability: Provisional** — see the
/// [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
#[cfg(unix)]
pub fn unsent_bytes(socket: std::os::fd::BorrowedFd<'_>) -> Option<usize> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        let mut n: libc::c_int = 0;
        // SAFETY: `socket` borrows an open FD for the duration of the call;
        // `&mut n` is a valid pointer to the c_int SIOCOUTQNSD writes
        // (tcp(7)). The request is `c_ulong` in libc but `ioctl` takes a
        // `c_int` request on musl and Android, hence `as _`.
        let rc = unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCOUTQNSD as _, &mut n) };
        if rc == 0 {
            usize::try_from(n).ok()
        } else {
            None
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = socket;
        None
    }
}

/// See the Unix [`unsent_bytes`]: Windows gives no count of unsent bytes,
/// so this is always `None`.
///
/// **Stability: Provisional** — see the
/// [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
#[cfg(windows)]
pub fn unsent_bytes(_socket: std::os::windows::io::BorrowedSocket<'_>) -> Option<usize> {
    None
}

/// The bytes the kernel holds for the peer of a connected TCP socket: not
/// sent, or sent and not yet acknowledged. `SIOCOUTQ` (tcp(7)) on Linux and
/// Android, where the end of the stream counts as one byte once the write
/// side is shut ([`all_acknowledged`] allows for it). `None` on every other
/// system, and when the call fails.
///
/// After the peer's reset the count keeps the value it had, although the
/// kernel holds nothing any more: whether something is still held takes
/// [`connection_gone`] too.
///
/// Only a connected TCP socket's count means this. On Linux a UDP or Unix
/// socket and a TCP socket never connected may answer `Some(0)` too, and a
/// listening one gives `None`.
///
/// `written` is the number of bytes the kernel has taken on this connection
/// since it was made. Linux and Android do not need it.
///
/// **Stability: Provisional** — see the
/// [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
#[cfg(unix)]
pub fn unacknowledged_bytes(socket: std::os::fd::BorrowedFd<'_>, written: u64) -> Option<usize> {
    let _ = written;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        let mut n: libc::c_int = 0;
        // SAFETY: as in `unsent_bytes`; TIOCOUTQ is SIOCOUTQ's other name
        // and writes one c_int.
        let rc = unsafe { libc::ioctl(socket.as_raw_fd(), libc::TIOCOUTQ as _, &mut n) };
        if rc == 0 {
            usize::try_from(n).ok()
        } else {
            None
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = socket;
        None
    }
}

/// See the Unix [`unacknowledged_bytes`]: always `None` on Windows.
///
/// **Stability: Provisional** — see the
/// [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
#[cfg(windows)]
pub fn unacknowledged_bytes(
    _socket: std::os::windows::io::BorrowedSocket<'_>,
    _written: u64,
) -> Option<usize> {
    None
}

/// Whether `count`, read by [`unacknowledged_bytes`], means that the peer
/// has everything. Linux and Android count the end of the stream as one
/// byte once the write side is shut.
///
/// **Stability: Provisional** — see the
/// [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
pub fn all_acknowledged(count: usize, write_side_shut: bool) -> bool {
    let end = cfg!(any(target_os = "linux", target_os = "android")) && write_side_shut;
    count <= usize::from(end)
}

/// Whether a connection that was established is over for the kernel: the
/// peer reset it, the kernel gave it up, or both sides ended it in order. It
/// is true after a clean end too; [`unacknowledged_bytes`] tells whether
/// bytes were not acknowledged, since it keeps its last value after a reset.
///
/// The state is then `TCP_CLOSE` (`TCP_INFO`, tcp(7)). It is also `true` for
/// a TCP socket never connected, which has the same state, and for a socket
/// whose state cannot be read, such as a UDP or Unix one. `false` while a
/// connect is in progress and for a listening socket. Read on Linux and
/// Android only; `false` on every other system.
///
/// **Stability: Provisional** — see the
/// [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
#[cfg(unix)]
pub fn connection_gone(socket: std::os::fd::BorrowedFd<'_>) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        /// `TCP_CLOSE` in the kernel's `include/net/tcp_states.h`.
        const TCP_CLOSE: u8 = 7;
        // `tcpi_state`, the first byte of `struct tcp_info`: the kernel
        // writes as much of the struct as the caller has room for.
        let mut state: u8 = 0;
        let mut len: libc::socklen_t = 1;
        // SAFETY: `socket` borrows an open FD for the duration of the call,
        // and the option writes at most `len` bytes through the pointer.
        let rc = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                (&mut state as *mut u8).cast(),
                &mut len,
            )
        };
        rc != 0 || state == TCP_CLOSE
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = socket;
        false
    }
}

/// See the Unix [`connection_gone`]: the state is not read on Windows, so
/// this is always `false`.
///
/// **Stability: Provisional** — see the
/// [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
#[cfg(windows)]
pub fn connection_gone(_socket: std::os::windows::io::BorrowedSocket<'_>) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::{all_acknowledged, connection_gone, unacknowledged_bytes, unsent_bytes};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    const SENT: usize = 128 * 1024;

    /// A listener whose accepted connections advertise a 4 KiB receive
    /// window from the handshake on: the buffer is set before `listen`.
    fn small_window_listener() -> TcpListener {
        use socket2::{Domain, Socket, Type};
        let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        s.set_recv_buffer_size(4096).unwrap();
        s.bind(
            &"127.0.0.1:0"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
        )
        .unwrap();
        s.listen(1).unwrap();
        s.into()
    }

    fn count(s: &TcpStream) -> Option<usize> {
        #[cfg(unix)]
        let h = std::os::fd::AsFd::as_fd(s);
        #[cfg(windows)]
        let h = std::os::windows::io::AsSocket::as_socket(s);
        unsent_bytes(h)
    }

    /// Bytes a never-reading peer has not taken are counted; once it has
    /// read them all the count is 0. Elsewhere the count is `None`.
    #[test]
    fn unsent_bytes_counts_what_a_peer_has_not_taken_loopback() {
        let (tx, mut rx, written) = unread_connection();
        if !COUNTS {
            assert_eq!(count(&tx), None);
            return;
        }
        let left = count(&tx).expect("SIOCOUTQNSD answers on a connected socket");
        assert!(left > 0, "{written} bytes written, none left unsent");
        let mut got = vec![0u8; written];
        rx.read_exact(&mut got).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while count(&tx) != Some(0) {
            assert!(
                Instant::now() < deadline,
                "still {:?} unsent after the peer read all {written}",
                count(&tx)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether this system gives the two counts.
    const COUNTS: bool = cfg!(any(target_os = "linux", target_os = "android"));

    fn held(s: &TcpStream, written: usize) -> Option<usize> {
        #[cfg(unix)]
        let h = std::os::fd::AsFd::as_fd(s);
        #[cfg(windows)]
        let h = std::os::windows::io::AsSocket::as_socket(s);
        unacknowledged_bytes(h, written as u64)
    }

    fn gone(s: &TcpStream) -> bool {
        #[cfg(unix)]
        let h = std::os::fd::AsFd::as_fd(s);
        #[cfg(windows)]
        let h = std::os::windows::io::AsSocket::as_socket(s);
        connection_gone(h)
    }

    /// A connection whose peer has read nothing, the peer, and the bytes
    /// the sending kernel took.
    pub(super) fn unread_connection() -> (TcpStream, TcpStream, usize) {
        let listener = small_window_listener();
        let mut tx = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (rx, _) = listener.accept().unwrap();
        tx.set_write_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let payload = vec![0x47u8; SENT];
        let mut written = 0;
        while written < SENT {
            match tx.write(&payload[written..]) {
                Ok(n) => written += n,
                Err(_) => break,
            }
        }
        (tx, rx, written)
    }

    pub(super) fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "never happened: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Bytes a peer has not taken are counted, sent or not, so the count is
    /// never below the unsent one; once the peer has read them all it is 0,
    /// and once the write side is shut and the peer has not read its end it
    /// still means "everything".
    #[test]
    fn unacknowledged_bytes_counts_what_a_peer_has_not_taken_loopback() {
        let (tx, mut rx, written) = unread_connection();
        if !COUNTS {
            return;
        }
        let left = held(&tx, written).expect("a count on a connected socket");
        let unsent = count(&tx).expect("an unsent count on a connected socket");
        assert!(
            0 < unsent && unsent <= left && left <= written,
            "{written} written, {left} unacknowledged, {unsent} unsent"
        );
        assert!(!all_acknowledged(left, false));
        assert!(!gone(&tx));
        let mut got = vec![0u8; written];
        rx.read_exact(&mut got).unwrap();
        eventually("no byte unacknowledged", || held(&tx, written) == Some(0));
        tx.shutdown(std::net::Shutdown::Write).unwrap();
        let after = held(&tx, written).expect("a count after the shutdown");
        assert!(all_acknowledged(after, true), "{after} after the shutdown");
        assert!(!gone(&tx), "the peer has not ended its side");
    }

    /// The end of the stream counts as one byte on Linux, and only once the
    /// write side is shut; elsewhere it is not in the count.
    #[test]
    fn all_acknowledged_allows_for_our_own_fin() {
        assert!(all_acknowledged(0, false));
        assert!(all_acknowledged(0, true));
        assert!(!all_acknowledged(1, false));
        assert_eq!(all_acknowledged(1, true), COUNTS);
        assert!(!all_acknowledged(2, true));
    }

    /// Where the system gives no count the answer is `None`, never a number.
    #[test]
    fn a_system_without_a_count_reads_none() {
        let (tx, _rx, written) = unread_connection();
        assert_eq!(held(&tx, written).is_some(), COUNTS);
    }

    /// After the peer's reset the kernel holds nothing, yet the count keeps
    /// its last value: only the connection's state tells.
    #[test]
    fn connection_gone_after_a_reset_while_the_count_stays_loopback() {
        let (tx, rx, written) = unread_connection();
        assert!(!gone(&tx), "the connection is open");
        if !COUNTS {
            return;
        }
        socket2::SockRef::from(&rx)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(rx);
        eventually("the connection gone", || gone(&tx));
        assert!(
            held(&tx, written).is_some_and(|n| n > 0),
            "the count after the reset: {:?}",
            held(&tx, written)
        );
    }

    /// A socket without a TCP state reads as gone: nobody waits for one.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_socket_whose_state_cannot_be_read_is_gone() {
        use std::os::fd::AsFd;
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(connection_gone(udp.as_fd()));
        let (unix, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(connection_gone(unix.as_fd()));
    }

    /// A connection both sides have ended in order reads as gone too, with
    /// everything acknowledged: gone alone does not mean that bytes were
    /// left unacknowledged.
    #[test]
    fn connection_gone_after_a_clean_end_with_everything_acknowledged_loopback() {
        let (tx, mut rx, written) = unread_connection();
        if !COUNTS {
            return;
        }
        tx.shutdown(std::net::Shutdown::Write).unwrap();
        let mut got = Vec::new();
        rx.read_to_end(&mut got).unwrap();
        assert_eq!(got.len(), written);
        drop(rx);
        eventually("the connection gone", || gone(&tx));
        let left = held(&tx, written).expect("a count");
        assert!(all_acknowledged(left, true), "{left} unacknowledged");
    }
}
