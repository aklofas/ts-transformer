//! Server accept loop. Binds a tokio `TcpListener` to the configured
//! bind URL, runs an async accept loop, and spawns
//! `session::handle_tcp_connection` (or `handle_tls_connection`) per
//! accepted client. For `rtsps://` binds, the accepted TCP stream is
//! handed to `tls::TlsServerConfig::accept` before being passed to the
//! per-session task.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::net::TcpListener;

use crate::error::RtspServerError;
use crate::rtsp::server::ServerState;

/// How long the accept loop waits before it asks again after an accept that
/// failed for a cause that can last (no free descriptor, no memory): such an
/// accept fails again at once, with the connection still waiting.
const ACCEPT_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);

/// Run the accept loop until cancellation or unrecoverable error.
///
/// Reports the bind outcome (address or typed error) through
/// `state.startup_tx`, the one-shot channel `RtspServer::start` blocks on.
/// Sets `state.local_addr` once the listener binds. Accepts until
/// `state.stop_accepting` fires (`stop()` has begun), then closes the
/// listening socket, reports it through `state.listener_closed` and goes on
/// reaping sessions; returns once the server's cancellation token fires:
/// `stop()`, Drop, or the server's hard-cancel watcher once the hard cancel
/// handle is flipped.
pub(crate) async fn run_listener(state: Arc<ServerState>) -> Result<(), RtspServerError> {
    run_listener_with(state, tokio::task::JoinSet::new()).await
}

