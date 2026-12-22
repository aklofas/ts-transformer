//! Integration tests for `proxy::run`: transparent relay (byte
//! transparency at loss=0), scheduled outage windows, phase-scheduled
//! impairment (the echoed phase table and per-phase counters), a lost
//! final stats write failing the run, and an end-to-end SRT-through-proxy cell
//! (SRT's own retransmission recovering from a lossy/jittered link).
//!
//! # nextest group placement
//!
//! The binary is `net_proxy`, so `.config/nextest.toml`'s `binary(/^net_/)`
//! filter puts every test here in the single-threaded `network` group with
//! its 10 s period / 2 terminate budget (20 s hard kill; 40 s on Windows via
//! the platform override). The tests still use ephemeral OS-assigned ports
//! and generous tolerances (or no wall-clock assertion at all): the group
//! removes contention from sibling network tests, not CPU load from the
//! parallel non-network ones. `transparent_relay_preserves_order_and_bytes`
//! once flaked on a fixed 3 s window against a sleep-paced send loop; it is
//! now sender-completion-driven with an explicitly stopped proxy, which is
//! the deterministic shape to copy.
//! [`srt_background_reconnect_keeps_producing_through_an_outage`]'s doc
//! comment accounts for its time against the 20 s kill.
//!
//! Deterministic-test policy (mirrors `tests/net_loopback.rs`/`tests/
//! net_serve.rs`): ports are ephemeral, and the socket
//! the OS gave one to keeps it (none is picked with a throwaway bind);
//! `proxy::run`'s `on_bound` callback (not stdout-JSON parsing) is how
//! these tests learn the proxy's actual listen port; every thread join
//! is timeout-bounded, never a bare `.join()`.

use std::cell::Cell;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tst_interop::impair::ImpairConfig;
use tst_interop::report_types::CellMetrics;
use tst_interop::verify::KlvExpect;
use tst_interop::{profiles, proxy, recv, send, transport};
use tst_pipeline::ManagedStatsHandle;

/// Receive-buffer size every UDP socket on a relay path in this file asks
/// for: the proxy's listen socket (through `proxy::run`'s `rcvbuf`, the
/// knob stress.sh sizes from the keyframe burst) and the destination
/// socket a test drains.
///
/// These tests assert loss-free loopback UDP, which no OS guarantees: a
/// datagram is dropped the moment the receiving socket's buffer is full
/// and the reading thread has not been scheduled. A descheduled reader
/// overflowing a default-sized receive buffer loses a datagram mid-stream;
/// windows-msvc runners default to a 64 KiB UDP buffer, which a
/// paced 500-datagram stream can fill within one timeslice. 1 MiB
/// is far above any burst here (500 datagrams of a dozen bytes, with
/// per-datagram kernel accounting) and costs nothing; Linux silently
/// clamps a request above `net.core.rmem_max`, so the applied size is
/// read back and logged rather than asserted.
const RELAY_RCVBUF: usize = 1 << 20;

/// Apply [`RELAY_RCVBUF`] to a test's own receive socket, logging the
/// size the OS actually applied (the proxy logs its own the same way).
fn widen_rcvbuf(sock: &UdpSocket, what: &str) {
    let sr = socket2::SockRef::from(sock);
    sr.set_recv_buffer_size(RELAY_RCVBUF)
        .unwrap_or_else(|e| panic!("{what}: set_recv_buffer_size({RELAY_RCVBUF}): {e}"));
    let applied = sr
        .recv_buffer_size()
        .unwrap_or_else(|e| panic!("{what}: recv_buffer_size: {e}"));
    eprintln!("{what}: rcvbuf requested={RELAY_RCVBUF} applied={applied}");
}

/// An SRT listener on a port the OS picked, bound before the relay, the
/// proxy and the sender take ports of their own.
///
/// The listener keeps the port it was given. A port picked with a throwaway
/// socket and named in the listener's URL is free until the receiver's
/// thread binds it, and one of the others can be handed it meanwhile.
/// Picking it after the relay and the proxy have bound would only narrow
/// that: the sender's dial, and any other process, still take ephemeral
/// ports. `conntimeo_ms` bounds each wait for a connection.
fn bind_srt_receiver(conntimeo_ms: u32) -> transport::BoundRecv {
    transport::make_recv_bound(&format!(
        "srt://127.0.0.1:0?mode=listener&conntimeo={conntimeo_ms}"
    ))
    .expect("bind the SRT listener")
}

