//! How long an ended push keeps what its server has not acknowledged.

use super::*;

/// A `close()` whose TEARDOWN the server answers finds nothing held: it
/// waits for the client's thread to end, not only for its word that it is
/// done.
#[test]
fn a_close_with_nothing_held_joins_the_thread() {
    let (port, server) = serve(|peer| (peer.accept_push(), peer.until_teardown()));
    let (held_tx, held) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let mut client = builder(port, "/live");
    client.done_gate = Some((held_tx, release_rx));
    let push = RtspPush::connect(client, &PushDescription::Mp2t).unwrap();
    let closing = std::thread::spawn(move || push.close());
    held.recv_timeout(scaled(Duration::from_secs(5)))
        .expect("the client's thread said it is done");
    // Time for a close that does not wait for the thread to return.
    std::thread::sleep(Duration::from_millis(100));
    assert!(!closing.is_finished(), "close returned before the thread");
    release.send(false).unwrap();
    closing.join().unwrap().expect("an accepted TEARDOWN");
    joined(server);
}

/// The rest reads the client's socket in the kernel's table.
#[cfg(target_os = "linux")]
mod linux {
    use std::net::Shutdown;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    use super::*;
    use crate::rtsp::client::driver::TailPlaces;
    use crate::rtsp::client::test_warnings::WarningLines;

    /// The bound of the tests that wait for it.
    const BOUND: Duration = Duration::from_secs(1);
    /// The bound of the tests in which something else ends the connection.
    const FAR: Duration = Duration::from_secs(60);
    /// The frames a push holds at its end, for the most part unsent.
    const FRAMES: usize = 200;

    /// What a test reads of a push after its end.
    #[derive(Clone)]
    struct Seen {
        ports: Ports,
        undelivered: Arc<AtomicU64>,
        /// The ended connections that hold a place now.
        taken: Arc<AtomicUsize>,
    }

    impl Seen {
        fn undelivered(&self) -> u64 {
            self.undelivered.load(Ordering::Relaxed)
        }

        fn taken(&self) -> usize {
            self.taken.load(Ordering::Relaxed)
        }

        fn wait_state(&self, state: u8) {
            eventually("the client's socket in the state of its end", || {
                self.ports.row() == Some(state)
            });
        }

        /// The bytes the kernel holds, or `last` once the socket is gone.
        fn held_or(&self, last: usize) -> usize {
            match self.ports.held() {
                0 => last,
                held => held,
            }
        }