/// [`run_listener`] with the set of session tasks it starts with: a test
/// puts a task there that outlives the cancel, to see what the drain waits
/// for.
async fn run_listener_with(
    state: Arc<ServerState>,
    mut sessions: tokio::task::JoinSet<()>,
) -> Result<(), RtspServerError> {
    // Bind. `RtspServerBuilder::new` takes only an IP literal as the host;
    // `with_url` (which the C binding's `_bind` ends in) does not check it, so
    // a DNS name can arrive here, where the bind resolves it.
    let bind_addr = format!(
        "{}:{}",
        state.builder.bind_url.host, state.builder.bind_url.port
    );

    // Take the startup channel installed by start(). Present exactly once
    // per start(); None only if the receiver was already dropped.
    let startup_tx = state.startup_tx.lock().unwrap().take();

    // Bind phase: any error here is reported through `startup_tx` so
    // start() returns it typed, instead of only logging it.
    let bind_result: Result<(TcpListener, std::net::SocketAddr), RtspServerError> = async {
        let listener = TcpListener::bind(&bind_addr).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                RtspServerError::BindAddrInUse
            } else {
                RtspServerError::Io(e.kind())
            }
        })?;
        let local = listener
            .local_addr()
            .map_err(|e| RtspServerError::Io(e.kind()))?;
        Ok((listener, local))
    }
    .await;
    let (listener, local) = match bind_result {
        Ok(ok) => ok,
        Err(e) => match startup_tx {
            // Delivered to start() — don't double-report via the task log.
            Some(tx) => match tx.send(Err(e)) {
                Ok(()) => return Ok(()),
                // start() stopped listening (timeout) — surface via the
                // spawn wrapper's error log instead.
                Err(std::sync::mpsc::SendError(Err(e))) => return Err(e),
                Err(std::sync::mpsc::SendError(Ok(_))) => unreachable!(),
            },
            None => return Err(e),
        },
    };
    // Resolve + publish the bound address BEFORE reporting success —
    // start() returning Ok guarantees local_addr() is populated.
    *state.local_addr.lock().unwrap() = Some(local);
    tracing::info!(target: "tst_rtp::server", "RTSP server listening at {local}");
    // Reports "every session task has ended" to `RtspServer::stop` on every
    // way out after a successful bind, the drain below included. Installed
    // only now, before start() hears of the success: a failed bind ran no
    // session, and latching the flag there would let a retried server's
    // `stop()` skip its drain.
    let _ended = SessionsEnded(state.sessions_ended.clone());
    if let Some(tx) = startup_tx {
        // Best-effort: start() may have timed out and dropped the receiver.
        let _ = tx.send(Ok(local));
    }

    // TLS config was pre-loaded by start() (synchronously — so bad
    // cert/key paths failed start() itself). Plaintext binds carry None.
    #[cfg(feature = "rtsp-server-tls")]
    let tls_config = state.tls_config.lock().unwrap().take();

    // `None` once `stop()` has begun: the socket is closed and nothing is
    // accepted, while the sessions live on to be sent their Notice.
    let mut listener = Some(listener);
    // Set by an accept that failed for a cause that can last: the time
    // before which the next one is not asked for, and how many have failed
    // since one succeeded.
    let mut retry_at: Option<tokio::time::Instant> = None;
    let mut failed: u64 = 0;
    loop {
        // Reap finished sessions at every turn, so the set stays as small as
        // the live count: the biased pick below takes a waiting connection
        // before it looks at the set.
        while sessions.try_join_next().is_some() {}
        tokio::select! {
            // Biased, in this order: once `stop()` has begun no connection
            // waiting in the backlog may be accepted (a random pick could take
            // the accept arm first), and a hard cancel racing `stop()` is
            // taken after the stop arm, which reports the closed socket that
            // `stop()` waits for.
            biased;
            () = state.stop_accepting.cancelled(), if listener.is_some() => {
                tracing::info!(target: "tst_rtp::server", "server stopping; listener closed");
                listener = None;
                state.listener_closed.send_replace(true);
            }
            _ = state.cancel_token.cancelled() => {
                tracing::info!(target: "tst_rtp::server", "server cancel observed; listener exiting");
                // Close the socket before the drain: `SessionsEnded` reports
                // "done" to `stop()` when this task returns, and the socket
                // must not outlive that report, or a connect made right after
                // `stop()` returns is accepted by the kernel and then reset.
                drop(listener);
                drain_sessions(&mut sessions, state.builder.graceful_shutdown_drain).await;
                return Ok(());
            }
            accept_res = accept(listener.as_ref(), retry_at) => {
                match accept_res {
                    Ok((tcp, peer)) => {
                        if failed > 0 {
                            tracing::info!(
                                target: "tst_rtp::server",
                                failed,
                                "accepting again"
                            );
                            failed = 0;
                        }
                        #[cfg(test)]
                        tests::SET_AT_ACCEPT.with_borrow_mut(|s| {
                            s.push((sessions.len(), state.active_sessions.load(Ordering::Relaxed)));
                        });
                        // Max-sessions guard — reserve the slot ATOMICALLY here,
                        // in the single-threaded accept loop, BEFORE spawning the
                        // per-session task. A plain load-then-check raced an
                        // unauthenticated connection burst: the loop accepts +
                        // spawns faster than the spawned tasks get polled to
                        // increment, so every accept read the same low count and
                        // all passed the check, blowing past the cap. The CAS
                        // reservation (compare-exchange loop) only increments while below
                        // the cap, so the counter NEVER exceeds `max_sessions`,
                        // even transiently — `stats().active_sessions` reads this
                        // same atomic, and the earlier fetch_add-then-fetch_sub
                        // refusal briefly exposed cap+1 to pollers. On over-cap we
                        // refuse (drop the TCP + continue). On success the
                        // reservation is owned by a `SessionSlot` RAII guard moved
                        // into the spawned task, whose `Drop` releases the slot on
                        // EVERY exit path (including a TLS-handshake failure that
                        // returns before the session loop runs — the leak the old
                        // in-session `fetch_sub` couldn't cover).
                        // Hand-rolled compare-exchange loop rather than
                        // `fetch_update`: that helper is deprecated on nightly in
                        // favor of `try_update`, which the pinned toolchain
                        // does not have, and the loop is all `fetch_update` does.
                        let mut n = state.active_sessions.load(Ordering::Relaxed);
                        let reserved = loop {
                            if n >= state.builder.max_sessions {
                                break false;
                            }
                            match state.active_sessions.compare_exchange_weak(
                                n,
                                n + 1,
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                            ) {
                                Ok(_) => break true,
                                Err(current) => n = current,
                            }
                        };
                        if !reserved {
                            tracing::warn!(
                                target: "tst_rtp::server",
                                "max sessions ({}) reached; refusing {peer}",
                                state.builder.max_sessions
                            );
                            drop(tcp);
                            continue;
                        }
                        let st = state.clone();
                        let slot = crate::rtsp::server::session::SessionSlot::new(state.clone());
                        #[cfg(feature = "rtsp-server-tls")]
                        {
                            let cfg = tls_config.clone();
                            if let Some(cfg) = cfg {
                                let handshake_timeout = state.builder.tls_handshake_timeout;
                                sessions.spawn(async move {
                                    let (guard, tcp) = crate::rtsp::server::socket::EndGuard::new(
                                        tcp,
                                        peer,
                                        st.builder.write_timeout,
                                        st.ended.clone(),
                                        st.resets.clone(),
                                    );
                                    // The look at the send memory covers the handshake.
                                    let connection = std::pin::pin!(async {
                                        // `slot` moves into the session on success and is
                                        // dropped by this task on the handshake-failure and
                                        // timeout paths, releasing the reserved slot either way.
                                        // Bounded handshake: a peer that connects and never
                                        // sends a ClientHello would otherwise park this
                                        // task — and its slot — forever; `max_sessions`
                                        // such connects would wedge the server at its cap.
                                        match tokio::time::timeout(handshake_timeout, cfg.accept(tcp)).await {
                                            Ok(Ok(tls_stream)) => {
                                                if let Err(e) = crate::rtsp::server::session::handle_tls_connection(st, tls_stream, peer, slot).await {
                                                    tracing::warn!(
                                                        target: "tst_rtp::server",
                                                        peer = %peer, error = ?e,
                                                        "tls session ended with error"
                                                    );
                                                }
                                            }
                                            Ok(Err(e)) if crate::rtsp::server::socket::is_given_up(&e) => {
                                                tracing::debug!(
                                                    target: "tst_rtp::server",
                                                    peer = %peer, error = %e,
                                                    "TLS handshake failed"
                                                );
                                            }
                                            Ok(Err(e)) => {
                                                tracing::warn!(
                                                    target: "tst_rtp::server",
                                                    peer = %peer, error = %e,
                                                    "TLS handshake failed"
                                                );
                                            }
                                            Err(_elapsed) => {
                                                tracing::warn!(
                                                    target: "tst_rtp::server",
                                                    peer = %peer,
                                                    // `duration_ms_saturating`, not a bare
                                                    // `as_millis() as u64`: the latter
                                                    // silently truncates for a Duration
                                                    // past ~584 million years — see its
                                                    // doc comment.
                                                    timeout_ms = crate::rtsp::client::duration_ms_saturating(handshake_timeout),
                                                    "TLS handshake deadline elapsed; dropping connection"
                                                );
                                            }
                                        }
                                    });
                                    guard.watch(connection).await;
                                });
                                continue;
                            }
                        }
                        // Plain TCP path (always available regardless of `rtsp-server-tls` feature):
                        sessions.spawn(async move {
                            if let Err(e) = crate::rtsp::server::session::handle_tcp_connection(st, tcp, peer, slot).await {
                                tracing::warn!(
                                    target: "tst_rtp::server",
                                    peer = %peer, error = ?e,
                                    "session ended with error"
                                );
                            }
                        });
                    }
                    // That connection is gone from the queue, and the next
                    // one may be sound.
                    Err(e) if lost_its_connection(&e) => {
                        tracing::warn!(
                            target: "tst_rtp::server",
                            error = %e,
                            "accept failed; continuing"
                        );
                    }
                    // Any other failure repeats at once for as long as its
                    // cause lasts: wait before the retry, and warn of the
                    // first of a run only.
                    Err(e) => {
                        retry_at = Some(tokio::time::Instant::now() + ACCEPT_RETRY_PAUSE);
                        failed += 1;
                        if failed == 1 {
                            tracing::warn!(
                                target: "tst_rtp::server",
                                error = %e,
                                "accept failed; retrying every {} ms, further failures are logged at debug level",
                                ACCEPT_RETRY_PAUSE.as_millis()
                            );
                        } else {
                            tracing::debug!(
                                target: "tst_rtp::server",
                                error = %e,
                                failed,
                                "accept failed again"
                            );
                        }
                    }
                }
            }
            // A session that ends while nothing else happens is reaped now.
            Some(_) = sessions.join_next(), if !sessions.is_empty() => {}
        }
    }
}

