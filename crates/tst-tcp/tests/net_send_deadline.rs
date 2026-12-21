//! A `tcp://` or `tcps://` send that reports `Backpressure` has taken
//! nothing, so the retry the contract allows puts each byte on the wire
//! once; a receive that runs out its tick has taken nothing either.
//!
//! On Windows a blocking send that ran out its socket timeout had already
//! queued its bytes, so every retry sent them twice (and over `tcps://` the
//! peer failed the stream with a decrypt error). On Windows each send test
//! fails as vacuous when none of its sends was refused with `Backpressure`:
//! a send that never waited proves nothing here. Elsewhere the count is
//! printed (see `Waits::check`): Linux and macOS never had the defect, and
//! there these tests check only that each byte still arrives once.
//!
//! Every peer that reads late or slowly sets a 4 KiB receive buffer on its
//! LISTENING socket, so each accepted connection advertises a small window
//! from the handshake on (a buffer shrunk after `accept` comes too late).
//!
//! Every test carries `loopback` in its name, so nextest runs it in the
//! serialised `network` group.

#[path = "support/small_window.rs"]
mod small_window;
use small_window::small_window_listener;

use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener as StdTcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tst_core::mpegts::common::Pts90khz;
use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
use tst_core::transport::{BrokenCause, RecvTransport, Transport, TransportError};
use tst_pipeline::{MuxSender, Sender, SenderConfig, SenderErrorSource, ShellErrorKind};
use tst_tcp::TcpTransport;
use tst_test_helpers::timing::scaled;

const BUNDLE: usize = 1316;
/// Just over 512 KiB of bundles.
const BUNDLES: usize = 399;
const BIG: usize = 64 * 1024;
/// The most one peer read takes.
const READ_CHUNK: usize = 8 * 1024;
/// The transport's tick (`CANCEL_POLL_INTERVAL`).
const TICK: Duration = Duration::from_millis(100);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// `len` bytes of numbered TS packets: packet `k` is `0x47`, the null PID,
/// then `k` big-endian, so a duplicated or lost stretch shows at its place.
fn numbered(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 188);
    let mut k = 0u32;
    while out.len() < len {
        let mut p = [0xA5u8; 188];
        p[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
        p[4..8].copy_from_slice(&k.to_be_bytes());
        out.extend_from_slice(&p);
        k += 1;
    }
    out.truncate(len);
    out
}

/// Where `got` first leaves `want`, for a failed comparison.
fn departure(got: &[u8], want: &[u8]) -> String {
    let at = got.iter().zip(want).position(|(a, b)| a != b);
    format!(
        "peer read {} bytes, {} expected; first difference at {:?}",
        got.len(),
        want.len(),
        at.or_else(|| (got.len() != want.len()).then(|| got.len().min(want.len())))
    )
}

/// How a raw peer reads.
#[derive(Clone, Copy)]
enum Pace {
    /// 350 ms after the accept, then one read every 10 ms. The wait is
    /// three and a half ticks, so a sender meets more than one refusal even
    /// when its first full buffer comes late.
    Slow,
    /// Nothing for this long after the accept, then everything at once.
    Stall(Duration),
}

/// A raw `std::net` peer on a small window, reading on its own thread to
/// the end of the stream.
struct Peer {
    port: u16,
    done: mpsc::Receiver<(Vec<u8>, Result<(), ErrorKind>)>,
}

impl Peer {
    fn spawn(pace: Pace) -> Self {
        let listener = small_window_listener();
        let port = listener.local_addr().unwrap().port();
        let (tx, done) = mpsc::channel();
        thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("peer accept");
            s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            thread::sleep(match pace {
                Pace::Slow => ms(350),
                Pace::Stall(d) => d,
            });
            let mut buf = vec![0u8; READ_CHUNK];
            let mut got = Vec::new();
            let end = loop {
                match s.read(&mut buf) {
                    Ok(0) => break Ok(()),
                    Ok(n) => {
                        got.extend_from_slice(&buf[..n]);
                        if let Pace::Slow = pace {
                            thread::sleep(ms(10));
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => break Err(e.kind()),
                }
            };
            let _ = tx.send((got, end));
        });
        Self { port, done }
    }

    fn url(&self, query: &str) -> String {
        format!("tcp://127.0.0.1:{}{query}", self.port)
    }