        /// The connection of a push whose end began at `began` or later is
        /// still there `bound` later, and gone soon after that. Returns what
        /// the kernel last held, the end of the stream counted as a byte.
        fn reset_at(&self, began: Instant, bound: Duration) -> usize {
            let mut last = 0;
            while began.elapsed() < bound {
                last = self.held_or(last);
                let row = self.ports.row();
                assert!(
                    row.is_some() || began.elapsed() >= bound,
                    "gone after {:?}",
                    began.elapsed()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            let give_up = Instant::now() + scaled(Duration::from_secs(3));
            while let Some(state) = self.ports.row() {
                last = self.held_or(last);
                assert!(
                    Instant::now() < give_up,
                    "in state {state:#04x}, {} bytes held {:?} after the end began",
                    self.ports.held(),
                    began.elapsed()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            last
        }
    }

    /// A push built from `client` that keeps an ended connection for `bound`
    /// and whose places are its own.
    fn push_from(client: RtspClientBuilder, bound: Duration) -> (RtspPush, TcpStream, Seen) {
        let places = TailPlaces {
            taken: Arc::default(),
            limit: 64,
        };
        push_in(client, bound, places)
    }

    fn push_in(
        client: RtspClientBuilder,
        bound: Duration,
        places: TailPlaces,
    ) -> (RtspPush, TcpStream, Seen) {
        let mut client = client.undelivered_timeout(bound);
        let taken = Arc::clone(&places.taken);
        client.tail_places = Some(places);
        let (push, socket) = push_with_socket_from(client);
        let seen = Seen {
            ports: Ports::of(&socket),
            undelivered: Arc::clone(&push.client().undelivered),
            taken,
        };
        (push, socket, seen)
    }

    /// A push to the server on `port` with [`FRAMES`] frames in the kernel,
    /// which its server does not take.
    fn holding(port: u16, bound: Duration) -> (RtspPush, Seen) {
        let (mut push, socket, seen) = push_from(builder(port, "/live"), bound);
        held_in_the_kernel(&mut push, &socket, FRAMES);
        // `socket` goes here: its descriptor would keep the connection.
        (push, seen)
    }

    /// What a server read after the handshake.
    #[derive(Debug, Default)]
    struct Got {
        media: usize,
        teardown: bool,
        /// How its reads ended: `None` for the clean end.
        end: Option<ErrorKind>,
    }

    /// Read to the end of the connection, at most `chunk` bytes a read with
    /// `period` before each; nothing is answered.
    fn read_all(peer: &mut Peer, chunk: usize, period: Duration) -> Got {
        let mut got = Got::default();
        let mut buf = vec![0u8; chunk];
        loop {
            while let Some((unit, used)) = split_unit(&peer.pending[peer.at..]) {
                peer.at += used;
                match unit {
                    Unit::Frame(0, _) => got.media += 1,
                    Unit::Frame(..) => {}
                    Unit::Request(r) => got.teardown |= r.method == RtspMethod::Teardown,
                }
            }
            peer.pending.drain(..peer.at);
            peer.at = 0;
            std::thread::sleep(period);
            match peer.sock.read(&mut buf) {
                Ok(0) => return got,
                Ok(n) => peer.pending.extend_from_slice(&buf[..n]),
                Err(e) => {
                    got.end = Some(e.kind());
                    return got;
                }
            }
        }
    }

    /// A server that takes the handshake, ends its own side at the first
    /// `open` and reads to the end from the second one on.
    fn half_closing_server() -> (u16, mpsc::Sender<()>, JoinHandle<Got>) {
        let (open, gate) = mpsc::channel::<()>();
        let (port, server) = serve_small(move |peer| {
            peer.accept_push();
            let wait = || {
                gate.recv_timeout(scaled(Duration::from_secs(20)))
                    .expect("the test opens the gate");
            };
            wait();
            peer.sock.shutdown(Shutdown::Write).unwrap();
            wait();
            read_all(peer, 64 * 1024, Duration::ZERO)
        });
        (port, open, server)
    }

    /// An ended push whose server reads nothing: gone at the bound, reset,
    /// and the bytes not acknowledged are counted.
    fn ends_at_the_bound(end: impl FnOnce(RtspPush)) {
        let (port, open, server) = stopped_server();
        let (push, seen) = holding(port, BOUND);
        let began = Instant::now();
        end(push);
        let held = seen.reset_at(began, BOUND) as u64;
        eventually("the bytes counted", || seen.undelivered() > 0);
        let counted = seen.undelivered();
        // The server's kernel takes a little now and then, so what was held
        // a moment before the reset is the most that can be counted.
        assert!(
            held / 2 < counted && counted < held,
            "{held} bytes held before the reset, {counted} counted"
        );
        open.send(()).unwrap();
        let ended = joined(server);
        assert!(ended.is_reset(), "{ended:?}");
    }

    /// `close()` on a server that reads nothing answers as it always has,
    /// before the bound; the connection is reset at the bound.
    #[test]
    fn a_closed_push_to_a_server_that_reads_nothing_is_reset_at_the_bound() {
        ends_at_the_bound(|push| {
            let closed = push.close();
            assert!(matches!(closed, Err(RtspError::Timeout)), "{closed:?}");
        });
    }

    #[test]
    fn a_dropped_push_to_a_server_that_reads_nothing_is_reset_at_the_bound() {
        ends_at_the_bound(drop);
    }

    #[test]
    fn a_push_dropped_by_a_panic_is_reset_at_the_bound() {
        ends_at_the_bound(|push| {
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _push = push;
                panic!("the caller's own");
            }));
            assert!(unwound.is_err());
        });
    }

