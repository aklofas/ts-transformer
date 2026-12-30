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
//! taken nothing, and reports the same `WSAETIMEDOUT` as before. Once the peer
//! has half-closed, `WSAPoll` reports `POLLHUP` at once on every wait, so a
//! write that still cannot go retries in short steps for the rest of the tick
//! instead of polling again.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Duration;
#[cfg(any(windows, test))]
use std::time::Instant;

#[cfg(windows)]
use tst_core::cancel::CANCEL_POLL_INTERVAL;

// The poll events for room in the send buffer and for data to read.
#[cfg(all(unix, feature = "tls"))]
use libc::{POLLIN as ARRIVED, POLLOUT as ROOM};
#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock::{POLLRDNORM as ARRIVED, POLLWRNORM as ROOM};

/// A wait [`PollStream::set_wait`] could not set. Linux never refuses one
/// and Windows sets no option; macOS refuses every socket option on a
/// connection the peer reset, and on one whose both directions have ended,
/// in order too.
// Windows never refuses.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) enum WaitRefused {
    /// The socket's pending error, which the refusal stands for.
    Pending(io::Error),
    /// The refusal, with no error pending.
    Alone,
}

pub(crate) struct PollStream {
    sock: TcpStream,
    /// How long one call waits on Windows: the tick, or less during an
    /// ordinary close ([`Self::set_wait`]).
    #[cfg(windows)]
    wait: Duration,
}

impl PollStream {
    /// Wrap a socket `apply_knobs` has configured. On Windows the socket
    /// becomes non-blocking here, once, before any I/O.
    pub(crate) fn new(sock: TcpStream) -> io::Result<Self> {
        #[cfg(windows)]
        sock.set_nonblocking(true)?;
        Ok(Self {
            sock,
            #[cfg(windows)]
            wait: CANCEL_POLL_INTERVAL,
        })
    }

    /// How long each later call may wait (`wait` is not zero): an ordinary
    /// close cuts the tick to the time it has left. Linux and macOS: the
    /// socket's own timeouts; Windows: the `WSAPoll` wait.
    pub(crate) fn set_wait(&mut self, wait: Duration) -> Result<(), WaitRefused> {
        #[cfg(windows)]
        {
            self.wait = wait;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            self.sock
                .set_read_timeout(Some(wait))
                .and_then(|()| self.sock.set_write_timeout(Some(wait)))
                .map_err(|_| match self.sock.take_error() {
                    Ok(Some(pending)) => WaitRefused::Pending(pending),
                    _ => WaitRefused::Alone,
                })
        }
    }

    pub(crate) fn get_ref(&self) -> &TcpStream {
        &self.sock
    }

