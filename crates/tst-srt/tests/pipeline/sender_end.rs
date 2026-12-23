//! The end of a `Sender` over SRT whose receiver has stopped reading for a
//! while: what the send buffer refused is sent once there is room, within a
//! bound.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tst_core::transport::{RecvTransport, Transport, TransportError};
use tst_pipeline::{
    ManagedTransport, ReconnectMode, ReconnectPolicy, Sender, SenderConfig, ShellErrorKind,
};
use tst_srt::shells::managed_sender_from_url;
use tst_srt::{SrtListenerBuilder, SrtSocketBuilder, SrtSocketState, SrtTransport, SrtUrl};
use tst_test_helpers::timing::scaled;

/// Small buffers fill fast, and no message is dropped for its age: what a
/// receiver misses was dropped by the sender's end.
const BUFFER: u32 = 1 << 20;

/// What the receiver read, and the error that ended it.
type Read = (usize, String);

/// A listener whose one connection is read only from the instant sent
/// through the returned channel on.
fn stalled_receiver() -> (SocketAddr, mpsc::Sender<Instant>, mpsc::Receiver<Read>) {
    let mut listener = SrtListenerBuilder::new()
        .latency(Duration::from_millis(20))
        .recv_buf_bytes(BUFFER)
        .too_late_packet_drop(false)
        .bind("127.0.0.1:0")
        .expect("bind");
    let addr = listener.local_addr().expect("listener address");
    let (go, start) = mpsc::channel::<Instant>();
    let (read, done) = mpsc::channel();
    thread::spawn(move || {
        let (socket, _) = listener.accept().expect("accept");
        // Reads a broken connection to its end; a bare socket does not.
        let mut transport = SrtTransport::new(socket);
        let Ok(at) = start.recv() else { return };
        thread::sleep(at.saturating_duration_since(Instant::now()));
        let mut buf = [0u8; 1500];
        let mut got = 0;
        let end = loop {
            match transport.recv_bytes(&mut buf) {
                Ok(n) => got += n,
                Err(e) => break e.to_string(),
            }
        };
        let _ = read.send((got, end));
    });
    (addr, go, done)
}

/// A connected sender's transport with a 100 ms send timeout.
fn transport(addr: SocketAddr) -> SrtTransport {
    transport_with(addr, Duration::from_secs(5))
}

fn transport_with(addr: SocketAddr, linger: impl Into<Option<Duration>>) -> SrtTransport {
    let mut builder = SrtSocketBuilder::new();
    builder
        .latency(Duration::from_millis(20))
        .send_buf_bytes(BUFFER)
        .send_timeout(Duration::from_millis(100));
    if let Some(linger) = linger.into() {
        builder.linger(linger);
    }
    SrtTransport::new(builder.connect(addr).expect("connect"))
}

