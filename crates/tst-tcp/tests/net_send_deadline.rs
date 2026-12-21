//! A `tcp://` or `tcps://` send that reports `Backpressure` has taken
//! nothing, so the retry the contract allows puts each byte on the wire
//! once; a receive that runs out its tick has taken nothing either.
//!
//! On Windows a blocking send that ran out its socket timeout had already
//! queued its bytes, so every retry sent them twice (and over `tcps://` the
//! peer failed the stream with a decrypt error). On Windows each send test
//! fails as vacuous when none of its sends was refused with `Backpressure`:
//! a send that never waited proves nothing here. Elsewhere the count is
//! printed (see `Waits::check`).
//!
//! Every peer that reads late or slowly sets a 4 KiB receive buffer on its
//! LISTENING socket, so each accepted connection advertises a small window
//! from the handshake on (a buffer shrunk after `accept` comes too late).
//!
//! Every test carries `loopback` in its name, so nextest runs it in the
//! serialised `network` group.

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

/// How a raw peer reads.
#[derive(Clone, Copy)]
enum Pace {
    /// 200 ms after the accept, then one read every 10 ms.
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
                Pace::Slow => ms(200),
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
    /// `Backpressure`, the retry that sent bytes twice there. Windows takes a
    /// send whole or refuses it. Linux and macOS also take part of a send and
    /// the rest waits inside it, and Linux's self-tuning send buffer can take
    /// a whole test's stream at once, so there it is printed only.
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

/// A send parked against a peer that never reads ends with `ExplicitClose`
/// within about one tick of a cancel from another thread. The cancel fires
/// only once the send can do nothing but wait: three sends were refused, or
/// one send has waited three ticks with part of its bundle taken (Linux and
/// macOS can take part of a send; Windows takes it whole or refuses it).
#[test]
fn a_cancel_ends_a_send_parked_on_a_full_buffer_within_a_tick_loopback() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    let listener = small_window_listener();
    let port = listener.local_addr().unwrap().port();
    let (hold_tx, hold_rx) = mpsc::channel::<()>();
    let peer = thread::spawn(move || {
        let (s, _) = listener.accept().expect("peer accept");
        let _ = hold_rx.recv_timeout(Duration::from_secs(30));
        drop(s);
    });
    let mut t =
        TcpTransport::connect(&format!("tcp://127.0.0.1:{port}?sndbuf=4096")).expect("connect");
    let cancel = t.cancel_handle();
    let t0 = Instant::now();
    let since_t0 = move || t0.elapsed().as_millis() as u64;
    let refused = Arc::new(AtomicUsize::new(0));
    // When the send in progress began, in ms since `t0` plus one; 0 between sends.
    let in_send = Arc::new(AtomicU64::new(0));
    let (done_tx, done_rx) = mpsc::channel();
    let sender = {
        let (refused, in_send) = (Arc::clone(&refused), Arc::clone(&in_send));
        thread::spawn(move || {
            let bundle = numbered(BUNDLE);
            let r = loop {
                in_send.store(since_t0() + 1, Ordering::SeqCst);
                let r = t.send_bytes(&bundle);
                in_send.store(0, Ordering::SeqCst);
                match r {
                    Ok(()) => {}
                    Err(e) if is_backpressure(&e) => {
                        refused.fetch_add(1, Ordering::SeqCst);
                    }
                    other => break other,
                }
            };
            let _ = done_tx.send((r, Transport::is_alive(&t)));
        })
    };
    let ticks = TICK.as_millis() as u64;
    let parked = |since: u64| since != 0 && since_t0() + 1 >= since + 3 * ticks;
    let fill_until = Instant::now() + scaled(Duration::from_secs(20));
    while refused.load(Ordering::SeqCst) < 3 && !parked(in_send.load(Ordering::SeqCst)) {
        assert!(Instant::now() < fill_until, "the send never parked");
        thread::sleep(ms(5));
    }
    let fired = Instant::now();
    cancel.cancel();
    let (r, alive) = done_rx
        .recv_timeout(scaled(Duration::from_secs(5)))
        .expect("the cancel ended the parked send");
    let woke = fired.elapsed();
    sender.join().unwrap();
    let _ = hold_tx.send(());
    peer.join().unwrap();
    eprintln!(
        "the parked send ended {woke:?} after the cancel ({} refused): {r:?}",
        refused.load(Ordering::SeqCst)
    );
    assert!(matches!(r, Err(TransportError::ExplicitClose)), "{r:?}");
    assert!(!alive, "a cancelled transport reads dead");
    assert!(
        woke <= scaled(TICK + ms(500)),
        "the parked send ended {woke:?} after the cancel"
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
/// out their tick: each of eight streams arrives whole, in order.
#[test]
fn receives_that_run_out_their_tick_lose_nothing_loopback() {
    const WRITES: usize = 48;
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

    /// `tcps://` to a peer that reads one record's worth, then nothing for
    /// 1.5 s, then the rest: the peer decrypts every byte once, in order,
    /// and the stream ends with `close_notify`. On Windows a TLS record
    /// written twice ended the stream with a decrypt error.
    #[test]
    fn a_tls_stream_through_a_stalled_peer_arrives_whole_loopback() {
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
        let (done_tx, done) = mpsc::channel();
        thread::spawn(move || {
            let (s, addr) = listener.accept().expect("peer accept");
            let mut conn =
                tst_tcp::tls::accept_tls(s, addr, &TcpConfig::default(), Arc::new(server))
                    .expect("accept_tls");
            let mut buf = vec![0u8; 16 * 1024];
            let mut got = Vec::new();
            let end = loop {
                match conn.recv_bytes(&mut buf) {
                    Ok(n) => {
                        let first = got.is_empty();
                        got.extend_from_slice(&buf[..n]);
                        if first {
                            thread::sleep(ms(1500));
                        }
                    }
                    Err(e) => break e,
                }
            };
            let _ = done_tx.send((got, end));
        });
        let url = format!("tcps://localhost:{port}?ca={}", ca.display());
        let mut t = TcpTransport::connect(&url).expect("connect");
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
}