    pub(crate) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.sock.shutdown(how)
    }

    /// The socket, switched to not wait at all (the TLS close drain). Undo
    /// with [`Self::end_no_wait`]. On Windows it never waits anyway.
    pub(crate) fn begin_no_wait(&mut self) -> io::Result<&mut TcpStream> {
        #[cfg(not(windows))]
        self.sock.set_nonblocking(true)?;
        Ok(&mut self.sock)
    }

    pub(crate) fn end_no_wait(&mut self) {
        #[cfg(not(windows))]
        let _ = self.sock.set_nonblocking(false);
    }

    /// One read without a wait.
    pub(crate) fn read_now(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let r = self.begin_no_wait().and_then(|raw| raw.read(buf));
        self.end_no_wait();
        r
    }

    /// Read and discard what the peer has sent, without waiting (at most
    /// 64 reads of 16 KiB). The bytes read, `None` after the peer's end of
    /// file, or the read error that ended it: no more can come after
    /// either.
    pub(crate) fn discard_arrived(&mut self) -> io::Result<Option<usize>> {
        let Ok(raw) = self.begin_no_wait() else {
            return Ok(None);
        };
        let mut chunk = [0u8; 16 * 1024];
        let (mut read, mut end) = (0, Ok(true));
        for _ in 0..64 {
            match raw.read(&mut chunk) {
                Ok(0) => {
                    end = Ok(false);
                    break;
                }
                Ok(n) => read += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    break;
                }
                Err(e) => {
                    end = Err(e);
                    break;
                }
            }
        }
        self.end_no_wait();
        end.map(|open| open.then_some(read))
    }

    /// Wait up to `wait` for room in the send buffer or, with `arrivals`,
    /// for something to read (data, the peer's end or an error), and say
    /// whether there is something to read. A socket whose peer has ended
    /// reads as ready for ever, so a caller that has read the end passes
    /// `arrivals` false.
    #[cfg(feature = "tls")]
    pub(crate) fn wait_for_room(&self, wait: Duration, arrivals: bool) -> io::Result<bool> {
        let asked = if arrivals { ROOM | ARRIVED } else { ROOM };
        let seen = poll_socket(&self.sock, asked, wait)?;
        if seen & ROOM == 0 && seen != 0 && !arrivals {
            // Only a hang-up or an error, reported at once on every wait
            // (Windows, after the peer's end).
            std::thread::sleep(wait.min(HUNG_UP_STEP));
        }
        Ok(arrivals && seen & !ROOM != 0)
    }

    /// One call on the socket. On Windows it is retried while `WSAPoll`
    /// reports the socket ready for it, for at most one tick (or the wait
    /// [`Self::set_wait`] set); elsewhere it is the blocking call itself.
    fn call<T>(
        &self,
        write: bool,
        mut op: impl FnMut(&TcpStream) -> io::Result<T>,
    ) -> io::Result<T> {
        #[cfg(windows)]
        {
            within_tick(
                self.wait,
                Instant::now,
                || op(&self.sock),
                |left| wait_ready(&self.sock, write, left),
                std::thread::sleep,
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

/// What a wait for the socket saw.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Readiness {
    /// Ready for the call, or an error on the socket that the call returns.
    Ready,
    /// The time given ran out.
    TimedOut,
    /// Only the peer's hang-up: after a half-close it is reported at once on
    /// every wait, whether the call can go or not.
    HungUp,
}

/// How long a call waits between tries once the socket reports only a
/// hang-up.
#[cfg(any(windows, test, feature = "tls"))]
const HUNG_UP_STEP: Duration = Duration::from_millis(5);

/// One non-blocking `op`, retried while the socket reports ready, for at
/// most `tick`: `wait(left)` blocks until the socket is ready or `left` has
/// passed. After a wait that saw only a hang-up, `op` is retried every
/// [`HUNG_UP_STEP`] (`pause`) instead, for the rest of the tick. Running out
/// the tick is [`tick_expired`]: `op` took nothing.
#[cfg(any(windows, test))]
fn within_tick<T>(
    tick: Duration,
    now: impl Fn() -> Instant,
    mut op: impl FnMut() -> io::Result<T>,
    mut wait: impl FnMut(Duration) -> io::Result<Readiness>,
    mut pause: impl FnMut(Duration),
) -> io::Result<T> {
    let deadline = now() + tick;
    let mut hung_up = false;
    loop {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            other => return other,
        }
        let left = deadline.saturating_duration_since(now());
        if left.is_zero() {
            return Err(tick_expired());
        }
        if hung_up {
            pause(left.min(HUNG_UP_STEP));
            continue;
        }
        match wait(left)? {
            Readiness::Ready => {}
            Readiness::TimedOut => return Err(tick_expired()),
            Readiness::HungUp => hung_up = true,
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
/// writable. An error on the socket reports ready, so the retried call
/// returns the socket's own error; a hang-up with neither reports
/// [`Readiness::HungUp`].
#[cfg(windows)]
fn wait_ready(sock: &TcpStream, write: bool, left: Duration) -> io::Result<Readiness> {
    use windows_sys::Win32::Networking::WinSock::{POLLERR, POLLHUP, POLLNVAL};
    let want = if write { ROOM } else { ARRIVED };
    let seen = poll_socket(sock, want, left)?;
    Ok(if seen == 0 {
        Readiness::TimedOut
    } else if seen & (want | POLLERR | POLLNVAL) == 0 && seen & POLLHUP != 0 {
        Readiness::HungUp
    } else {
        Readiness::Ready
    })
}

/// One poll of `sock` for `events`, for up to `left`: what it reported, 0
/// when the time ran out (or a signal ended the wait).
#[cfg(any(windows, feature = "tls"))]
fn poll_socket(sock: &TcpStream, events: i16, left: Duration) -> io::Result<i16> {
    // Round up: a remainder under a millisecond still waits.
    let ms = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{
            SOCKET_ERROR, WSAGetLastError, WSAPOLLFD, WSAPoll,
        };
        let mut fd = WSAPOLLFD {
            fd: sock.as_raw_socket() as usize,
            events,
            revents: 0,
        };
        // SAFETY: one valid WSAPOLLFD, alive for the call.
        let r = unsafe { WSAPoll(&mut fd, 1, ms) };
        if r == SOCKET_ERROR {
            // SAFETY: no preconditions.
            return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
        }
        Ok(if r == 0 { 0 } else { fd.revents })
    }
    #[cfg(not(windows))]
    {
        use std::os::fd::AsRawFd;
        let mut fd = libc::pollfd {
            fd: sock.as_raw_fd(),
            events,
            revents: 0,
        };
        // SAFETY: one valid pollfd, alive for the call.
        let r = unsafe { libc::poll(&mut fd, 1, ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted {
                Ok(0)
            } else {
                Err(e)
            };
        }
        Ok(if r == 0 { 0 } else { fd.revents })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const TICK: Duration = Duration::from_millis(100);

    fn would_block<T>() -> io::Result<T> {
        Err(io::ErrorKind::WouldBlock.into())
    }

    fn no_pause(_: Duration) {
        panic!("paused without a hang-up");
    }

    #[test]
    fn a_ready_call_does_not_wait() {
        let r = within_tick(
            TICK,
            Instant::now,
            || Ok(5),
            |_| panic!("no wait"),
            no_pause,
        );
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
            |_| Ok(Readiness::Ready),
            no_pause,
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
                Ok(Readiness::TimedOut)
            },
            no_pause,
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
                Ok(Readiness::Ready)
            },
            no_pause,
        );
        assert_eq!(r.unwrap_err().kind(), tick_expired().kind());
        let ms = Duration::from_millis;
        assert_eq!(*lefts.borrow(), [ms(100), ms(70), ms(40), ms(10)]);
        assert_eq!(clock.get() - t0, ms(120));
    }

    #[test]
    fn a_failed_wait_and_a_failed_call_pass_through() {
        let r: io::Result<usize> = within_tick(
            TICK,
            Instant::now,
            would_block,
            |_| Err(io::ErrorKind::InvalidInput.into()),
            no_pause,
        );
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let r: io::Result<usize> = within_tick(
            TICK,
            Instant::now,
            || Err(io::ErrorKind::ConnectionReset.into()),
            |_| panic!("no wait"),
            no_pause,
        );
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
    }

    /// A wait that sees only a hang-up is not asked again in that tick: the
    /// call is retried every step until the deadline taken at the start.
    #[test]
    fn a_hang_up_retries_the_call_in_steps_to_the_deadline() {
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let calls = Cell::new(0);
        let waits = Cell::new(0);
        let pauses = std::cell::RefCell::new(Vec::new());
        let r: io::Result<usize> = within_tick(
            TICK,
            || clock.get(),
            || {
                calls.set(calls.get() + 1);
                assert!(calls.get() <= 30, "retried without a pause");
                would_block()
            },
            |_| {
                waits.set(waits.get() + 1);
                assert_eq!(waits.get(), 1, "waited again after a hang-up");
                clock.set(clock.get() + Duration::from_millis(1));
                Ok(Readiness::HungUp)
            },
            |d| {
                pauses.borrow_mut().push(d);
                assert!(pauses.borrow().len() <= 20, "paused past the deadline");
                clock.set(clock.get() + d);
            },
        );
        assert_eq!(r.unwrap_err().kind(), tick_expired().kind());
        let pauses = pauses.into_inner();
        assert_eq!(pauses.len(), 20);
        assert!(pauses[..19].iter().all(|&d| d == HUNG_UP_STEP));
        assert_eq!(pauses[19], Duration::from_millis(4));
        assert_eq!(calls.get(), 22);
        assert_eq!(clock.get() - t0, TICK);
    }

    /// A signal ends the wait as if its time had run out, not as an error
    /// (`poll` is not restarted after a handler, `SA_RESTART` or not).
    #[cfg(all(unix, feature = "tls"))]
    #[test]
    fn a_signal_does_not_fail_the_wait_for_room_loopback() {
        use std::sync::atomic::{AtomicBool, Ordering};

        extern "C" fn nothing(_: libc::c_int) {}

        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let near = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let _far = l.accept().unwrap();
        let sock = PollStream::new(near).unwrap();
        // A full send buffer: the wait has nothing to report.
        let raw = sock.get_ref();
        raw.set_nonblocking(true).unwrap();
        while (&*raw).write(&[0u8; 64 * 1024]).is_ok() {}

        // SAFETY: a zeroed `sigaction` is a valid value; the handler does
        // nothing, so it is safe in any thread; the old one is put back.
        let old = unsafe {
            let mut new: libc::sigaction = std::mem::zeroed();
            new.sa_sigaction = nothing as extern "C" fn(libc::c_int) as libc::sighandler_t;
            let mut old: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(libc::SIGUSR2, &new, &mut old), 0);
            old
        };
        // SAFETY: no preconditions.
        let waiting = unsafe { libc::pthread_self() } as usize;
        let done = AtomicBool::new(false);
        let (seen, took) = std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(5));
                    // SAFETY: the waiting thread outlives this scope.
                    unsafe { libc::pthread_kill(waiting as libc::pthread_t, libc::SIGUSR2) };
                }
            });
            let t0 = Instant::now();
            let seen = sock.wait_for_room(Duration::from_secs(10), true);
            let took = t0.elapsed();
            done.store(true, Ordering::Release);
            (seen, took)
        });
        // SAFETY: `old` is what the first call returned.
        unsafe { libc::sigaction(libc::SIGUSR2, &old, std::ptr::null_mut()) };
        assert!(matches!(seen, Ok(false)), "{seen:?}");
        assert!(
            took < Duration::from_secs(5),
            "no signal ended the wait: {took:?}"
        );
    }

    /// After a hang-up, a call that goes (the peer took some bytes) returns
    /// its count.
    #[test]
    fn a_call_that_goes_after_a_hang_up_returns_its_count() {
        let calls = Cell::new(0);
        let r = within_tick(
            TICK,
            Instant::now,
            || {
                calls.set(calls.get() + 1);
                if calls.get() < 4 {
                    would_block()
                } else {
                    Ok(9)
                }
            },
            |_| Ok(Readiness::HungUp),
            |_| {},
        );
        assert_eq!(r.unwrap(), 9);
        assert_eq!(calls.get(), 4);
    }

    /// A discard without a wait tells apart nothing yet, the peer's end of
    /// file and a reset, and hands back the reset's error.
    #[test]
    fn a_discard_tells_a_reset_from_the_end_of_file_loopback() {
        let pair = || {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let near = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let (far, _) = l.accept().unwrap();
            (PollStream::new(near).unwrap(), far)
        };
        // What a discard finds once the peer's end has arrived.
        let found = |near: &mut PollStream| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match near.discard_arrived() {
                    Ok(Some(_)) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    other => return other,
                }
            }
        };

        let (mut near, far) = pair();
        let open = near.discard_arrived();
        assert!(matches!(open, Ok(Some(0))), "{open:?}");
        drop(far);
        let ended = found(&mut near);
        assert!(matches!(ended, Ok(None)), "{ended:?}");

        let (mut near, far) = pair();
        socket2::SockRef::from(&far)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(far);
        let e = found(&mut near).expect_err("the reset");
        assert_eq!(e.kind(), io::ErrorKind::ConnectionReset, "{e}");
    }
}