fn ts_packets(n: usize) -> Vec<u8> {
    let mut ts = vec![0xffu8; 188 * n];
    for packet in ts.chunks_mut(188) {
        packet[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
    }
    ts
}

/// Pushes TS until the send buffer refuses a bundle; how many bytes the
/// sender was given.
fn fill<T: Transport>(sender: &mut Sender<T>) -> usize {
    let ts = ts_packets(7 * 20);
    let mut pushed = 0;
    while pushed < 256 << 20 {
        pushed += ts.len();
        if let Err(e) = sender.send_ts(&ts) {
            assert_eq!(e.kind, ShellErrorKind::Backpressure, "{e}");
            return pushed;
        }
    }
    panic!("the send buffer never filled");
}

#[test]
fn an_srt_receiver_that_pauses_400_ms_gets_every_bundle_loopback() {
    require_loopback!();
    type End = fn(Sender<SrtTransport>);
    let ends: [(&str, End); 3] = [
        ("finish", |mut s| s.finish().expect("finish")),
        ("close", |mut s| s.close()),
        ("drop", drop),
    ];
    for (name, end) in ends {
        let (addr, go, done) = stalled_receiver();
        let mut sender = Sender::new(transport(addr), SenderConfig::default());
        let pushed = fill(&mut sender);
        go.send(Instant::now() + Duration::from_millis(400))
            .expect("the receiver waits for its start");
        end(sender);
        let (got, ended) = done
            .recv_timeout(scaled(Duration::from_secs(20)))
            .expect("the receiver reads to the end");
        assert_eq!(got, pushed, "{name}: the receiver ended with {ended}");
    }
}

/// Without a linger the close discards what the peer has not acknowledged,
/// so `finish` waits for the acknowledgements itself.
#[test]
fn an_srt_finish_without_a_linger_delivers_every_bundle_loopback() {
    require_loopback!();
    for linger in [None, Some(Duration::ZERO)] {
        let (addr, go, done) = stalled_receiver();
        go.send(Instant::now()).expect("the receiver reads at once");
        let mut sender = Sender::new(transport_with(addr, linger), SenderConfig::default());
        let ts = ts_packets(7 * 100);
        sender.send_ts(&ts).expect("the send buffer has room");
        sender.finish().expect("the receiver is healthy");
        let (got, ended) = done
            .recv_timeout(scaled(Duration::from_secs(20)))
            .expect("the receiver reads to the end");
        assert_eq!(got, ts.len(), "{linger:?}: the receiver ended with {ended}");
    }
}

/// The managed wrapper asks its connection before it fires its own cancel,
/// which would have closed the socket.
#[test]
fn a_managed_srt_finish_reports_what_the_receiver_has_not_acknowledged_loopback() {
    require_loopback!();
    let (addr, go, _done) = stalled_receiver();
    let managed = ManagedTransport::new(
        transport_with(addr, Duration::from_secs(1)),
        || Err(TransportError::Closed),
        ReconnectPolicy::default(),
    )
    .expect("the policy validates");
    let mut sender = Sender::new(managed, SenderConfig::default());
    fill(&mut sender);
    let e = sender.finish().expect_err("nobody reads");
    assert_eq!(e.kind, ShellErrorKind::Backpressure, "{e}");
    let text = e.to_string();
    assert!(text.contains("the receiver did not keep up"), "{text}");
    assert!(
        text.ends_with("bytes were not acknowledged before the connection closed"),
        "{text}"
    );
    drop(go);
}

/// A managed sender opened from a URL may take as long as its `linger` where
/// that is above 5 s.
#[test]
fn a_managed_srt_end_takes_the_urls_linger_loopback() {
    require_loopback!();
    let mut listener = SrtListenerBuilder::new().bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("listener address");
    let peer = thread::spawn(move || drop(listener.accept().expect("accept")));
    let url = format!("srt://{addr}?linger=7&conntimeo=500");
    let policy = ReconnectPolicy::default()
        .with_mode(ReconnectMode::Background)
        .with_max_attempts(None);
    let (mut sender, handles, _) = managed_sender_from_url(
        &SrtUrl::parse(&url).expect("url"),
        policy,
        SenderConfig::default(),
    )
    .expect("open");
    peer.join().expect("the peer is gone, with its listener");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !handles.reconnecting.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "the break was never seen");
        sender.send_ts(&ts_packets(7)).expect("sent or queued");
        thread::sleep(Duration::from_millis(5));
    }
    let began = Instant::now();
    let e = sender.finish().expect_err("no connection");
    let took = began.elapsed();
    assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{e}");
    assert!(
        took >= Duration::from_millis(6_900) && took < scaled(Duration::from_secs(9)),
        "{took:?}"
    );
}

