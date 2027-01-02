//! The ordinary close of a sender: write out what TLS still holds, shut the
//! write side, read on and discard until the peer's end, a bound, the
//! caller's cancel, or a cap (see `Transport::close` for `TcpTransport`).

use std::fmt;
use std::io::{self, Read};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

use tst_core::cancel::CANCEL_POLL_INTERVAL;

use crate::poll_stream::{PollStream, WaitRefused};
use crate::transport::InnerStream;

/// The shortest bound of an ordinary close: the RTSP server's linger.
const CLOSE_BOUND_FLOOR: Duration = Duration::from_millis(250);

/// The longest bound, whatever the round trip reads: the house's other
/// "the peer took nothing" bound (the RTSP client's write stall). Also the
/// longest an ordinary close waits in all, however often its peer takes
/// bytes.
const CLOSE_BOUND_CAP: Duration = Duration::from_secs(5);

/// When an ordinary close gives up: its bound after it began or after the
/// last bytes the kernel took from its write-out, whichever is later, and
/// never later than [`CLOSE_BOUND_CAP`] after it began. A receiver that is
/// still reading keeps the write-out going; one that takes nothing ends it
/// at the bound, and the read-on after it waits at most the bound from the
/// write-out's last progress.
pub(crate) struct CloseDeadline {
    at: Instant,
    bound: Duration,
    began: Instant,
    capped: bool,
}

impl CloseDeadline {
    fn new(bound: Duration) -> Self {
        Self::starting(Instant::now(), bound)
    }

    fn starting(now: Instant, bound: Duration) -> Self {
        Self {
            at: now + bound,
            bound,
            began: now,
            capped: false,
        }
    }

    /// The instant the close gives up at, as things stand.
    pub(crate) fn at(&self) -> Instant {
        self.at
    }

    /// The kernel took bytes of the write-out: the bound counts from now.
    #[cfg(feature = "tls")]
    pub(crate) fn progressed(&mut self) {
        self.progressed_at(Instant::now());
    }

    #[cfg_attr(not(feature = "tls"), allow(dead_code))]
    fn progressed_at(&mut self, now: Instant) {
        let idle = now + self.bound;
        let cap = self.began + CLOSE_BOUND_CAP;
        self.capped = idle > cap;
        self.at = idle.min(cap);
    }

    /// Whether [`CLOSE_BOUND_CAP`] ends the close, not its bound after the
    /// last progress.
    #[cfg_attr(not(feature = "tls"), allow(dead_code))]
    fn capped(&self) -> bool {
        self.capped
    }
}

/// The most an ordinary close discards of what its peer sends, in each of
/// its two stages: a `tcps://` write-out then stops waking for the peer's
/// bytes and reads once a step, and the read-on after it ends. A receiver
/// that writes up to this much in large pieces before it reads still gets
/// the whole stream; one that sends more, or in small pieces, can lose the
/// end of it, which the close reports.
/// Large enough for a receiver that answers with a few MiB first, small
/// enough to take a few milliseconds to read. Each stage counts from zero,
/// and a small read as more than it was ([`READ_ON_LEAST`] here).
pub(crate) const CLOSE_DISCARD_CAP: usize = 16 * 1024 * 1024;

/// The least one read of the read-on counts against [`CLOSE_DISCARD_CAP`],
/// so the read-on ends after 16 384 reads: a peer that writes single bytes
/// would otherwise keep the thread busy until the deadline. No larger,
/// because the count ends the read-on, and with it the stream of a peer
/// that writes first: 16 384 single TS packets are 3 MB.
const READ_ON_LEAST: usize = 1024;

/// How long an ordinary close waits for a peer that takes nothing: twice
/// the connection's smoothed round trip, at least [`CLOSE_BOUND_FLOOR`], at
/// most [`CLOSE_BOUND_CAP`]; the floor when the system gives no round trip.
/// [`CloseDeadline`] says what it counts from.
///
/// A TLS 1.3 receiver's session tickets reach the sender about one round
/// trip after the handshake, behind its data on a shared path, so a bound
/// shorter than that resets a short push to a remote receiver.
pub(crate) fn close_bound(rtt: Option<Duration>) -> Duration {
    rtt.map_or(CLOSE_BOUND_FLOOR, |r| {
        r.saturating_mul(2)
            .clamp(CLOSE_BOUND_FLOOR, CLOSE_BOUND_CAP)
    })
}