/// Poll `handle.is_finished()` until it's done or `timeout` elapses —
/// mirrors `tests/net_loopback.rs::join_with_timeout`.
fn join_with_timeout<T>(handle: thread::JoinHandle<T>, timeout: Duration) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if handle.is_finished() {
            return handle.join().expect("spawned thread panicked");
        }
        assert!(
            Instant::now() < deadline,
            "thread did not finish within {timeout:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Retry `send::run` on a bounded budget — mirrors `tests/net_loopback.rs::
/// send_with_retry` (a failed SRT `connect()` attempt sends no data at
/// all, so retrying the whole call never risks a double/partial send).
fn send_with_retry(
    profile: &profiles::Profile,
    url: &str,
    seconds: f64,
    budget: Duration,
) -> CellMetrics {
    let deadline = Instant::now() + budget;
    loop {
        match send::run(
            profile,
            url,
            seconds,
            None,
            false,
            tst_interop::fixtures::AuSizeMode::Compact,
            tst_interop::fixtures::KlvSet::Compact,
            0,
            None,
        ) {
            Ok(metrics) => return metrics,
            Err(e) => {
                assert!(
                    Instant::now() < deadline,
                    "send::run kept failing until the retry budget ({budget:?}) ran out: {e}"
                );
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// Spawn `proxy::run` on its own thread and block until it reports its
/// bound listen address via `on_bound` — the in-process bound-address
/// discovery these tests use instead of parsing the CLI's stdout JSON
/// line. Also returns the proxy's stop flag: set it to end the relay
/// promptly once a test's traffic is done (tests that simply wait out
/// `run_seconds` ignore it).
///
/// `schedule` mirrors `proxy::run`'s own parameter: `None` is fixed mode
/// (`cfg`'s knobs for the whole run), `Some((seed, phases, phase_s))`
/// runs the generated phase schedule.
fn spawn_proxy(
    listen: SocketAddr,
    forward: SocketAddr,
    cfg: ImpairConfig,
    schedule: Option<(u64, u32, u64)>,
    stats_json: Option<PathBuf>,
    run_seconds: u64,
) -> (
    SocketAddr,
    thread::JoinHandle<Result<proxy::ProxyStats, String>>,
    Arc<AtomicBool>,
) {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let handle = {
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            proxy::run(
                listen,
                forward,
                cfg,
                schedule,
                stats_json,
                Some(run_seconds),
                Some(Box::new(move |addr| {
                    let _ = tx.send(addr);
                })),
                Some(stop),
                Some(RELAY_RCVBUF),
            )
        })
    };
    let bound = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("proxy must report its bound address via on_bound");
    (bound, handle, stop)
}

/// Transparent mode (`ImpairConfig::default()`, i.e. loss/dup/reorder/
/// jitter all off) is the byte-transparent tier's foundation: 500
/// distinct datagrams sent through the proxy must arrive at the real
/// destination in the exact order they were sent, byte-identical.
#[test]
fn transparent_relay_preserves_order_and_bytes() {
    let dest_sock = UdpSocket::bind("127.0.0.1:0").expect("bind destination socket");
    widen_rcvbuf(&dest_sock, "destination");
    dest_sock
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("set_read_timeout");
    let dest_addr = dest_sock.local_addr().expect("destination local_addr");

    // The proxy is stopped explicitly (`proxy_stop`, below) the moment
    // the receiver is done, so `run_seconds` here is only a safety net
    // against a wedged test — NOT a window the traffic has to fit inside.
    // This test's original shape (proxy window 3s, receiver deadline 3s,
    // both fixed before the first send) was its macOS CI flake: 4
    // failures in 2026-08-31..09-04, every one pure tail loss (492-497
    // of 500, in order). The 500 x 500us pacing sleeps below oversleep
    // to a full scheduler timeslice on a loaded runner, the send loop
    // overran 3s, and whichever window expired first truncated the
    // tail. Reproduced locally by widening the pace to 6.5ms/packet:
    // 458/500, same shape.
    let (proxy_addr, proxy_handle, proxy_stop) = spawn_proxy(
        "127.0.0.1:0".parse().unwrap(),
        dest_addr,
        ImpairConfig::default(),
        None,
        None,
        30,
    );

    let payloads: Vec<Vec<u8>> = (0..500u32)
        .map(|i| format!("packet-{i:04}").into_bytes())
        .collect();
    let expected_count = payloads.len();

    // Read on its own thread, CONCURRENTLY with the send loop below,
    // rather than sending all 500 first and only then reading: the
    // latter would let all 500 datagrams pile up in the destination
    // socket's kernel receive buffer before this test ever drains it,
    // risking an overflow-driven loss under a burst this size (see the
    // outage-window test's own note for the closely related "arrival
    // timing gets destroyed by batch-draining" failure mode this same
    // pattern avoids).
    //
    // The receiver's end condition is derived from the SENDER, not the
    // wall clock: it reads until it has every packet, or until the
    // sender has been finished for `TAIL_GRACE` (the in-flight tail has
    // had that long to land). `SAFETY_CAP` only bounds a genuinely
    // broken relay so the failure is a clear message, not a hang.
    let (send_done_tx, send_done_rx) = mpsc::channel::<Instant>();
    let receiver = thread::spawn(move || {
        const TAIL_GRACE: Duration = Duration::from_secs(2);
        const SAFETY_CAP: Duration = Duration::from_secs(20);
        let started = Instant::now();
        let mut received = Vec::with_capacity(expected_count);
        let mut buf = [0u8; 256];
        let mut send_done_at: Option<Instant> = None;
        while received.len() < expected_count {
            if send_done_at.is_none() {
                send_done_at = send_done_rx.try_recv().ok();
            }
            if send_done_at.is_some_and(|t| t.elapsed() >= TAIL_GRACE) {
                break;
            }
            assert!(
                started.elapsed() < SAFETY_CAP,
                "receiver hit its {SAFETY_CAP:?} safety cap with {}/{expected_count} packets",
                received.len()
            );
            match dest_sock.recv(&mut buf) {
                Ok(n) => received.push(buf[..n].to_vec()),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => panic!("recv error: {e}"),
            }
        }
        received
    });

    // A small per-send pace (500us/packet, ~250ms total) rather than
    // firing all 500 in a zero-delay tight loop: this single-threaded
    // proxy's recv/decide/send loop has real per-packet syscall +
    // scheduling overhead, and an instantaneous burst this size can
    // outrun it fast enough to overflow the LISTEN socket's own kernel
    // receive buffer before the proxy ever gets scheduled to drain it —
    // genuine UDP behavior, not a proxy bug, but not what this test
    // means to exercise either (it's checking transparent-mode
    // byte/order fidelity, not this crate's raw burst throughput
    // ceiling).
    //
    // Paced against an ABSOLUTE schedule (the outage-window test's
    // pattern), sleeping only while ahead of it: a late wakeup is
    // absorbed by the following iterations instead of accumulating, so
    // the whole send phase is bounded by ~250ms plus real syscall time —
    // never 500 x (however far one sleep overshoots on a loaded runner).
    const PACE: Duration = Duration::from_micros(500);
    let sender = UdpSocket::bind("127.0.0.1:0").expect("bind sender socket");
    let send_start = Instant::now();
    for (i, p) in payloads.iter().enumerate() {
        sender
            .send_to(p, proxy_addr)
            .expect("send datagram to proxy");
        let target = PACE * (i as u32 + 1);
        let elapsed = send_start.elapsed();
        if target > elapsed {
            thread::sleep(target - elapsed);
        }
    }
    let _ = send_done_tx.send(Instant::now());

    let received = join_with_timeout(receiver, Duration::from_secs(25));

    // Everything the receiver was ever going to see has landed (or the
    // grace expired): end the proxy now and collect its stats.
    proxy_stop.store(true, Ordering::Relaxed);
    let stats =
        join_with_timeout(proxy_handle, Duration::from_secs(10)).expect("proxy::run must succeed");

    assert_eq!(
        received, payloads,
        "a transparent proxy must preserve order and content exactly"
    );

    assert_eq!(stats.forwarded, payloads.len() as u64);
    assert_eq!(stats.dropped, 0);
    assert_eq!(stats.duped, 0);
}

/// The client peer is learned from the FIRST forward-direction datagram
/// only (per `proxy::run`'s own module doc) -- a stray datagram from a
/// third socket later in the session must not re-aim the return path.
/// Regression test for a bug where `client_peer` was unconditionally
/// overwritten on every forward-direction packet.
#[test]
fn spoofed_third_party_datagram_does_not_hijack_the_return_path() {
    let dest_sock = UdpSocket::bind("127.0.0.1:0").expect("bind destination socket");
    dest_sock
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set_read_timeout");
    let dest_addr = dest_sock.local_addr().expect("destination local_addr");

    let (proxy_addr, proxy_handle, _proxy_stop) = spawn_proxy(
        "127.0.0.1:0".parse().unwrap(),
        dest_addr,
        ImpairConfig::default(),
        None,
        None,
        3,
    );

    let real_client = UdpSocket::bind("127.0.0.1:0").expect("bind real client socket");
    real_client
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set_read_timeout");
    let spoofer = UdpSocket::bind("127.0.0.1:0").expect("bind spoofer socket");
    spoofer
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set_read_timeout");

    // Real client's first datagram learns client_peer.
    real_client
        .send_to(b"hello-from-real-client", proxy_addr)
        .expect("send from real client");
    let mut buf = [0u8; 64];
    let n = dest_sock
        .recv(&mut buf)
        .expect("destination must see the real client's datagram");
    assert_eq!(&buf[..n], b"hello-from-real-client");

    // A stray datagram from a THIRD, unrelated socket -- must still be
    // relayed (impairment applies to forward-direction traffic
    // regardless of source), but must NOT re-aim the learned return path.
    spoofer
        .send_to(b"spoofed", proxy_addr)
        .expect("send spoofed datagram");
    let n = dest_sock
        .recv(&mut buf)
        .expect("spoofed datagram must still be relayed");
    assert_eq!(&buf[..n], b"spoofed");

    // The "server" (forward) now replies -- this must reach the REAL
    // client, not the spoofer.
    dest_sock
        .send_to(b"reply", proxy_addr)
        .expect("send reply from destination");

    let n = real_client
        .recv(&mut buf)
        .expect("real client must receive the reply");
    assert_eq!(&buf[..n], b"reply");
    assert!(
        spoofer.recv(&mut buf).is_err(),
        "the spoofer must NOT receive the reply -- the return path must stay aimed at the real client"
    );

    let stats =
        join_with_timeout(proxy_handle, Duration::from_secs(10)).expect("proxy::run must succeed");
    assert_eq!(
        stats.forwarded, 2,
        "both the real and spoofed datagrams were forwarded"
    );
}

/// (Fix-wave regression) A datagram from a NEW source, arriving after
/// the current `client_peer` has gone quiet for longer than
/// `CLIENT_RELEARN_GRACE`, must be treated as a legitimate reconnect —
/// replies must route to the NEW source afterward, not the stale
/// original one. Positive-control twin of the spoofed-datagram test
/// above (that one's spoofer arrives with essentially zero gap and must
/// NOT hijack the path; this one's "new client" arrives after a
/// genuine multi-second quiet gap and MUST take over it) — together
/// they pin exactly the boundary the grace period is meant to draw.
/// Found empirically while developing `recv --managed`: a `send
/// --managed` reconnect after a real SRT-level break uses a brand-new
/// ephemeral source port every attempt (`tst-srt`'s `Socket::
/// connect_with` never explicitly binds a local port first), and the
/// proxy's OLD "learn the first datagram, forever" rule left every
/// reconnect attempt's replies routed to a dead port, so the handshake
/// could never complete no matter how many times either side retried.
#[test]
fn client_relearns_after_a_genuine_quiet_period() {
    let dest_sock = UdpSocket::bind("127.0.0.1:0").expect("bind destination socket");
    dest_sock
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set_read_timeout");
    let dest_addr = dest_sock.local_addr().expect("destination local_addr");

    let (proxy_addr, proxy_handle, _proxy_stop) = spawn_proxy(
        "127.0.0.1:0".parse().unwrap(),
        dest_addr,
        ImpairConfig::default(),
        None,
        None,
        10,
    );

    let original_client = UdpSocket::bind("127.0.0.1:0").expect("bind original client socket");
    original_client
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set_read_timeout");
    let reconnected_client =
        UdpSocket::bind("127.0.0.1:0").expect("bind reconnected client socket");
    reconnected_client
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set_read_timeout");

    // Original client establishes client_peer.
    original_client
        .send_to(b"hello-from-original", proxy_addr)
        .expect("send from original client");
    let mut buf = [0u8; 64];
    let n = dest_sock
        .recv(&mut buf)
        .expect("destination must see the original client's datagram");
    assert_eq!(&buf[..n], b"hello-from-original");

    // Let client_peer go quiet past the grace period — simulates the
    // real gap a genuine SRT peer-idle-timeout break produces (per this
    // module's own doc comment: confirmed empirically to be several
    // seconds, never sub-second — 2.2s sits safely past the proxy's own
    // 1s `CLIENT_RELEARN_GRACE`).
    thread::sleep(Duration::from_millis(2200));

    // "Reconnect": a DIFFERENT source sends forward-direction traffic.
    // A slow runner can delay or lose a loopback datagram, so the send is
    // retried a bounded number of times; a proxy that never re-learns the
    // client still fails once the attempts run out.
    let mut got = None;
    for _ in 0..6 {
        reconnected_client
            .send_to(b"hello-from-reconnect", proxy_addr)
            .expect("send from reconnected client");
        if let Ok(n) = dest_sock.recv(&mut buf) {
            got = Some(n);
            break;
        }
    }
    let n = got.expect("destination must see the reconnected client's datagram");
    assert_eq!(&buf[..n], b"hello-from-reconnect");

    // The reply must now route to the RECONNECTED client, not the
    // stale original one.
    let mut got = None;
    for _ in 0..6 {
        dest_sock
            .send_to(b"reply", proxy_addr)
            .expect("send reply from destination");
        if let Ok(n) = reconnected_client.recv(&mut buf) {
            got = Some(n);
            break;
        }
    }
    let n = got.expect("reconnected client must receive the reply after a genuine reconnect");
    assert_eq!(&buf[..n], b"reply");
    assert!(
        original_client.recv(&mut buf).is_err(),
        "the stale original client must NOT receive the reply after a genuine reconnect"
    );

    let stats =
        join_with_timeout(proxy_handle, Duration::from_secs(10)).expect("proxy::run must succeed");
    assert!(
        stats.forwarded >= 2,
        "both the original and reconnected datagrams were forwarded (got {})",
        stats.forwarded
    );
}

/// A client that dials again from a fresh port gets its answers well
/// before that attempt ends, even when the attempt before it lasted just
/// long enough to take the return path.
///
/// This is the shape of a managed SRT sender's re-dial: a handshake every
/// 250 ms for the 2 s of its connect timeout, then a new attempt from a
/// new port. The first attempt's last handshakes come more than 2 s after
/// the old connection's last packet, so a grace of 2 s hands them the
/// return path just as the attempt ends, and the second attempt then waits
/// out another 2 s while its answers go to the dead port.
///
/// The spacing is a lower bound (`sleep` never returns early), and a longer
/// quiet only makes the proxy follow the new port sooner.
#[test]
fn a_second_redial_is_answered_well_before_it_ends() {
    /// Handshakes in one attempt, and the time between two of them.
    const HANDSHAKES: u32 = 8;
    const SPACING: Duration = Duration::from_millis(250);
    /// From the old connection's last packet to the first attempt.
    const TO_FIRST_DIAL: Duration = Duration::from_millis(400);
    /// From the first attempt's last handshake to the second attempt.
    const TO_SECOND_DIAL: Duration = Duration::from_millis(450);
    /// The second attempt's handshake that must have been answered at the
    /// latest: it leaves two more to finish a connection.
    const ANSWERED_BY: u32 = 6;

    let listener = UdpSocket::bind("127.0.0.1:0").expect("bind listener socket");
    listener
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set_read_timeout");
    let (proxy_addr, proxy_handle, proxy_stop) = spawn_proxy(
        "127.0.0.1:0".parse().unwrap(),
        listener.local_addr().expect("listener local_addr"),
        ImpairConfig::default(),
        None,
        None,
        15,
    );
    let client = |what: &str| {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("bind {what}: {e}"));
        sock.set_nonblocking(true)
            .unwrap_or_else(|e| panic!("{what} set_nonblocking: {e}"));
        sock
    };
    let old = client("old connection");
    let first = client("first attempt");
    let second = client("second attempt");
    let mut buf = [0u8; 64];
    let mut relay = |from: &UdpSocket| {
        from.send_to(b"handshake", proxy_addr)
            .expect("send through the proxy");
        listener
            .recv(&mut buf)
            .expect("the listener must see every datagram");
        listener
            .send_to(b"answer", proxy_addr)
            .expect("answer through the proxy");
    };

    relay(&old);
    thread::sleep(TO_FIRST_DIAL);
    for n in 1..=HANDSHAKES {
        relay(&first);
        if n < HANDSHAKES {
            thread::sleep(SPACING);
        }
    }
    thread::sleep(TO_SECOND_DIAL);
    let mut answered_at = None;
    for n in 1..=HANDSHAKES {
        relay(&second);
        // Read after the spacing, which is ample for an answer over loopback.
        thread::sleep(SPACING);
        if second.recv(&mut [0u8; 64]).is_ok() {
            answered_at = Some(n);
            break;
        }
    }

    proxy_stop.store(true, Ordering::Relaxed);
    join_with_timeout(proxy_handle, Duration::from_secs(5)).expect("proxy::run must succeed");
    assert!(
        answered_at.is_some_and(|n| n <= ANSWERED_BY),
        "the second attempt must be answered by handshake {ANSWERED_BY} of {HANDSHAKES}, \
         got {answered_at:?}"
    );
}

/// `outage_period_s=2, outage_dur_s=1` at 10Hz for ~6s (3 full periods):
/// the receiver must observe MULTIPLE periodic ~1s gaps where the outage
/// windows suppressed traffic — not just one contiguous pause — and the
/// stats JSON written at exit must agree with `proxy::run`'s own
/// returned counters.
///
/// Three periods (not two) is deliberate: a single-max-gap check can't
/// tell "period=2s,dur=1s repeating" apart from a proxy bug that (say)
/// computed `elapsed_ms` from the wrong reference instant and produced
/// one contiguous ~2s pause instead of two separate ~1s ones — both
/// shapes have the same max gap and roughly the same drop fraction. This
/// test instead asserts on the COUNT of qualifying gaps. A gap only
/// shows up in `arrivals.windows(2)` when there's a real delivery both
/// immediately before AND after it (the very first and very last outage
/// windows the send loop happens to straddle are NOT bounded this way,
/// since there's no prior/subsequent arrival to diff against) — so with
/// only 2 periods (one interior down window) an unlucky phase alignment
/// could leave zero or one FULLY interior down window observable
/// regardless of correctness. 3 periods guarantees at least 2 fully
/// interior down windows land inside the observed arrivals no matter
/// where in the cycle the send loop happens to start (worked through in
/// the review-fix report).
#[test]
fn outage_windows_produce_periodic_gaps() {
    let dest_sock = UdpSocket::bind("127.0.0.1:0").expect("bind destination socket");
    dest_sock
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("set_read_timeout");
    let dest_addr = dest_sock.local_addr().expect("destination local_addr");

    let stats_path = std::env::temp_dir().join(format!(
        "tst-interop-proxy-outage-stats-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before UNIX_EPOCH")
            .as_nanos(),
    ));

    let cfg = ImpairConfig {
        outage_period_s: Some(2),
        outage_dur_s: 1,
        ..ImpairConfig::default()
    };
    let (proxy_addr, proxy_handle, _proxy_stop) = spawn_proxy(
        "127.0.0.1:0".parse().unwrap(),
        dest_addr,
        cfg,
        None,
        Some(stats_path.clone()),
        8,
    );

    const HZ: u32 = 10;
    const TOTAL: u32 = HZ * 6; // ~6s at 10Hz -- 3 full outage periods, see the test's own doc comment
    // Send window is ~6s; give the collector a further 2s margin past
    // that for the last few packets' proxy-relay + wire latency to
    // land. Runs on its own thread, CONCURRENTLY with the paced send
    // loop below — reading only AFTER the send loop finished would just
    // batch-drain whatever piled up in the kernel receive buffer over
    // the whole 6s window, and every arrival would then read back nearly
    // simultaneously: the real wall-clock gaps this test's assertions
    // depend on only exist if arrivals are timestamped as they actually
    // land, not after the fact.
    let collect_for = Duration::from_secs(6) + Duration::from_secs(2);
    let receiver = thread::spawn(move || {
        let deadline = Instant::now() + collect_for;
        let mut arrivals: Vec<Instant> = Vec::new();
        let mut buf = [0u8; 16];
        while Instant::now() < deadline {
            match dest_sock.recv(&mut buf) {
                Ok(_) => arrivals.push(Instant::now()),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => panic!("recv error: {e}"),
            }
        }
        arrivals
    });

    let sender = UdpSocket::bind("127.0.0.1:0").expect("bind sender socket");
    let send_start = Instant::now();
    for i in 0..TOTAL {
        sender
            .send_to(&i.to_le_bytes(), proxy_addr)
            .expect("send datagram to proxy");
        let target = Duration::from_millis((i as u64 + 1) * 1000 / HZ as u64);
        let elapsed = send_start.elapsed();
        if target > elapsed {
            thread::sleep(target - elapsed);
        }
    }

    let arrivals = join_with_timeout(receiver, Duration::from_secs(10));

    assert!(
        !arrivals.is_empty(),
        "expected at least some packets to survive the up windows"
    );
    assert!(
        arrivals.len() < TOTAL as usize,
        "expected some packets to be dropped by the outage windows, got all {}/{TOTAL}",
        arrivals.len()
    );

    // Count, not just detect, outage-sized gaps between consecutive
    // arrivals — a single contiguous pause (e.g. a proxy bug that
    // dropped for one long stretch instead of periodically) would also
    // produce one big max gap, so a max-gap-only check can't tell
    // "periodic" apart from "one pause" (see this test's own doc
    // comment). Threshold (500ms) is generous — half the configured 1s
    // outage — so ordinary scheduling jitter can't flake this; requiring
    // >= 2 qualifying gaps is what actually exercises the periodicity
    // wiring (the elapsed-ms reference instant and the period/duration
    // math), not just "a pause happened somewhere."
    let big_gaps: Vec<Duration> = arrivals
        .windows(2)
        .map(|w| w[1].duration_since(w[0]))
        .filter(|&gap| gap >= Duration::from_millis(500))
        .collect();
    assert!(
        big_gaps.len() >= 2,
        "expected at least 2 separate outage-sized (>=500ms) gaps between arrivals — \
         period=2s,dur=1s over a 6s send window should straddle multiple periodic outage \
         windows, not one contiguous pause; found {} qualifying gap(s): {:?}",
        big_gaps.len(),
        big_gaps
    );

    let stats =
        join_with_timeout(proxy_handle, Duration::from_secs(10)).expect("proxy::run must succeed");
    assert!(
        stats.dropped > 0,
        "expected some packets to be dropped by the outage windows"
    );
    assert!(
        stats.forwarded > 0,
        "expected some packets to survive the up windows"
    );
    // Roughly half of a 6s send window (3 full 2s periods) falls inside
    // outage windows (period=2s, dur=1s) — generous 30%/70% band around
    // that 50% nominal split to tolerate where the 6s window happens to
    // land relative to the proxy's own outage-window phase.
    let total = stats.dropped + stats.forwarded;
    let dropped_frac = stats.dropped as f64 / total as f64;
    assert!(
        (0.3..=0.7).contains(&dropped_frac),
        "dropped fraction {dropped_frac:.2} out of the expected ~50% band (dropped={}, forwarded={})",
        stats.dropped,
        stats.forwarded
    );

    let json = std::fs::read_to_string(&stats_path).expect("read stats json written at exit");
    let parsed: proxy::ProxyStats = serde_json::from_str(&json).expect("stats json must parse");
    assert_eq!(
        parsed.dropped, stats.dropped,
        "stats file must match proxy::run's own returned counters"
    );
    assert_eq!(parsed.forwarded, stats.forwarded);
    assert_eq!(parsed.seed, cfg.seed);
    assert_eq!(parsed.config.outage_period_s, cfg.outage_period_s);
    assert_eq!(parsed.config.outage_dur_s, cfg.outage_dur_s);

    let _ = std::fs::remove_file(&stats_path);
}

/// A process-and-time unique temp path for a stats JSON — mirrors the
/// expression the outage-window test above builds inline (this file's
/// convention is small local helpers, and the two scheduled-mode tests
/// below both need one).
fn unique_stats_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "tst-interop-proxy-{tag}-stats-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before UNIX_EPOCH")
            .as_nanos(),
    ))
}

