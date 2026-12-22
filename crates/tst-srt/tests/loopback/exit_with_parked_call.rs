//! Process exit with a thread still parked inside libsrt.
//!
//! `tst-srt` registers `srt_cleanup()` with C `atexit`, and `srt_cleanup()`
//! joins libsrt's `SRT:GC` thread. With a thread parked in `srt_accept` the
//! GC thread cannot finish (it destroys the condition variable the accept
//! is waiting on), so the process never exits. The exit handler therefore
//! refuses new operations, closes every socket that is still open and waits
//! for the operations in flight to return BEFORE it calls `srt_cleanup()` —
//! see `src/exit_guard.rs`.
//!
//! A regression here is a HANG, which no in-process assertion can catch, so
//! every test re-executes this test binary as a child process and gives it
//! a hard deadline: the test function is the PARENT when [`CHILD_ENV`] is
//! unset and the CHILD when it is set. The child parks a thread, proves the
//! park, prints [`PARKED`] and calls `std::process::exit(0)`.

use crate::common::{ParkLatch, park_deadline};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::UdpSocket;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tst_core::mpegts::demux::DemuxerConfig;
use tst_core::transport::RecvTransport;
use tst_pipeline::{ReconnectPolicy, SenderConfig};
use tst_srt::url::SrtUrl;
use tst_srt::{SrtListenerBuilder, SrtSocket, SrtSocketBuilder, SrtSocketConfig, SrtTransport};

/// Set (to any value) in the child's environment.
const CHILD_ENV: &str = "TST_SRT_EXIT_WITH_PARKED_CALL_CHILD";

/// Printed by the child once the park is proven (by the clean-close
/// control's child, right before its exit).
const PARKED: &str = "PARKED";

/// How long the parent lets the child run before it declares a hang. The
/// exit handler's own ceiling is 2 s; this sits well above that and under
/// nextest's 20 s kill for the network group.
const CHILD_DEADLINE: Duration = Duration::from_secs(12);

/// Prove the park, then tell the parent: [`PARKED`] is printed only once
/// [`ParkLatch::assert_parked`] has held.
fn prove_parked(latch: &ParkLatch) {
    latch.assert_parked();
    println!("{PARKED}");
    std::io::stdout().flush().expect("flush stdout");
}