/// The kernel's smoothed round trip of a connected socket, where the system
/// gives one: Linux `TCP_INFO` (`tcpi_rtt`, microseconds), macOS
/// and the other Apple systems `TCP_CONNECTION_INFO` (`tcpi_srtt`,
/// milliseconds: XNU's `tcp_connection_fill_info` sets it to
/// `t_srtt >> TCP_RTT_SHIFT` in `bsd/netinet/tcp_usrreq.c`, and
/// `bsd/netinet/tcp_var.h` keeps `t_srtt` in `tcp_now` ticks of 1 ms
/// (`TCP_RETRANSHZ` 1000) scaled by `TCP_RTT_SHIFT` 5), Windows
/// `SIO_TCP_INFO` (`TCP_INFO_v0.RttUs`, microseconds; Windows 10 1703 and
/// later). `None` where the read fails or the system has none; also on
/// Android, for which `libc` defines no `tcp_info`.
pub(crate) fn smoothed_rtt(sock: &TcpStream) -> Option<Duration> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: an all-zero `tcp_info` is a valid value of the plain C
        // struct.
        let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
        // SAFETY: an open socket for the call; `info` is a writable buffer
        // of `len` bytes and `len` a valid in/out length.
        let rc = unsafe {
            libc::getsockopt(
                sock.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                (&raw mut info).cast(),
                &mut len,
            )
        };
        (rc == 0).then(|| Duration::from_micros(u64::from(info.tcpi_rtt)))
    }
    #[cfg(target_vendor = "apple")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: an all-zero `tcp_connection_info` is a valid value of the
        // plain C struct.
        let mut info: libc::tcp_connection_info = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::tcp_connection_info>() as libc::socklen_t;
        // SAFETY: an open socket for the call; `info` is a writable buffer
        // of `len` bytes and `len` a valid in/out length.
        let rc = unsafe {
            libc::getsockopt(
                sock.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_CONNECTION_INFO,
                (&raw mut info).cast(),
                &mut len,
            )
        };
        (rc == 0).then(|| Duration::from_millis(u64::from(info.tcpi_srtt)))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{SIO_TCP_INFO, TCP_INFO_v0, WSAIoctl};
        // Version 0 of the structure.
        let version: u32 = 0;
        let mut info = TCP_INFO_v0::default();
        let mut returned: u32 = 0;
        // SAFETY: an open socket for the call; the input is one u32 and the
        // output a writable `TCP_INFO_v0`, each with its size; no overlapped
        // I/O, so the call completes before it returns.
        let rc = unsafe {
            WSAIoctl(
                sock.as_raw_socket() as usize,
                SIO_TCP_INFO,
                (&raw const version).cast(),
                std::mem::size_of::<u32>() as u32,
                (&raw mut info).cast(),
                std::mem::size_of::<TCP_INFO_v0>() as u32,
                &mut returned,
                std::ptr::null_mut(),
                None,
            )
        };
        (rc == 0).then(|| Duration::from_micros(u64::from(info.RttUs)))
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple", windows)))]
    {
        let _ = sock;
        None
    }
}

#[cfg(all(test, feature = "tls"))]
thread_local! {
    static NO_COUNT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Make this thread's closes read no count of unsent bytes, as on a system
/// that gives none.
#[cfg(all(test, feature = "tls"))]
pub(crate) fn no_count_for_test() {
    NO_COUNT.set(true);
}

/// The kernel's count of bytes written to `sock` and not yet sent, where
/// the system gives one (Linux and Android).
fn unsent(sock: &TcpStream) -> Option<usize> {
    #[cfg(all(test, feature = "tls"))]
    if NO_COUNT.get() {
        return None;
    }
    #[cfg(unix)]
    {
        tst_core::net::unsent_bytes(std::os::fd::AsFd::as_fd(sock))
    }
    #[cfg(windows)]
    {
        tst_core::net::unsent_bytes(std::os::windows::io::AsSocket::as_socket(sock))
    }
}

/// What an ordinary close knows it could not deliver.
#[derive(Debug)]
pub(crate) struct Undelivered {
    /// How many bytes, when the system can count them.
    bytes: Option<usize>,
    /// What the bytes are.
    what: &'static str,
    why: String,
    pub(crate) errno_code: Option<i32>,
}

/// What the read-on's report counts: the kernel's unsent bytes. Bytes the
/// receiver acknowledged and did not read are lost to its reset too, and
/// are not among them.
const UNSENT: &str = "bytes the sender had not yet sent";

impl fmt::Display for Undelivered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.bytes {
            Some(n) => write!(f, "{n} {} were lost: {}", self.what, self.why),
            // No count: the last send met a full send buffer, or the close
            // began with TLS records still to write, which is all that is
            // known.
            None => write!(f, "{} may have been lost: {}", self.what, self.why),
        }
    }
}