    /// Every byte the peer read; its reads must have ended at the end of
    /// the stream.
    fn end(self) -> Vec<u8> {
        let (got, end) = self
            .done
            .recv_timeout(scaled(Duration::from_secs(30)))
            .expect("the peer's reads ended");
        assert_eq!(
            end,
            Ok(()),
            "the peer's reads failed after {} bytes",
            got.len()
        );
        got
    }
}

/// How a test's sends met a full buffer.
#[derive(Debug, Default)]
struct Waits {
    backpressure: usize,
    /// The `errno_code` of the first `Backpressure`.
    errno: Option<Option<i32>>,
    /// The longest single send call.
    longest: Duration,
}

impl Waits {
    /// Make one send call, timed.
    fn time<R>(&mut self, call: impl FnOnce() -> R) -> R {
        let t0 = Instant::now();
        let r = call();
        self.longest = self.longest.max(t0.elapsed());
        r
    }

    fn refused(&mut self, errno_code: Option<i32>) {
        self.backpressure += 1;
        self.errno.get_or_insert(errno_code);
    }

    /// The precondition, asserted on Windows: a send was refused with
    /// `Backpressure`, the retry that sent bytes twice there. As measured,
    /// Windows took each send whole or refused it. Linux and macOS also take
    /// part of a send and the rest waits inside it, and Linux's self-tuning
    /// send buffer can take a whole test's stream at once, so there it is
    /// printed only.
    fn check(&self, what: &str) {
        eprintln!("{what}: {self:?}");
        if cfg!(windows) {
            assert!(
                self.backpressure > 0,
                "vacuous: {what} met no Backpressure: {self:?}"
            );
        }
    }
}

/// What a run of sends did.
#[derive(Debug, Default)]
struct Sent {
    /// Bytes of the sends that succeeded.
    bytes: usize,
    waits: Waits,
}

/// Send `data` in `msg`-byte slices, retrying `Backpressure` as the contract
/// allows, until it is all sent or `until` has passed.
fn send_retrying<T: Transport + ?Sized>(
    t: &mut T,
    data: &[u8],
    msg: usize,
    until: Option<Instant>,
) -> Sent {
    let mut sent = Sent::default();
    'all: for chunk in data.chunks(msg) {
        loop {
            if until.is_some_and(|u| Instant::now() >= u) {
                break 'all;
            }
            match sent.waits.time(|| t.send_bytes(chunk)) {
                Ok(()) => {
                    sent.bytes += chunk.len();
                    break;
                }
                Err(TransportError::Backpressure { errno_code, .. }) => {
                    sent.waits.refused(errno_code);
                }
                Err(e) => panic!("send after {} bytes: {e:?}", sent.bytes),
            }
        }
    }
    sent
}

/// A slow peer reads every byte once, in order, whatever the sends it
/// refused; on Windows the refused send reports the socket's own timeout
/// code (10060, `WSAETIMEDOUT`), as it did before.
fn slow_peer_reads_each_byte_once(query: &str, msg: usize, total: usize) {
    let peer = Peer::spawn(Pace::Slow);
    let mut t = TcpTransport::connect(&peer.url(query)).expect("connect");
    let data = numbered(total);
    let sent = send_retrying(&mut t, &data, msg, None);
    Transport::close(&mut t);
    let got = peer.end();
    sent.waits.check(&format!("{msg}-byte sends{query}"));
    assert!(got == data, "{}", departure(&got, &data));
    if let Some(errno) = sent.waits.errno {
        if cfg!(windows) {
            assert_eq!(errno, Some(10060), "the refused send's errno_code");
        } else {
            assert!(errno.is_some(), "the refused send's errno_code");
        }
    }
}

#[test]
fn a_refused_bundle_is_sent_once_loopback() {
    slow_peer_reads_each_byte_once("", BUNDLE, BUNDLE * BUNDLES);
}

#[test]
fn a_refused_bundle_on_a_small_send_buffer_is_sent_once_loopback() {
    slow_peer_reads_each_byte_once("?sndbuf=4096", BUNDLE, BUNDLE * BUNDLES);
}

#[test]
fn a_refused_64k_message_is_sent_once_loopback() {
    slow_peer_reads_each_byte_once("", BIG, 2 << 20);
}