    /// The reset comes at the bound and not at a multiple of it. The bound
    /// here is long against what a busy machine adds; the exact time is the
    /// driver's own test, which needs no clock.
    #[test]
    fn the_reset_comes_soon_after_the_bound() {
        let bound = Duration::from_secs(4);
        let (port, open, server) = stopped_server();
        let (push, seen) = holding(port, bound);
        let began = Instant::now();
        drop(push);
        seen.reset_at(began, bound);
        let took = began.elapsed();
        assert!(
            took < bound + Duration::from_millis(3_500),
            "a bound of {bound:?} took {took:?}"
        );
        open.send(()).unwrap();
        joined(server);
    }

    /// A Rust drop after the caller's cancel does not reset at once, so the
    /// bound applies to it.
    #[test]
    fn a_push_dropped_after_its_cancel_is_reset_at_the_bound() {
        ends_at_the_bound(|push| {
            push.cancel_handle().cancel();
            drop(push);
        });
    }

    /// The bound is one total from the end: a server that goes on taking a
    /// little does not move it.
    #[test]
    fn a_server_that_takes_a_little_does_not_extend_the_bound() {
        let (open, gate) = mpsc::channel::<()>();
        let (port, server) = serve_small(move |peer| {
            peer.accept_push();
            gate.recv_timeout(scaled(Duration::from_secs(20)))
                .expect("the test opens the gate");
            read_all(peer, 1448, Duration::from_millis(20))
        });
        let (push, seen) = holding(port, BOUND);
        let before = seen.ports.held();
        open.send(()).unwrap();
        let began = Instant::now();
        drop(push);
        while began.elapsed() < BOUND / 2 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let halfway = seen.ports.held();
        seen.reset_at(began, BOUND);
        assert!(
            halfway < before,
            "the server took nothing: {before} bytes held at the end, {halfway} later"
        );
        let got = joined(server);
        assert_eq!(got.end, Some(ErrorKind::ConnectionReset), "{got:?}");
        assert!(seen.undelivered() > 0);
    }

    /// A server that ends its own side and reads nothing has the bound too,
    /// and the push's calls report that end as they always have.
    #[test]
    fn a_half_closed_push_is_held_for_the_bound_then_reset() {
        let (port, open, server) = half_closing_server();
        let (push, seen) = holding(port, BOUND);
        let began = Instant::now();
        open.send(()).unwrap();
        seen.wait_state(LAST_ACK);
        seen.reset_at(began, BOUND);
        eventually("the bytes counted", || seen.undelivered() > 0);
        assert_eq!(push.stats().undelivered_bytes, seen.undelivered());
        let closed = push.close();
        assert!(
            matches!(closed, Err(RtspError::Io(ErrorKind::UnexpectedEof))),
            "{closed:?}"
        );
        open.send(()).unwrap();
        let got = joined(server);
        assert_eq!(got.end, Some(ErrorKind::ConnectionReset), "{got:?}");
    }

    /// A server that ends its own side and reads on gets every byte and the
    /// clean end.
    #[test]
    fn a_half_closed_push_whose_server_reads_on_closes_in_order() {
        let (port, open, server) = half_closing_server();
        let (push, seen) = holding(port, FAR);
        open.send(()).unwrap();
        seen.wait_state(LAST_ACK);
        // Several looks at the connection.
        std::thread::sleep(Duration::from_millis(200));
        open.send(()).unwrap();
        let got = joined(server);
        assert_eq!((got.media, got.end), (FRAMES, None), "{got:?}");
        eventually("the connection let go", || seen.ports.row().is_none());
        assert_eq!(seen.undelivered(), 0);
        drop(push);
    }