/// The ordinary close of `inner` within its [`CloseDeadline`]: over
/// `tcps://` the records rustls holds and the `close_notify` are written
/// while the send buffer takes them; then the write side is shut and, when
/// nothing was left unwritten, the socket is read and discarded until the
/// peer's end of file, the deadline, `stop()`, [`CLOSE_DISCARD_CAP`] or an
/// error. With records left unwritten, only what has already arrived is
/// read. The descriptor itself stays open (it closes with the transport);
/// the kernel keeps sending what it holds.
///
/// `stalled` stands in for the kernel's count of unsent bytes where the
/// system gives none: the last send met a full send buffer, or left TLS
/// records that were still held when the close began.
pub(crate) fn close_in_order(
    inner: &mut InnerStream,
    bound: Duration,
    stop: &dyn Fn() -> bool,
    stalled: bool,
) -> Option<Undelivered> {
    #[cfg_attr(not(feature = "tls"), allow(unused_mut))]
    let mut deadline = CloseDeadline::new(bound);
    let sock = match inner {
        InnerStream::Plain(s) => s,
        #[cfg(feature = "tls")]
        InnerStream::Tls(t) => {
            let (left, err) = t.write_out(&mut deadline, stop);
            if left > 0 {
                // Left unread, what has arrived would make the descriptor's
                // close a reset. The loss is reported below either way.
                let _ = t.sock_mut().discard_arrived();
                let _ = t.sock_mut().shutdown(Shutdown::Write);
                let (why, errno_code) = match err {
                    Some(e) => (format!("write error: {e}"), e.raw_os_error()),
                    None if stop() => ("a cancel ended the close".to_string(), None),
                    None if deadline.capped() => (
                        format!(
                            "the close's limit of {} s ran out; the receiver reads a \
                             truncated stream",
                            CLOSE_BOUND_CAP.as_secs()
                        ),
                        None,
                    ),
                    None => (
                        format!(
                            "the receiver took none of them for {} ms; it reads a \
                             truncated stream",
                            bound.as_millis()
                        ),
                        None,
                    ),
                };
                return Some(Undelivered {
                    bytes: Some(left),
                    what: "bytes of TLS records",
                    why,
                    errno_code,
                });
            }
            t.sock_mut()
        }
        InnerStream::Closed => return None,
    };
    let _ = sock.shutdown(Shutdown::Write);
    read_on(sock, deadline.at(), stop, stalled)
}

/// The calls the read-on makes on its socket.
trait ReadOnSocket {
    /// How long the next read may wait.
    fn set_wait(&mut self, wait: Duration) -> Result<(), WaitRefused>;
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    /// One read without a wait.
    fn read_now(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    /// Read and discard what has arrived, without waiting: the read error
    /// that ended it, if one did.
    fn discard_arrived(&mut self) -> io::Result<()>;
    /// The kernel's count of unsent bytes, where the system gives one.
    fn unsent(&self) -> Option<usize>;
}

impl ReadOnSocket for PollStream {
    fn set_wait(&mut self, wait: Duration) -> Result<(), WaitRefused> {
        PollStream::set_wait(self, wait)
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Read::read(self, buf)
    }

    fn read_now(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        PollStream::read_now(self, buf)
    }

    fn discard_arrived(&mut self) -> io::Result<()> {
        PollStream::discard_arrived(self).map(|_| ())
    }