/// Drain `sock` on its own thread until `stop` is set, returning how many
/// datagrams landed. Neither scheduled-mode test below asserts on arrival
/// timing or content (they assert on the proxy's own counters), but the
/// destination must still be drained while traffic flows so nothing piles
/// up in its kernel receive buffer.
fn spawn_drain(sock: UdpSocket, stop: Arc<AtomicBool>) -> thread::JoinHandle<usize> {
    thread::spawn(move || {
        let mut buf = [0u8; 64];
        let mut seen = 0usize;
        while !stop.load(Ordering::Relaxed) {
            match sock.recv(&mut buf) {
                Ok(_) => seen += 1,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => panic!("recv error: {e}"),
            }
        }
        seen
    })
}

/// Scheduled mode (`--schedule seed=9,phases=2,phase_s=1`): the proxy
/// must echo the exact phase table it ran into its stats JSON, and split
/// its own totals across one counter per phase.
///
/// Two 1-second phases under ~3s of traffic guarantees the phase boundary
/// is crossed (phase 0 covers elapsed `[0,1s)`, phase 1 everything after
/// — `Engine::phase_index` clamps to the last phase), which is what makes
/// "both phases saw traffic" a real assertion rather than a tautology.
///
/// Deliberately NOT asserting exact drop counts per phase: the number of
/// packets that land in each phase depends on wall-clock pacing, so only
/// the engine's DECISIONS are seeded-deterministic here, not how many of
/// them each phase gets. The invariant that matters — and the one Task
/// 14's soak verdicts will lean on — is that every counted packet lands
/// in exactly one phase, i.e. the per-phase sums reproduce the totals.
///
/// Left out of the `network` nextest group (its name matches no
/// `test(...)` filter) per this file's module doc: ephemeral port, no
/// wall-clock-shape assertion, ~3s of traffic against the default
/// profile's 60s safety net.
#[test]
fn scheduled_proxy_echoes_its_phase_table_and_per_phase_counters() {
    let dest_sock = UdpSocket::bind("127.0.0.1:0").expect("bind destination socket");
    dest_sock
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("set_read_timeout");
    let dest_addr = dest_sock.local_addr().expect("destination local_addr");

    let stats_path = unique_stats_path("scheduled");

    // (schedule seed, phase count, seconds per phase). The schedule seed
    // is its own key, independent of the engine seed below — see
    // `impair::SCHEDULE_SALT`.
    const SCHED_SEED: u64 = 9;
    const PHASES: u32 = 2;
    const PHASE_S: u64 = 1;

    let cfg = ImpairConfig {
        seed: 1,
        ..ImpairConfig::default()
    };
    let (proxy_addr, proxy_handle, proxy_stop) = spawn_proxy(
        "127.0.0.1:0".parse().unwrap(),
        dest_addr,
        cfg,
        Some((SCHED_SEED, PHASES, PHASE_S)),
        Some(stats_path.clone()),
        30,
    );

    let drain_stop = Arc::new(AtomicBool::new(false));
    let drainer = spawn_drain(dest_sock, Arc::clone(&drain_stop));

    // 200 pkt/s for ~3s, paced against an ABSOLUTE schedule (the
    // transparent-relay test's pattern: a late wakeup is absorbed by the
    // following iterations instead of accumulating).
    const PACE: Duration = Duration::from_millis(5);
    const TOTAL: u32 = 600;
    let sender = UdpSocket::bind("127.0.0.1:0").expect("bind sender socket");
    let send_start = Instant::now();
    for i in 0..TOTAL {
        sender
            .send_to(&i.to_le_bytes(), proxy_addr)
            .expect("send datagram to proxy");
        let target = PACE * (i + 1);
        let elapsed = send_start.elapsed();
        if target > elapsed {
            thread::sleep(target - elapsed);
        }
    }
    // Let the proxy finish deciding the tail before stopping it: it
    // breaks out of its loop at the top, so datagrams still sitting in
    // its socket buffer would never be counted at all. The schedule's own
    // worst-case delay (base <=60ms + jitter <=40ms + reorder hold
    // <=300ms) is comfortably inside this.
    thread::sleep(Duration::from_millis(600));

    proxy_stop.store(true, Ordering::Relaxed);
    let stats =
        join_with_timeout(proxy_handle, Duration::from_secs(10)).expect("proxy::run must succeed");
    drain_stop.store(true, Ordering::Relaxed);
    let delivered = join_with_timeout(drainer, Duration::from_secs(5));

    // Non-vacuity floor, deliberately loose (this is not a throughput
    // test): the run must have actually relayed a substantial share of
    // the traffic, so the per-phase assertions below aren't about a
    // handful of packets.
    assert!(
        stats.forwarded + stats.dropped >= (TOTAL / 2) as u64,
        "expected most of the {TOTAL} datagrams to be decided, got forwarded={} dropped={} (delivered={delivered})",
        stats.forwarded,
        stats.dropped,
    );

    assert_eq!(
        stats.phases.len(),
        PHASES as usize,
        "one counter per scheduled phase"
    );
    for (i, p) in stats.phases.iter().enumerate() {
        assert_eq!(p.index as usize, i, "phase counters are position-indexed");
        assert!(
            p.forwarded + p.dropped > 0,
            "phase {i} saw no traffic — the ~3s send window must straddle both 1s phases: {:?}",
            stats.phases
        );
    }
    assert_eq!(
        stats.phases.iter().map(|p| p.forwarded).sum::<u64>(),
        stats.forwarded,
        "per-phase forwarded must sum to the total"
    );
    assert_eq!(
        stats.phases.iter().map(|p| p.dropped).sum::<u64>(),
        stats.dropped,
        "per-phase dropped must sum to the total"
    );
    assert_eq!(
        stats.phases.iter().map(|p| p.duped).sum::<u64>(),
        stats.duped,
        "per-phase duped must sum to the total"
    );

    let json = std::fs::read_to_string(&stats_path).expect("read stats json written at exit");
    let parsed: proxy::ProxyStats = serde_json::from_str(&json).expect("stats json must parse");
    let echo = parsed
        .config
        .schedule
        .as_ref()
        .expect("a scheduled run must echo its schedule");
    assert_eq!(
        (echo.seed, echo.phases, echo.phase_s),
        (SCHED_SEED, PHASES, PHASE_S)
    );
    assert_eq!(echo.table.len(), PHASES as usize);
    assert_eq!(
        echo.table,
        tst_interop::impair::generate_schedule(SCHED_SEED, PHASES),
        "the echoed table must be exactly what this seed generates"
    );
    assert_eq!(
        parsed.phases, stats.phases,
        "stats file must match proxy::run's own returned per-phase counters"
    );
    assert_eq!(parsed.forwarded, stats.forwarded);
    assert_eq!(parsed.dropped, stats.dropped);

    let _ = std::fs::remove_file(&stats_path);
}