    /// After the server has ended its side, the caller's cancel and the
    /// close reset the connection before the close returns, and that is not
    /// a reset the library decided on.
    #[test]
    fn the_callers_cancel_resets_a_push_its_server_has_half_closed() {
        let (port, open, server) = half_closing_server();
        let (push, seen) = holding(port, FAR);
        open.send(()).unwrap();
        seen.wait_state(LAST_ACK);
        push.cancel_handle().cancel();
        let closed = push.close();
        assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
        assert_eq!(seen.ports.row(), None, "still there after the close");
        assert_eq!(seen.taken(), 0);
        assert_eq!(seen.undelivered(), 0);
        open.send(()).unwrap();
        let got = joined(server);
        assert_eq!(got.end, Some(ErrorKind::ConnectionReset), "{got:?}");
    }

    /// The caller does not wait for a server that takes its time: `close()`
    /// returns after its own waits and leaves the connection to the bound.
    #[test]
    fn a_close_with_bytes_held_returns_before_the_bound() {
        let (port, open, server) = stopped_server();
        let (push, seen) = holding(port, FAR);
        let began = Instant::now();
        let closed = push.close();
        let took = began.elapsed();
        assert!(matches!(closed, Err(RtspError::Timeout)), "{closed:?}");
        // The TEARDOWN's 500 ms, without the 2 s wait for the thread.
        assert!(took < Duration::from_secs(2), "close took {took:?}");
        seen.wait_state(FIN_WAIT1);
        open.send(()).unwrap();
        let ended = joined(server);
        assert!(ended.teardown && ended.end.is_none(), "{ended:?}");
    }

    /// A server that reads slowly but has everything before the bound reads
    /// every byte and the clean end.
    #[test]
    fn a_slow_server_that_empties_the_buffer_in_time_reads_a_clean_end() {
        let (open, gate) = mpsc::channel::<()>();
        let (port, server) = serve_small(move |peer| {
            peer.accept_push();
            gate.recv_timeout(scaled(Duration::from_secs(20)))
                .expect("the test opens the gate");
            read_all(peer, 4096, Duration::from_millis(5))
        });
        let (push, seen) = holding(port, FAR);
        drop(push);
        seen.wait_state(FIN_WAIT1);
        open.send(()).unwrap();
        let got = joined(server);
        assert_eq!(
            (got.media, got.teardown, got.end),
            (FRAMES, true, None),
            "{got:?}"
        );
        assert_eq!(seen.undelivered(), 0);
    }

    /// A server that resets the connection while it is followed ends it at
    /// once. The kernel has let the bytes go, so there is nothing to cut.
    #[test]
    fn a_push_whose_peer_resets_during_the_bound_ends_at_once_and_is_not_a_cut() {
        let (open, gate) = mpsc::channel::<()>();
        let (port, server) = serve_small(move |peer| {
            peer.accept_push();
            gate.recv_timeout(scaled(Duration::from_secs(20)))
                .expect("the test opens the gate");
            socket2::SockRef::from(&peer.sock)
                .set_linger(Some(Duration::ZERO))
                .unwrap();
        });
        let (push, seen) = holding(port, FAR);
        drop(push);
        seen.wait_state(FIN_WAIT1);
        eventually("a place taken", || seen.taken() == 1);
        open.send(()).unwrap();
        joined(server);
        eventually("the reset connection let go", || seen.taken() == 0);
        assert_eq!(seen.undelivered(), 0);
    }

