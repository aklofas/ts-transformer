//! A `tcp://` or `tcps://` sender whose CALLER fired its cancel resets its
//! connection at its end when what it wrote has not left the machine; every
//! other end closes in order, as it always did.
//!
//! Every peer that reads late or slowly sets a 4 KiB receive buffer on its
//! LISTENING socket, so each accepted connection advertises a small window
//! from the handshake on (a buffer shrunk after `accept` comes too late: the
//! window is negotiated by then).
//!
//! A guard first asserts its precondition, on Linux: bytes were still in the
//! sender's kernel when the end returned (the peer's queued bytes plus what
//! it has read are fewer than were sent). A guard whose bytes had all left
//! the kernel would pass whatever the end did. Elsewhere it is printed.
//!
//! Every test carries `loopback` in its name, so nextest runs it in the
//! serialised `network` group.

use std::io::{ErrorKind, Read};
use std::net::{TcpListener as StdTcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tst_core::mpegts::common::Pts90khz;
use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
use tst_core::transport::{Transport, TransportCancel, TransportError};
use tst_pipeline::binding::{HandleState, Owned};
use tst_pipeline::{
    ManagedTransport, MuxSender, RawSender, RawSenderConfig, RawSenderErrorSource, ReconnectPolicy,
    Sender, SenderConfig, SenderError, SenderErrorSource, ShellErrorKind,
};
use tst_tcp::TcpTransport;
use tst_test_helpers::timing::scaled;

const BUNDLE: usize = 1316;
/// Just over 512 KiB: the slow-peer guards' stream.
const GUARD_BUNDLES: usize = 399;
/// A sender buffer that takes 128 KiB at once (Linux doubles the 256 KiB
/// asked for).
const BIG_SNDBUF: &str = "?sndbuf=256K";
/// The most one peer read takes, so a read in flight when the precondition
/// is taken is at most this.
const READ_CHUNK: usize = 8 * 1024;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// `n` bundles of numbered TS packets: packet `k` is `0x47`, the null PID,
/// then `k` big-endian, so a lost or reordered packet shows at its place.
fn payload(bundles: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(bundles * BUNDLE);
    for k in 0..(bundles * BUNDLE / 188) as u32 {
        let mut p = [0xA5u8; 188];
        p[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
        p[4..8].copy_from_slice(&k.to_be_bytes());
        out.extend_from_slice(&p);
    }
    out
}

/// A listener whose connections advertise a 4 KiB window from the
/// handshake on: the buffer is set before `listen`.
fn small_window_listener() -> StdTcpListener {
    use socket2::{Domain, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::STREAM, None).expect("socket");
    s.set_recv_buffer_size(4096)
        .expect("SO_RCVBUF before listen");
    let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    s.bind(&addr.into()).expect("bind");
    s.listen(1).expect("listen");
    s.into()
}

/// When a peer starts reading, counted from its accept.
enum Start {
    Now,
    After(Duration),
    WhenTold,
}

/// How a peer reads once it has started, [`READ_CHUNK`] at a time.
#[derive(Clone, Copy)]
enum Pace {
    Fast,
    /// One read every 10 ms.
    Slow,
}

/// How a peer's reads ended.
#[derive(Debug, PartialEq, Eq)]
enum PeerEnd {
    Eof,
    Err(ErrorKind),
}

/// One accepted connection read on its own thread.
struct Peer {
    port: u16,
    accepted: mpsc::Receiver<(TcpStream, u16)>,
    /// A duplicate of the PEER's socket, for `FIONREAD` (never the
    /// sender's), and the sender's port, taken at the accept.
    conn: Option<(TcpStream, u16)>,
    read: Arc<AtomicUsize>,
    go: mpsc::Sender<()>,
    done: mpsc::Receiver<(Vec<u8>, PeerEnd)>,
}

impl Peer {
    fn spawn(start: Start, pace: Pace) -> Self {
        Self::on(small_window_listener(), start, pace)
    }

    fn on(listener: StdTcpListener, start: Start, pace: Pace) -> Self {
        let port = listener.local_addr().unwrap().port();
        let (acc_tx, accepted) = mpsc::channel();
        let (go, go_rx) = mpsc::channel::<()>();
        let (done_tx, done) = mpsc::channel();
        let read = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&read);
        thread::spawn(move || {
            let (mut s, from) = listener.accept().expect("peer accept");
            s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            let _ = acc_tx.send((s.try_clone().expect("peer duplicate"), from.port()));
            match start {
                Start::Now => {}
                Start::After(d) => thread::sleep(d),
                Start::WhenTold => {
                    let _ = go_rx.recv();
                }
            }
            let mut buf = vec![0u8; READ_CHUNK];
            let mut got = Vec::new();
            let end = loop {
                match s.read(&mut buf) {
                    Ok(0) => break PeerEnd::Eof,
                    Ok(n) => {
                        got.extend_from_slice(&buf[..n]);
                        counter.fetch_add(n, Ordering::SeqCst);
                        if let Pace::Slow = pace {
                            thread::sleep(ms(10));
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => break PeerEnd::Err(e.kind()),
                }
            };
            let _ = done_tx.send((got, end));
        });
        Self {
            port,
            accepted,
            conn: None,
            read,
            go,
            done,
        }
    }

    fn url(&self, query: &str) -> String {
        format!("tcp://127.0.0.1:{}{query}", self.port)
    }

    fn accepted(&mut self) -> &(TcpStream, u16) {
        if self.conn.is_none() {
            let c = self
                .accepted
                .recv_timeout(scaled(Duration::from_secs(10)))
                .expect("the peer accepted");
            self.conn = Some(c);
        }
        self.conn.as_ref().unwrap()
    }

    fn conn(&mut self) -> &TcpStream {
        &self.accepted().0
    }

    /// The sender's `/proc/self/net/tcp` row: its local port and this
    /// peer's port name it (a local port alone can also name a socket of an
    /// earlier connection still in `TIME_WAIT`).
    fn sender_row(&mut self) -> Option<(u8, u64)> {
        let port = self.accepted().1;
        proc_row(port, self.port)
    }

    fn go(&self) {
        let _ = self.go.send(());
    }

    fn read_so_far(&self) -> usize {
        self.read.load(Ordering::SeqCst)
    }

    /// Every byte the peer read, and how its reads ended.
    fn end(&self) -> (Vec<u8>, PeerEnd) {
        self.done
            .recv_timeout(scaled(Duration::from_secs(15)))
            .expect("the peer's reads ended")
    }

    /// The precondition, taken when the end returned: bytes were still in
    /// the sender's kernel. `FIONREAD` is read before the count, so a read
    /// between the two loads is counted twice; one read's worth is added
    /// for a read that has left the queue and not yet reached the count.
    fn assert_kernel_held(&mut self, sent: usize, what: &str) {
        let queued = fionread(self.conn());
        let read = self.read_so_far();
        let row = self.sender_row();
        let reached = queued.unwrap_or(0) + read + READ_CHUNK;
        eprintln!(
            "precondition {what}: sent {sent}, peer FIONREAD {queued:?}, peer read {read}, \
             sender row (state, tx_queue) {:?}, sent / reached {:.1}",
            row,
            sent as f64 / reached as f64
        );
        if cfg!(target_os = "linux") {
            let queued = queued.expect("FIONREAD answers on Linux");
            assert!(
                queued + read + READ_CHUNK < sent,
                "precondition not met: {what}: {queued} queued + {read} read + {} in flight \
                 of {sent} sent",
                READ_CHUNK
            );
        }
    }

    /// On Linux, the sender's row leaves `/proc/self/net/tcp` within 2 s: a
    /// reset frees the socket at once, an orderly close leaves it waiting on
    /// the peer (which this test holds open).
    fn assert_sender_row_gone(&mut self) {
        if !cfg!(target_os = "linux") {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Some(row) = self.sender_row() {
            assert!(
                Instant::now() < deadline,
                "the sender's socket is still there 2 s after its end: {row:?}"
            );
            thread::sleep(ms(10));
        }
    }
}

#[cfg(unix)]
fn fionread(s: &TcpStream) -> Option<usize> {
    use std::os::fd::AsRawFd;
    let mut n: libc::c_int = 0;
    // SAFETY: the FD is owned by `s` for the call; FIONREAD writes one c_int.
    let rc = unsafe { libc::ioctl(s.as_raw_fd(), libc::FIONREAD as _, &mut n) };
    if rc == 0 {
        usize::try_from(n).ok()
    } else {
        None
    }
}

#[cfg(not(unix))]
fn fionread(_: &TcpStream) -> Option<usize> {
    None
}

/// The `(state, tx_queue)` of the IPv4 row of `/proc/self/net/tcp` whose
/// local port is `local` and remote port `remote`; `None` when there is
/// none (and off Linux).
fn proc_row(local: u16, remote: u16) -> Option<(u8, u64)> {
    let text = std::fs::read_to_string("/proc/self/net/tcp").ok()?;
    let port = |field: &str| u16::from_str_radix(field.rsplit(':').next()?, 16).ok();
    text.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        if port(f.get(1)?)? != local || port(f.get(2)?)? != remote {
            return None;
        }
        let state = u8::from_str_radix(f.get(3)?, 16).ok()?;
        let tx = u64::from_str_radix(f.get(4)?.split(':').next()?, 16).ok()?;
        Some((state, tx))
    })
}

fn of_sender(e: SenderError) -> TransportError {
    match e.source {
        SenderErrorSource::Transport(t) => t,
        other => panic!("not a transport error: {other}"),
    }
}

fn is_backpressure(e: &TransportError) -> bool {
    matches!(e, TransportError::Backpressure { .. })
}

thread_local! {
    /// The bundles of this thread's `send_all_*` call whose send reported
    /// `Backpressure` at least once, for the message of a failed comparison.
    static REFUSED: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn note_refused(bundle: usize) {
    REFUSED.with(|r| {
        let mut r = r.borrow_mut();
        if r.last() != Some(&bundle) {
            r.push(bundle);
        }
    });
}

/// Where `got` leaves `sent`, in numbered packets, and which bundles a send
/// refused first: a bundle that arrives twice shows as its own packets again.
fn departure(got: &[u8], sent: &[u8]) -> String {
    let number = |b: &[u8], k: usize| {
        b.get(k * 188 + 4..k * 188 + 8)
            .map(|n| u32::from_be_bytes([n[0], n[1], n[2], n[3]]))
    };
    let at = (0..got.len().max(sent.len()) / 188)
        .find(|k| got.get(k * 188..k * 188 + 188) != sent.get(k * 188..k * 188 + 188));
    let refused = REFUSED.with(|r| r.borrow().clone());
    match at {
        Some(k) => format!(
            "packet {k} (bundle {}) holds number {:?}, the next {:?}; bundles refused first: {refused:?}",
            k * 188 / BUNDLE,
            number(got, k),
            number(got, k + 1),
        ),
        None => format!("no whole packet differs; bundles refused first: {refused:?}"),
    }
}

/// Send `data` in bundles, retrying `Backpressure` as the contract allows.
fn send_all_transport<T: Transport + ?Sized>(t: &mut T, data: &[u8]) {
    for (i, b) in data.chunks(BUNDLE).enumerate() {
        loop {
            match t.send_bytes(b) {
                Ok(()) => break,
                Err(e) if is_backpressure(&e) => note_refused(i),
                Err(e) => panic!("send: {e:?}"),
            }
        }
    }
}

fn send_all_raw<T: Transport>(s: &mut RawSender<T>, data: &[u8]) {
    for (i, b) in data.chunks(BUNDLE).enumerate() {
        loop {
            match s.send(b) {
                Ok(()) => break,
                Err(e) => match e.source {
                    RawSenderErrorSource::Transport(t) if is_backpressure(&t) => note_refused(i),
                    other => panic!("send: {other:?}"),
                },
            }
        }
    }
}

/// `send_ts` keeps a bundle the transport refused with `Backpressure`;
/// `flush` sends it.
fn send_all_sender<T: Transport>(s: &mut Sender<T>, data: &[u8]) {
    let flush = |s: &mut Sender<T>| {
        loop {
            match s.flush().map_err(of_sender) {
                Ok(()) => break,
                Err(e) if is_backpressure(&e) => {}
                Err(e) => panic!("flush: {e:?}"),
            }
        }
    };
    for (i, b) in data.chunks(BUNDLE).enumerate() {
        match s.send_ts(b).map_err(of_sender) {
            Ok(()) => {}
            Err(e) if is_backpressure(&e) => {
                note_refused(i);
                flush(s);
            }
            Err(e) => panic!("send_ts: {e:?}"),
        }
    }
    flush(s);
}

fn mux_config() -> MuxerConfig {
    let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
    prog.add_video(0x1011, VideoCodec::H264);
    let mut b = MuxerConfig::builder();
    b.add_program(prog.build());
    b.build().expect("valid single-program config")
}

/// Push just over 512 KiB of video as TS, then send whatever a
/// `Backpressure` left in the shell's own queue.
fn push_video<T: Transport>(m: &MuxSender<T>) {
    let busy = |e: &tst_pipeline::MuxSenderError| e.kind == ShellErrorKind::Backpressure;
    let mut au = vec![0xBBu8; 12 * 1024];
    let mut pts = Pts90khz::new(0);
    for i in 0..42u32 {
        au[..5].copy_from_slice(&[0, 0, 0, 1, if i == 0 { 0x65 } else { 0x41 }]);
        pts = Pts90khz::new(i64::from(i) * 3000);
        loop {
            match m.send_video(&au, pts, i == 0) {
                Ok(()) => break,
                // Not taken: push it again.
                Err(e) if busy(&e) && e.input_consumed == Some(false) => {}
                // Taken and kept: the next call sends it first.
                Err(e) if busy(&e) => break,
                Err(e) => panic!("push: {e}"),
            }
        }
    }
    let deadline = Instant::now() + scaled(Duration::from_secs(10));
    while m.stats().pending_bytes_queued > 0 {
        match m.tick(1, pts) {
            Ok(()) => {}
            Err(e) if busy(&e) => {}
            Err(e) => panic!("tick: {e}"),
        }
        assert!(Instant::now() < deadline, "the shell's queue never emptied");
    }
}

/// A managed transport whose factory dials the peer once: the first call is
/// the connection, every later one fails.
fn managed(url: &str) -> ManagedTransport<TcpTransport> {
    let url = url.to_string();
    let dialled = std::sync::atomic::AtomicBool::new(false);
    let factory = move || {
        if dialled.swap(true, Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        TcpTransport::connect(&url).map_err(|_| TransportError::Closed)
    };
    let first = factory().expect("the first dial");
    ManagedTransport::new(first, factory, ReconnectPolicy::default()).expect("the policy validates")
}

fn connect(url: &str) -> TcpTransport {
    TcpTransport::connect(url).expect("connect")
}

/// Run `send` (one bundle a call) on a helper thread until a call has not
/// returned for 300 ms, or one returned `Backpressure`; then fire `cancel`.
/// Returns the shell, the error the cancelled call (after a `Backpressure`,
/// the next call) reported, and the bytes of the calls that returned `Ok`.
fn send_until_parked<S: Send + 'static>(
    shell: S,
    cancel: &Arc<dyn TransportCancel + Send + Sync>,
    send: fn(&mut S, &[u8]) -> Result<(), TransportError>,
) -> (S, TransportError, usize) {
    let began = Arc::new(Mutex::new(None::<Instant>));
    let (bp_tx, bp_rx) = mpsc::channel::<()>();
    let (fired_tx, fired_rx) = mpsc::channel::<()>();
    let in_call = Arc::clone(&began);
    let sending = thread::spawn(move || {
        let mut shell = shell;
        let bundle = payload(1);
        let mut ok = 0usize;
        // When the kernel began to refuse the bundle. One refusal is not a
        // park: with a 4 KiB send buffer a delayed ACK alone holds a write
        // past its deadline while the peer has taken every byte.
        let mut refused = None::<Instant>;
        for _ in 0..100_000 {
            *in_call.lock().unwrap() = Some(Instant::now());
            let r = send(&mut shell, &bundle);
            *in_call.lock().unwrap() = None;
            match r {
                Ok(()) => {
                    ok += BUNDLE;
                    refused = None;
                }
                Err(e)
                    if is_backpressure(&e)
                        && refused.get_or_insert_with(Instant::now).elapsed() < ms(300) => {}
                Err(e) if is_backpressure(&e) => {
                    let _ = bp_tx.send(());
                    fired_rx.recv().expect("the cancel fires");
                    let after = send(&mut shell, &bundle).expect_err("a send after the cancel");
                    return (shell, after, ok);
                }
                Err(e) => return (shell, e, ok),
            }
        }
        panic!("no send ever waited");
    });
    let deadline = Instant::now() + scaled(Duration::from_secs(10));
    loop {
        if bp_rx.try_recv().is_ok() {
            break;
        }
        if began
            .lock()
            .unwrap()
            .is_some_and(|t| t.elapsed() >= ms(300))
        {
            break;
        }
        assert!(Instant::now() < deadline, "no send parked");
        thread::sleep(ms(5));
    }
    cancel.cancel();
    let _ = fired_tx.send(());
    sending.join().expect("the sending thread")
}

fn sender_send(s: &mut Sender<TcpTransport>, b: &[u8]) -> Result<(), TransportError> {
    s.send_ts(b).map_err(of_sender)
}

fn transport_send(t: &mut TcpTransport, b: &[u8]) -> Result<(), TransportError> {
    t.send_bytes(b)
}

/// The peer's reads end in a reset, after fewer bytes than were sent.
fn assert_reset(peer: &Peer, sent: usize) {
    let (got, end) = peer.end();
    eprintln!("the peer read {} of {sent} bytes, then {end:?}", got.len());
    assert!(
        matches!(
            end,
            PeerEnd::Err(ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted)
        ),
        "expected a reset, got {end:?} after {} bytes",
        got.len()
    );
    assert!(got.len() < sent, "{} of {sent} bytes", got.len());
}

// ---------------------------------------------------------------------------
// The caller's cancel resets
// ---------------------------------------------------------------------------

/// A send parked on a peer that never reads; the caller's cancel; the
/// sender's `close()`. The peer reads a reset.
#[test]
fn a_parked_sender_cancelled_then_closed_resets_loopback() {
    let mut peer = Peer::spawn(Start::WhenTold, Pace::Fast);
    let tx = Sender::new(connect(&peer.url("?sndbuf=4096")), SenderConfig::default());
    let cancel = tx.cancel_handle().expect("tcp has a cancel handle");
    let (mut tx, err, ok) = send_until_parked(tx, &cancel, sender_send);
    assert!(matches!(err, TransportError::ExplicitClose), "{err:?}");
    tx.close();
    peer.assert_sender_row_gone();
    peer.go();
    assert_reset(&peer, ok);
}

/// After the caller's cancel and `abandon()`, a send reports the cancel.
#[test]
fn a_send_after_cancel_and_abandon_reports_the_cancel_loopback() {
    let mut peer = Peer::spawn(Start::WhenTold, Pace::Fast);
    let t = connect(&peer.url("?sndbuf=4096"));
    let cancel: Arc<dyn TransportCancel + Send + Sync> = Arc::new(t.cancel_handle());
    let (mut t, err, ok) = send_until_parked(t, &cancel, transport_send);
    assert!(matches!(err, TransportError::ExplicitClose), "{err:?}");
    t.abandon();
    let r = t.send_bytes(&payload(1));
    assert!(matches!(r, Err(TransportError::ExplicitClose)), "{r:?}");
    peer.assert_sender_row_gone();
    peer.go();
    assert_reset(&peer, ok);
}

/// A Rust caller's own `abandon()`, no cancel, about 128 KiB still in the
/// kernel: the peer (not yet reading), the transport and what it sent.
fn abandoned_without_a_cancel() -> (Peer, TcpTransport, usize) {
    let mut peer = Peer::spawn(Start::WhenTold, Pace::Fast);
    let mut t = connect(&peer.url(BIG_SNDBUF));
    let data = payload(100);
    send_all_transport(&mut t, &data);
    peer.assert_kernel_held(data.len(), "abandon without a cancel");
    t.abandon();
    (peer, t, data.len())
}

/// A send after the caller's own `abandon()` reports the plain close and
/// the transport reads dead. On Linux, where the abandon resets, liveness is
/// down before the stream is replaced, so no I/O error reaches the caller.
#[test]
fn a_send_after_abandon_without_a_cancel_reports_closed_loopback() {
    let (_peer, mut t, _) = abandoned_without_a_cancel();
    let r = t.send_bytes(&payload(1));
    assert!(matches!(r, Err(TransportError::Closed)), "{r:?}");
    assert!(!Transport::is_alive(&t));
}

/// That `abandon()` resets on Linux, where the kernel's count decides.
#[cfg(target_os = "linux")]
#[test]
fn an_abandon_without_a_cancel_with_bytes_in_the_kernel_resets_loopback() {
    let (mut peer, _t, sent) = abandoned_without_a_cancel();
    peer.assert_sender_row_gone();
    peer.go();
    assert_reset(&peer, sent);
}

/// Every send went into the kernel at once and none of it was sent; the
/// caller's cancel; `close()`. Only Linux can tell: elsewhere no send met a
/// full buffer, so the end closes in order (accepted).
#[cfg(target_os = "linux")]
#[test]
fn a_sender_cancelled_with_every_byte_in_the_kernel_resets_loopback() {
    let mut peer = Peer::spawn(Start::After(Duration::from_secs(2)), Pace::Fast);
    let mut tx = Sender::new(connect(&peer.url(BIG_SNDBUF)), SenderConfig::default());
    let data = payload(100);
    for b in data.chunks(BUNDLE) {
        tx.send_ts(b)
            .expect("the kernel takes every bundle at once");
    }
    tx.flush().expect("flush");
    tx.cancel_handle().expect("cancel handle").cancel();
    tx.close();
    peer.assert_kernel_held(data.len(), "at close()");
    peer.assert_sender_row_gone();
    assert_reset(&peer, data.len());
}

// ---------------------------------------------------------------------------
// Ends without the caller's cancel close in order, and the first end wins
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum End {
    TransportClose,
    SenderClose,
    SenderFinish,
    SenderDrop,
    MuxClose,
    MuxFinish,
    RawClose,
    ManagedSenderClose,
    ManagedMuxClose,
    /// `finish()`, then the caller's cancel, then the drop.
    SenderFinishCancelDrop,
    /// `close()`, then the caller's cancel, then the drop.
    RawCloseCancelDrop,
    /// `close()`, then the cancel, then `abandon()`.
    TransportCloseCancelAbandon,
    /// `finish()`, then the cancel, then `close()`.
    MuxFinishCancelClose,
}

/// A slow peer (200 ms, then 8 KiB every 10 ms) and about 512 KiB, still
/// mostly in the sender's kernel when `end` returns: the peer gets every
/// byte, in order, and the end of the stream.
fn delivers_every_byte(end: End) {
    let mut peer = Peer::spawn(Start::After(ms(200)), Pace::Slow);
    // On Windows the kernel has already taken a send that reports
    // `Backpressure`, so the retry these helpers make arrives twice. A send
    // buffer that holds the whole payload keeps every send from waiting.
    let url = peer.url(if cfg!(windows) { "?sndbuf=1M" } else { "" });
    let data = payload(GUARD_BUNDLES);
    let fire = |c: Option<Arc<dyn TransportCancel + Send + Sync>>| {
        c.expect("tcp has a cancel handle").cancel()
    };
    // `Some(n)` for a muxing end: the shell's own count of what it sent.
    let mut muxed = None;
    match end {
        End::TransportClose => {
            let mut t = connect(&url);
            send_all_transport(&mut t, &data);
            Transport::close(&mut t);
        }
        End::TransportCloseCancelAbandon => {
            let mut t = connect(&url);
            send_all_transport(&mut t, &data);
            Transport::close(&mut t);
            t.cancel_handle().cancel();
            t.abandon();
        }
        End::SenderClose | End::SenderFinish | End::SenderDrop | End::SenderFinishCancelDrop => {
            let mut s = Sender::new(connect(&url), SenderConfig::default());
            send_all_sender(&mut s, &data);
            match end {
                End::SenderClose => s.close(),
                End::SenderFinish => s.finish().expect("finish"),
                End::SenderDrop => drop(s),
                _ => {
                    s.finish().expect("finish");
                    fire(s.cancel_handle());
                    drop(s);
                }
            }
        }
        End::RawClose | End::RawCloseCancelDrop => {
            let mut s = RawSender::new(connect(&url), RawSenderConfig::default());
            send_all_raw(&mut s, &data);
            s.close();
            if let End::RawCloseCancelDrop = end {
                fire(s.cancel_handle());
                drop(s);
            }
        }
        End::ManagedSenderClose => {
            let mut s = Sender::new(managed(&url), SenderConfig::default());
            send_all_sender(&mut s, &data);
            s.close();
        }
        End::MuxClose | End::MuxFinish | End::MuxFinishCancelClose => {
            let m = MuxSender::new(connect(&url), mux_config()).expect("mux sender");
            push_video(&m);
            match end {
                End::MuxClose => m.close(),
                End::MuxFinish => m.finish().expect("finish"),
                _ => {
                    m.finish().expect("finish");
                    fire(m.cancel_handle());
                    m.close();
                }
            }
            muxed = Some(m.stats().bytes_sent);
        }
        End::ManagedMuxClose => {
            let m = MuxSender::new(managed(&url), mux_config()).expect("mux sender");
            push_video(&m);
            m.close();
            muxed = Some(m.stats().bytes_sent);
        }
    }
    let sent = muxed.map_or(data.len(), |n| n as usize);
    peer.assert_kernel_held(sent, &format!("{end:?}"));
    let (got, how) = peer.end();
    assert_eq!(
        how,
        PeerEnd::Eof,
        "{end:?}: after {} of {sent} bytes",
        got.len()
    );
    match muxed {
        None => assert!(
            got == data,
            "{end:?}: {} of {sent} bytes, or out of order: {}",
            got.len(),
            departure(&got, &data)
        ),
        Some(_) => {
            assert_eq!(got.len(), sent, "{end:?}");
            assert!(
                got.chunks(188).all(|p| p[0] == 0x47),
                "{end:?}: not whole TS packets"
            );
        }
    }
}

#[test]
fn a_transport_closed_without_a_cancel_delivers_every_byte_loopback() {
    delivers_every_byte(End::TransportClose);
}

#[test]
fn a_sender_closed_without_a_cancel_delivers_every_byte_loopback() {
    delivers_every_byte(End::SenderClose);
}

#[test]
fn a_finished_sender_delivers_every_byte_loopback() {
    delivers_every_byte(End::SenderFinish);
}

#[test]
fn a_sender_dropped_without_a_cancel_delivers_every_byte_loopback() {
    delivers_every_byte(End::SenderDrop);
}

/// `MuxSender::close` fires the cancel itself, to wake a parked send: that
/// cancel is not the caller's.
#[test]
fn a_mux_sender_closed_without_a_cancel_delivers_every_byte_loopback() {
    delivers_every_byte(End::MuxClose);
}

#[test]
fn a_finished_mux_sender_delivers_every_byte_loopback() {
    delivers_every_byte(End::MuxFinish);
}

#[test]
fn a_raw_sender_closed_without_a_cancel_delivers_every_byte_loopback() {
    delivers_every_byte(End::RawClose);
}

#[test]
fn a_sender_over_a_managed_transport_closed_delivers_every_byte_loopback() {
    delivers_every_byte(End::ManagedSenderClose);
}

/// The mux sender's own cancel latches the managed wrapper's cancel flag;
/// the wrapper still closes its connection in order.
#[test]
fn a_mux_sender_over_a_managed_transport_closed_delivers_every_byte_loopback() {
    delivers_every_byte(End::ManagedMuxClose);
}

#[test]
fn a_finished_sender_cancelled_then_dropped_delivers_every_byte_loopback() {
    delivers_every_byte(End::SenderFinishCancelDrop);
}

#[test]
fn a_raw_sender_closed_cancelled_then_dropped_delivers_every_byte_loopback() {
    delivers_every_byte(End::RawCloseCancelDrop);
}

#[test]
fn a_transport_closed_then_cancelled_then_abandoned_delivers_every_byte_loopback() {
    delivers_every_byte(End::TransportCloseCancelAbandon);
}

#[test]
fn a_finished_mux_sender_cancelled_then_closed_delivers_every_byte_loopback() {
    delivers_every_byte(End::MuxFinishCancelClose);
}

// ---------------------------------------------------------------------------
// The caller's cancel with nothing left unsent closes in order
// ---------------------------------------------------------------------------

/// The peer has read everything; the caller's cancel; `close()`.
#[test]
fn a_sender_cancelled_after_the_peer_read_everything_closes_in_order_loopback() {
    let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind");
    let peer = Peer::on(listener, Start::Now, Pace::Fast);
    let mut tx = Sender::new(connect(&peer.url("")), SenderConfig::default());
    let data = payload(25);
    send_all_sender(&mut tx, &data);
    wait_for_peer(&peer, data.len());
    tx.cancel_handle().expect("cancel handle").cancel();
    tx.close();
    let (got, end) = peer.end();
    assert_eq!(end, PeerEnd::Eof);
    assert!(got == data);
}

/// Linux decides by the kernel's count alone: a last send that met a full
/// buffer, but whose bytes the peer has since read, closes in order.
#[cfg(target_os = "linux")]
#[test]
fn a_sender_whose_last_send_waited_closes_in_order_once_read_loopback() {
    let peer = Peer::spawn(Start::WhenTold, Pace::Fast);
    let tx = RawSender::new(
        connect(&peer.url("?sndbuf=4096")),
        RawSenderConfig::default(),
    );
    let cancel = tx.cancel_handle().expect("cancel handle");
    // One message larger than both buffers: it parks, the peer starts
    // reading 300 ms later, and the message completes.
    let msg = payload(49);
    let sending = {
        let msg = msg.clone();
        thread::spawn(move || {
            let mut tx = tx;
            tx.send(&msg).expect("the parked send completes");
            tx
        })
    };
    thread::sleep(ms(300));
    assert!(!sending.is_finished(), "the send did not wait");
    peer.go();
    let mut tx = sending.join().expect("the sending thread");
    wait_for_peer(&peer, msg.len());
    cancel.cancel();
    tx.close();
    let (got, end) = peer.end();
    assert_eq!(end, PeerEnd::Eof);
    assert!(got == msg);
}

fn wait_for_peer(peer: &Peer, n: usize) {
    let deadline = Instant::now() + scaled(Duration::from_secs(10));
    while peer.read_so_far() < n {
        assert!(
            Instant::now() < deadline,
            "the peer read {} of {n}",
            peer.read_so_far()
        );
        thread::sleep(ms(5));
    }
}

// ---------------------------------------------------------------------------
// A shell retired by the binding layer closes in order
// ---------------------------------------------------------------------------

/// About 128 KiB at a 512 KiB sender buffer; the peer reads 2 s after its
/// accept. `retire` ends the `Owned` without the caller's cancel.
fn retired_without_the_callers_cancel(retire: fn(Owned<Sender<TcpTransport>, ()>)) {
    let mut peer = Peer::spawn(Start::After(Duration::from_secs(2)), Pace::Fast);
    let tx = Sender::new(connect(&peer.url(BIG_SNDBUF)), SenderConfig::default());
    let cancel: Arc<dyn TransportCancel> = tx.cancel_handle().expect("cancel handle");
    let owned = Owned::new(tx, cancel, ());
    let data = payload(100);
    owned
        .with_mut(|s| send_all_sender(s, &data))
        .expect("the sends");
    retire(owned);
    peer.assert_kernel_held(data.len(), "a retired shell");
    let (got, end) = peer.end();
    assert_eq!(
        end,
        PeerEnd::Eof,
        "after {} of {} bytes",
        got.len(),
        data.len()
    );
    assert!(got == data);
}

/// A panicking call retires the shell; the retire's own cancel is not
/// the caller's.
#[test]
fn a_shell_retired_by_a_panic_delivers_every_byte_loopback() {
    retired_without_the_callers_cancel(|owned| {
        let r: Result<(), HandleState> = owned.with_mut(|_| panic!("retire"));
        assert!(matches!(r, Err(HandleState::Panicked { .. })), "{r:?}");
    });
}

/// The `Owned` dropped while it holds the shell.
#[test]
fn a_shell_dropped_by_the_binding_layer_delivers_every_byte_loopback() {
    retired_without_the_callers_cancel(drop);
}

// ---------------------------------------------------------------------------
// An end on one thread wakes a call on another: still no caller's cancel
// ---------------------------------------------------------------------------

/// A `TcpTransport` whose next send, once `park` is set, waits until the
/// transport's latch is set and then sends (and fails as a cancelled send
/// does). Its cancel handle's first `cancel`, when held, keeps its caller
/// after the latch is set until `open`: an end that has fired its cancel
/// and not yet gone on.
struct Hold {
    t: TcpTransport,
    latch: Arc<HoldCancel>,
    park: Arc<AtomicBool>,
    parked: Arc<AtomicBool>,
    sent: Arc<AtomicUsize>,
}

struct HoldCancel {
    inner: Arc<dyn TransportCancel + Send + Sync>,
    hold: AtomicBool,
    open: AtomicBool,
}

impl HoldCancel {
    fn open(&self) {
        self.open.store(true, Ordering::SeqCst);
    }
}

impl TransportCancel for HoldCancel {
    fn cancel(&self) {
        self.inner.cancel();
        if self.hold.swap(false, Ordering::SeqCst) {
            let deadline = Instant::now() + scaled(Duration::from_secs(10));
            while !self.open.load(Ordering::SeqCst) {
                assert!(
                    Instant::now() < deadline,
                    "the held cancel was never opened"
                );
                thread::sleep(ms(1));
            }
        }
    }
    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

impl Hold {
    fn connect(url: &str, hold: bool) -> Self {
        let t = connect(url);
        let latch = Arc::new(HoldCancel {
            inner: Arc::new(t.cancel_handle()),
            hold: AtomicBool::new(hold),
            open: AtomicBool::new(false),
        });
        Self {
            t,
            latch,
            park: Arc::default(),
            parked: Arc::default(),
            sent: Arc::default(),
        }
    }
}

impl Transport for Hold {
    fn send_bytes(&mut self, b: &[u8]) -> Result<(), TransportError> {
        if self.park.swap(false, Ordering::SeqCst) {
            self.parked.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + scaled(Duration::from_secs(10));
            while !self.latch.is_cancelled() {
                assert!(Instant::now() < deadline, "the parked send was never woken");
                thread::sleep(ms(1));
            }
        }
        let r = self.t.send_bytes(b);
        if r.is_ok() {
            self.sent.fetch_add(b.len(), Ordering::SeqCst);
        }
        r
    }
    fn max_payload(&self) -> usize {
        self.t.max_payload()
    }
    fn close(&mut self) {
        Transport::close(&mut self.t);
    }
    fn abandon(&mut self) {
        self.t.abandon();
    }
    fn is_alive(&self) -> bool {
        Transport::is_alive(&self.t)
    }
    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        Some(Arc::clone(&self.latch) as Arc<dyn TransportCancel + Send + Sync>)
    }
}

/// Every byte `sent` reached the peer, in order, and then the end of the
/// stream; the precondition is taken first.
fn assert_delivered(peer: &mut Peer, sent: usize, what: &str) {
    peer.assert_kernel_held(sent, what);
    peer.go();
    let (got, end) = peer.end();
    assert_eq!(
        end,
        PeerEnd::Eof,
        "{what}: after {} of {sent} bytes",
        got.len()
    );
    assert_eq!(got.len(), sent, "{what}");
}

/// Two ordinary `MuxSender::close()` calls, no caller's cancel: a
/// watchdog's close wakes a send parked on the sending thread, which then
/// closes on the error it got back. Every byte arrives in order, whichever
/// close takes the lock first: odd rounds hold the watchdog's close inside
/// its own cancel until the sending thread's close has ended the
/// connection.
#[test]
fn two_ordinary_mux_closes_on_two_threads_deliver_every_byte_loopback() {
    let mut au = vec![0xBBu8; 3 * 1024];
    for round in 0..6u32 {
        let hold = round % 2 == 1;
        let mut peer = Peer::spawn(Start::WhenTold, Pace::Fast);
        let t = Hold::connect(&peer.url(BIG_SNDBUF), hold);
        let (latch, park, parked, sent) = (
            Arc::clone(&t.latch),
            Arc::clone(&t.park),
            Arc::clone(&t.parked),
            Arc::clone(&t.sent),
        );
        let m = Arc::new(MuxSender::new(t, mux_config()).expect("mux sender"));
        for i in 0..40u32 {
            au[..5].copy_from_slice(&[0, 0, 0, 1, if i == 0 { 0x65 } else { 0x41 }]);
            m.send_video(&au, Pts90khz::new(i64::from(i) * 3000), i == 0)
                .expect("the kernel takes it");
        }
        park.store(true, Ordering::SeqCst);
        let sending = {
            let (m, latch, au) = (Arc::clone(&m), Arc::clone(&latch), au.clone());
            thread::spawn(move || {
                let r = m.send_video(&au, Pts90khz::new(40 * 3000), false);
                m.close();
                latch.open();
                r.is_err()
            })
        };
        let deadline = Instant::now() + scaled(Duration::from_secs(10));
        while !parked.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the send never parked");
            thread::sleep(ms(1));
        }
        m.close();
        assert!(
            sending.join().expect("the sending thread"),
            "the woken send failed"
        );
        let sent = sent.load(Ordering::SeqCst);
        assert_delivered(&mut peer, sent, &format!("round {round}, hold {hold}"));
    }
}

/// A `close` on one thread wakes a call parked inside the `Owned` on
/// another, and that call then panics: the panic retire ends the shell
/// after the close's wake, which is not the caller's cancel.
#[test]
fn a_close_that_wakes_a_call_that_then_panics_delivers_every_byte_loopback() {
    let mut peer = Peer::spawn(Start::WhenTold, Pace::Fast);
    let t = Hold::connect(&peer.url(BIG_SNDBUF), false);
    let (park, parked, sent) = (
        Arc::clone(&t.park),
        Arc::clone(&t.parked),
        Arc::clone(&t.sent),
    );
    let s = Sender::new(t, SenderConfig::default());
    let c: Arc<dyn TransportCancel> = s.cancel_handle().expect("a cancel handle");
    let owned = Arc::new(Owned::new(s, c, ()));
    owned
        .with_mut(|s| send_all_sender(s, &payload(100)))
        .expect("the sends");
    park.store(true, Ordering::SeqCst);
    let call = {
        let owned = Arc::clone(&owned);
        thread::spawn(move || {
            let r: Result<(), HandleState> = owned.with_mut(|s| {
                let r = s.send_ts(&payload(1)).and_then(|()| s.flush());
                panic!("woken: {}", r.is_err());
            });
            matches!(r, Err(HandleState::Panicked { .. }))
        })
    };
    let deadline = Instant::now() + scaled(Duration::from_secs(10));
    while !parked.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the call never parked");
        thread::sleep(ms(1));
    }
    owned.close().expect("close");
    assert!(
        call.join().expect("the parked call"),
        "the parked call panicked"
    );
    let sent = sent.load(Ordering::SeqCst);
    assert_delivered(&mut peer, sent, "a panic retire after a close's wake");
}

// ---------------------------------------------------------------------------
// tcps://
// ---------------------------------------------------------------------------

#[cfg(feature = "tls")]
mod tls {
    use super::*;
    use std::path::PathBuf;
    use tst_core::transport::{BrokenCause, RecvTransport};
    use tst_tcp::TcpConfig;

    /// How the TLS peer's receives ended.
    #[derive(Debug)]
    enum TlsEnd {
        CleanEof,
        Error(TransportError),
    }

    struct TlsPeer {
        port: u16,
        _dir: tempfile::TempDir,
        ca: PathBuf,
        read: Arc<AtomicUsize>,
        go: mpsc::Sender<()>,
        done: mpsc::Receiver<(usize, TlsEnd)>,
    }

    impl TlsPeer {
        /// A TLS peer: it completes the handshake and reads the first
        /// plaintext, then reads the rest at once (`told == false`) or only
        /// once told.
        fn spawn(told: bool) -> Self {
            let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
                .expect("self-signed cert");
            let dir = tempfile::tempdir().expect("tempdir");
            let ca = dir.path().join("cert.pem");
            std::fs::write(&ca, cert.cert.pem()).expect("write cert.pem");
            let server = tst_core::net::tls::server_config_from_pem(
                cert.cert.pem().as_bytes(),
                cert.signing_key.serialize_pem().as_bytes(),
            )
            .expect("server config");
            let listener = small_window_listener();
            let port = listener.local_addr().unwrap().port();
            let (go, go_rx) = mpsc::channel::<()>();
            let (done_tx, done) = mpsc::channel();
            let read = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&read);
            thread::spawn(move || {
                let (s, addr) = listener.accept().expect("peer accept");
                let mut conn =
                    tst_tcp::tls::accept_tls(s, addr, &TcpConfig::default(), Arc::new(server))
                        .expect("accept_tls");
                let mut buf = vec![0u8; 64 * 1024];
                let mut first = true;
                let end = loop {
                    match conn.recv_bytes(&mut buf) {
                        Ok(n) => {
                            counter.fetch_add(n, Ordering::SeqCst);
                            if std::mem::take(&mut first) && told {
                                let _ = go_rx.recv();
                            }
                        }
                        Err(TransportError::Broken {
                            cause: BrokenCause::CleanEof,
                            ..
                        }) => break TlsEnd::CleanEof,
                        Err(e) => break TlsEnd::Error(e),
                    }
                };
                let _ = done_tx.send((counter.load(Ordering::SeqCst), end));
            });
            Self {
                port,
                _dir: dir,
                ca,
                read,
                go,
                done,
            }
        }

        fn url(&self, query: &str) -> String {
            format!(
                "tcps://localhost:{}?ca={}{query}",
                self.port,
                self.ca.display()
            )
        }

        fn end(&self) -> (usize, TlsEnd) {
            self.done
                .recv_timeout(scaled(Duration::from_secs(15)))
                .expect("the TLS peer's receives ended")
        }
    }

    /// The parked send over TLS. The peer reads a reset: an error from its socket,
    /// not a `close_notify`, and not the plain end of the TCP stream that
    /// rustls reports as an unexpected end of file (an in-order close whose
    /// `close_notify` could not be written reads so).
    #[test]
    fn a_parked_tls_sender_cancelled_then_closed_resets_loopback() {
        let peer = TlsPeer::spawn(true);
        let tx = Sender::new(connect(&peer.url("&sndbuf=4096")), SenderConfig::default());
        let cancel = tx.cancel_handle().expect("cancel handle");
        let (mut tx, err, ok) = send_until_parked(tx, &cancel, sender_send);
        assert!(matches!(err, TransportError::ExplicitClose), "{err:?}");
        tx.close();
        let _ = peer.go.send(());
        let (got, end) = peer.end();
        eprintln!("the TLS peer read {got} of {ok} bytes, then {end:?}");
        assert!(
            matches!(
                end,
                TlsEnd::Error(TransportError::Broken {
                    errno_code: Some(code),
                    ..
                }) if is_reset_code(code)
            ),
            "expected a reset, got {end:?}"
        );
        assert!(got < ok, "{got} of {ok}");
    }

    /// The OS error a read returns once the peer has reset the connection.
    fn is_reset_code(code: i32) -> bool {
        // macOS reports a write to a reset connection as EPIPE, and the TLS
        // peer writes before its first read returns (its session tickets).
        #[cfg(unix)]
        {
            code == libc::ECONNRESET
                || code == libc::ECONNABORTED
                || (cfg!(target_os = "macos") && code == libc::EPIPE)
        }
        // WSAECONNRESET, WSAECONNABORTED.
        #[cfg(windows)]
        {
            code == 10054 || code == 10053
        }
    }

    /// Nothing left unsent, over TLS. The peer reads the `close_notify`.
    #[test]
    fn a_tls_sender_cancelled_after_the_peer_read_everything_closes_in_order_loopback() {
        let peer = TlsPeer::spawn(false);
        let mut tx = Sender::new(connect(&peer.url("")), SenderConfig::default());
        let data = payload(25);
        send_all_sender(&mut tx, &data);
        let deadline = Instant::now() + scaled(Duration::from_secs(10));
        while peer.read.load(Ordering::SeqCst) < data.len() {
            assert!(
                Instant::now() < deadline,
                "the TLS peer did not read it all"
            );
            thread::sleep(ms(5));
        }
        tx.cancel_handle().expect("cancel handle").cancel();
        tx.close();
        let (got, end) = peer.end();
        assert!(matches!(end, TlsEnd::CleanEof), "{end:?}");
        assert_eq!(got, data.len());
    }
}