/// Returns once libsrt has removed the socket of every connection that was
/// lost before the call. libsrt removes them in passes, each over all the
/// sockets it holds: this loses a connection of its own and waits for its
/// socket to go.
fn wait_until_lost_sockets_are_removed() {
    let mut listener = SrtListenerBuilder::new().bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("listener address");
    let peer = thread::spawn(move || drop(listener.accept().expect("accept")));
    let socket = SrtSocketBuilder::new().connect(addr).expect("connect");
    peer.join().expect("the peer is gone, with its listener");
    let deadline = Instant::now() + scaled(Duration::from_secs(20));
    while socket.state() != SrtSocketState::Closed {
        assert!(Instant::now() < deadline, "libsrt kept a lost socket");
        thread::sleep(Duration::from_millis(10));
    }
}

/// With nothing held an end does not dial: a new connection could not say
/// what the lost one delivered.
#[test]
fn a_managed_srt_finish_after_an_idle_loss_is_broken_without_a_dial_loopback() {
    require_loopback!();
    for mode in [ReconnectMode::Blocking, ReconnectMode::Background] {
        let mut listener = SrtListenerBuilder::new().bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("listener address");
        let peer = thread::spawn(move || {
            let (socket, _) = listener.accept().expect("accept");
            let mut transport = SrtTransport::new(socket);
            transport.recv_bytes(&mut [0; 1500]).expect("the bundle")
        });
        let dials = Arc::new(AtomicUsize::new(0));
        let dialled = Arc::clone(&dials);
        let managed = ManagedTransport::new(
            transport(addr),
            move || {
                dialled.fetch_add(1, Ordering::SeqCst);
                Err(TransportError::Closed)
            },
            ReconnectPolicy::default().with_mode(mode),
        )
        .expect("the policy validates");
        let mut sender = Sender::new(managed, SenderConfig::default());
        let ts = ts_packets(7);
        sender.send_ts(&ts).expect("sent");
        assert_eq!(peer.join().expect("the peer"), ts.len());
        // No statistics: the connection is lost. libsrt still holds the
        // socket, and until it removes it `finish` can read that everything
        // was acknowledged.
        let deadline = Instant::now() + scaled(Duration::from_secs(20));
        while sender.transport().socket_stats().is_some() {
            assert!(Instant::now() < deadline, "the loss was never seen");
            thread::sleep(Duration::from_millis(10));
        }
        wait_until_lost_sockets_are_removed();
        let e = sender.finish().expect_err("what arrived is not known");
        assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{e}");
        let text = e.to_string();
        assert!(
            text.ends_with("what the receiver got is not known"),
            "{text}"
        );
        assert_eq!(dials.load(Ordering::SeqCst), 0, "{mode:?}");
    }
}

/// The send that met the loss reports it once; the transport then answers
/// `Closed`, which is no close of the caller's.
#[test]
fn an_srt_finish_after_a_send_met_the_loss_is_broken_loopback() {
    require_loopback!();
    for cancelled in [false, true] {
        let mut listener = SrtListenerBuilder::new().bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("listener address");
        let peer = thread::spawn(move || drop(listener.accept().expect("accept")));
        let mut sender = Sender::new(transport(addr), SenderConfig::default());
        peer.join().expect("the peer is gone, with its listener");
        let ts = ts_packets(7);
        let deadline = Instant::now() + scaled(Duration::from_secs(20));
        let e = loop {
            assert!(Instant::now() < deadline, "no send met the loss");
            match sender.send_ts(&ts) {
                Ok(()) => thread::sleep(Duration::from_millis(5)),
                Err(e) => break e,
            }
        };
        assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{e}");
        if cancelled {
            sender.cancel_handle().expect("a cancel handle").cancel();
        }
        let e = sender.finish().expect_err("a bundle is left");
        let text = e.to_string();
        if cancelled {
            assert_eq!(e.kind, ShellErrorKind::Closed, "{text}");
        } else {
            assert_eq!(e.kind, ShellErrorKind::TransportBroken, "{text}");
            assert!(
                text.contains("the connection was lost before the end"),
                "{text}"
            );
            assert!(text.ends_with("; 1 bundle was not sent"), "{text}");
        }
        let again = sender.finish().expect_err("the first finish failed");
        assert_eq!(again.kind, ShellErrorKind::Closed, "{again}");
    }
}