/// A peer that reads nothing for 2.5 s while the sender sends for 2 s and
/// closes: the peer then reads exactly what the sender counted as sent (on
/// Windows each refused send used to stay queued as well).
fn a_stalled_peer_reads_what_was_counted(msg: usize) {
    let peer = Peer::spawn(Pace::Stall(ms(2500)));
    let mut t = TcpTransport::connect(&peer.url("")).expect("connect");
    let data = numbered(16 << 20);
    let sent = send_retrying(&mut t, &data, msg, Some(Instant::now() + ms(2000)));
    let counted = t.stats().bytes_sent;
    Transport::close(&mut t);
    let got = peer.end();
    sent.waits
        .check(&format!("{msg}-byte sends to a stalled peer"));
    assert_eq!(counted, sent.bytes as u64, "the transport's own count");
    assert!(
        got == data[..sent.bytes],
        "{}",
        departure(&got, &data[..sent.bytes])
    );
}

#[test]
fn a_stalled_peer_reads_the_bundles_counted_as_sent_loopback() {
    a_stalled_peer_reads_what_was_counted(BUNDLE);
}

#[test]
fn a_stalled_peer_reads_the_64k_messages_counted_as_sent_loopback() {
    a_stalled_peer_reads_what_was_counted(BIG);
}

fn is_backpressure(e: &TransportError) -> bool {
    matches!(e, TransportError::Backpressure { .. })
}

/// `Sender` keeps a bundle the transport refused and sends it first at the
/// next `flush`: the peer reads each packet once, as many as the shell
/// counted.
#[test]
fn a_sender_sends_a_refused_bundle_once_loopback() {
    let peer = Peer::spawn(Pace::Slow);
    let t = TcpTransport::connect(&peer.url("")).expect("connect");
    let mut s = Sender::new(t, SenderConfig::default());
    let data = numbered(BUNDLE * BUNDLES);
    let mut waits = Waits::default();
    // Count a `Backpressure`; any other error fails the test.
    let busy = |waits: &mut Waits, e: tst_pipeline::SenderError| match e.source {
        SenderErrorSource::Transport(TransportError::Backpressure { errno_code, .. }) => {
            waits.refused(errno_code);
        }
        other => panic!("send: {other}"),
    };
    let flush = |s: &mut Sender<TcpTransport>, waits: &mut Waits| {
        while let Err(e) = waits.time(|| s.flush()) {
            busy(waits, e);
        }
    };
    for b in data.chunks(BUNDLE) {
        if let Err(e) = waits.time(|| s.send_ts(b)) {
            busy(&mut waits, e);
            flush(&mut s, &mut waits);
        }
    }
    flush(&mut s, &mut waits);
    let packets = s.stats().packets_sent;
    s.close();
    let got = peer.end();
    waits.check("Sender");
    assert_eq!(packets * 188, data.len() as u64, "the shell's own count");
    assert!(got == data, "{}", departure(&got, &data));
}

/// `MuxSender` keeps what the transport refused in its own queue: the peer
/// reads exactly the shell's `bytes_sent`, in whole packets.
#[test]
fn a_mux_sender_sends_a_refused_chunk_once_loopback() {
    let peer = Peer::spawn(Pace::Slow);
    let t = TcpTransport::connect(&peer.url("")).expect("connect");
    let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
    prog.add_video(0x1011, VideoCodec::H264);
    let mut b = MuxerConfig::builder();
    b.add_program(prog.build());
    let m = MuxSender::new(t, b.build().expect("config")).expect("mux sender");
    let busy = |e: &tst_pipeline::MuxSenderError| e.kind == ShellErrorKind::Backpressure;
    let mut waits = Waits::default();
    let mut au = vec![0xBBu8; 12 * 1024];
    let mut pts = Pts90khz::new(0);
    for i in 0..42u32 {
        au[..5].copy_from_slice(&[0, 0, 0, 1, if i == 0 { 0x65 } else { 0x41 }]);
        pts = Pts90khz::new(i64::from(i) * 3000);
        loop {
            match waits.time(|| m.send_video(&au, pts, i == 0)) {
                Ok(()) => break,
                // Not taken: push it again.
                Err(e) if busy(&e) && e.input_consumed == Some(false) => waits.refused(None),
                // Taken and kept: the next call sends it first.
                Err(e) if busy(&e) => {
                    waits.refused(None);
                    break;
                }
                Err(e) => panic!("push: {e}"),
            }
        }
    }
    let deadline = Instant::now() + scaled(Duration::from_secs(20));
    while m.stats().pending_bytes_queued > 0 {
        match waits.time(|| m.tick(1, pts)) {
            Ok(()) => {}
            Err(e) if busy(&e) => waits.refused(None),
            Err(e) => panic!("tick: {e}"),
        }
        assert!(Instant::now() < deadline, "the shell's queue never emptied");
    }
    let counted = m.stats().bytes_sent;
    m.close();
    let got = peer.end();
    waits.check("MuxSender");
    assert_eq!(got.len() as u64, counted, "the shell's own count");
    assert!(
        got.chunks(188).all(|p| p.len() == 188 && p[0] == 0x47),
        "not whole TS packets"
    );
}