    /// The caller's cancel does not take the TEARDOWN's 500 ms away: with
    /// the send buffer full at the cancel, a server that then reads finds
    /// the TEARDOWN behind the media, and the client chooses how to close
    /// only after it was written.
    #[test]
    fn a_cancelled_push_still_writes_its_teardown_first() {
        let (open, gate) = mpsc::channel::<()>();
        let (seen_tx, teardown_seen) = mpsc::channel::<()>();
        let (port, server) = serve_small(move |peer| {
            peer.accept_push();
            gate.recv_timeout(scaled(Duration::from_secs(20)))
                .expect("the test opens the gate");
            while let Some(unit) = peer.read_unit() {
                if matches!(&unit, Unit::Request(r) if r.method == RtspMethod::Teardown) {
                    let _ = seen_tx.send(());
                }
            }
        });
        let (held_tx, held) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let mut client = builder(port, "/live");
        client.drop_gate = Some((held_tx, release_rx));
        let (push, socket, _seen) = push_from(client, FAR);
        let cancel = push.cancel_handle();
        let (queue, sender) = sending_until_refused(push, Duration::ZERO);
        wait_parked(&queue);
        steady_unsent(&socket);
        drop(socket);
        cancel.cancel();
        let (_, push) = sender.join().unwrap();
        open.send(()).unwrap();
        let closing = std::thread::spawn(move || push.close());
        held.recv_timeout(scaled(Duration::from_secs(5)))
            .expect("the client's thread reached the drop");
        let teardown = teardown_seen.recv_timeout(scaled(Duration::from_secs(5)));
        release.send(()).unwrap();
        assert!(teardown.is_ok(), "no TEARDOWN reached the server");
        let closed = closing.join().unwrap();
        assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
        joined(server);
    }

    /// With every place taken an ended push that still holds bytes after
    /// its first second is reset then and counted; a place is free again
    /// once its connection is gone.
    #[test]
    fn above_the_limit_an_ended_push_is_reset_after_its_first_second() {
        // The client's own threads log the warnings, so the subscriber is
        // the process's: no other unit test of the crate sets one.
        let warned = Arc::<Mutex<Vec<String>>>::default();
        tracing::subscriber::set_global_default(WarningLines(Arc::clone(&warned)))
            .expect("the only subscriber");
        let places = TailPlaces {
            taken: Arc::default(),
            limit: 1,
        };
        let holding = |port| {
            let (mut push, socket, seen) = push_in(builder(port, "/live"), FAR, places.clone());
            held_in_the_kernel(&mut push, &socket, FRAMES);
            (push, seen)
        };
        let (port, open_first, first_server) = stopped_server();
        let (push, first) = holding(port);
        drop(push);
        eventually("the place taken", || first.taken() == 1);

        let (port, open, server) = stopped_server();
        let (push, second) = holding(port);
        let began = Instant::now();
        drop(push);
        second.reset_at(began, Duration::from_secs(1));
        eventually("the bytes counted", || second.undelivered() > 0);
        let peer = format!("peer=127.0.0.1:{port};");
        eventually("the warning", || {
            let warned = warned.lock().unwrap();
            warned
                .iter()
                .any(|line| line.contains("too many ended connections") && line.contains(&peer))
        });
        assert_eq!(first.taken(), 1, "the first is still followed");
        open.send(()).unwrap();
        let ended = joined(server);
        assert!(ended.is_reset(), "{ended:?}");

        open_first.send(()).unwrap();
        let ended = joined(first_server);
        assert!(ended.end.is_none(), "{ended:?}");
        eventually("the place given back", || first.taken() == 0);
        assert_eq!(first.undelivered(), 0);

        let (port, open, server) = stopped_server();
        let (push, third) = holding(port);
        drop(push);
        eventually("the place taken again", || third.taken() == 1);
        open.send(()).unwrap();
        assert!(joined(server).end.is_none());
    }