/// The next connection on `listener`, asked for no earlier than `not_before`;
/// never resolves once it is closed.
async fn accept(
    listener: Option<&TcpListener>,
    not_before: Option<tokio::time::Instant>,
) -> std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)> {
    if let Some(at) = not_before {
        tokio::time::sleep_until(at).await;
    }
    match listener {
        #[cfg(not(test))]
        Some(l) => l.accept().await,
        #[cfg(test)]
        Some(l) => tests::scripted_or(l.accept()).await,
        None => std::future::pending().await,
    }
}

/// Whether a failed accept took its connection with it: the peer gave it up
/// while it waited to be accepted.
fn lost_its_connection(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionRefused, ConnectionReset, InvalidInput};
    match e.kind() {
        ConnectionAborted | ConnectionRefused | ConnectionReset => true,
        // The connection came out of the queue without an address, as
        // macOS hands out one reset in an IPv6 listener's queue. That error
        // is made above the system and has no code of its own; a listening
        // socket's lasting `EINVAL` has one.
        InvalidInput => e.raw_os_error().is_none(),
        _ => false,
    }
}

/// Flips the shared "sessions ended" flag when the listener task is done,
/// however it got there.
struct SessionsEnded(Arc<tokio::sync::watch::Sender<bool>>);

impl Drop for SessionsEnded {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

/// Wait for every session task to finish, but no longer than `drain`. Tasks
/// still running at the bound are detached, not aborted: they keep ending on
/// their own cancel, as they did before the wait was tracked.
async fn drain_sessions(sessions: &mut tokio::task::JoinSet<()>, drain: std::time::Duration) {
    let all_ended = async { while sessions.join_next().await.is_some() {} };
    let _ = tokio::time::timeout(drain, all_ended).await;
    sessions.detach_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtsp::server::builder::RtspServerBuilder;
    use crate::rtsp::server::socket::tests::Lines;
    use crate::rtsp::server::test_state_with;
    use std::time::Duration;
    use tokio::time::{Instant, timeout};

    type Accepted = std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)>;