/// How a peer that never reads ends its connection.
enum PeerEnd {
    Close,
    Reset,
}

/// One send call of a [`Parked`] sender.
struct Call {
    began: Instant,
    ended: Instant,
    result: Result<(), TransportError>,
}

/// A sender on a 4 KiB send buffer sending bundles from its own thread to a
/// peer that never reads, until a send ends other than `Ok` or
/// `Backpressure`.
struct Parked {
    t0: Instant,
    refused: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// When the send in progress began, in ms since `t0` plus one; 0 between
    /// sends.
    in_send: std::sync::Arc<std::sync::atomic::AtomicU64>,
    done: mpsc::Receiver<(Vec<Call>, bool)>,
    sender: thread::JoinHandle<()>,
    peer_end: mpsc::Sender<PeerEnd>,
    /// When the peer's socket was gone.
    peer_gone: mpsc::Receiver<Instant>,
    cancel: tst_tcp::TcpCancelHandle,
}

impl Parked {
    fn start() -> Self {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

        let listener = small_window_listener();
        let port = listener.local_addr().unwrap().port();
        let (peer_end, end_rx) = mpsc::channel::<PeerEnd>();
        let (gone_tx, peer_gone) = mpsc::channel();
        thread::spawn(move || {
            let (s, _) = listener.accept().expect("peer accept");
            let end = end_rx
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or(PeerEnd::Close);
            if let PeerEnd::Reset = end {
                socket2::SockRef::from(&s)
                    .set_linger(Some(Duration::ZERO))
                    .expect("zero linger");
            }
            drop(s);
            let _ = gone_tx.send(Instant::now());
        });
        let mut t =
            TcpTransport::connect(&format!("tcp://127.0.0.1:{port}?sndbuf=4096")).expect("connect");
        let cancel = t.cancel_handle();
        let t0 = Instant::now();
        let refused = Arc::new(AtomicUsize::new(0));
        let in_send = Arc::new(AtomicU64::new(0));
        let (done_tx, done) = mpsc::channel();
        let sender = {
            let (refused, in_send) = (Arc::clone(&refused), Arc::clone(&in_send));
            thread::spawn(move || {
                let bundle = numbered(BUNDLE);
                let mut calls = Vec::new();
                loop {
                    let began = Instant::now();
                    in_send.store(
                        began.duration_since(t0).as_millis() as u64 + 1,
                        Ordering::SeqCst,
                    );
                    let result = t.send_bytes(&bundle);
                    in_send.store(0, Ordering::SeqCst);
                    let last = !matches!(result, Ok(()) | Err(TransportError::Backpressure { .. }));
                    if matches!(result, Err(TransportError::Backpressure { .. })) {
                        refused.fetch_add(1, Ordering::SeqCst);
                    }
                    if result.is_err() {
                        calls.push(Call {
                            began,
                            ended: Instant::now(),
                            result,
                        });
                    }
                    if last {
                        break;
                    }
                }
                let _ = done_tx.send((calls, Transport::is_alive(&t)));
            })
        };
        Self {
            t0,
            refused,
            in_send,
            done,
            sender,
            peer_end,
            peer_gone,
            cancel,
        }
    }