    /// A panic of the client's thread while it follows an ended connection
    /// does not leave the bytes with the kernel: the connection is reset at
    /// once, and its bytes are counted.
    #[test]
    fn a_panic_of_the_clients_thread_resets_the_connection_it_follows() {
        let (port, open, server) = stopped_server();
        let (held_tx, held) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let mut client = builder(port, "/live");
        client.done_gate = Some((held_tx, release_rx));
        let (mut push, socket, seen) = push_from(client, FAR);
        held_in_the_kernel(&mut push, &socket, FRAMES);
        drop(socket);
        drop(push);
        held.recv_timeout(scaled(Duration::from_secs(5)))
            .expect("the client's thread is done with the session");
        assert_eq!(seen.ports.row(), Some(FIN_WAIT1));
        // All but the end of the stream, which the kernel counts as a byte.
        let bytes = seen.ports.held() as u64 - 1;
        release.send(true).unwrap();
        eventually("the connection reset", || seen.ports.row().is_none());
        assert_eq!(seen.undelivered(), bytes);
        open.send(()).unwrap();
        let ended = joined(server);
        assert!(ended.is_reset(), "{ended:?}");
    }

    /// How a push ends is fixed when its end begins: a cancel fired while
    /// `close()` waits, or after it has returned, leaves the connection to
    /// the bound.
    #[test]
    fn a_cancel_after_the_close_began_changes_nothing() {
        let (port, open, server) = stopped_server();
        let (push, seen) = holding(port, FAR);
        let cancel = push.cancel_handle();
        let stats = push.stats_handle();
        let reports = stats.stats().sender_reports_sent;
        let closing = std::thread::spawn(move || push.close());
        // The close has queued its last report, so it has begun.
        eventually("the close under way", || {
            stats.stats().sender_reports_sent > reports
        });
        cancel.cancel();
        let closed = closing.join().unwrap();
        assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
        seen.wait_state(FIN_WAIT1);
        cancel.cancel();
        // Several looks at the connection.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(seen.ports.row(), Some(FIN_WAIT1));
        assert_eq!(seen.undelivered(), 0);
        open.send(()).unwrap();
        let ended = joined(server);
        assert!(ended.teardown && ended.end.is_none(), "{ended:?}");
    }

    /// A cancel that ends the close's wait for its queued media came after
    /// the end began: it discards the queue and does not reset what the
    /// kernel holds.
    #[test]
    fn a_cancel_while_the_close_waits_for_its_queue_does_not_reset() {
        let (port, open, server) = stopped_server();
        let (mut push, socket, seen) = push_from(builder(port, "/live"), FAR);
        let queue = push.client().driver.media_queue();
        // Until the queue keeps frames that neither the kernel nor the
        // stream's own buffer takes.
        eventually("frames left in the queue", || {
            push.send_ts(&ts(7, 0)).unwrap();
            queue.len() >= 16
        });
        steady_unsent(&socket);
        assert!(queue.len() > 0, "the queue emptied");
        drop(socket);
        let cancel = push.cancel_handle();
        let stats = push.stats_handle();
        let reports = stats.stats().sender_reports_sent;
        let closing = std::thread::spawn(move || push.close());
        eventually("the close under way", || {
            stats.stats().sender_reports_sent > reports
        });
        assert!(queue.len() > 0, "the close had nothing to wait for");
        cancel.cancel();
        let closed = closing.join().unwrap();
        assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
        seen.wait_state(FIN_WAIT1);
        // Several looks at the connection.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(seen.ports.row(), Some(FIN_WAIT1));
        assert_eq!(seen.undelivered(), 0);
        open.send(()).unwrap();
        let ended = joined(server);
        assert!(ended.end.is_none(), "{ended:?}");
    }

    /// The same bound on `rtsps://`, where the bytes held are ciphertext.
    #[cfg(feature = "tls")]
    #[test]
    fn an_rtsps_push_is_reset_at_the_bound() {
        use crate::rtsp::client::tls::test_peer::tls_test_peer;

        let (open, gate) = mpsc::channel::<()>();
        let (port, roots, peer) = tls_test_peer(
            move |mut s| {
                accept_push_over_tls(&mut s);
                let _ = gate.recv_timeout(scaled(Duration::from_secs(20)));
            },
            |_| {},
        );
        let client = RtspClientBuilder::new(&format!("rtsps://127.0.0.1:{port}/live"))
            .unwrap()
            .tls_root_certs(roots);
        let (mut push, socket, seen) = push_from(client, BOUND);
        // The server's receive buffer is the system's: enough to fill it.
        for _ in 0..400 {
            push.send_ts(&ts(7, 0)).unwrap();
        }
        steady_unsent(&socket);
        drop(socket);
        let began = Instant::now();
        drop(push);
        seen.reset_at(began, BOUND);
        assert!(seen.undelivered() > 0);
        open.send(()).unwrap();
        peer.join().unwrap();
    }