    fn unsent(&self) -> Option<usize> {
        unsent(self.get_ref())
    }
}

/// Why the read-on ended on `e`.
fn read_error(e: &io::Error) -> String {
    if e.kind() == io::ErrorKind::ConnectionReset {
        format!("the receiver reset the connection ({e})")
    } else {
        format!("read error: {e}")
    }
}

/// Read and discard until the peer's end of file, `deadline`, `stop()`,
/// [`CLOSE_DISCARD_CAP`] or an error. A read error or the cap loses what
/// the kernel has not sent (the peer reset the connection, or this end
/// closes with unread data, which resets it), so either reports it when
/// there was any. A refused wait that carries the socket's pending error
/// stands for the read it was set for, failed with that error (macOS
/// refuses a socket option on a reset connection). A refusal with no error
/// pending (macOS refuses every option once both directions have ended,
/// in order too) is followed by one read without a wait, and that read
/// decides: the end of file, data (read on), an error, or nothing yet,
/// which ends the read-on as the bound does. A stop and the bound still
/// read what has already arrived, without waiting, so the descriptor's
/// close that follows does not reset the connection over it; a read error
/// met there is reported as one a waiting read met.
fn read_on(
    sock: &mut impl ReadOnSocket,
    deadline: Instant,
    stop: &dyn Fn() -> bool,
    stalled: bool,
) -> Option<Undelivered> {
    let lost = |count: Option<usize>, why: String, errno_code: Option<i32>| {
        let bytes = match count {
            Some(0) => return None,
            Some(n) => Some(n),
            None if stalled => None,
            None => return None,
        };
        Some(Undelivered {
            bytes,
            what: UNSENT,
            why,
            errno_code,
        })
    };
    let mut discarded = 0usize;
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if stop() || left.is_zero() {
            return match sock.discard_arrived() {
                Ok(()) => None,
                Err(e) => lost(sock.unsent(), read_error(&e), e.raw_os_error()),
            };
        }
        if discarded >= CLOSE_DISCARD_CAP {
            return lost(
                sock.unsent(),
                format!(
                    "the receiver kept sending after the close began, past the close's limit \
                     of {} MiB or {} reads",
                    CLOSE_DISCARD_CAP >> 20,
                    CLOSE_DISCARD_CAP / READ_ON_LEAST
                ),
                None,
            );
        }
        let (read, waited) = match sock.set_wait(left.min(CANCEL_POLL_INTERVAL)) {
            Ok(()) => (sock.read(&mut chunk), true),
            Err(WaitRefused::Pending(e)) => {
                return lost(sock.unsent(), read_error(&e), e.raw_os_error());
            }
            Err(WaitRefused::Alone) => (sock.read_now(&mut chunk), false),
        };
        match read {
            Ok(0) => return None,
            Ok(n) => discarded += n.max(READ_ON_LEAST),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                // After a read without a wait: nothing has arrived, and no
                // wait can be set to wait for more.
                if !waited {
                    return None;
                }
            }
            // The kernel's count (sequence numbers) outlives the reset
            // that emptied its queue.
            Err(e) => return lost(sock.unsent(), read_error(&e), e.raw_os_error()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A socket for the read-on that answers from a script: each wait is
    /// refused with `refuse_wait()` when it is set, each read (with or
    /// without a wait, or of a discard) takes the next answer (`WouldBlock`
    /// once they run out), and the kernel's count reads `before` until a
    /// read or a wait has failed, `after` then.
    struct Scripted {
        refuse_wait: Option<fn() -> WaitRefused>,
        reads: VecDeque<io::Result<usize>>,
        before: Option<usize>,
        after: Option<usize>,
        failed: bool,
        reads_with_a_wait: usize,
        reads_without_a_wait: usize,
    }

    impl Scripted {
        fn new(before: Option<usize>, after: Option<usize>) -> Self {
            Self {
                refuse_wait: None,
                reads: VecDeque::new(),
                before,
                after,
                failed: false,
                reads_with_a_wait: 0,
                reads_without_a_wait: 0,
            }
        }

        fn next_read(&mut self) -> io::Result<usize> {
            let r = self
                .reads
                .pop_front()
                .unwrap_or_else(|| Err(io::ErrorKind::WouldBlock.into()));
            if r.as_ref()
                .is_err_and(|e| e.kind() != io::ErrorKind::WouldBlock)
            {
                self.failed = true;
            }
            r
        }
    }

    impl ReadOnSocket for Scripted {
        fn set_wait(&mut self, _: Duration) -> Result<(), WaitRefused> {
            match self.refuse_wait {
                Some(refusal) => {
                    self.failed = true;
                    Err(refusal())
                }
                None => Ok(()),
            }
        }

        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.reads_with_a_wait += 1;
            self.next_read()
        }

        fn read_now(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.reads_without_a_wait += 1;
            self.next_read()
        }

        fn discard_arrived(&mut self) -> io::Result<()> {
            loop {
                match self.next_read() {
                    Ok(0) => return Ok(()),
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) => return Err(e),
                }
            }
        }

        fn unsent(&self) -> Option<usize> {
            if self.failed { self.after } else { self.before }
        }
    }

