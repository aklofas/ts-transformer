//! Stopping the server: bounded with a viewer streaming and a request
//! half sent, idempotent, and the ports free when it returns. Dropping the
//! server cancels without waiting; the ports free soon after.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use tst_core::mpegts::common::Pts90khz;
use tst_webrtc::url::WhepUrl;
use tst_webrtc::{Clock, MountConfig, MountHandle, PushError, WhepServer, WhepServerError};

#[cfg(feature = "test-hooks")]
use crate::fixtures::whep_post;
use crate::fixtures::{
    STOP_REPORT, TestViewer, connect_all, eventually, h264_gop, join, parse_response,
};

#[test]
fn stop_returns_within_bound_with_a_connected_viewer_and_a_parked_poster() {
    let srv = Arc::new(WhepServer::bind("whep://127.0.0.1:0").unwrap());
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut v = TestViewer::new();
    join(srv.local_addr(), "/cam", &mut v, true);
    assert!(
        v.pump(|v| v.connected && v.dc_open, Duration::from_secs(5)),
        "{}",
        v.trace()
    );
    let aus = h264_gop();
    m.push_video(&aus[0].0, Pts90khz::new(0), true).unwrap();
    assert!(
        v.pump(|v| !v.frames.is_empty(), Duration::from_secs(5)),
        "{}",
        v.trace()
    );

    // A POST whose body never finishes: the accept thread waits on it.
    let addr = srv.local_addr();
    let (written_tx, written_rx) = mpsc::channel();
    let (answer_tx, answer_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(b"POST /cam HTTP/1.1\r\nContent-Length: 1000\r\n\r\nv=0\r\n")
            .unwrap();
        written_tx.send(()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut raw = Vec::new();
        let outcome = s.read_to_end(&mut raw).map(|_| raw);
        let _ = answer_tx.send(outcome);
    });
    written_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // Keep the viewer streaming while the request is parked.
    m.push_video(&aus[1].0, Pts90khz::new(3000), false).unwrap();
    assert!(
        v.pump(|v| v.frames.len() >= 2, Duration::from_secs(5)),
        "{}",
        v.trace()
    );

    let (stopped_tx, stopped_rx) = mpsc::channel();
    let stopper = Arc::clone(&srv);
    thread::spawn(move || {
        stopper.stop();
        let _ = stopped_tx.send(());
    });
    stopped_rx
        .recv_timeout(STOP_REPORT)
        .expect("stop() returned");

    // The parked request is answered 503, or its connection is closed.
    let outcome = answer_rx
        .recv_timeout(STOP_REPORT)
        .expect("the poster finished");
    if let Ok(raw) = outcome
        && !raw.is_empty()
    {
        let (status, _, _) = parse_response(&raw).expect("an HTTP response");
        assert_eq!(status, 503);
    }
    assert!(matches!(
        m.push_video(&aus[2].0, Pts90khz::new(6000), false),
        Err(PushError::Closed)
    ));
    assert!(m.sessions().is_empty());
    srv.stop();
    assert!(matches!(
        srv.add_mount("/late", MountConfig::default()),
        Err(WhepServerError::Shutdown)
    ));
}

/// Rebinds a server on exactly these two ports.
fn rebind(http_port: u16, media_port: u16) -> Result<WhepServer, WhepServerError> {
    WhepServer::bind(&format!(
        "whep://127.0.0.1:{http_port}?media_port={media_port}"
    ))
}

#[test]
fn stop_frees_both_ports() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let (http_port, media_port) = (srv.local_addr().port(), srv.media_addr().port());
    srv.stop();
    assert!(srv.threads_joined_for_test());
    let again = rebind(http_port, media_port).expect("both ports are free after stop");
    assert_eq!(again.local_addr().port(), http_port);
    assert_eq!(again.media_addr().port(), media_port);
}