/// PARENT half: re-execute this binary on `test_name` with [`CHILD_ENV`]
/// set, and require a clean exit inside [`CHILD_DEADLINE`].
pub(crate) fn expect_child_exits_cleanly(test_name: &str, expect_parked: bool) {
    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .args([test_name, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the child test process");

    let deadline = Instant::now() + CHILD_DEADLINE;
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    // The child prints a few lines at most, far below a pipe buffer, so
    // reading after it exited cannot have blocked it.
    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }

    let Some(status) = status else {
        panic!(
            "{test_name}: the child did not exit within {CHILD_DEADLINE:?} — \
             process exit hung with a call parked in libsrt\n\
             stdout:\n{stdout}\nstderr:\n{stderr}"
        );
    };
    if stdout.contains("SKIP: loopback unavailable") || stderr.contains("SKIP: loopback") {
        eprintln!("SKIP: loopback unavailable in the child");
        return;
    }
    if expect_parked {
        assert!(
            stdout.contains(PARKED),
            "{test_name}: the child never proved the park\n\
             status: {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
    assert_eq!(
        status.code(),
        Some(0),
        "{test_name}: the child did not exit cleanly\n\
         status: {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

/// The control whose child is a clean exit: everything closed, then
/// [`PARKED`], then `process::exit`.
const CLEAN_CLOSE_CONTROL: &str = "exit_with_parked_call::exit_is_clean_after_a_clean_close";

/// How much later than the clean-close control's child a timed child may
/// exit, each counted from its [`PARKED`] line. A timed child's own cost
/// over a clean exit is a few milliseconds: the exit's close ends a dial
/// at once and a read-on within one of its 5 ms pauses (measured within
/// 10 ms of the control, with and without TSan, also on one core). A dial
/// that the exit's close does not end holds the exit until libsrt next
/// looks at the dial, up to a second later (about 700 ms later in
/// `exit_ends_a_dial_in_progress_at_once`, whose exit begins 300 ms into
/// the dial).
const EXIT_MARGIN: Duration = Duration::from_millis(300);

/// PARENT half, timed: run the clean-close control's child, then
/// `test_name`'s, and require `test_name`'s to exit no more than
/// [`EXIT_MARGIN`] later after its [`PARKED`] line than the control's did.
/// The bound is relative because what a clean exit costs depends on the
/// build: libsrt's cleanup waits about a second for its collector to retire
/// the sockets closed just before, and a sanitizer's runtime adds its own
/// time to every exit (TSan sleeps one more second by default).
pub(crate) fn expect_child_exits_as_promptly_as_a_clean_one(test_name: &str) {
    let Some((control, _)) = timed_child_exit(CLEAN_CLOSE_CONTROL) else {
        return;
    };
    let Some((took, output)) = timed_child_exit(test_name) else {
        return;
    };
    eprintln!("{test_name}: exited {took:?} after the park, the clean-close control {control:?}");
    assert!(
        took <= control + EXIT_MARGIN,
        "{test_name}: the child exited {took:?} after the park, the clean-close control \
         {control:?} after its line; the margin is {EXIT_MARGIN:?}\n{output}"
    );
}

/// Run `test_name`'s child as [`expect_child_exits_cleanly`] does with the
/// park required, and return how long after printing [`PARKED`] it exited,
/// with its output; `None` when the child skipped. The child's stdout is
/// read on a thread as it comes, so the line's arrival is known to within
/// a scheduling slice.
fn timed_child_exit(test_name: &str) -> Option<(Duration, String)> {
    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .args([test_name, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the child test process");
    let out = child.stdout.take().expect("the child's stdout is piped");
    let (parked_tx, parked_rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut all = String::new();
        for line in BufReader::new(out).lines() {
            let Ok(line) = line else { break };
            if line.contains(PARKED) {
                let _ = parked_tx.send(Instant::now());
            }
            all.push_str(&line);
            all.push('\n');
        }
        all
    });

    let deadline = Instant::now() + CHILD_DEADLINE;
    let exited = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break Some((status, Instant::now()));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(2));
    };

    // The reader ends at the child's end of stdout, which its exit closes.
    let stdout = reader.join().expect("the stdout reader");
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }
    let Some((status, exited_at)) = exited else {
        panic!(
            "{test_name}: the child did not exit within {CHILD_DEADLINE:?} — \
             process exit hung with a call parked in libsrt\n\
             stdout:\n{stdout}\nstderr:\n{stderr}"
        );
    };
    if stdout.contains("SKIP: loopback unavailable") || stderr.contains("SKIP: loopback") {
        eprintln!("SKIP: loopback unavailable in the child");
        return None;
    }
    let Ok(parked_at) = parked_rx.try_recv() else {
        panic!(
            "{test_name}: the child never proved the park\n\
             status: {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    };
    assert_eq!(
        status.code(),
        Some(0),
        "{test_name}: the child did not exit cleanly\n\
         status: {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let took = exited_at.saturating_duration_since(parked_at);
    Some((took, format!("stdout:\n{stdout}\nstderr:\n{stderr}")))
}

pub(crate) fn is_child() -> bool {
    std::env::var_os(CHILD_ENV).is_some()
}

/// A listener parked in the plain blocking `accept()`.
#[test]
fn exit_is_clean_with_a_listener_parked_in_accept() {
    if !is_child() {
        expect_child_exits_cleanly(
            "exit_with_parked_call::exit_is_clean_with_a_listener_parked_in_accept",
            true,
        );
        return;
    }
    require_loopback!();
    let mut listener = SrtListenerBuilder::new()
        .bind("127.0.0.1:0")
        .expect("bind 127.0.0.1:0");
    let latch = ParkLatch::default();
    latch.park(move || listener.accept());
    prove_parked(&latch);
    // Deliberately no close and no join: the leaked-parked-thread shape.
    std::process::exit(0);
}

/// A listener parked in `accept_timeout()` — the wait is `srt_epoll_wait`,
/// not `srt_accept`.
#[test]
fn exit_is_clean_with_a_listener_parked_in_accept_timeout() {
    if !is_child() {
        expect_child_exits_cleanly(
            "exit_with_parked_call::exit_is_clean_with_a_listener_parked_in_accept_timeout",
            true,
        );
        return;
    }
    require_loopback!();
    let mut listener = SrtListenerBuilder::new()
        .bind("127.0.0.1:0")
        .expect("bind 127.0.0.1:0");
    let latch = ParkLatch::default();
    latch.park(move || listener.accept_timeout(Duration::from_secs(300)));
    prove_parked(&latch);
    std::process::exit(0);
}

/// The shape no caller-side cancel can reach: the FIRST accept inside the
/// listener-mode URL open every binding uses. The open has not returned, so
/// nothing exists to close.
#[test]
fn exit_is_clean_with_a_thread_parked_in_the_url_opens_first_accept() {
    if !is_child() {
        expect_child_exits_cleanly(
            "exit_with_parked_call::exit_is_clean_with_a_thread_parked_in_the_url_opens_first_accept",
            true,
        );
        return;
    }
    require_loopback!();
    let url = SrtUrl::parse("srt://127.0.0.1:0?mode=listener").expect("parse url");
    let latch = ParkLatch::default();
    latch.park(move || {
        tst_srt::shells::managed_demux_receiver_from_url(
            &url,
            ReconnectPolicy::default(),
            DemuxerConfig::default(),
        )
        .map(|_| ())
    });
    prove_parked(&latch);
    std::process::exit(0);
}

/// A connected socket parked in `recv()` with nothing to read.
#[test]
fn exit_is_clean_with_a_socket_parked_in_recv() {
    if !is_child() {
        expect_child_exits_cleanly(
            "exit_with_parked_call::exit_is_clean_with_a_socket_parked_in_recv",
            true,
        );
        return;
    }
    require_loopback!();
    let lb = crate::common::Loopback::bind();
    let port = lb.port;
    // The accepted side only has to stay open: hand it back and keep it.
    let accept = lb.spawn_accept(|sock| sock);
    accept.wait_ready();
    let mut socket = SrtSocketBuilder::new()
        .connect(format!("127.0.0.1:{port}"))
        .expect("connect");
    let _accepted = accept.join();

    let latch = ParkLatch::default();
    latch.park(move || {
        let mut buf = [0u8; 1500];
        socket.recv(&mut buf)
    });
    prove_parked(&latch);
    std::process::exit(0);
}

/// A connected socket parked in `send()`: the peer never reads, so its
/// receive buffer fills, the flow window closes, and the sender's own
/// buffer fills behind it. Too-late packet drop is off on both sides —
/// with it on, the sender discards what it could not deliver in time and
/// the buffer never stays full.
#[test]
fn exit_is_clean_with_a_socket_parked_in_send() {
    if !is_child() {
        expect_child_exits_cleanly(
            "exit_with_parked_call::exit_is_clean_with_a_socket_parked_in_send",
            true,
        );
        return;
    }
    require_loopback!();
    let mut listener = SrtListenerBuilder::new()
        .too_late_packet_drop(false)
        .bind("127.0.0.1:0")
        .expect("bind 127.0.0.1:0");
    let port = listener.local_addr().expect("local_addr").port();
    let cancel_accept = listener.cancel_handle();
    let accept = std::thread::spawn(move || listener.accept());
    let mut socket = SrtSocketBuilder::new()
        .too_late_packet_drop(false)
        .connect(format!("127.0.0.1:{port}"))
        .expect("connect");
    // The accept is queued by the time connect returned; the cancel only
    // rescues the join if it somehow is not.
    let joined_by = Instant::now() + crate::common::ACCEPT_DEADLINE;
    while !accept.is_finished() {
        if Instant::now() >= joined_by {
            cancel_accept.cancel();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // Kept open and never read.
    let _accepted = accept.join().expect("join accept").expect("accept");

    let latch = ParkLatch::default();
    let worker = latch.clone();
    latch.park(move || {
        let packet = [0x47u8; 1316];
        loop {
            if socket.send(&packet).is_err() {
                return;
            }
            worker.bump();
        }
    });
    prove_parked(&latch);
    std::process::exit(0);
}

/// A caller parked in `connect()`: the peer is a plain UDP socket that
/// never answers the handshake.
#[test]
fn exit_is_clean_with_a_caller_parked_in_connect() {
    if !is_child() {
        expect_child_exits_cleanly(
            "exit_with_parked_call::exit_is_clean_with_a_caller_parked_in_connect",
            true,
        );
        return;
    }
    require_loopback!();
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind the silent peer");
    let port = silent.local_addr().expect("local_addr").port();
    let latch = ParkLatch::default();
    latch.park(move || {
        SrtSocketBuilder::new()
            .connect_timeout(Duration::from_secs(300))
            .connect(format!("127.0.0.1:{port}"))
    });
    prove_parked(&latch);
    drop(silent);
    std::process::exit(0);
}

/// Control: everything closed before exit. Must exit 0 as it always did.
/// Its child prints [`PARKED`] right before the exit, so the timed tests
/// measure a clean exit against it.
#[test]
fn exit_is_clean_after_a_clean_close() {
    if !is_child() {
        expect_child_exits_cleanly(CLEAN_CLOSE_CONTROL, true);
        return;
    }
    require_loopback!();
    let lb = crate::common::Loopback::bind();
    let port = lb.port;
    let accept = lb.spawn_accept(|sock| sock);
    accept.wait_ready();
    let socket = SrtSocketBuilder::new()
        .connect(format!("127.0.0.1:{port}"))
        .expect("connect");
    let accepted = accept.join();
    socket.close();
    accepted.close();
    println!("{PARKED}");
    std::io::stdout().flush().expect("flush stdout");
    std::process::exit(0);
}

/// CHILD half: a managed sender whose `finish()` dials again, with the thread
/// that ends that dial 5 s into the end; the process exits `after` that long.
fn exit_during_a_managed_finish(after: Duration) -> ! {
    let mut listener = SrtListenerBuilder::new()
        .bind("127.0.0.1:0")
        .expect("bind 127.0.0.1:0");
    let addr = listener.local_addr().expect("listener address");
    let peer = std::thread::spawn(move || drop(listener.accept().expect("accept")));
    let url = format!("srt://{addr}?conntimeo=300000");
    let (mut sender, handles, _) = tst_srt::shells::managed_sender_from_url(
        &SrtUrl::parse(&url).expect("parse url"),
        ReconnectPolicy::default(),
        SenderConfig::default(),
    )
    .expect("open");
    // One packet waits for the end; its send then meets the closed connection.
    let mut packet = [0xffu8; 188];
    packet[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
    sender.send_ts(&packet).expect("held for the end");
    peer.join().expect("the peer is gone, with its listener");
    let deadline = Instant::now() + park_deadline();
    while sender.socket_stats().is_some() {
        assert!(Instant::now() < deadline, "the break was never seen");
        std::thread::sleep(Duration::from_millis(5));
    }
    let began = Instant::now();
    std::thread::spawn(move || sender.finish());
    while handles.attempts.load(Ordering::Acquire) == 0 {
        assert!(Instant::now() < deadline, "the end never dialled");
        std::thread::sleep(Duration::from_millis(1));
    }
    println!("{PARKED}");
    std::io::stdout().flush().expect("flush stdout");
    std::thread::sleep(after.saturating_sub(began.elapsed()));
    std::process::exit(0);
}

/// The dial of a managed sender's end is in progress, its deadline far.
#[test]
fn exit_is_clean_during_the_dial_of_a_managed_finish() {
    if !is_child() {
        expect_child_exits_cleanly(
            "exit_with_parked_call::exit_is_clean_during_the_dial_of_a_managed_finish",
            true,
        );
        return;
    }
    require_loopback!();
    exit_during_a_managed_finish(Duration::ZERO);
}

/// The process exits at the moment the dial's deadline closes its socket.
#[test]
fn exit_is_clean_at_the_deadline_of_a_managed_finish() {
    if !is_child() {
        expect_child_exits_cleanly(
            "exit_with_parked_call::exit_is_clean_at_the_deadline_of_a_managed_finish",
            true,
        );
        return;
    }
    require_loopback!();
    exit_during_a_managed_finish(Duration::from_secs(5));
}

/// A caller parked in a dial to the first of two silent addresses with a
/// 300 s connect timeout. The exit's close of its socket ends the dial,
/// the walk does not go on to the second address, and the exit takes no
/// longer than a clean one.
#[test]
fn exit_ends_a_dial_in_progress_at_once() {
    if !is_child() {
        expect_child_exits_as_promptly_as_a_clean_one(
            "exit_with_parked_call::exit_ends_a_dial_in_progress_at_once",
        );
        return;
    }
    require_loopback!();
    let silent_a = UdpSocket::bind("127.0.0.1:0").expect("bind the first silent socket");
    let silent_b = UdpSocket::bind("127.0.0.1:0").expect("bind the second silent socket");
    let a = silent_a.local_addr().expect("first silent address");
    let b = silent_b.local_addr().expect("second silent address");
    let started = Instant::now();
    let latch = ParkLatch::default();
    latch.park(move || {
        SrtSocketBuilder::new()
            .connect_timeout(Duration::from_secs(300))
            .connect(&[a, b][..])
    });
    latch.assert_parked();
    let mut buf = [0u8; 1500];
    silent_a
        .set_read_timeout(Some(park_deadline()))
        .expect("read timeout");
    silent_a
        .recv_from(&mut buf)
        .expect("the dial's first datagram reaches the first address");
    // The schedule, not a synchronisation: the exit begins 300 ms into the
    // dial, away from the moment a blocking dial would next be looked at.
    if let Some(rest) = Duration::from_millis(300).checked_sub(started.elapsed()) {
        std::thread::sleep(rest);
    }
    println!("{PARKED}");
    std::io::stdout().flush().expect("flush stdout");
    // Deliberately no close and no join: the exit handler must end the dial.
    std::process::exit(0);
}

/// A receive transport still reading a connection on after its peer closed:
/// the sender (1 000 ms latency) sends 20 messages and closes, and the
/// child exits once two of them have come out after the close, with libsrt
/// still holding the rest. The exit ends the read and takes no longer than
/// a clean one.
#[test]
fn exit_during_the_drain_is_clean_and_prompt() {
    if !is_child() {
        expect_child_exits_as_promptly_as_a_clean_one(
            "exit_with_parked_call::exit_during_the_drain_is_clean_and_prompt",
        );
        return;
    }
    require_loopback!();
    let latency = Duration::from_millis(1_000);
    let mut builder = SrtListenerBuilder::new();
    builder.latency(latency);
    let mut listener = builder.bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    let port = listener.local_addr().expect("local_addr").port();
    let mut config = SrtSocketConfig::sender_defaults();
    config.latency = Some(latency);
    let mut sender = SrtSocket::connect_with(&config, ("127.0.0.1", port)).expect("connect");
    let (socket, _) = listener.accept_timeout(park_deadline()).expect("accept");
    let (arrived_tx, arrived) = mpsc::channel();
    std::thread::spawn(move || {
        let mut transport = SrtTransport::new(socket);
        let mut buf = [0u8; 1500];
        // Ends at the transport's first error; the exit's close is one.
        while transport.recv_bytes(&mut buf).is_ok() {
            let _ = arrived_tx.send(Instant::now());
        }
    });
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(10));
        sender.send(&[0x47u8; 1316]).expect("send");
    }
    sender.close();
    let closed_at = Instant::now();
    let deadline = Instant::now() + park_deadline();
    let mut after_the_close = 0;
    while after_the_close < 2 {
        let Ok(at) = arrived.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        else {
            // The read ended (or never got a message after the close): no
            // PARKED, and the parent reports it.
            std::process::exit(0);
        };
        if at > closed_at {
            after_the_close += 1;
        }
    }
    println!("{PARKED}");
    std::io::stdout().flush().expect("flush stdout");
    // Deliberately no close and no join: the exit handler must end the read.
    std::process::exit(0);
}