    /// Tests that change the loopback itself, each inside a network namespace
    /// of its own.
    mod own_loopback {
        use std::process::Command;

        use tst_test_helpers::capability::skip_unless_required;

        use super::*;

        /// Set in the copy of a test that runs inside the namespace.
        const CHILD: &str = "TST_RTSP_NETNS_CHILD";
        const MODULE: &str = "rtsp::client::push::tests::ended::linux::own_loopback";
        /// What the copy prints when the kernel cannot delay packets.
        const NO_NETEM: &str = "no netem here: ";
        /// What the copy prints when it has run on delayed packets.
        const RAN: &str = "ran: ";

        /// Run `scenario` inside a new network namespace, by running the test
        /// `name` of this module again there: unprivileged (a user namespace)
        /// where the host allows it, through `sudo -n` where
        /// `TST_NETNS_SUDO=1` says the host has password-less sudo.
        fn in_a_namespace(name: &str, scenario: impl FnOnce()) {
            if std::env::var_os(CHILD).is_some() {
                return scenario();
            }
            if let Err(e) = Command::new("ip").arg("-V").output() {
                return skip_unless_required("NETNS", format!("no ip tool: {e}"));
            }
            let exe = std::env::current_exe().unwrap();
            let test = format!("{MODULE}::{name}");
            let test = [&test, "--exact", "--nocapture", "--test-threads=1"];
            let sudo = std::env::var("TST_NETNS_SUDO").is_ok_and(|v| v == "1");
            let mut cmd = if sudo {
                let mut c = Command::new("sudo");
                c.args(["-n", "unshare", "--net", "--", "env"])
                    .arg(format!("{CHILD}=1"));
                c
            } else {
                let mut c = Command::new("unshare");
                c.args(["--user", "--map-root-user", "--net", "--"])
                    .env(CHILD, "1");
                c
            };
            let out = match cmd.arg(&exe).args(test).output() {
                Ok(out) => out,
                Err(e) => return skip_unless_required("NETNS", format!("cannot run unshare: {e}")),
            };
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if let Some((_, why)) = text.split_once(NO_NETEM) {
                return skip_unless_required("NETEM", why.lines().next().unwrap_or_default());
            }
            // The child ran the scenario only if the harness reports this
            // test.
            if out.status.success() {
                assert!(text.contains("1 passed"), "the child ran no test: {text}");
                if let Some((_, what)) = text.split_once(RAN) {
                    eprintln!("{RAN}{}", what.lines().next().unwrap_or_default());
                }
                return;
            }
            if !text.contains("running 1 test") {
                return skip_unless_required("NETNS", format!("no network namespace: {text}"));
            }
            panic!("the scenario failed inside the namespace:\n{text}");
        }