    fn refused(&self) -> usize {
        self.refused.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Wait until the send can do nothing but wait: three sends were
    /// refused, or one send has waited three ticks with part of its bundle
    /// taken (Linux and macOS can take part of a send).
    fn wait(&self) {
        let ticks = TICK.as_millis() as u64;
        let parked = || {
            let since = self.in_send.load(std::sync::atomic::Ordering::SeqCst);
            since != 0 && self.t0.elapsed().as_millis() as u64 + 1 >= since + 3 * ticks
        };
        let until = Instant::now() + scaled(Duration::from_secs(20));
        while self.refused() < 3 && !parked() {
            assert!(Instant::now() < until, "the send never parked");
            thread::sleep(ms(5));
        }
    }

    /// The peer ends its connection; returns when its socket was gone.
    fn end_peer(&self, how: PeerEnd) -> Instant {
        self.peer_end.send(how).expect("the peer waits");
        self.peer_gone
            .recv_timeout(Duration::from_secs(5))
            .expect("the peer ended")
    }

    /// The sends that did not succeed, the last one ending the run, and
    /// whether the transport read alive after it.
    fn end(self) -> (Vec<Call>, bool) {
        let r = self
            .done
            .recv_timeout(scaled(Duration::from_secs(5)))
            .expect("the sends ended");
        self.sender.join().unwrap();
        let _ = self.peer_end.send(PeerEnd::Close);
        r
    }
}

/// A send parked against a peer that never reads ends with `ExplicitClose`
/// within about one tick of a cancel from another thread.
#[test]
fn a_cancel_ends_a_send_parked_on_a_full_buffer_within_a_tick_loopback() {
    let parked = Parked::start();
    parked.wait();
    let fired = Instant::now();
    parked.cancel.cancel();
    let refused = parked.refused();
    let (calls, alive) = parked.end();
    let last = calls.last().expect("a last send");
    let woke = last.ended - fired;
    eprintln!(
        "the parked send ended {woke:?} after the cancel ({refused} refused): {:?}",
        last.result
    );
    assert!(
        matches!(last.result, Err(TransportError::ExplicitClose)),
        "{:?}",
        last.result
    );
    assert!(!alive, "a cancelled transport reads dead");
    assert!(
        woke <= scaled(TICK + ms(500)),
        "the parked send ended {woke:?} after the cancel"
    );
}

/// A peer that resets while a send is parked against it ends that send, or
/// at the latest the next one, with `Broken`: no send that begins after the
/// reset is refused with `Backpressure`, and the transport reads dead.
#[test]
fn a_peer_reset_ends_a_parked_send_loopback() {
    let parked = Parked::start();
    parked.wait();
    let refused = parked.refused();
    let reset = parked.end_peer(PeerEnd::Reset);
    let (calls, alive) = parked.end();
    let last = calls.last().expect("a last send");
    let after = last.ended.saturating_duration_since(reset);
    let refused_later: Vec<_> = calls
        .iter()
        .filter(|c| c.began >= reset && is_backpressure(c.result.as_ref().unwrap_err()))
        .map(|c| c.ended - reset)
        .collect();
    eprintln!(
        "the sends ended {after:?} after the reset ({refused} refused before it): {:?}",
        last.result
    );
    assert!(
        matches!(last.result, Err(TransportError::Broken { .. })),
        "{:?}",
        last.result
    );
    assert!(
        refused_later.is_empty(),
        "sends begun after the reset were refused: {refused_later:?}"
    );
    assert!(!alive, "a reset transport reads dead");
    assert!(
        after <= scaled(TICK + ms(500)),
        "the sends ended {after:?} after the reset"
    );
}

/// A small deterministic generator for the receive test's gaps and sizes.
struct Rng(u64);

impl Rng {
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        lo + self.0 % (hi - lo)
    }
}

/// `recv_bytes` over writes with gaps of 50 to 300 ms, so many receives run
/// out their tick: each of eight streams arrives whole, in order. 32 writes
/// keep the slowest stream near 6.4 s of gaps, inside the network group's
/// slow mark (10 s) with room for a runner's oversleeping.
#[test]
fn receives_that_run_out_their_tick_lose_nothing_loopback() {
    const WRITES: usize = 32;
    let streams: Vec<_> = (0..8u64)
        .map(|i| {
            thread::spawn(move || {
                let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind");
                let port = listener.local_addr().unwrap().port();
                let mut rng = Rng(0xDEAD_BEEF ^ ((i + 1) * 0x9E37_79B9));
                let writes: Vec<(u64, usize)> = (0..WRITES)
                    .map(|_| (rng.range(50, 300), rng.range(1, 3000) as usize))
                    .collect();
                let data = numbered(writes.iter().map(|w| w.1).sum());
                let sent = data.clone();
                let writer = thread::spawn(move || {
                    let (mut s, _) = listener.accept().expect("accept");
                    s.set_nodelay(true).unwrap();
                    let mut off = 0;
                    for (gap, n) in writes {
                        thread::sleep(ms(gap));
                        s.write_all(&sent[off..off + n]).expect("write");
                        off += n;
                    }
                    s.shutdown(std::net::Shutdown::Write).expect("shutdown");
                    // Keep the socket until the reader has read the end.
                    thread::sleep(ms(300));
                });
                let mut t =
                    TcpTransport::connect(&format!("tcp://127.0.0.1:{port}")).expect("connect");
                let mut got = Vec::new();
                let mut buf = vec![0u8; BUNDLE];
                let end = loop {
                    match t.recv_bytes(&mut buf) {
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                        Err(e) => break e,
                    }
                };
                writer.join().unwrap();
                (i, got, data, end)
            })
        })
        .collect();
    for h in streams {
        let (i, got, data, end) = h.join().unwrap();
        assert!(
            matches!(
                end,
                TransportError::Broken {
                    cause: BrokenCause::CleanEof,
                    ..
                }
            ),
            "stream {i}: {end:?}"
        );
        assert!(got == data, "stream {i}: {}", departure(&got, &data));
    }
}