    fn read_on_for(sock: &mut Scripted, stalled: bool) -> Option<Undelivered> {
        read_on(
            sock,
            Instant::now() + Duration::from_secs(5),
            &|| false,
            stalled,
        )
    }

    fn reset_pending() -> WaitRefused {
        WaitRefused::Pending(io::ErrorKind::ConnectionReset.into())
    }

    /// What macOS answers once both directions have ended: `EINVAL`, no
    /// error pending.
    fn refused_alone() -> WaitRefused {
        WaitRefused::Alone
    }

    /// A refused wait that carries the socket's pending error stands for
    /// the read it was set for: the reset it reports (macOS refuses a
    /// socket option on a reset connection) loses what the kernel had not
    /// sent, and nothing when it had sent all; without a count, the last
    /// send's full buffer decides.
    #[test]
    fn a_refused_wait_with_an_error_pending_is_reported_as_that_error() {
        let reset = io::Error::from(io::ErrorKind::ConnectionReset);
        let mut sock = Scripted::new(Some(5), Some(5));
        sock.refuse_wait = Some(reset_pending);
        let lost = read_on_for(&mut sock, false).expect("the reset is reported");
        assert_eq!(
            lost.to_string(),
            format!(
                "5 bytes the sender had not yet sent were lost: the receiver reset the \
                 connection ({reset})"
            )
        );
        let mut sock = Scripted::new(Some(0), Some(0));
        sock.refuse_wait = Some(reset_pending);
        assert!(read_on_for(&mut sock, false).is_none());
        let mut sock = Scripted::new(None, None);
        sock.refuse_wait = Some(reset_pending);
        assert!(read_on_for(&mut sock, false).is_none());
        let mut sock = Scripted::new(None, None);
        sock.refuse_wait = Some(reset_pending);
        let lost = read_on_for(&mut sock, true).expect("reported after a stalled send");
        assert_eq!(
            lost.to_string(),
            format!(
                "bytes the sender had not yet sent may have been lost: the receiver reset \
                 the connection ({reset})"
            )
        );
        assert_eq!(sock.reads_without_a_wait, 0);
    }

    /// The receiver's end of file after the last send met a full buffer:
    /// macOS refuses the wait with no error pending, and the read without
    /// a wait finds the end, so nothing is reported.
    #[test]
    fn an_in_order_end_after_a_stalled_send_is_not_a_loss() {
        let mut sock = Scripted::new(None, None);
        sock.refuse_wait = Some(refused_alone);
        sock.reads.push_back(Ok(0));
        let lost = read_on_for(&mut sock, true);
        assert!(lost.is_none(), "reported {}", lost.unwrap());
        assert_eq!(sock.reads_without_a_wait, 1);
    }

    /// A refused wait with no error pending is followed by one read without
    /// a wait, and that read decides: data is discarded and the read-on
    /// goes on, a read error is reported as the loss, and nothing yet ends
    /// the read-on without a report.
    #[test]
    fn a_refused_wait_with_no_error_pending_reads_once_without_waiting() {
        let mut sock = Scripted::new(None, None);
        sock.refuse_wait = Some(refused_alone);
        sock.reads.push_back(Ok(100));
        sock.reads.push_back(Ok(0));
        assert!(read_on_for(&mut sock, true).is_none());
        assert_eq!(
            sock.reads_without_a_wait, 2,
            "it did not read on after data"
        );

        let mut sock = Scripted::new(Some(5), Some(4));
        sock.refuse_wait = Some(refused_alone);
        sock.reads
            .push_back(Err(io::ErrorKind::ConnectionReset.into()));
        let lost = read_on_for(&mut sock, false).expect("the read's reset is reported");
        assert!(
            lost.to_string()
                .starts_with("4 bytes the sender had not yet sent were lost: the receiver reset"),
            "{lost}"
        );

        let mut sock = Scripted::new(None, None);
        sock.refuse_wait = Some(refused_alone);
        assert!(read_on_for(&mut sock, true).is_none());
        assert_eq!(sock.reads_without_a_wait, 1);
    }

