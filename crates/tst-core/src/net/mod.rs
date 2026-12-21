//! Network primitives shared across transport crates.
//!
//! **Stability: Stable** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
//!
//! This module hosts low-level helpers used by `tst-rtp`, `tst-udp`, and
//! future transport crates. Public for binding-crate use; not part of
//! the user-facing API.

pub mod dial;
pub mod io_classify;
pub mod udp_socket;
#[cfg(feature = "tls")]
pub mod tls;

pub use io_classify::{RecvAction, SendClass, classify_recv_error, classify_send_error};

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

#[cfg(test)]
mod tests {
    use super::unsent_bytes;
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
        let listener = small_window_listener();
        let mut tx = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut rx, _) = listener.accept().unwrap();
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
        if !cfg!(any(target_os = "linux", target_os = "android")) {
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
}