#[cfg(feature = "tls")]
mod tls {
    use super::*;
    use std::sync::Arc;
    use tst_tcp::TcpConfig;

    /// A self-signed `localhost` certificate: the server's config and the
    /// client's `ca=` file (kept while the directory lives).
    struct Certs {
        dir: tempfile::TempDir,
        server: Arc<rustls::ServerConfig>,
    }

    impl Certs {
        fn new() -> Self {
            let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
                .expect("self-signed cert");
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::write(dir.path().join("cert.pem"), cert.cert.pem()).expect("write cert.pem");
            let server = tst_core::net::tls::server_config_from_pem(
                cert.cert.pem().as_bytes(),
                cert.signing_key.serialize_pem().as_bytes(),
            )
            .expect("server config");
            Self {
                dir,
                server: Arc::new(server),
            }
        }

        fn url(&self, port: u16, query: &str) -> String {
            format!(
                "tcps://localhost:{port}?ca={}{query}",
                self.dir.path().join("cert.pem").display()
            )
        }
    }

    /// Read to the end of the stream: two reads, nothing for 1.5 s, then the
    /// rest. Returns what was read and the error that ended the reads.
    ///
    /// The second read is the first to reach the socket (the first takes
    /// all the plaintext the handshake's last read left), and a TLS server
    /// writes its session tickets there. A server that wrote them only after
    /// its stall would meet a sender that had already shut its socket down,
    /// whose kernel answers data with a reset.
    fn read_with_a_stall(t: &mut TcpTransport) -> (Vec<u8>, TransportError) {
        let mut buf = vec![0u8; 16 * 1024];
        let mut got = Vec::new();
        let mut reads = 0;
        let end = loop {
            match t.recv_bytes(&mut buf) {
                Ok(n) => {
                    got.extend_from_slice(&buf[..n]);
                    reads += 1;
                    if reads == 2 {
                        thread::sleep(ms(1500));
                    }
                }
                Err(e) => break e,
            }
        };
        (got, end)
    }

    /// A `tcps://` receiver on a small window that reads with a stall, on
    /// its own thread.
    fn stalling_tls_receiver(certs: &Certs) -> (u16, mpsc::Receiver<(Vec<u8>, TransportError)>) {
        let listener = small_window_listener();
        let port = listener.local_addr().unwrap().port();
        let server = Arc::clone(&certs.server);
        let (done_tx, done) = mpsc::channel();
        thread::spawn(move || {
            let (s, addr) = listener.accept().expect("peer accept");
            let mut conn = tst_tcp::tls::accept_tls(s, addr, &TcpConfig::default(), server)
                .expect("accept_tls");
            let _ = done_tx.send(read_with_a_stall(&mut conn));
        });
        (port, done)
    }

    /// `tcps://` to a peer that reads twice, then nothing for 1.5 s, then
    /// the rest: the peer decrypts every byte once, in order,
    /// and the stream ends with `close_notify`. On Windows a TLS record
    /// written twice ended the stream with a decrypt error.
    #[test]
    fn a_tls_stream_through_a_stalled_peer_arrives_whole_loopback() {
        let certs = Certs::new();
        let (port, done) = stalling_tls_receiver(&certs);
        let mut t = TcpTransport::connect(&certs.url(port, "")).expect("connect");
        let data = numbered(BUNDLE * 4000);
        let sent = send_retrying(&mut t, &data, BUNDLE, None);
        Transport::close(&mut t);
        let (got, end) = done
            .recv_timeout(scaled(Duration::from_secs(30)))
            .expect("the peer's reads ended");
        sent.waits.check("tcps:// sends to a stalled peer");
        assert!(
            matches!(
                end,
                TransportError::Broken {
                    cause: BrokenCause::CleanEof,
                    ..
                }
            ),
            "the stream did not end with close_notify after {} bytes: {end:?}",
            got.len()
        );
        assert!(got == data, "{}", departure(&got, &data));
    }