    /// The kernel's count is read when the read fails, not before it: a
    /// receiver that took bytes during the read's wait and then reset
    /// leaves fewer unsent than the count before the read.
    #[test]
    fn the_count_is_read_at_the_read_error() {
        let mut sock = Scripted::new(Some(9), Some(7));
        sock.reads.push_back(Ok(100));
        sock.reads
            .push_back(Err(io::ErrorKind::ConnectionReset.into()));
        let lost = read_on_for(&mut sock, false).expect("the reset is reported");
        assert!(lost.to_string().starts_with("7 bytes "), "{lost}");
    }

    /// The read-on's two ends that do not wait for the peer: the caller's
    /// cancel, and the bound.
    fn early_ends() -> [(&'static str, bool, Instant); 2] {
        let now = Instant::now();
        [
            ("the caller's cancel", true, now + Duration::from_secs(5)),
            ("the bound", false, now),
        ]
    }

    /// At the caller's cancel and at its bound the read-on still reads what
    /// has arrived, without a wait, and makes no read that waits.
    #[test]
    fn a_cancel_and_the_bound_read_what_arrived_without_a_wait() {
        for (end, cancelled, deadline) in early_ends() {
            for ends_with in [None, Some(0)] {
                let mut sock = Scripted::new(Some(3), Some(3));
                sock.reads.extend([Ok(100), Ok(200)]);
                sock.reads.extend(ends_with.map(Ok));
                let lost = read_on(&mut sock, deadline, &|| cancelled, false);
                assert!(lost.is_none(), "{end}: reported {}", lost.unwrap());
                assert!(
                    sock.reads.is_empty(),
                    "{end}: what had arrived was not read"
                );
                assert_eq!(sock.reads_with_a_wait, 0, "{end}: a read waited");
            }
        }
    }

    /// A reset met while the read-on reads what has arrived, at the caller's
    /// cancel or at its bound, lost what the kernel had not sent: it is
    /// reported like one a waiting read met, by the count read after it.
    #[test]
    fn a_reset_met_reading_what_arrived_at_a_cancel_or_the_bound_is_reported() {
        let reset = io::Error::from(io::ErrorKind::ConnectionReset);
        let read = |deadline, cancelled, count, stalled| {
            let mut sock = Scripted::new(Some(9), count);
            sock.reads.push_back(Ok(100));
            sock.reads
                .push_back(Err(io::ErrorKind::ConnectionReset.into()));
            let lost = read_on(&mut sock, deadline, &|| cancelled, stalled);
            assert_eq!(sock.reads_with_a_wait, 0, "a read waited");
            lost.map(|l| l.to_string())
        };
        for (end, cancelled, deadline) in early_ends() {
            assert_eq!(
                read(deadline, cancelled, Some(7), false),
                Some(format!(
                    "7 bytes the sender had not yet sent were lost: the receiver reset the \
                     connection ({reset})"
                )),
                "{end}"
            );
            assert_eq!(read(deadline, cancelled, Some(0), true), None, "{end}");
            assert_eq!(read(deadline, cancelled, None, false), None, "{end}");
            assert_eq!(
                read(deadline, cancelled, None, true),
                Some(format!(
                    "bytes the sender had not yet sent may have been lost: the receiver \
                     reset the connection ({reset})"
                )),
                "{end}"
            );
        }
    }

    #[test]
    fn the_deadline_counts_the_bound_from_the_last_progress_up_to_5_s() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut d = CloseDeadline::starting(t0, ms(250));
        assert_eq!(d.at(), t0 + ms(250), "no progress: the bound");
        assert!(!d.capped());
        d.progressed_at(t0 + ms(100));
        assert_eq!(d.at(), t0 + ms(350), "the bound from the last progress");
        d.progressed_at(t0 + ms(4_900));
        assert_eq!(d.at(), t0 + ms(5_000), "never past 5 s in all");
        assert!(d.capped());
        let mut d = CloseDeadline::starting(t0, ms(5_000));
        assert_eq!(d.at(), t0 + ms(5_000));
        assert!(!d.capped(), "a bound of 5 s with no progress is the bound");
        d.progressed_at(t0 + ms(100));
        assert_eq!(d.at(), t0 + ms(5_000));
        assert!(
            d.capped(),
            "progress inside a bound of 5 s: the limit ends it"
        );
    }