/// On a real socket, `WSAPoll` waits out the tick: a write to a peer that
/// reads nothing and a read from a silent peer each make a few calls in a
/// whole tick (a wait that returned at once would show as many calls, or as
/// a tick that ends early); after the peer's half-close, which `WSAPoll`
/// reports at once on every wait, the write is retried once a step; a reset
/// ends the tick at once with its error.
#[cfg(all(test, windows))]
mod on_a_socket {
    use super::*;
    use std::cell::Cell;
    use std::net::TcpListener;

    const WSAETIMEDOUT: i32 = windows_sys::Win32::Networking::WinSock::WSAETIMEDOUT;
    const ENOUGH: Duration = Duration::from_millis(80);

    struct Row {
        result: io::Result<usize>,
        calls: u32,
        took: Duration,
    }

    impl Row {
        fn show(&self, what: &str) {
            eprintln!(
                "{what}: {:?} after {} calls in {:?}",
                self.result, self.calls, self.took
            );
        }

        fn is_tick(&self) -> bool {
            matches!(&self.result, Err(e) if e.raw_os_error() == Some(WSAETIMEDOUT))
        }
    }

    /// A connected pair whose accepted end advertises a 4 KiB window.
    fn pair() -> (PollStream, TcpStream) {
        use socket2::{Domain, Socket, Type};
        let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        s.set_recv_buffer_size(4096).unwrap();
        let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        s.bind(&addr.into()).unwrap();
        s.listen(1).unwrap();
        let listener: TcpListener = s.into();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        (PollStream::new(client).unwrap(), peer)
    }