/// Fixed mode (no `--schedule`) writes NO schedule echo and exactly one
/// phase counter carrying the whole run — the degenerate one-phase shape
/// `impair::Engine::new` already models internally, now visible in the
/// stats file. `report soak`'s one-phase path relies on this shape.
#[test]
fn fixed_mode_proxy_records_one_phase_and_no_schedule() {
    let dest_sock = UdpSocket::bind("127.0.0.1:0").expect("bind destination socket");
    dest_sock
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("set_read_timeout");
    let dest_addr = dest_sock.local_addr().expect("destination local_addr");

    let stats_path = unique_stats_path("fixed");

    const TOTAL: u32 = 20;
    let (proxy_addr, proxy_handle, proxy_stop) = spawn_proxy(
        "127.0.0.1:0".parse().unwrap(),
        dest_addr,
        ImpairConfig::default(),
        None,
        Some(stats_path.clone()),
        30,
    );

    // Transparent config: every datagram is forwarded, so the proxy is
    // known to have decided all of them once the destination has seen all
    // of them — the sender-driven end condition the transparent-relay
    // test uses, rather than a fixed sleep.
    let receiver = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = 0u32;
        let mut buf = [0u8; 64];
        while seen < TOTAL {
            assert!(Instant::now() < deadline, "only {seen}/{TOTAL} relayed");
            match dest_sock.recv(&mut buf) {
                Ok(_) => seen += 1,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => panic!("recv error: {e}"),
            }
        }
        seen
    });

    let sender = UdpSocket::bind("127.0.0.1:0").expect("bind sender socket");
    for i in 0..TOTAL {
        sender
            .send_to(&i.to_le_bytes(), proxy_addr)
            .expect("send datagram to proxy");
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(join_with_timeout(receiver, Duration::from_secs(15)), TOTAL);

    proxy_stop.store(true, Ordering::Relaxed);
    let stats =
        join_with_timeout(proxy_handle, Duration::from_secs(10)).expect("proxy::run must succeed");

    assert_eq!(stats.forwarded, TOTAL as u64);
    assert_eq!(stats.dropped, 0);
    assert_eq!(stats.phases.len(), 1, "fixed mode is one implicit phase");
    assert_eq!(stats.phases[0].index, 0);
    assert_eq!(stats.phases[0].forwarded, stats.forwarded);
    assert_eq!(stats.phases[0].dropped, stats.dropped);
    assert_eq!(stats.phases[0].duped, stats.duped);

    let json = std::fs::read_to_string(&stats_path).expect("read stats json written at exit");
    let parsed: proxy::ProxyStats = serde_json::from_str(&json).expect("stats json must parse");
    assert!(
        parsed.config.schedule.is_none(),
        "a fixed-mode run must not claim a schedule it never ran"
    );
    assert_eq!(parsed.phases, stats.phases);

    let _ = std::fs::remove_file(&stats_path);
}