        fn loopback(state: &str) {
            let out = Command::new("ip")
                .args(["link", "set", "lo", state])
                .output()
                .expect("run ip");
            assert!(
                out.status.success(),
                "ip link set lo {state}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        /// One cancelled push on a path that has gone silent. `false`: this
        /// machine was slow, the kernel had given up on the first packets
        /// before the end and kept the TEARDOWN back, so bytes were unsent
        /// and the client reset at once, which is another rule.
        fn cancelled_in_flight() -> bool {
            loopback("up");
            let (port, _server) = serve(|peer| {
                peer.accept_push();
                peer.until_hangup()
            });
            let (held_tx, held) = mpsc::channel();
            let (release, release_rx) = mpsc::channel();
            let mut client = builder(port, "/live");
            client.drop_gate = Some((held_tx, release_rx));
            let (mut push, socket, seen) = push_from(client, BOUND);
            for _ in 0..50 {
                push.send_ts(&ts(7, 0)).unwrap();
            }
            eventually("everything acknowledged", || seen.ports.held() == 0);
            loopback("down");
            for _ in 0..5 {
                push.send_ts(&ts(7, 0)).unwrap();
            }
            push.client()
                .driver
                .drain_media(&push.cancel_handle())
                .unwrap();
            drop(socket);
            push.cancel_handle().cancel();
            let closing = std::thread::spawn(move || push.close());
            let reset = held
                .recv_timeout(scaled(Duration::from_secs(5)))
                .expect("the client's thread reached the drop");
            let began = Instant::now();
            release.send(()).unwrap();
            let closed = closing.join().unwrap();
            assert!(matches!(closed, Err(RtspError::LocalCancel)), "{closed:?}");
            if reset {
                return false;
            }
            seen.reset_at(began, BOUND);
            // Five packets and the TEARDOWN.
            assert!(
                seen.undelivered() > 5 * 1332,
                "{} counted",
                seen.undelivered()
            );
            true
        }

        /// The path to the server goes away: every byte is in flight and
        /// none is unsent.
        #[test]
        fn a_cancelled_push_on_a_silent_path_is_reset_at_the_bound() {
            in_a_namespace(
                "a_cancelled_push_on_a_silent_path_is_reset_at_the_bound",
                || {
                    assert!(
                        (0..10).any(|_| cancelled_in_flight()),
                        "bytes were unsent at the end of every push"
                    );
                },
            );
        }

        /// 150 pushes to servers that read everything end within one round
        /// trip of 40 ms: more than the process has places, and every
        /// server reads the TEARDOWN and the clean end.
        #[test]
        fn many_ends_within_a_round_trip_are_all_in_order() {
            in_a_namespace("many_ends_within_a_round_trip_are_all_in_order", || {
                loopback("up");
                let delay = Command::new("tc")
                    .args(["qdisc", "add", "dev", "lo", "root", "netem"])
                    .args(["delay", "20ms", "limit", "100000"])
                    .output();
                match delay {
                    Ok(out) if out.status.success() => {}
                    Ok(out) => {
                        let why = String::from_utf8_lossy(&out.stderr);
                        return println!("{NO_NETEM}{}", why.replace('\n', " "));
                    }
                    Err(e) => return println!("{NO_NETEM}{e}"),
                }
                let places = TailPlaces {
                    taken: Arc::default(),
                    limit: 64,
                };
                let connecting: Vec<_> = (0..150)
                    .map(|_| {
                        let places = places.clone();
                        std::thread::spawn(move || {
                            let (port, server) = serve(|peer| {
                                peer.accept_push();
                                read_all(peer, 64 * 1024, Duration::ZERO)
                            });
                            let (push, _, seen) = push_in(builder(port, "/live"), FAR, places);
                            (push, seen, server)
                        })
                    })
                    .collect();
                let pushes: Vec<_> = connecting.into_iter().map(|c| c.join().unwrap()).collect();
                let count = pushes.len();
                let began = Instant::now();
                let ended: Vec<_> = pushes
                    .into_iter()
                    .map(|(push, seen, server)| {
                        drop(push);
                        (seen, server)
                    })
                    .collect();
                let dropped = began.elapsed();
                for (seen, server) in ended {
                    let got = joined(server);
                    assert!(got.teardown && got.end.is_none(), "{got:?}");
                    assert_eq!(seen.undelivered(), 0);
                }
                println!(
                    "{RAN}{count} pushes dropped within {dropped:?} over netem's 20 ms each way, \
                     every server read its TEARDOWN and clean end within {:?}",
                    began.elapsed()
                );
            });
        }
    }
}