#[test]
fn drop_closes_mounts_at_once_and_frees_the_ports_soon() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let (http_port, media_port) = (srv.local_addr().port(), srv.media_addr().port());
    drop(srv);
    assert!(matches!(
        m.push_video(&h264_gop()[0].0, Pts90khz::new(0), true),
        Err(PushError::Closed)
    ));
    assert!(
        eventually(
            || rebind(http_port, media_port).is_ok(),
            Duration::from_secs(5)
        ),
        "both ports free after drop"
    );
}

/// A clock that, once armed, holds the media thread inside `now()` until
/// the gate opens, and reports on `parked` when it first does.
struct GatedClock {
    /// (armed, open)
    state: Mutex<(bool, bool)>,
    changed: Condvar,
    parked: Mutex<Option<mpsc::Sender<()>>>,
}

impl GatedClock {
    fn new() -> (Arc<Self>, mpsc::Receiver<()>) {
        let (tx, rx) = mpsc::channel();
        let clock = Arc::new(Self {
            state: Mutex::new((false, false)),
            changed: Condvar::new(),
            parked: Mutex::new(Some(tx)),
        });
        (clock, rx)
    }

    fn arm(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).0 = true;
    }

    fn open(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).1 = true;
        self.changed.notify_all();
    }
}

impl Clock for GatedClock {
    fn now(&self) -> Instant {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.0 && !state.1 {
            if let Some(tx) = self
                .parked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            {
                let _ = tx.send(());
            }
            while !state.1 {
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
        Instant::now()
    }
}

/// A server on `clock` with one mount whose media thread is held inside
/// the clock when this returns.
fn parked_server(
    clock: &Arc<GatedClock>,
    parked: &mpsc::Receiver<()>,
) -> (WhepServer, MountHandle) {
    let url = WhepUrl::parse("whep://127.0.0.1:0").unwrap();
    let srv = WhepServer::bind_with_clock(url, clock.clone()).unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    clock.arm();
    // The push wakes the media thread, which then reads the clock.
    m.push_video(&h264_gop()[0].0, Pts90khz::new(0), true)
        .unwrap();
    parked
        .recv_timeout(Duration::from_secs(5))
        .expect("the media thread parked in the clock");
    (srv, m)
}

#[test]
fn drop_does_not_wait_for_a_thread_that_cannot_exit() {
    let (clock, parked) = GatedClock::new();
    let (srv, _m) = parked_server(&clock, &parked);
    let t0 = Instant::now();
    drop(srv);
    let took = t0.elapsed();
    clock.open();
    assert!(took < Duration::from_secs(1), "drop took {took:?}");
}

#[test]
fn a_detached_media_thread_stops_when_its_queue_is_full() {
    let (clock, parked) = GatedClock::new();
    let (srv, m) = parked_server(&clock, &parked);
    let media_port = srv.media_addr().port();
    // Fill the media queue so the drop's stop message cannot be queued.
    // The queue holds 4096 messages, one per push; the cap is a little
    // above that so a push that stops counting drops fails here.
    const PUSH_CAP: u32 = 5_000;
    let idr = &h264_gop()[0].0;
    let mut pts = 0;
    let mut pushes = 0;
    while m.stats().viewer_packets_dropped_queue_full == 0 {
        assert!(
            pushes < PUSH_CAP,
            "{PUSH_CAP} pushes never counted a full media queue"
        );
        pushes += 1;
        pts += 3000;
        m.push_video(idr, Pts90khz::new(pts), true).unwrap();
    }
    drop(srv);
    clock.open();
    assert!(
        eventually(
            || WhepServer::bind(&format!("whep://127.0.0.1:0?media_port={media_port}")).is_ok(),
            Duration::from_secs(5)
        ),
        "the media port is free once the media thread runs again"
    );
}

#[test]
fn stop_before_any_viewer_is_immediate_and_idempotent() {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    srv.stop();
    srv.stop();
    assert!(matches!(
        m.push_klv(&[0x06], Pts90khz::new(0), 0),
        Err(PushError::Closed)
    ));
    assert!(matches!(
        srv.add_mount("/cam2", MountConfig::default()),
        Err(WhepServerError::Shutdown)
    ));
    let s = srv.stats();
    assert_eq!((s.mounts, s.active_sessions), (1, 0));
    assert!(eventually(
        || m.sessions().is_empty(),
        Duration::from_secs(1)
    ));
}

#[test]
fn a_mount_added_while_stop_runs_is_refused_or_closed() {
    const ADDERS: usize = 4;
    for round in 0..50 {
        let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
        let added = AtomicUsize::new(0);
        let start = Barrier::new(ADDERS + 1);
        let handles = thread::scope(|s| {
            let adders: Vec<_> = (0..ADDERS)
                .map(|t| {
                    let (srv, added, start) = (&srv, &added, &start);
                    s.spawn(move || {
                        start.wait();
                        let mut mine = Vec::new();
                        for k in 0.. {
                            match srv.add_mount(&format!("/r{t}-{k}"), MountConfig::default()) {
                                Ok(m) => {
                                    mine.push(m);
                                    added.fetch_add(1, Ordering::Release);
                                }
                                Err(WhepServerError::Shutdown) => break,
                                Err(e) => panic!("unexpected add_mount error: {e}"),
                            }
                        }
                        mine
                    })
                })
                .collect();
            start.wait();
            // Stop once at least ADDERS mounts were added, so the adders are
            // running and some add_mount calls straddle the moment stop begins.
            while added.load(Ordering::Acquire) < ADDERS {
                thread::yield_now();
            }
            srv.stop();
            adders
                .into_iter()
                .flat_map(|a| a.join().unwrap())
                .collect::<Vec<_>>()
        });
        // Every mount add_mount handed out is closed by stop: a push on it
        // is refused, never buffered for a server that is gone.
        for m in &handles {
            assert!(
                matches!(
                    m.push_klv(&[0x06], Pts90khz::new(0), 0),
                    Err(PushError::Closed)
                ),
                "round {round}: {} was added during stop and left open",
                m.mount_path()
            );
        }
    }
}

/// Connects `n` viewers to a fresh server's `/cam`.
fn serving(n: usize) -> (WhepServer, MountHandle, Vec<TestViewer>) {
    let srv = WhepServer::bind("whep://127.0.0.1:0").unwrap();
    let m = srv.add_mount("/cam", MountConfig::default()).unwrap();
    let mut viewers: Vec<TestViewer> = (0..n).map(|_| TestViewer::new()).collect();
    for v in &mut viewers {
        join(srv.local_addr(), "/cam", v, false);
    }
    connect_all(&m, &mut viewers);
    assert_eq!(srv.stats().active_sessions, n as u64);
    (srv, m, viewers)
}

/// `stats()`'s open sessions, the mount's listed sessions and its viewer
/// gauge.
fn readers(srv: &WhepServer, m: &MountHandle) -> (u64, usize, u64) {
    (
        srv.stats().active_sessions,
        m.sessions().len(),
        m.stats().viewers,
    )
}

/// Once `stop()` has joined the media thread, the readers show no session
/// at once, and the counters keep their values.
#[test]
fn after_a_stop_that_joined_the_readers_show_no_session() {
    let (srv, m, _viewers) = serving(2);
    srv.stop();
    assert!(srv.threads_joined_for_test());
    assert_eq!(readers(&srv, &m), (0, 0, 0));
    assert_eq!(srv.stats().sessions_total, 2);
}

/// A media thread held past `stop()`'s 2 s bound: until it ends, `stats()`
/// shows the sessions it last published as open, the closed mount lists
/// none, and its viewer gauge keeps its value; once the thread ends, none.
#[cfg(feature = "test-hooks")]
#[test]
fn after_a_stop_that_timed_out_the_readers_show_no_session_once_the_thread_ends() {
    use crate::loopback::STALL_MARKER;
    let (srv, m, _viewers) = serving(1);
    let poke = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    poke.send_to(STALL_MARKER, srv.media_addr()).unwrap();
    assert!(
        eventually(|| srv.stall_for_test().0.is_some(), Duration::from_secs(5)),
        "the media thread never stalled"
    );
    srv.stop();
    let right_after = readers(&srv, &m);
    let woke = srv.stall_for_test().1;
    assert!(
        woke.is_none() && !srv.threads_joined_for_test(),
        "the 3 s stall ended inside stop()'s 2 s bound"
    );
    assert_eq!(right_after, (1, 0, 1));
    assert!(
        eventually(|| readers(&srv, &m) == (0, 0, 0), Duration::from_secs(5)),
        "the readers after the media thread ended: {:?}",
        readers(&srv, &m)
    );
    assert!(srv.stall_for_test().1.is_some());
}

/// A datagram starting with this holds the media thread until a request or
/// a push is queued, then ends it by a panic outside every guard.
#[cfg(feature = "test-hooks")]
const THREAD_PANIC_MARKER: &[u8] = b"\x80tsthookthreadpanic";

/// A media thread that ends by a panic leaves no session listed or counted
/// open, from the moment it is gone and for good; `stop()` then joins it at
/// once and changes nothing the readers show.
#[cfg(feature = "test-hooks")]
#[test]
fn a_media_thread_that_dies_leaves_the_readers_showing_no_session() {
    let (srv, m, _viewers) = serving(2);
    hold_the_media_thread_before_it_dies(&srv);
    wait_until_the_media_thread_is_gone(&m);
    assert_eq!(readers(&srv, &m), (0, 0, 0));
    assert_eq!(srv.stats().sessions_total, 2);
    let (status, _, _) = whep_post(
        srv.local_addr(),
        "/cam",
        &TestViewer::new().offer(false),
        None,
    );
    assert_eq!(status, 503);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(readers(&srv, &m), (0, 0, 0));
    let t = Instant::now();
    srv.stop();
    assert!(t.elapsed() < Duration::from_secs(1) && srv.threads_joined_for_test());
    assert_eq!(readers(&srv, &m), (0, 0, 0));
}

/// `end_sessions` on a server whose media thread is gone is `Shutdown` at
/// once, whether the thread ended with the request queued or before it was
/// sent: nothing will ever carry it out, so it is not a `Timeout`.
#[cfg(feature = "test-hooks")]
#[test]
fn ending_sessions_once_the_media_thread_is_gone_is_shutdown() {
    let (srv, m, _viewers) = serving(1);
    hold_the_media_thread_before_it_dies(&srv);
    for when in ["queued as the thread died", "sent after it died"] {
        let t = Instant::now();
        let got = srv.end_sessions("/cam");
        let took = t.elapsed();
        assert!(
            matches!(got, Err(WhepServerError::Shutdown)),
            "{when}: {got:?}"
        );
        assert!(took < Duration::from_millis(500), "{when}: {took:?}");
        assert_eq!(readers(&srv, &m), (0, 0, 0), "{when}");
    }
    wait_until_the_media_thread_is_gone(&m);
}

/// The calls that need the media thread, on a server whose thread `end`
/// ended: each is refused as `Shutdown`, before it looks at its arguments;
/// `remove_mount` still takes a mount out of the server.
fn assert_refused_as_after_stop(srv: &WhepServer, end: &str) {
    let added = srv.add_mount("/new", MountConfig::default()).map(|_| ());
    assert!(
        matches!(added, Err(WhepServerError::Shutdown)),
        "{end}: add_mount {added:?}"
    );
    for n in [3, 65] {
        let got = srv.set_max_viewers(n);
        assert!(
            matches!(got, Err(WhepServerError::Shutdown)),
            "{end}: set_max_viewers({n}) {got:?}"
        );
    }
    for path in ["/cam", "/nowhere"] {
        let got = srv.end_sessions(path);
        assert!(
            matches!(got, Err(WhepServerError::Shutdown)),
            "{end}: end_sessions({path}) {got:?}"
        );
    }
    srv.remove_mount("/cam")
        .unwrap_or_else(|e| panic!("{end}: remove_mount {e:?}"));
    assert_eq!(srv.stats().mounts, 0, "{end}");
}

#[test]
fn after_a_stop_the_calls_that_need_the_media_thread_are_refused() {
    let (srv, _m, _viewers) = serving(1);
    srv.stop();
    assert_refused_as_after_stop(&srv, "after stop()");
}

#[cfg(feature = "test-hooks")]
#[test]
fn after_the_media_thread_dies_the_calls_that_need_it_are_refused_as_after_a_stop() {
    let (srv, m, _viewers) = serving(1);
    hold_the_media_thread_before_it_dies(&srv);
    wait_until_the_media_thread_is_gone(&m);
    assert_refused_as_after_stop(&srv, "after the media thread died");
    srv.stop();
}

/// At the first push a dead media thread refuses, the readers already show
/// no session and a call that needs the thread is already refused: the
/// thread publishes both before its queues disconnect. Ten rounds, each
/// pushing as fast as it can.
#[cfg(feature = "test-hooks")]
#[test]
fn at_the_first_push_refused_the_readers_and_the_calls_already_show_the_death() {
    let aus = h264_gop();
    for round in 0..10 {
        let (srv, m, _viewers) = serving(4);
        hold_the_media_thread_before_it_dies(&srv);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut i = 0;
        let at_first_refusal = loop {
            assert!(Instant::now() < deadline, "round {round}: still running");
            i += 1;
            let (au, key) = &aus[i % aus.len()];
            let pts = Pts90khz::new(i as i64 * 3000);
            if matches!(m.push_video(au, pts, *key), Err(PushError::Closed)) {
                break (readers(&srv, &m), srv.set_max_viewers(3));
            }
        };
        assert!(
            matches!(
                at_first_refusal,
                ((0, 0, 0), Err(WhepServerError::Shutdown))
            ),
            "round {round}: {at_first_refusal:?}"
        );
        srv.stop();
    }
}

/// A datagram starting with this and a mode byte holds the media thread
/// until a request is queued; the next `end_sessions` request then meets a
/// panic (`1` before the sessions close, `2` after, `3` inside the publish)
/// or has its reply dropped unanswered (`4`). After such a panic the thread
/// holds once more, before it publishes that no session is open, until the
/// next request is queued.
#[cfg(feature = "test-hooks")]
const END_SESSIONS_HOOK_MARKER: &[u8] = b"\x80tsthookendsessions";

/// Arms `mode` of the end-sessions hook on `srv` and waits until the media
/// thread holds for the request.
#[cfg(feature = "test-hooks")]
fn arm_the_end_sessions_hook(srv: &WhepServer, mode: u8) {
    let poke = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let datagram = [END_SESSIONS_HOOK_MARKER, &[mode]].concat();
    poke.send_to(&datagram, srv.media_addr()).unwrap();
    assert!(
        eventually(|| srv.stall_for_test().0.is_some(), Duration::from_secs(5)),
        "the media thread never held"
    );
}

/// `end_sessions` whose request the media thread held when a panic ended
/// it: `Shutdown` only once the readers show no session, however long the
/// unwinding takes, and `stop()` then joins at once.
#[cfg(feature = "test-hooks")]
fn a_request_held_as_the_thread_dies_reads_shutdown_after_the_readers_clear(mode: u8) {
    let (srv, m, _viewers) = serving(2);
    arm_the_end_sessions_hook(&srv, mode);
    let t = Instant::now();
    let got = srv.end_sessions("/cam");
    let at_return = readers(&srv, &m);
    let took = t.elapsed();
    assert!(matches!(got, Err(WhepServerError::Shutdown)), "{got:?}");
    assert_eq!(at_return, (0, 0, 0), "the readers when it returned");
    assert!(took < Duration::from_secs(1), "{took:?}");
    let t = Instant::now();
    srv.stop();
    assert!(t.elapsed() < Duration::from_secs(1) && srv.threads_joined_for_test());
}

#[cfg(feature = "test-hooks")]
#[test]
fn a_panic_before_the_sessions_close_reads_shutdown_after_the_readers_clear() {
    a_request_held_as_the_thread_dies_reads_shutdown_after_the_readers_clear(1);
}

#[cfg(feature = "test-hooks")]
#[test]
fn a_panic_after_the_sessions_close_reads_shutdown_after_the_readers_clear() {
    a_request_held_as_the_thread_dies_reads_shutdown_after_the_readers_clear(2);
}

#[cfg(feature = "test-hooks")]
#[test]
fn a_panic_inside_the_publish_reads_shutdown_after_the_readers_clear() {
    a_request_held_as_the_thread_dies_reads_shutdown_after_the_readers_clear(3);
}

/// A request a running media thread dropped unanswered is a `Timeout`,
/// never `Shutdown`: the thread answers the check that follows, so it is
/// not gone. Nothing was carried out, and the next request is.
#[cfg(feature = "test-hooks")]
#[test]
fn a_request_a_running_media_thread_drops_unanswered_is_a_timeout() {
    let (srv, m, _viewers) = serving(1);
    arm_the_end_sessions_hook(&srv, 4);
    let t = Instant::now();
    let got = srv.end_sessions("/cam");
    assert!(matches!(got, Err(WhepServerError::Timeout)), "{got:?}");
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert_eq!(readers(&srv, &m), (1, 1, 1));
    assert_eq!(srv.end_sessions("/cam").unwrap(), 1);
    assert_eq!(readers(&srv, &m), (0, 0, 0));
    srv.stop();
}

/// A request the media thread first reads as it finishes on a stop is
/// `Shutdown`, never `Ok(0)`: the thread ended no session for it.
#[cfg(feature = "test-hooks")]
#[test]
fn a_request_read_as_the_media_thread_finishes_on_a_stop_is_shutdown() {
    let (srv, m, _viewers) = serving(2);
    arm_the_end_sessions_hook(&srv, 6);
    thread::scope(|s| {
        let asked = s.spawn(|| srv.end_sessions("/cam"));
        assert!(
            eventually(|| srv.stall_for_test().1.is_some(), Duration::from_secs(5)),
            "the request was never queued"
        );
        srv.stop();
        let got = asked.join().unwrap();
        assert!(matches!(got, Err(WhepServerError::Shutdown)), "{got:?}");
    });
    assert_eq!(readers(&srv, &m), (0, 0, 0));
}

/// A request queued before `stop()` and not answered within its bound is
/// `Shutdown` once the server is stopped, never `Timeout`.
#[cfg(feature = "test-hooks")]
#[test]
fn a_late_answer_once_the_server_is_stopped_is_shutdown() {
    let (srv, m, _viewers) = serving(2);
    arm_the_end_sessions_hook(&srv, 7);
    thread::scope(|s| {
        let asked = s.spawn(|| {
            let t = Instant::now();
            (srv.end_sessions("/cam"), t.elapsed())
        });
        assert!(
            eventually(|| srv.stall_for_test().1.is_some(), Duration::from_secs(5)),
            "the request was never queued"
        );
        // Returns after its own 2 s bound: the thread holds past the
        // request's.
        srv.stop();
        let (got, took) = asked.join().unwrap();
        assert!(matches!(got, Err(WhepServerError::Shutdown)), "{got:?}");
        assert!(
            took >= Duration::from_millis(1900),
            "not the late answer: {took:?}"
        );
    });
    assert!(
        eventually(|| readers(&srv, &m) == (0, 0, 0), Duration::from_secs(5)),
        "the readers after the media thread ended: {:?}",
        readers(&srv, &m)
    );
}

/// The control queue holds 64 requests.
#[cfg(feature = "test-hooks")]
const CONTROL_QUEUE: usize = 64;

/// A request the full queue does not take is `Timeout`, never `Shutdown`,
/// and the readers still show the sessions: the server is not gone.
#[cfg(feature = "test-hooks")]
#[test]
fn a_request_the_full_queue_does_not_take_is_a_timeout() {
    use crate::loopback::STALL_MARKER;
    let (srv, m, _viewers) = serving(2);
    let poke = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    poke.send_to(STALL_MARKER, srv.media_addr()).unwrap();
    assert!(
        eventually(|| srv.stall_for_test().0.is_some(), Duration::from_secs(5)),
        "the media thread never stalled"
    );
    let began = srv.stall_for_test().0.expect("the stall began");
    // The stall lasts 3 s, the queue fills in a few milliseconds, and each
    // queued request waits 2 s: a call that starts more than 900 ms into
    // the stall may be answered, which says nothing about this rule.
    let answers: Vec<_> = thread::scope(|s| {
        let calls: Vec<_> = (0..CONTROL_QUEUE + 8)
            .map(|_| {
                s.spawn(|| {
                    let called = Instant::now();
                    let got = srv.end_sessions("/cam");
                    let took = called.elapsed();
                    (called, took, got, readers(&srv, &m), Instant::now())
                })
            })
            .collect();
        calls.into_iter().map(|c| c.join().unwrap()).collect()
    });
    let judged: Vec<_> = answers
        .iter()
        .filter(|(called, ..)| called.saturating_duration_since(began) < Duration::from_millis(900))
        .collect();
    for (_, took, got, ..) in &judged {
        assert!(
            matches!(got, Err(WhepServerError::Timeout)),
            "{got:?} after {took:?}"
        );
    }
    let refused: Vec<_> = judged
        .iter()
        .filter(|(_, took, ..)| *took < Duration::from_secs(1))
        .collect();
    assert!(!refused.is_empty(), "no request met a full queue");
    // Once the stall ends the thread reads the queued requests, which end
    // the sessions.
    let stall_ends = began + Duration::from_secs(3);
    for (.., after, read_at) in refused {
        if *read_at < stall_ends {
            assert_eq!(*after, (2, 2, 2), "the readers after a refusal");
        }
    }
}

/// A request whose reply a running media thread dropped, and whose check
/// the full queue does not take until the bound, is `Timeout`, never
/// `Shutdown`, and the readers still show the sessions.
#[cfg(feature = "test-hooks")]
#[test]
fn a_check_the_full_queue_does_not_take_is_a_timeout() {
    use std::sync::atomic::AtomicBool;
    let (srv, m, _viewers) = serving(2);
    arm_the_end_sessions_hook(&srv, 8);
    let armed = srv.stall_for_test().0;
    let stop = AtomicBool::new(false);
    let log = Mutex::new(Vec::new());
    let stopped = thread::scope(|s| {
        // Callers that keep the queue full: one that met the full queue
        // tries again 1 ms later.
        for _ in 0..CONTROL_QUEUE + 8 {
            s.spawn(|| {
                while !stop.load(Ordering::Acquire) {
                    let called = Instant::now();
                    let got = srv.end_sessions("/cam");
                    let took = called.elapsed();
                    let after = readers(&srv, &m);
                    let read_at = Instant::now();
                    log.lock()
                        .unwrap()
                        .push((called, took, got, after, read_at));
                    if took < Duration::from_millis(50) {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            });
        }
        assert!(
            eventually(
                || srv.stall_for_test().0 != armed && srv.stall_for_test().1.is_some(),
                Duration::from_secs(5)
            ),
            "the media thread never dropped a reply"
        );
        // Every request queued until the drop is past its 2 s bound 1.5 s
        // after it; the thread reads the queue again, which ends the
        // sessions, 2.5 s after it.
        let dropped = srv.stall_for_test().1.expect("the drop");
        let quiet = dropped + Duration::from_secs(2);
        thread::sleep(quiet.saturating_duration_since(Instant::now()));
        let stopped = Instant::now();
        stop.store(true, Ordering::Release);
        stopped
    });
    let (read, dropped) = srv.stall_for_test();
    let (read, dropped) = (read.unwrap(), dropped.unwrap());
    let log = log.into_inner().unwrap();
    let judged: Vec<_> = log
        .iter()
        .filter(|(.., read_at)| *read_at <= stopped)
        .collect();
    for (_, took, got, after, _) in &judged {
        assert!(
            matches!(got, Err(WhepServerError::Timeout)),
            "{got:?} after {took:?}"
        );
        assert_eq!(*after, (2, 2, 2), "the readers after {got:?}");
    }
    assert!(
        judged.iter().any(|(called, took, ..)| {
            *called >= read && *called + *took <= dropped && *took < Duration::from_millis(50)
        }),
        "the queue was not full when the reply was dropped"
    );
}

/// A request whose reply a running media thread dropped, and whose check
/// that thread does not answer within the bound, is `Timeout`, never
/// `Shutdown`; the readers still show the sessions, and the next request
/// is carried out once the thread reads again.
#[cfg(feature = "test-hooks")]
#[test]
fn a_check_a_running_media_thread_does_not_answer_in_time_is_a_timeout() {
    let (srv, m, _viewers) = serving(2);
    arm_the_end_sessions_hook(&srv, 9);
    let t = Instant::now();
    let got = srv.end_sessions("/cam");
    let took = t.elapsed();
    let after = readers(&srv, &m);
    assert!(matches!(got, Err(WhepServerError::Timeout)), "{got:?}");
    assert!(
        took >= Duration::from_millis(1900),
        "not the check's bound: {took:?}"
    );
    assert_eq!(after, (2, 2, 2));
    assert_eq!(srv.end_sessions("/cam").unwrap(), 2);
    assert_eq!(readers(&srv, &m), (0, 0, 0));
    srv.stop();
}

/// A refusal through the media thread's death comes only once the readers
/// show no session: while the dying thread holds before it publishes that,
/// `set_max_viewers` still answers `Ok` with the sessions showing, and the
/// first `Shutdown` finds the readers at zero.
#[cfg(feature = "test-hooks")]
#[test]
fn a_refusal_through_the_death_comes_only_once_the_readers_show_no_session() {
    let (srv, m, _viewers) = serving(2);
    let mut marker = END_SESSIONS_HOOK_MARKER.to_vec();
    marker.push(5);
    let poke = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    poke.send_to(&marker, srv.media_addr()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut answered_while_held = 0;
    let at_first_refusal = loop {
        assert!(Instant::now() < deadline, "never refused");
        let held = srv.stall_for_test().0.is_some();
        let answer = srv.set_max_viewers(3);
        let now = readers(&srv, &m);
        match answer {
            Ok(()) if held && now != (0, 0, 0) => answered_while_held += 1,
            Ok(()) => {}
            Err(WhepServerError::Shutdown) => break now,
            Err(e) => panic!("{e:?}"),
        }
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(
        at_first_refusal,
        (0, 0, 0),
        "the readers at the first Shutdown"
    );
    assert!(answered_while_held > 0, "no answer while the thread held");
    srv.stop();
}

/// Sends `srv`'s media thread the datagram that ends it and waits until it
/// holds: the next request or push queued ends it.
#[cfg(feature = "test-hooks")]
fn hold_the_media_thread_before_it_dies(srv: &WhepServer) {
    let poke = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    poke.send_to(THREAD_PANIC_MARKER, srv.media_addr()).unwrap();
    assert!(
        eventually(|| srv.stall_for_test().0.is_some(), Duration::from_secs(5)),
        "the media thread never held"
    );
}

/// Pushes on `m` until a push is refused as closed: the media thread is
/// gone.
#[cfg(feature = "test-hooks")]
fn wait_until_the_media_thread_is_gone(m: &MountHandle) {
    let aus = h264_gop();
    let next = std::cell::Cell::new(0);
    assert!(
        eventually(
            || {
                let i = next.replace(next.get() + 1);
                let (au, key) = &aus[i % aus.len()];
                matches!(
                    m.push_video(au, Pts90khz::new(i as i64 * 3000), *key),
                    Err(PushError::Closed)
                )
            },
            Duration::from_secs(5)
        ),
        "the media thread did not end"
    );
}