/// The final stats write is the run's evidence: when it fails, `run`
/// returns `Err` even though the relay itself forwarded every packet.
/// The stats directory exists when the proxy starts and is removed while
/// traffic flows, so the write at exit hits a missing directory (no
/// reliance on filesystem permissions, which vary across CI platforms).
/// Traffic keeps flowing while the evidence path is broken: only the
/// final write's failure fails the run.
#[test]
fn a_failed_final_stats_write_is_an_error() {
    let dest_sock = UdpSocket::bind("127.0.0.1:0").expect("bind destination socket");
    dest_sock
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set_read_timeout");
    let dest_addr = dest_sock.local_addr().expect("destination local_addr");

    let dir = unique_stats_path("final-write").with_extension("d");
    let stats_path = dir.join("sub/stats.json");
    std::fs::create_dir_all(stats_path.parent().unwrap()).expect("create stats dir");

    let (proxy_addr, proxy_handle, proxy_stop) = spawn_proxy(
        "127.0.0.1:0".parse().unwrap(),
        dest_addr,
        ImpairConfig::default(),
        None,
        Some(stats_path.clone()),
        30,
    );

    let sender = UdpSocket::bind("127.0.0.1:0").expect("bind sender socket");
    sender
        .send_to(b"hello", proxy_addr)
        .expect("send datagram to proxy");
    let mut buf = [0u8; 16];
    let n = dest_sock
        .recv(&mut buf)
        .expect("the relay forwards while its stats path is intact");
    assert_eq!(&buf[..n], b"hello");

    std::fs::remove_dir_all(dir.join("sub")).expect("remove the stats dir mid-run");
    sender
        .send_to(b"again", proxy_addr)
        .expect("send datagram to proxy");
    let n = dest_sock
        .recv(&mut buf)
        .expect("the relay keeps forwarding with its stats path gone");
    assert_eq!(&buf[..n], b"again");

    proxy_stop.store(true, Ordering::SeqCst);
    let err = join_with_timeout(proxy_handle, Duration::from_secs(10))
        .expect_err("a lost final stats write must fail the run");
    assert!(err.contains("final stats write failed"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The file a completed run leaves behind is marked as the final
/// snapshot; `report soak` judges a leg only from such a file.
#[test]
fn the_stats_file_written_at_exit_is_marked_final() {
    let dest_sock = UdpSocket::bind("127.0.0.1:0").expect("bind destination socket");
    let dest_addr = dest_sock.local_addr().expect("destination local_addr");
    let stats_path = unique_stats_path("final-flag");
    let (_proxy_addr, proxy_handle, proxy_stop) = spawn_proxy(
        "127.0.0.1:0".parse().unwrap(),
        dest_addr,
        ImpairConfig::default(),
        None,
        Some(stats_path.clone()),
        30,
    );
    proxy_stop.store(true, Ordering::SeqCst);
    let stats = join_with_timeout(proxy_handle, Duration::from_secs(10)).expect("proxy run");
    assert!(stats.final_snapshot);
    let on_disk: proxy::ProxyStats =
        serde_json::from_str(&std::fs::read_to_string(&stats_path).unwrap()).unwrap();
    assert!(on_disk.final_snapshot);
    let _ = std::fs::remove_file(&stats_path);
}

/// SRT sender -> impaired proxy (2% loss, 10ms jitter, fixed seed) ->
/// real SRT listener, full round trip: SRT's own retransmission over
/// UDP must recover the receiver's invariant checks (`recv report pass
/// == true`) despite the injected loss/jitter — that recovery is the
/// entire point of this cell (see `tst_interop::impair`'s module doc).
///
/// Named with `round_trip` deliberately — see this file's module doc's
/// "nextest group placement" section for why.
///
/// The `GracefulSrtClose` send-side close wait (300ms, reasoned against
/// unimpaired loopback — see `transport.rs`) gets real pressure here, and
/// was the first suspect for this test's video-AU deficit — but it was
/// experimentally RULED OUT (raising it to 1000ms changed nothing; see
/// the assertion's own comment for the full evidence chain, which
/// isolates the real cause to a `tst-pipeline`/`tst-srt` gap unrelated to
/// this margin, this proxy, or impairment at all). Verified enforcement
/// is exact for KLV (`klv_set_sha256` equality) and NARROWLY bounded for
/// video (deficit 0 or 1, never more — never a `send`-side error during
/// close either). A WIDER video deficit or a KLV mismatch would still
/// fail this test loudly — that is the real signal to watch for: don't
/// widen these bounds to chase a flake, investigate it the way the
/// assertion's own comment documents this one was.
#[test]
fn srt_round_trip_through_lossy_proxy_recovers_via_retransmission() {
    let profile = profiles::by_name("baseline").expect("baseline profile must exist");
    const SECONDS: f64 = 5.0;

    let receiver = bind_srt_receiver(15_000);
    let forward_addr = receiver.addr();
    let recv_handle = thread::spawn(move || {
        recv::recv_over_transport(
            receiver.into_transport()?,
            profile,
            SECONDS,
            false,
            false,
            KlvExpect::compact(),
            None,
        )
    });

    let cfg = ImpairConfig {
        loss_pct: 2.0,
        jitter_ms_max: 10,
        seed: 42,
        ..ImpairConfig::default()
    };
    let (proxy_addr, proxy_handle, _proxy_stop) = spawn_proxy(
        "127.0.0.1:0".parse().unwrap(),
        forward_addr,
        cfg,
        None,
        None,
        15,
    );

    let send_url = format!("srt://127.0.0.1:{}", proxy_addr.port());
    let send_metrics = send_with_retry(profile, &send_url, SECONDS, Duration::from_secs(10));

    let recv_report = join_with_timeout(recv_handle, Duration::from_secs(20))
        .expect("the receiver must return Ok");

    assert!(
        recv_report.pass,
        "recv failures over the lossy/jittered proxy: {:?}",
        recv_report.failures
    );
    assert_eq!(
        send_metrics.klv_set_sha256, recv_report.metrics.klv_set_sha256,
        "SRT must recover the full KLV record set despite injected loss"
    );
    // `recv_report.pass` alone doesn't catch a video tail-truncation
    // flake (its 70% nominal-count slack floor would tolerate over a
    // second of trailing AUs silently vanishing) -- but exact equality
    // is ALSO wrong here, for a reason that is NOT the `GracefulSrtClose`/
    // POST_START_GRACE margin this test originally suspected. Isolated
    // by experiment:
    //   1. Raising `transport::CLOSE_DRAIN` 300ms -> 1000ms did NOT
    //      change the deficit (10/10 runs each, always sent=150/
    //      received=149) -- rules out the send-side close margin.
    //   2. Giving `recv::run` a much larger wait budget (15s vs. the
    //      sender's real 5s) did NOT close the gap either (video_aus
    //      stayed 149) -- rules out the receive-side grace window too.
    //   3. `send_metrics.bytes`/`stream_sha256` matched
    //      `recv_report.metrics.bytes`/`stream_sha256` EXACTLY every
    //      run -- SRT delivered every wire byte; this is not data loss.
    //   4. Instrumenting `recv::recv_over_transport`'s loop showed the
    //      session ends with `ShellErrorKind::TransportBroken`, not
    //      `EndOfStream` -- `DemuxReceiver::recv_event()` only flushes
    //      its pending-PES reassembly state (needed to emit the final
    //      video AU: H.264 PES packets carry `PES_packet_length=0` and
    //      are demuxed by watching for the NEXT PES's PUSI, so the
    //      stream's last AU has no "next" to complete it without an
    //      explicit flush) on `EndOfStream` specifically; `Broken`
    //      bypasses that flush entirely.
    //   5. Confirmed this is NOT proxy/impairment-specific: the same
    //      exact-video-AU check against `tests/net_loopback.rs`'s plain,
    //      UNIMPAIRED SRT loopback cell showed the identical shape (5/5
    //      runs, deficit exactly 1, e.g. sent=90/received=89) -- this is
    //      a pre-existing gap in `tst-pipeline`/`tst-srt`'s
    //      `TransportBroken`-vs-`Closed` classification on a clean SRT
    //      disconnect, not something this proxy task introduced or can
    //      fix from `tst-interop` (flagged separately to the team lead;
    //      out of scope here).
    // Given that, the correct assertion for THIS test is the same
    // narrow, named bound as before -- deficit is 0 or 1, NEVER more --
    // but the comment above now reflects the actual, verified mechanism
    // instead of the disproven TSBPD-margin theory.
    let video_deficit = send_metrics
        .video_aus
        .saturating_sub(recv_report.metrics.video_aus);
    assert!(
        video_deficit <= 1 && recv_report.metrics.video_aus <= send_metrics.video_aus,
        "SRT with retransmission over 2% loss must deliver every video AU except, at \
         most, the one whose demux-side flush is skipped by the TransportBroken-vs-\
         EndOfStream gap documented above (sent={}, received={}, allowed deficit=0..=1)",
        send_metrics.video_aus,
        recv_report.metrics.video_aus
    );

    // Don't wait out the proxy's own run_seconds budget on the happy
    // path (mirrors tests/net_serve.rs's convention for its lingering
    // producer threads) — only surface its result if it already
    // finished (a fast failure). nextest reaps this test process's
    // threads at process exit either way.
    if proxy_handle.is_finished() {
        proxy_handle
            .join()
            .expect("proxy thread panicked")
            .expect("proxy::run must succeed");
    }
}

/// `--stats-json` with no following value must exit 2 like every sibling
/// flag (`--listen`/`--forward`/`--jitter`/etc.), not silently no-op.
/// Regression test for a bug where `args.get(i+1).map(PathBuf::from)`
/// swallowed a missing value into `None` instead of requiring presence.
/// Drives the real built CLI binary as a subprocess (the only way to
/// exercise `main.rs`'s argument loop directly -- it calls
/// `std::process::exit`, so it can't be unit-tested in-process).
///
/// `--run-seconds 1` is included even though the FIXED behavior never
/// reaches it (argument validation fails and exits before `proxy::run`
/// is ever called): without it, a REGRESSION back to the silent-no-op
/// bug would let `stats_json` fall back to `None` and `run_seconds` stay
/// unset too, starting a real relay that runs until killed -- turning a
/// test failure into an indefinitely hanging subprocess. This bounds
/// that failure mode to ~1s instead, so a regression fails fast with a
/// clear mismatch instead of wedging the test run.
#[test]
fn stats_json_missing_value_exits_with_usage_error() {
    let output = Command::new(env!("CARGO_BIN_EXE_tst-interop"))
        .args([
            "proxy",
            "--listen",
            "127.0.0.1:0",
            "--forward",
            "127.0.0.1:1",
            "--run-seconds",
            "1",
            "--stats-json",
        ])
        .output()
        .expect("spawn tst-interop binary");

    assert_eq!(
        output.status.code(),
        Some(2),
        "missing --stats-json value must exit 2, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("stats-json"),
        "usage error should name the flag, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `--schedule` overrides loss/jitter/reorder/delay per phase, so passing
/// one of those alongside it must be a usage error naming the offending
/// flag — NOT a silently ignored knob on a run that may be hours long.
/// Drives the real binary (argument validation calls `std::process::exit`,
/// so it can't be unit-tested in-process).
#[test]
fn schedule_combined_with_a_fixed_impairment_flag_exits_with_usage_error() {
    let output = Command::new(env!("CARGO_BIN_EXE_tst-interop"))
        .args([
            "proxy",
            "--listen",
            "127.0.0.1:0",
            "--forward",
            "127.0.0.1:1",
            "--run-seconds",
            "1",
            "--schedule",
            "seed=7,phases=2,phase_s=1",
            "--loss",
            "2",
        ])
        .output()
        .expect("spawn tst-interop binary");

    assert_eq!(
        output.status.code(),
        Some(2),
        "--schedule with --loss must exit 2, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--loss") && stderr.contains("--schedule"),
        "usage error should name both conflicting flags, got: {stderr}"
    );
}

/// Positive control for the exclusion above: `--schedule` WITH the knobs
/// that stay per-run (`--dup`, `--seed`, `--outage`) is a valid
/// combination and must run normally — without this, a check that simply
/// rejected `--schedule` outright would satisfy the test above.
#[test]
fn schedule_combined_with_per_run_knobs_is_accepted() {
    let output = Command::new(env!("CARGO_BIN_EXE_tst-interop"))
        .args([
            "proxy",
            "--listen",
            "127.0.0.1:0",
            "--forward",
            "127.0.0.1:1",
            "--run-seconds",
            "1",
            "--schedule",
            "seed=7,phases=2,phase_s=1",
            "--dup",
            "1",
            "--seed",
            "3",
            "--outage",
            "period=10s,dur=1s",
        ])
        .output()
        .expect("spawn tst-interop binary");

    assert_eq!(
        output.status.code(),
        Some(0),
        "a scheduled run with only per-run knobs must succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A counting UDP relay the background-reconnect test puts between the
/// harness proxy and the SRT listener. It impairs nothing; it exists
/// because nothing else in this topology can be read WHILE it runs —
/// `send::run_managed` and `recv::run_managed` report when they return,
/// and `proxy::run` writes its stats every 10 s and at exit. The test
/// needs one live fact ("media is flowing, start the outage now") and
/// one exact count ("this many datagrams reached the listener's port
/// before the outage"), and a relay that counts what it forwards gives
/// both without a sleep standing in for either.
struct CountingRelay {
    addr: SocketAddr,
    /// Datagrams relayed TOWARDS the listener (data, plus the caller's
    /// handshake and control packets). The reverse direction is relayed
    /// but not counted.
    forwarded: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<()>,
}

fn spawn_counting_relay(forward: SocketAddr) -> CountingRelay {
    let sock = UdpSocket::bind("127.0.0.1:0").expect("bind counting relay");
    // Short poll so the stop flag is seen promptly.
    sock.set_read_timeout(Some(Duration::from_millis(50)))
        .expect("counting relay set_read_timeout");
    let addr = sock.local_addr().expect("counting relay local_addr");
    let forwarded = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let handle = {
        let forwarded = Arc::clone(&forwarded);
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            // The only client this relay ever has is the harness proxy,
            // whose two instances bind the same port one after the other
            // (see the test), so "the last forward-direction source" is
            // always the right place to send a reply.
            let mut client: Option<SocketAddr> = None;
            let mut buf = vec![0u8; 65536];
            while !stop.load(Ordering::Relaxed) {
                match sock.recv_from(&mut buf) {
                    Ok((n, peer)) if peer == forward => {
                        if let Some(client) = client {
                            let _ = sock.send_to(&buf[..n], client);
                        }
                    }
                    Ok((n, peer)) => {
                        client = Some(peer);
                        // Counted only once it has actually been handed
                        // to the kernel for the listener's port.
                        if sock.send_to(&buf[..n], forward).is_ok() {
                            forwarded.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    // Poll timeout, or a transient error (an ICMP
                    // port-unreachable surfacing as ECONNRESET while the
                    // listener is between two binds): keep relaying.
                    Err(_) => {}
                }
            }
        })
    };
    CountingRelay {
        addr,
        forwarded,
        stop,
        handle,
    }
}

/// The proxy and the relay take whatever port the OS hands them, so the
/// port a test names for its SRT listener must not be free when they bind:
/// a proxy on the listener's own port takes everything the relay sends to
/// the listener, the relay reads its own client as the listener's replies,
/// and no connection is ever made ("relay forwarded 0").
///
/// The OS picks that port about once in ten thousand runs, so this test
/// offers it: the proxy listens on the listener's port if that port can be
/// bound at all, and on an ephemeral one if it cannot. Media must arrive
/// either way.
#[test]
fn a_proxy_offered_the_listeners_port_leaves_the_receiver_reachable() {
    const SECONDS: f64 = 1.0;
    let profile = profiles::by_name("baseline").expect("baseline profile must exist");

    let receiver = bind_srt_receiver(5000);
    let listener_addr = receiver.addr();
    let relay = spawn_counting_relay(listener_addr);
    let offered = match UdpSocket::bind(listener_addr) {
        Ok(_free) => listener_addr,
        Err(_) => "127.0.0.1:0".parse().unwrap(),
    };
    let (proxy_addr, proxy_handle, proxy_stop) =
        spawn_proxy(offered, relay.addr, ImpairConfig::default(), None, None, 15);
    let recv_handle = thread::spawn(move || {
        recv::recv_over_transport(
            receiver.into_transport()?,
            profile,
            SECONDS,
            false,
            false,
            KlvExpect::compact(),
            None,
        )
    });

    // The sender's 2 s connect timeout bounds the failing case.
    let sent = send::run(
        profile,
        &format!("srt://{proxy_addr}"),
        SECONDS,
        None,
        false,
        tst_interop::fixtures::AuSizeMode::Compact,
        tst_interop::fixtures::KlvSet::Compact,
        0,
        None,
    );

    // Join everything before asserting anything, so that a failure leaves
    // no thread parked inside libsrt at process exit.
    let received = join_with_timeout(recv_handle, Duration::from_secs(8));
    proxy_stop.store(true, Ordering::Relaxed);
    let proxied = join_with_timeout(proxy_handle, Duration::from_secs(5));
    relay.stop.store(true, Ordering::Relaxed);
    let forwarded = relay.forwarded.load(Ordering::Relaxed);
    join_with_timeout(relay.handle, Duration::from_secs(5));

    assert!(
        forwarded > 0,
        "the proxy on {proxy_addr} cut off the listener on {listener_addr} (relay forwarded 0): \
         send {:?}, receive {:?}",
        sent.err(),
        received.err()
    );
    sent.expect("the sender must connect");
    proxied.expect("the proxy must succeed");
    let report = received.expect("the receiver must return Ok");
    assert!(
        report.metrics.video_aus > 0,
        "media must reach the receiver: {:?}",
        report.failures
    );
}

/// `send --managed --reconnect-mode background` over a live SRT link
/// that an outage really breaks: the one reconnect path the next
/// release-candidate soak runs its SRT leg on, and one that until this
/// test had only ever been exercised by hand. `tst-pipeline`'s own
/// Background tests drive mock transports; this is the mode over libsrt,
/// through the harness functions the soak calls.
///
/// # Topology
///
/// `send::run_managed` (Background) → harness proxy → counting relay →
/// `recv::run_managed` (SRT listener). The same shape as `soak.sh`'s SRT
/// leg, plus the relay (see [`CountingRelay`]).
///
/// # Placing the outage
///
/// `impair::Engine::in_outage` puts a window at the START of every
/// period — `[0, dur)`, `[period, period + dur)`, … measured from the
/// proxy's own start — so a single proxy cannot give a test traffic
/// first and an outage second without sitting through a whole window
/// before the first packet. Two proxy instances on the same port do: a
/// transparent one carries the opening of the stream, and once the relay
/// has counted enough of it, that proxy is stopped and one configured
/// with an outage window is started in its place, which is therefore in
/// outage from its first packet. The window is the harness's own
/// (`ImpairConfig::outage_dur_s`); only its phase is the test's.
///
/// # How long the outage has to be, and what the test waits for
///
/// An SRT connection that stops hearing from its peer breaks after
/// libsrt's peer-idle timeout, 5 s. `peeridletimeo` exists, but it cannot
/// shorten the 5 s floor. Every reconnect test over a silent link therefore
/// pays those 5 s, and the numbers below follow from that one. Measured on an
/// idle machine, from the start of the outage:
///
/// - **+5.1 s** both ends break, together. (The proxy impairs the
///   forward direction only; the sender's connection still went down
///   with the receiver's rather than 5 s after it.)
/// - **+5.2 s to +7.2 s** the first reconnect attempt, inside the outage.
/// - **+7.4 s** the second attempt starts. Each attempt dials from a fresh
///   ephemeral port and repeats its handshake every 250 ms, and the proxy
///   re-aims its return path only once the previous client has been quiet
///   for 1 s (`CLIENT_RELEARN_GRACE` in `proxy.rs`), so the answers reach
///   this attempt about 0.8 s after it starts.
/// - **+8.2 s** it connects and media flows again.
///
/// `OUTAGE_S = 8` outlasts the break by almost 3 s (the window has to
/// outlast the idle timeout or nothing breaks at all) and ends before the
/// second attempt can have been answered, so it costs no time. Those 3 s
/// are also the floor under assertion (3) below: nothing can reconnect
/// before the window closes, and at this profile's rate they are some 580
/// sends against a 256-message buffer.
///
/// How long a runner takes from the break to a working connection is not
/// the test's business, so the stream does not end at a fixed time: the
/// sender goes on until it counts a reconnect, the receiver has delivered
/// from its rebuilt connection, and `POST_RECONNECT_DATAGRAMS` more have
/// passed the relay. The receiver's capture is stopped after that.
/// `MAX_SEND_SECONDS` only ends a run in which that never happens, some
/// 5 s after it is due, which is time for two more attempts. The receiver
/// then returns within one accept timeout (`conntimeo=2000`, the value
/// `tests/net_loopback.rs` settled on for a managed listener). A passing
/// run takes about 13 s and a failing one about 18 s, libsrt's teardown at
/// exit included, against the `network` group's 20 s kill (this test's
/// name matches `test(reconnect)`).
///
/// The sender's URL carries no keys: `transport.rs`'s defaults (2 s
/// connect timeout, 120 ms latency) are what a reconnect attempt through
/// a dead link needs — an attempt that fails inside the outage costs 2 s
/// and the next one starts 100 ms later.
///
/// # What is asserted, and from what
///
/// Nothing here measures a duration. Every claim is a counter.
///
/// 1. **The link broke and both ends reconnected** — the sender's own
///    `reconnect_successes` and the receiver's `reconnects`.
/// 2. **Media arrived before and after** — before: the relay had
///    forwarded `PRE_OUTAGE_DATAGRAMS` to the listener when the outage
///    began. After: the receiver tallied more bytes than every datagram
///    forwarded before the outage could have carried at SRT's maximum
///    payload, and its verifier was fed a reconnect marker, which the
///    managed receiver only raises once bytes flow on the new connection.
/// 3. **The producer kept producing while the transport was down** —
///    `gap_messages_dropped > 0`. The gap buffer evicts only when a send
///    arrives with the buffer full, so one eviction means more than
///    `gap_buffer_capacity` sends were accepted with no transport to
///    carry them. `Blocking` cannot produce this: it parks the producer
///    inside the first send that finds the transport dead, and the
///    buffer never holds more than that one message. This is the
///    assertion that fails if `send::run_managed` ignores its `mode`.
/// 4. **The replay was bounded** — what the buffer evicted was never
///    sent, so the receiver's byte total plus the evicted bytes cannot
///    exceed what the sender's tee counted. (The tee sits above the
///    managed transport and counts a message when the producer hands it
///    over, delivered or not.) The receiver is short of the sender by
///    more than that — the sends libsrt accepted during the 5 s before
///    the break are lost too — but that part has no counter to check it
///    against, so the bound asserted is the one that has.
/// 5. **The run ends cleanly** — both harness calls return `Ok`, and
///    every thread this test started is joined against a deadline before
///    any assertion runs, so a failed assertion cannot leave a thread
///    parked inside libsrt at process exit.
///
/// `report.pass` is NOT asserted, and is in fact `false`: the receiver
/// judges its tally against the nominal count for its capture length,
/// and half of this capture was an outage.
#[test]
fn srt_background_reconnect_keeps_producing_through_an_outage() {
    const MAX_SEND_SECONDS: f64 = 14.0;
    /// Longer than any run: the test stops the capture itself.
    const MAX_RECV_SECONDS: f64 = 30.0;
    const OUTAGE_S: u64 = 8;
    /// Forward datagrams the relay must have counted before the outage
    /// starts. About half a second of the realistic profile (~200
    /// datagrams/s) — enough that it is media and not just the two
    /// handshake packets, little enough to cost almost nothing.
    const PRE_OUTAGE_DATAGRAMS: u64 = 100;
    /// Datagrams the relay must count once both ends have reconnected:
    /// more than the 256 the gap buffer replays, so live media is among
    /// them.
    const POST_RECONNECT_DATAGRAMS: u64 = 400;
    /// SRT live mode's maximum payload per datagram, and therefore the
    /// most application bytes one forwarded datagram can have carried.
    const SRT_MAX_PAYLOAD: u64 = 1316;

    let profile = profiles::by_name("baseline").expect("baseline profile must exist");

    let receiver = bind_srt_receiver(2000);
    let listener_addr = receiver.addr();
    // What the receiver binds again after the break: the same port, by name.
    let recv_url = format!("srt://{listener_addr}?mode=listener&conntimeo=2000");
    let capture = Arc::new(recv::CaptureControl::default());
    let recv_handle = {
        let capture = Arc::clone(&capture);
        thread::spawn(move || {
            recv::run_managed_with(
                receiver.into_transport()?,
                &recv_url,
                profile,
                MAX_RECV_SECONDS,
                None,
                false,
                false,
                KlvExpect::compact(),
                None,
                None,
                &capture,
            )
        })
    };

    let relay = spawn_counting_relay(listener_addr);
    let (proxy_addr, clear_proxy, clear_proxy_stop) = spawn_proxy(
        "127.0.0.1:0".parse().unwrap(),
        relay.addr,
        ImpairConfig::default(),
        None,
        None,
        30,
    );

    let send_url = format!("srt://127.0.0.1:{}", proxy_addr.port());
    let forwarded = Arc::clone(&relay.forwarded);
    let sender_capture = Arc::clone(&capture);
    let send_handle = thread::spawn(move || {
        // The relay's count when both ends were first seen reconnected.
        let reconnected_at = Cell::new(None);
        let done = |stats: &ManagedStatsHandle| {
            let forwarded = forwarded.load(Ordering::Relaxed);
            if reconnected_at.get().is_none()
                && sender_capture.reconnects.load(Ordering::Relaxed) >= 1
                && stats.stats().is_some_and(|s| s.reconnect_successes >= 1)
            {
                reconnected_at.set(Some(forwarded));
            }
            reconnected_at
                .get()
                .is_some_and(|at| forwarded >= at + POST_RECONNECT_DATAGRAMS)
        };
        // Same retry as `send_with_retry`: a connect that fails has sent
        // nothing. Only the FIRST connect can fail this way — once
        // `run_managed` is streaming, a broken link is the managed
        // transport's to handle and never comes back as an `Err`
        // (`max_attempts: None`).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match send::run_managed_until(
                profile,
                &send_url,
                MAX_SEND_SECONDS,
                None,
                false,
                // Realistic sizes are what make the outage outrun the
                // gap buffer: ~200 messages/s fills its 256 slots in
                // little over a second. The compact fixtures produce
                // about 6 messages/s and would need a 40 s outage.
                tst_interop::fixtures::AuSizeMode::REALISTIC,
                tst_interop::fixtures::KlvSet::Compact,
                0,
                None,
                tst_pipeline::ReconnectMode::Background,
                &done,
            ) {
                Ok(metrics) => return metrics,
                Err(e) => {
                    assert!(
                        Instant::now() < deadline,
                        "send::run_managed kept failing to connect: {e}"
                    );
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
    });

    // Latch, not a sleep: the outage starts once media has demonstrably
    // reached the listener's port, however long the connect took.
    let latch_deadline = Instant::now() + Duration::from_secs(8);
    while relay.forwarded.load(Ordering::Relaxed) < PRE_OUTAGE_DATAGRAMS {
        assert!(
            Instant::now() < latch_deadline,
            "no media reached the listener within 8s of starting the sender (relay forwarded {})",
            relay.forwarded.load(Ordering::Relaxed)
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Swap the proxies. Read the relay's count only AFTER the transparent
    // proxy has returned: from then until the outage window closes
    // nothing can reach the relay, so this is exactly what was forwarded
    // before the outage.
    clear_proxy_stop.store(true, Ordering::Relaxed);
    let clear_stats = join_with_timeout(clear_proxy, Duration::from_secs(5));
    let forwarded_before_outage = relay.forwarded.load(Ordering::Relaxed);
    let (_, outage_proxy, outage_proxy_stop) = spawn_proxy(
        proxy_addr,
        relay.addr,
        ImpairConfig {
            // One window: the period only has to outlast the test.
            outage_period_s: Some(3600),
            outage_dur_s: OUTAGE_S,
            ..ImpairConfig::default()
        },
        None,
        None,
        30,
    );

    // Join everything before asserting anything — see (5) in the doc
    // comment. The deadlines are hang detectors, not expectations.
    let send_metrics = join_with_timeout(send_handle, Duration::from_secs(17));
    capture.stop.store(true, Ordering::Relaxed);
    let recv_result = join_with_timeout(recv_handle, Duration::from_secs(15));
    outage_proxy_stop.store(true, Ordering::Relaxed);
    let outage_stats = join_with_timeout(outage_proxy, Duration::from_secs(5));
    relay.stop.store(true, Ordering::Relaxed);
    join_with_timeout(relay.handle, Duration::from_secs(5));

    let report = recv_result.expect("recv::run_managed must return Ok");
    clear_stats.expect("the transparent proxy must succeed");
    let outage_stats = outage_stats.expect("the outage proxy must succeed");
    let managed = send_metrics
        .managed_send
        .clone()
        .expect("a managed send must report its reconnect stats");

    // The outage window did what it was configured to do.
    assert!(
        outage_stats.dropped > 0 && outage_stats.forwarded > 0,
        "the outage proxy must have both dropped (the window) and forwarded (after it): {outage_stats:?}"
    );

    // (1) The link broke and both ends reconnected.
    assert!(
        managed.reconnect_successes >= 1,
        "the sender must have reconnected at least once: {managed:?}"
    );
    assert!(
        report.reconnects.is_some_and(|n| n >= 1),
        "the receiver must have rebuilt its transport at least once, got {:?}",
        report.reconnects
    );

    // (2) Media before the outage, and after the reconnect.
    assert!(
        forwarded_before_outage >= PRE_OUTAGE_DATAGRAMS,
        "the latch guarantees this; got {forwarded_before_outage}"
    );
    assert!(
        report.metrics.bytes > forwarded_before_outage * SRT_MAX_PAYLOAD,
        "the receiver tallied {} bytes, no more than the {forwarded_before_outage} datagrams \
         forwarded before the outage could have carried — nothing arrived after the reconnect",
        report.metrics.bytes
    );
    assert!(
        report
            .metrics
            .since_reconnect
            .as_ref()
            .is_some_and(|s| s.reconnects >= 1),
        "the verifier must have been fed a reconnect marker, got {:?}",
        report.metrics.since_reconnect
    );

    // (3) The producer kept producing while the transport was down.
    assert!(
        managed.gap_messages_dropped > 0,
        "Background mode must have accepted more sends during the outage than the gap buffer \
         holds ({} messages) and evicted the excess; no eviction means the producer was \
         stalled instead: {managed:?}",
        managed.gap_buffer_capacity
    );

    // (4) The replay was bounded: evicted bytes were never delivered.
    assert!(
        managed.gap_bytes_dropped > 0
            && report.metrics.bytes + managed.gap_bytes_dropped <= send_metrics.bytes,
        "received ({}) + evicted ({}) must not exceed what the producer handed over ({})",
        report.metrics.bytes,
        managed.gap_bytes_dropped,
        send_metrics.bytes
    );
    assert!(
        report.metrics.video_aus > 0 && report.metrics.video_aus < send_metrics.video_aus,
        "the receiver must be short of the sender by the outage's frames: sent {}, received {}",
        send_metrics.video_aus,
        report.metrics.video_aus
    );
    assert!(
        report.media_tail_s.is_some(),
        "a managed receive that saw media records when it last did: {:?}",
        report.media_tail_s
    );
}