    /// Large reads end the read-on at 16 MiB and small ones after 16 384
    /// reads, whichever comes first; both report what was not sent.
    #[test]
    fn the_read_on_ends_at_16_mib_or_16384_reads() {
        for (size, most) in [(16 * 1024, 1024), (188, 16_384), (1, 16_384)] {
            let mut sock = Scripted::new(Some(5), Some(5));
            sock.reads.extend((0..most + 10).map(|_| Ok(size)));
            let lost = read_on_for(&mut sock, false).expect("the limit is reported");
            assert_eq!(
                lost.to_string(),
                "5 bytes the sender had not yet sent were lost: the receiver kept sending \
                 after the close began, past the close's limit of 16 MiB or 16384 reads"
            );
            assert_eq!(sock.reads.len(), 10, "reads of {size} bytes left");

            // The receiver's end one read before the limit is in order.
            let mut sock = Scripted::new(Some(5), Some(5));
            sock.reads.extend((1..most).map(|_| Ok(size)));
            sock.reads.push_back(Ok(0));
            assert!(read_on_for(&mut sock, false).is_none());
        }
    }

    /// A plain connection: the sender's end, and the peer's.
    fn plain_pair() -> (InnerStream, TcpStream) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let near = TcpStream::connect(l.local_addr().unwrap()).expect("connect");
        let (far, _) = l.accept().expect("accept");
        far.set_nodelay(true).expect("TCP_NODELAY");
        let near = PollStream::new(near).expect("the sender's end");
        (InnerStream::Plain(near), far)
    }

    /// The longest bound a close can have, for rows the count must decide.
    const LONG: Duration = CLOSE_BOUND_CAP;

    /// A peer that writes single bytes without end ends the read-on by the
    /// number of reads, before a long bound.
    #[test]
    fn single_bytes_end_the_read_on_by_the_count_of_reads_loopback() {
        use std::io::Write;
        let (mut near, mut far) = plain_pair();
        let peer = std::thread::spawn(move || {
            let mut wrote = 0usize;
            while far.write_all(b"x").is_ok() {
                wrote += 1;
            }
            wrote
        });
        let InnerStream::Plain(sock) = &mut near else {
            unreachable!()
        };
        let mut sock = Counted { sock, reads: 0 };
        let t0 = Instant::now();
        let ended = read_on(&mut sock, t0 + LONG, &|| false, true);
        let (took, reads) = (t0.elapsed(), sock.reads);
        drop(near);
        let wrote = peer.join().expect("peer");
        let what = format!("{reads} reads in {took:?}, the peer wrote {wrote}");
        eprintln!("{what}: {:?}", ended.map(|l| l.to_string()));
        assert!(reads <= 16_384, "{what}");
        assert!(took < LONG, "{what}");
    }

    /// The sender's socket, counting the reads that found bytes.
    struct Counted<'a> {
        sock: &'a mut PollStream,
        reads: usize,
    }

    impl ReadOnSocket for Counted<'_> {
        fn set_wait(&mut self, wait: Duration) -> Result<(), WaitRefused> {
            self.sock.set_wait(wait)
        }

        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let r = Read::read(self.sock, buf);
            self.reads += usize::from(matches!(r, Ok(n) if n > 0));
            r
        }

        fn read_now(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.sock.read_now(buf)
        }

        fn discard_arrived(&mut self) -> io::Result<()> {
            self.sock.discard_arrived().map(|_| ())
        }

        fn unsent(&self) -> Option<usize> {
            unsent(self.sock.get_ref())
        }
    }

    /// The close of a sender that sent 1 MiB to a peer which writes
    /// `pieces` pieces of 188 bytes, one every `every`, before it reads:
    /// the peer reads the whole stream, and nothing is reported.
    fn a_peer_that_writes_ts_packets_first_gets_the_stream(pieces: usize, every: Duration) {
        use std::io::Write;
        const STREAM: usize = 1024 * 1024;
        let (mut near, mut far) = plain_pair();
        let InnerStream::Plain(sock) = &near else {
            unreachable!()
        };
        socket2::SockRef::from(sock.get_ref())
            .set_send_buffer_size(2 * STREAM)
            .expect("SO_SNDBUF");
        let (closing, close_began) = std::sync::mpsc::channel::<()>();
        let peer = std::thread::spawn(move || {
            close_began.recv().expect("the close began");
            let mut due = Instant::now();
            for i in 0..pieces {
                if let Err(e) = far.write_all(&[0x5A; 188]) {
                    return (i, 0, Err(e));
                }
                due += every;
                while Instant::now() < due {
                    std::hint::spin_loop();
                }
            }
            let mut got = Vec::new();
            let end = far.read_to_end(&mut got).map(|_| ());
            (pieces, got.len(), end)
        });
        let InnerStream::Plain(sock) = &mut near else {
            unreachable!()
        };
        let mut out = sock.get_ref();
        out.write_all(&vec![0x47; STREAM]).expect("the stream");
        closing.send(()).unwrap();
        let t0 = Instant::now();
        let lost = close_in_order(&mut near, LONG, &|| false, false);
        let took = t0.elapsed();
        drop(near);
        let (wrote, got, end) = peer.join().expect("peer");
        let what = format!(
            "the close took {took:?} and reported {:?}; the peer wrote {wrote} of {pieces} \
             pieces, read {got} bytes, then {end:?}",
            lost.map(|l| l.to_string())
        );
        eprintln!("{what}");
        assert!(got == STREAM && end.is_ok(), "{what}");
        assert!(!what.contains("lost"), "{what}");
    }

    /// 2 MiB of single TS packets take at most 11 156 reads, in the count.
    #[test]
    fn two_mib_of_ts_packets_written_first_do_not_cost_the_stream_loopback() {
        a_peer_that_writes_ts_packets_first_gets_the_stream(
            2 * 1024 * 1024 / 188 + 1,
            Duration::ZERO,
        );
    }

    /// Live TS packets, one every 50 us, are read nearly one by one: 6 000
    /// of them end no read-on.
    #[test]
    fn live_ts_packets_do_not_end_the_read_on_early_loopback() {
        a_peer_that_writes_ts_packets_first_gets_the_stream(6000, Duration::from_micros(50));
    }

    #[test]
    fn the_bound_is_twice_the_round_trip_between_250_ms_and_5_s() {
        let ms = Duration::from_millis;
        assert_eq!(close_bound(None), ms(250), "no round trip: the floor");
        assert_eq!(close_bound(Some(Duration::ZERO)), ms(250));
        assert_eq!(close_bound(Some(ms(10))), ms(250), "a LAN: the floor");
        assert_eq!(close_bound(Some(ms(125))), ms(250));
        assert_eq!(close_bound(Some(ms(126))), ms(252), "twice the round trip");
        assert_eq!(close_bound(Some(ms(300))), ms(600));
        assert_eq!(close_bound(Some(ms(2500))), ms(5000));
        assert_eq!(close_bound(Some(ms(2501))), ms(5000), "the cap");
        assert_eq!(close_bound(Some(Duration::MAX)), ms(5000), "no overflow");
    }

    /// The round trip of a loopback connection reads, on every system that
    /// gives one, as a plausible value.
    #[test]
    fn the_round_trip_of_a_loopback_connection_reads_loopback() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let mut c = TcpStream::connect(l.local_addr().unwrap()).expect("connect");
        let (mut a, _) = l.accept().expect("accept");
        // One exchange gives the kernel a round-trip sample.
        std::io::Write::write_all(&mut c, b"x").unwrap();
        let mut b = [0u8; 1];
        a.read_exact(&mut b).unwrap();
        std::io::Write::write_all(&mut a, b"y").unwrap();
        c.read_exact(&mut b).unwrap();
        let rtt = smoothed_rtt(&c);
        eprintln!("the smoothed round trip of a loopback connection read {rtt:?}");
        if cfg!(any(target_os = "linux", target_vendor = "apple", windows)) {
            let rtt = rtt.unwrap_or_else(|| {
                panic!(
                    "the round-trip read failed on this system: {}",
                    std::io::Error::last_os_error()
                )
            });
            assert!(
                rtt < Duration::from_secs(1),
                "a loopback round trip read {rtt:?}"
            );
        } else {
            assert_eq!(rtt, None);
        }
    }
}