    /// One tick of `op`, its calls counted.
    fn tick(
        s: &PollStream,
        write: bool,
        mut op: impl FnMut(&TcpStream) -> io::Result<usize>,
    ) -> Row {
        let calls = Cell::new(0);
        let started = Instant::now();
        let result = within_tick(
            CANCEL_POLL_INTERVAL,
            Instant::now,
            || {
                calls.set(calls.get() + 1);
                op(&s.sock)
            },
            |left| wait_ready(&s.sock, write, left),
            std::thread::sleep,
        );
        Row {
            result,
            calls: calls.get(),
            took: started.elapsed(),
        }
    }

    fn send_tick(s: &PollStream, len: usize) -> Row {
        let buf = vec![0u8; len];
        tick(s, true, |mut sock| sock.write(&buf))
    }

    /// Write until a write runs out its tick, then one more tick: the row.
    /// Filled again if the stack took more in between.
    fn refused_send(s: &PollStream) -> Row {
        let started = Instant::now();
        loop {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the send buffer never filled"
            );
            let fill = send_tick(s, 64 * 1024);
            match &fill.result {
                Ok(_) => continue,
                Err(_) if fill.is_tick() => {}
                Err(e) => panic!("filling: {e:?}"),
            }
            let row = send_tick(s, 1316);
            if row.result.is_err() {
                return row;
            }
        }
    }

    #[test]
    fn a_tick_that_runs_out_makes_few_calls() {
        let (s, peer) = pair();
        let reads_nothing = refused_send(&s);
        reads_nothing.show("a peer that reads nothing");

        peer.shutdown(Shutdown::Write).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let half_closed = refused_send(&s);
        half_closed.show("a peer that half-closed and reads nothing");

        socket2::SockRef::from(&peer)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(peer);
        std::thread::sleep(Duration::from_millis(50));
        let reset = send_tick(&s, 1316);
        reset.show("a peer that reset");

        let (r, _silent) = pair();
        let mut buf = [0u8; 1024];
        let silent = tick(&r, false, |mut sock| sock.read(&mut buf));
        silent.show("a read from a silent peer");

        let stepped = (CANCEL_POLL_INTERVAL.as_millis() / HUNG_UP_STEP.as_millis()) as u32 + 5;
        for (what, row, most) in [
            ("reads nothing", &reads_nothing, 3),
            ("half-closed", &half_closed, stepped),
            ("silent read", &silent, 3),
        ] {
            assert!(row.is_tick(), "{what}: {:?}", row.result);
            assert!(
                row.took >= ENOUGH,
                "{what}: the tick ended after {:?}",
                row.took
            );
            assert!(row.calls <= most, "{what}: {} calls in one tick", row.calls);
        }
        let kind = reset.result.as_ref().map_err(io::Error::kind);
        assert!(
            matches!(
                kind,
                Err(io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted)
            ),
            "reset: {:?}",
            reset.result
        );
        assert!(reset.calls <= 2, "reset: {} calls", reset.calls);
        assert!(reset.took < ENOUGH, "reset: took {:?}", reset.took);
    }
}
