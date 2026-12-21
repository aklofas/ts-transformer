//! The socket under a [`crate::TcpTransport`], read and written with the
//! 100 ms cancel-poll tick (`CANCEL_POLL_INTERVAL`).
//!
//! Linux and macOS: a blocking socket with `SO_RCVTIMEO` / `SO_SNDTIMEO`
//! (`apply_knobs`). A write that runs out the tick returns the count the
//! kernel took, or an error when it took nothing.
//!
//! Windows: a blocking write that runs out `SO_SNDTIMEO` fails with
//! `WSAETIMEDOUT` after the kernel has taken its bytes (Microsoft calls the
//! socket "indeterminate" after such a timeout), so a retry would send them
//! twice. There the socket is non-blocking and each read or write waits for
//! readiness with `WSAPoll` for at most the tick: a call that runs it out has
//! taken nothing, and reports the same `WSAETIMEDOUT` as before.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
#[cfg(any(windows, test))]
use std::time::{Duration, Instant};

#[cfg(windows)]
use tst_core::cancel::CANCEL_POLL_INTERVAL;

pub(crate) struct PollStream {
    sock: TcpStream,
}

impl PollStream {
    /// Wrap a socket `apply_knobs` has configured. On Windows the socket
    /// becomes non-blocking here, once, before any I/O.
    pub(crate) fn new(sock: TcpStream) -> io::Result<Self> {
        #[cfg(windows)]
        sock.set_nonblocking(true)?;
        Ok(Self { sock })
    }

    pub(crate) fn get_ref(&self) -> &TcpStream {
        &self.sock
    }

    pub(crate) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.sock.shutdown(how)
    }

    /// The socket, switched to not wait at all (the TLS close drain). Undo
    /// with [`Self::end_no_wait`]. On Windows it never waits anyway.
    #[cfg(feature = "tls")]
    pub(crate) fn begin_no_wait(&mut self) -> io::Result<&mut TcpStream> {
        #[cfg(not(windows))]
        self.sock.set_nonblocking(true)?;
        Ok(&mut self.sock)
    }

    #[cfg(feature = "tls")]
    pub(crate) fn end_no_wait(&mut self) {
        #[cfg(not(windows))]
        let _ = self.sock.set_nonblocking(false);
    }

    /// One call on the socket. On Windows it is retried while `WSAPoll`
    /// reports the socket ready for it, for at most one tick; elsewhere it is
    /// the blocking call itself.
    fn call<T>(
        &self,
        write: bool,
        mut op: impl FnMut(&TcpStream) -> io::Result<T>,
    ) -> io::Result<T> {
        #[cfg(windows)]
        {
            within_tick(
                CANCEL_POLL_INTERVAL,
                Instant::now,
                || op(&self.sock),
                |left| wait_ready(&self.sock, write, left),
            )
        }
        #[cfg(not(windows))]
        {
            let _ = write;
            op(&self.sock)
        }
    }
}

impl Read for PollStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.call(false, |mut s| s.read(buf))
    }
}

impl Write for PollStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.call(true, |mut s| s.write(buf))
    }

    /// Forwarded, not the default (which writes the first buffer only):
    /// rustls writes its whole queue with one vectored write, and the TLS
    /// close writes its `close_notify` behind any queued record once.
    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        self.call(true, |mut s| s.write_vectored(bufs))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sock.flush()
    }
}

/// One non-blocking `op`, retried while the socket reports ready, for at
/// most `tick`: `wait(left)` blocks until the socket is ready (`true`) or
/// `left` has passed (`false`). Running out the tick is [`tick_expired`]:
/// `op` took nothing.
#[cfg(any(windows, test))]
fn within_tick<T>(
    tick: Duration,
    now: impl Fn() -> Instant,
    mut op: impl FnMut() -> io::Result<T>,
    mut wait: impl FnMut(Duration) -> io::Result<bool>,
) -> io::Result<T> {
    let deadline = now() + tick;
    loop {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            other => return other,
        }
        let left = deadline.saturating_duration_since(now());
        if left.is_zero() || !wait(left)? {
            return Err(tick_expired());
        }
    }
}