    thread_local! {
        /// What [`accept`] answers on this thread in place of the listening
        /// socket.
        static ACCEPTS: std::cell::RefCell<std::collections::VecDeque<Accepted>> =
            const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
        /// When each of those answers was given.
        static ANSWERED: std::cell::RefCell<Vec<Instant>> =
            const { std::cell::RefCell::new(Vec::new()) };
        /// The session tasks in the set and the live sessions, at each
        /// connection accepted on this thread.
        pub(super) static SET_AT_ACCEPT: std::cell::RefCell<Vec<(usize, usize)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// The next of [`ACCEPTS`] at whichever poll finds one, as a connection
    /// arrives while the loop waits; else what the socket answers.
    pub(super) async fn scripted_or(socket: impl Future<Output = Accepted>) -> Accepted {
        let mut socket = std::pin::pin!(socket);
        std::future::poll_fn(|cx| match ACCEPTS.with_borrow_mut(|a| a.pop_front()) {
            Some(answer) => {
                ANSWERED.with_borrow_mut(|at| at.push(Instant::now()));
                std::task::Poll::Ready(answer)
            }
            None => socket.as_mut().poll(cx),
        })
        .await
    }

    /// Wait for `met`, and say `what` did not come.
    async fn until(what: &str, met: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !met() {
            assert!(Instant::now() < deadline, "not within 10 s: {what}");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// A connection of this machine as the listening socket would hand it
    /// out, with its client.
    async fn a_connection() -> (
        std::net::TcpStream,
        (tokio::net::TcpStream, std::net::SocketAddr),
    ) {
        let source = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = std::net::TcpStream::connect(source.local_addr().unwrap()).unwrap();
        (client, source.accept().await.unwrap())
    }

    /// The loop takes a waiting connection before it looks at its set of
    /// session tasks, so it takes the ended ones out at every turn: a peer
    /// that keeps a connection waiting at every turn would otherwise keep
    /// every ended task in the set.
    #[tokio::test]
    async fn an_ended_session_is_reaped_although_a_connection_waits_at_every_turn() {
        let state = test_state_with(RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap());
        let (first, accepted) = a_connection().await;
        ACCEPTS.with_borrow_mut(|a| a.push_back(Ok(accepted)));
        let listener = tokio::spawn(run_listener_with(
            state.clone(),
            tokio::task::JoinSet::new(),
        ));
        until("the first connection is a session", || {
            state.active_sessions.load(Ordering::Relaxed) == 1
        })
        .await;

        // Two connections wait when the first session ends, and nothing but
        // that end wakes the loop: it takes one with the ended task in its
        // set, and has a turn before it takes the other.
        let (_second, second) = a_connection().await;
        let (_third, third) = a_connection().await;
        ACCEPTS.with_borrow_mut(|a| a.extend([Ok(second), Ok(third)]));
        drop(first);
        until("the waiting connections are accepted", || {
            SET_AT_ACCEPT.with_borrow(|s| s.len() == 3)
        })
        .await;
        let at = SET_AT_ACCEPT.with_borrow(|s| s.clone());
        assert_eq!(
            at[1],
            (1, 0),
            "the row's precondition is not met: the second connection was not \
             taken as the first session ended (tasks in the set, live sessions)"
        );
        assert_eq!(
            at[2],
            (1, 1),
            "an ended session's task was in the set a turn after it ended \
             (tasks in the set, live sessions)"
        );

        state.cancel_token.cancel();
        listener.await.unwrap().unwrap();
    }

    /// An accept that fails as it does with no free descriptor.
    fn no_descriptor() -> Accepted {
        Err(std::io::Error::other("no descriptor is free"))
    }

    /// An accept that fails for a cause that lasts fails again at once, so
    /// the loop waits before each retry and warns of the first failure only;
    /// it takes the next connection when the cause is gone, and the stop
    /// signal closes the listening socket in the middle of a wait.
    #[tokio::test(start_paused = true)]
    async fn a_failing_accept_is_retried_after_a_pause_and_warned_of_once() {
        let lines = Lines::default();
        let _logs = tracing::subscriber::set_default(lines.clone());
        let state = test_state_with(RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap());
        let (_client, accepted) = a_connection().await;
        ACCEPTS.with_borrow_mut(|a| {
            a.extend([
                no_descriptor(),
                no_descriptor(),
                no_descriptor(),
                Ok(accepted),
                no_descriptor(),
            ]);
        });
        let listener = tokio::spawn(run_listener_with(
            state.clone(),
            tokio::task::JoinSet::new(),
        ));
        until("the accept after the connection has failed", || {
            ANSWERED.with_borrow(|at| at.len() == 5)
        })
        .await;
        let failed_last = ANSWERED.with_borrow(|at| at[4]);
        // The loop is in its wait after that failure.
        state.stop_accepting.cancel();
        let mut closed = state.listener_closed.subscribe();
        closed.wait_for(|closed| *closed).await.unwrap();
        assert!(
            failed_last.elapsed() < ACCEPT_RETRY_PAUSE,
            "the stop signal waited out the pause after a failed accept"
        );

        let at = ANSWERED.with_borrow(|at| at.clone());
        for (n, retry) in at[..4].windows(2).enumerate() {
            let waited = retry[1] - retry[0];
            assert!(
                waited >= ACCEPT_RETRY_PAUSE && waited < 2 * ACCEPT_RETRY_PAUSE,
                "the accept after failure {} came after {waited:?}",
                n + 1
            );
        }
        assert_eq!(
            at[4] - at[3],
            Duration::ZERO,
            "an accept after an accepted connection waited"
        );
        assert_eq!(
            SET_AT_ACCEPT.with_borrow(|s| s.len()),
            1,
            "the connection behind the failures was not accepted"
        );
        let warned: Vec<_> = lines
            .warnings()
            .into_iter()
            .filter(|l| l.contains("accept failed"))
            .collect();
        assert_eq!(warned.len(), 2, "one warning a run of failures: {warned:?}");
        let again: Vec<_> = lines
            .of("INFO")
            .into_iter()
            .filter(|l| l.contains("accepting again"))
            .collect();
        assert_eq!(again.len(), 1, "{again:?}");
        assert!(again[0].contains("failed=3"), "{again:?}");

        state.cancel_token.cancel();
        listener.await.unwrap().unwrap();
    }

    /// A connection that failed before it was accepted is gone from the
    /// queue: the next one is asked for at once.
    #[tokio::test(start_paused = true)]
    async fn an_accept_that_lost_its_connection_delays_no_other() {
        let state = test_state_with(RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap());
        let (_client, accepted) = a_connection().await;
        ACCEPTS.with_borrow_mut(|a| {
            a.extend([
                Err(std::io::ErrorKind::ConnectionAborted.into()),
                Err(std::io::ErrorKind::ConnectionReset.into()),
                Err(std::io::ErrorKind::ConnectionRefused.into()),
                // As accept answers on macOS for a connection reset in an
                // IPv6 listener's queue: no system code.
                Err(std::io::ErrorKind::InvalidInput.into()),
                Ok(accepted),
            ]);
        });
        let listener = tokio::spawn(run_listener_with(
            state.clone(),
            tokio::task::JoinSet::new(),
        ));
        until("the connection is accepted", || {
            SET_AT_ACCEPT.with_borrow(|s| s.len() == 1)
        })
        .await;
        let at = ANSWERED.with_borrow(|at| at.clone());
        let waits: Vec<_> = at.windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(
            waits,
            [Duration::ZERO; 4],
            "the wait before the accept after each of the four failures"
        );

        state.cancel_token.cancel();
        listener.await.unwrap().unwrap();
    }

    /// `EINVAL` from the listening socket itself has the same kind as the
    /// error of a connection accepted without an address, and lasts: it is
    /// told apart by its system code.
    #[test]
    fn an_invalid_input_with_a_system_code_is_no_lost_connection() {
        #[cfg(unix)]
        let einval = libc::EINVAL;
        // WSAEINVAL
        #[cfg(windows)]
        let einval = 10022;
        let lasting = std::io::Error::from_raw_os_error(einval);
        assert_eq!(
            lasting.kind(),
            std::io::ErrorKind::InvalidInput,
            "the row's precondition is not met: the system's code {einval} reads {lasting}"
        );
        assert!(!lost_its_connection(&lasting), "{lasting}");
        let no_address: std::io::Error = std::io::ErrorKind::InvalidInput.into();
        assert!(lost_its_connection(&no_address), "{no_address}");
    }

    /// A system out of descriptors or memory fails every accept until
    /// something is freed: its codes are no lost connection, and the loop
    /// pauses before it asks again.
    #[test]
    fn an_accept_out_of_resources_is_no_lost_connection() {
        #[cfg(unix)]
        let out_of_resources = [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM];
        // WSAEMFILE, WSAENOBUFS
        #[cfg(windows)]
        let out_of_resources = [10024, 10055];
        for code in out_of_resources {
            let e = std::io::Error::from_raw_os_error(code);
            assert!(!lost_its_connection(&e), "{e}");
        }
    }

    /// The token alone ends the listener on a hard cancel or Drop: the
    /// listening socket is closed while the drain still waits for a session
    /// task that outlives the cancel, not when the task returns.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_listening_socket_is_closed_before_the_session_drain() {
        let mut builder = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        builder.graceful_shutdown_drain(Duration::from_secs(60));
        let state = test_state_with(builder);
        let (startup_tx, startup_rx) = std::sync::mpsc::channel();
        *state.startup_tx.lock().unwrap() = Some(startup_tx);
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let mut sessions = tokio::task::JoinSet::new();
        sessions.spawn(async move {
            let _ = released.await;
        });
        let listener = tokio::spawn(run_listener_with(state.clone(), sessions));
        let addr =
            tokio::task::spawn_blocking(move || startup_rx.recv_timeout(Duration::from_secs(10)))
                .await
                .unwrap()
                .expect("the listener reported its bind")
                .expect("the listener bound");
        let connect = || timeout(Duration::from_secs(5), tokio::net::TcpStream::connect(addr));
        // Control: the address takes connections before the cancel.
        drop(connect().await.expect("connect in time").expect("accepted"));

        state.cancel_token.cancel();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(Err(e)) = connect().await
                && e.kind() == std::io::ErrorKind::ConnectionRefused
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the listening socket outlived the cancel while the drain waited"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !*state.sessions_ended.borrow(),
            "the drain no longer waits for the session task"
        );
        assert!(!listener.is_finished());

        release.send(()).unwrap();
        listener.await.unwrap().unwrap();
        assert!(*state.sessions_ended.borrow());
    }

    /// Once the stop-accepting signal has fired, the accept loop takes the
    /// stop arm before another connection: during a burst of connects at
    /// most the one accept already past its `select!` is counted after the
    /// signal. Without the loop's bias a ready accept arm can be picked again
    /// and again. Linux only: a round holds about 1 800 descriptors.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn at_most_one_connection_is_accepted_after_the_stop_signal() {
        use std::sync::atomic::AtomicBool;
        use std::time::Instant as StdInstant;
        for round in 0..20 {
            let mut builder = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
            builder.max_sessions(100_000);
            builder.graceful_shutdown_drain(Duration::from_millis(10));
            let state = test_state_with(builder);
            let (startup_tx, startup_rx) = std::sync::mpsc::channel();
            *state.startup_tx.lock().unwrap() = Some(startup_tx);
            let listener = tokio::spawn(run_listener_with(
                state.clone(),
                tokio::task::JoinSet::new(),
            ));
            let addr = tokio::task::spawn_blocking(move || {
                startup_rx.recv_timeout(Duration::from_secs(10))
            })
            .await
            .unwrap()
            .expect("the listener reported its bind")
            .expect("the listener bound");

            // Connects as fast as it can until told to stop, keeping fewer
            // than 100 connections unaccepted: a full backlog (128) makes the
            // kernel drop SYNs, and each connect then waits out a 1 s retry.
            let done = Arc::new(AtomicBool::new(false));
            // Set however the round ends, so a failed round's connector stops.
            struct Done(Arc<AtomicBool>);
            impl Drop for Done {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
            let _done = Done(Arc::clone(&done));
            let connector = {
                let done = Arc::clone(&done);
                let st = Arc::clone(&state);
                std::thread::spawn(move || {
                    let mut held = Vec::new();
                    while !done.load(Ordering::Relaxed) && held.len() < 900 {
                        if held.len() - st.active_sessions.load(Ordering::Relaxed).min(held.len())
                            >= 100
                        {
                            std::thread::yield_now();
                            continue;
                        }
                        if let Ok(tcp) = std::net::TcpStream::connect(addr) {
                            held.push(tcp);
                        }
                    }
                    held
                })
            };
            // In the middle of the burst: fire the signal, count, wait for
            // the listener's report, count again.
            let st = Arc::clone(&state);
            let (at_signal, at_report) = tokio::task::spawn_blocking(move || {
                let deadline = StdInstant::now() + Duration::from_secs(10);
                while st.active_sessions.load(Ordering::Relaxed) < 200 {
                    assert!(StdInstant::now() < deadline, "the burst never reached 200");
                    std::thread::yield_now();
                }
                st.stop_accepting.cancel();
                let at_signal = st.active_sessions.load(Ordering::Relaxed);
                while !*st.listener_closed.borrow() {
                    assert!(StdInstant::now() < deadline, "the listener never reported");
                    std::thread::yield_now();
                }
                (at_signal, st.active_sessions.load(Ordering::Relaxed))
            })
            .await
            .unwrap();
            done.store(true, Ordering::Relaxed);
            let held = tokio::task::spawn_blocking(move || connector.join().unwrap())
                .await
                .unwrap();
            assert!(
                at_report <= at_signal + 1,
                "round {round}: {} connections accepted after the stop signal",
                at_report - at_signal
            );
            state.cancel_token.cancel();
            drop(held);
            listener.await.unwrap().unwrap();
        }
    }
}