    /// The same the other way round: an accepted `tcps://` transport, whose
    /// first send drives the server's handshake, sends to a client that
    /// reads twice, then nothing for 1.5 s, then the rest. The stream is
    /// larger than Linux's largest send buffer (4 MiB by default) and the
    /// client's window together, so the sends outlast the stall.
    #[test]
    fn a_tls_server_sending_to_a_stalled_client_arrives_whole_loopback() {
        let certs = Certs::new();
        let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let url = certs.url(port, "");
        let client = thread::spawn(move || {
            let mut t = TcpTransport::connect(&url).expect("connect");
            read_with_a_stall(&mut t)
        });
        let (s, addr) = listener.accept().expect("accept");
        let mut t =
            tst_tcp::tls::accept_tls(s, addr, &TcpConfig::default(), Arc::clone(&certs.server))
                .expect("accept_tls");
        let data = numbered(BUNDLE * 8000);
        let sent = send_retrying(&mut t, &data, BUNDLE, None);
        Transport::close(&mut t);
        let (got, end) = client.join().expect("the client's reads ended");
        sent.waits.check("tcps:// server sends to a stalled client");
        assert!(
            matches!(
                end,
                TransportError::Broken {
                    cause: BrokenCause::CleanEof,
                    ..
                }
            ),
            "the stream did not end with close_notify after {} bytes: {end:?}",
            got.len()
        );
        assert!(got == data, "{}", departure(&got, &data));
    }

    /// An ordinary close of a `tcps://` sender while its receiver reads
    /// nothing returns within about one tick. It writes what rustls still
    /// holds and the `close_notify` once; the receiver, reading on later,
    /// gets a prefix of what the sends accepted and then a truncated stream
    /// (the records not yet written are lost), never a decrypt error.
    #[test]
    fn an_ordinary_close_while_the_peer_stalls_reports_a_truncation_loopback() {
        let certs = Certs::new();
        let (port, done) = stalling_tls_receiver(&certs);
        let mut t = TcpTransport::connect(&certs.url(port, "")).expect("connect");
        let data = numbered(BUNDLE * 4000);
        let mut sent = Sent::default();
        let until = Instant::now() + scaled(Duration::from_secs(10));
        for chunk in data.chunks(BUNDLE) {
            if sent.waits.backpressure >= 3 {
                break;
            }
            assert!(
                Instant::now() < until,
                "no third Backpressure: {:?}",
                sent.waits
            );
            loop {
                match sent.waits.time(|| t.send_bytes(chunk)) {
                    Ok(()) => {
                        sent.bytes += chunk.len();
                        break;
                    }
                    Err(TransportError::Backpressure { errno_code, .. }) => {
                        sent.waits.refused(errno_code);
                        if sent.waits.backpressure >= 3 {
                            break;
                        }
                    }
                    Err(e) => panic!("send after {} bytes: {e:?}", sent.bytes),
                }
            }
        }
        let t0 = Instant::now();
        Transport::close(&mut t);
        let took = t0.elapsed();
        let (got, end) = done
            .recv_timeout(scaled(Duration::from_secs(30)))
            .expect("the peer's reads ended");
        eprintln!(
            "close took {took:?}; the sends accepted {} bytes, the peer read {}, then {end:?}",
            sent.bytes,
            got.len()
        );
        assert!(took <= scaled(TICK + ms(500)), "close took {took:?}");
        assert!(got.len() <= sent.bytes, "the peer read more than was sent");
        assert!(
            got == data[..got.len()],
            "{}",
            departure(&got, &data[..sent.bytes])
        );
        match &end {
            TransportError::Broken {
                msg,
                errno_code: None,
                cause: BrokenCause::Unspecified,
            } if msg.contains("unexpected end of file") => {}
            other => panic!("not a truncated stream: {other:?}"),
        }
    }
}