/// What a call that ran out its tick reports: what a blocking socket's
/// timeout reported on each platform.
#[cfg(any(windows, test))]
fn tick_expired() -> io::Error {
    #[cfg(windows)]
    {
        io::Error::from_raw_os_error(windows_sys::Win32::Networking::WinSock::WSAETIMEDOUT)
    }
    #[cfg(not(windows))]
    {
        io::Error::from(io::ErrorKind::WouldBlock)
    }
}

/// Wait up to `left` for the socket to be readable (`write == false`) or
/// writable. An error or hang-up on the socket reports ready, so the retried
/// call returns the socket's own error.
#[cfg(windows)]
fn wait_ready(sock: &TcpStream, write: bool, left: Duration) -> io::Result<bool> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        POLLRDNORM, POLLWRNORM, SOCKET_ERROR, WSAGetLastError, WSAPOLLFD, WSAPoll,
    };
    let mut fd = WSAPOLLFD {
        fd: sock.as_raw_socket() as usize,
        events: if write { POLLWRNORM } else { POLLRDNORM },
        revents: 0,
    };
    // Round up: a remainder under a millisecond still waits.
    let ms = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
    // SAFETY: one valid WSAPOLLFD, alive for the call.
    let r = unsafe { WSAPoll(&mut fd, 1, ms) };
    if r == SOCKET_ERROR {
        // SAFETY: no preconditions.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(r > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const TICK: Duration = Duration::from_millis(100);

    fn would_block<T>() -> io::Result<T> {
        Err(io::ErrorKind::WouldBlock.into())
    }

    #[test]
    fn a_ready_call_does_not_wait() {
        let r = within_tick(TICK, Instant::now, || Ok(5), |_| panic!("no wait"));
        assert_eq!(r.unwrap(), 5);
    }

    #[test]
    fn a_call_that_waits_then_succeeds_returns_its_count() {
        let calls = Cell::new(0);
        let r = within_tick(
            TICK,
            Instant::now,
            || {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    would_block()
                } else {
                    Ok(7)
                }
            },
            |_| Ok(true),
        );
        assert_eq!(r.unwrap(), 7);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn a_wait_that_runs_out_is_the_tick_and_tries_no_more() {
        let calls = Cell::new(0);
        let waits = Cell::new(0);
        let r: io::Result<usize> = within_tick(
            TICK,
            Instant::now,
            || {
                calls.set(calls.get() + 1);
                would_block()
            },
            |_| {
                waits.set(waits.get() + 1);
                assert_eq!(waits.get(), 1, "waited again after a wait ran out");
                Ok(false)
            },
        );
        assert_eq!(r.unwrap_err().kind(), tick_expired().kind());
        assert_eq!(calls.get(), 1);
    }

    /// A socket that reports ready but whose call still would block (a
    /// spurious wake) is retried until the deadline taken at the start, and
    /// each wait is given only what is left of it.
    #[test]
    fn spurious_readiness_ends_at_the_deadline() {
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let lefts = std::cell::RefCell::new(Vec::new());
        let r: io::Result<usize> = within_tick(
            TICK,
            || clock.get(),
            would_block,
            |left| {
                lefts.borrow_mut().push(left);
                assert!(lefts.borrow().len() <= 4, "waited past the deadline");
                clock.set(clock.get() + Duration::from_millis(30));
                Ok(true)
            },
        );
        assert_eq!(r.unwrap_err().kind(), tick_expired().kind());
        let ms = Duration::from_millis;
        assert_eq!(*lefts.borrow(), [ms(100), ms(70), ms(40), ms(10)]);
        assert_eq!(clock.get() - t0, ms(120));
    }

    #[test]
    fn a_failed_wait_and_a_failed_call_pass_through() {
        let r: io::Result<usize> = within_tick(TICK, Instant::now, would_block, |_| {
            Err(io::ErrorKind::InvalidInput.into())
        });
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let r: io::Result<usize> = within_tick(
            TICK,
            Instant::now,
            || Err(io::ErrorKind::ConnectionReset.into()),
            |_| panic!("no wait"),
        );
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
    }
}
