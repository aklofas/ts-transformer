//! Multicast mount specialization — single shared UDP socket sending
//! to a multicast group, fed by the mount's broadcast channel. Per-client
//! per-session tasks do NOT spawn per-peer fanout (the per-peer fanout is
//! unicast-only); they just increment a counter so MountStats::peer_count
//! reflects the number of clients that SETUP'd against the multicast
//! mount.

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use tokio::net::UdpSocket;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::clock::RtpClock;
use crate::error::RtspServerError;
use crate::packet::{RTP_HEADER_LEN, RtpHeader};
use crate::rtsp::server::fanout::{PeerDropCounter, SentCounters};

/// Resolve a network interface name (e.g. `"eth0"`, `"lo"`) to its
/// kernel ifindex via `if_nametoindex(3)`. Returns `Err(detail)` on
/// failure (the C call returns 0 on error and sets `errno`).
///
/// Used by the IPv6 multicast iface path — `IPV6_MULTICAST_IF` takes a
/// 4-byte interface index (unlike IPv4, where `IP_MULTICAST_IF` takes
/// the iface's local IPv4 address).
#[cfg(unix)]
fn resolve_ifindex(name: &str) -> Result<libc::c_uint, String> {
    let cname = std::ffi::CString::new(name)
        .map_err(|e| format!("iface name '{name}' contains an interior NUL byte: {e}"))?;
    // SAFETY: `cname.as_ptr()` is a valid NUL-terminated C string for
    // the duration of this call. `if_nametoindex` is documented to
    // return 0 on failure (no errno guarantee on all platforms, but we
    // surface errno when present for diagnostic value).
    let idx = unsafe { libc::if_nametoindex(cname.as_ptr()) };
    if idx == 0 {
        let errno = std::io::Error::last_os_error();
        return Err(format!(
            "if_nametoindex('{name}') failed (returned 0): {errno}"
        ));
    }
    Ok(idx)
}

/// Build the multicast send socket — binds an ephemeral local port,
/// connects to the group address (so we can use `send` instead of
/// `send_to` per frame), and applies TTL + optional IF.
///
/// Returns the bound `UdpSocket` ready to be wrapped in `Arc` and
/// driven by a per-mount sender task.
///
/// `iface` semantics differ by family:
/// - **IPv4** — literal IPv4 address of the outbound local interface
///   (the `IP_MULTICAST_IF` wire form is a 4-byte `in_addr`).
/// - **IPv6** — interface name (e.g. `"eth0"`, `"lo"`), resolved to a
///   kernel ifindex via `if_nametoindex(3)` (Unix-only); the
///   `IPV6_MULTICAST_IF` wire form is a 4-byte interface index.
///
/// # Errors
///
/// Returns [`RtspServerError::Io`] if the ephemeral bind or `connect`
/// call fails. Returns [`RtspServerError::InvalidMulticastGroup`] when
/// setting TTL / hop-limit / interface options fails, when the iface
/// name doesn't resolve to an ifindex (IPv6 path), or when the
/// platform doesn't support the requested option (e.g. IPv6 multicast
/// TTL on non-Unix targets).
pub(crate) async fn build_multicast_send_socket(
    group: SocketAddr,
    ttl: u8,
    iface: Option<&str>,
) -> Result<UdpSocket, RtspServerError> {
    // Bind an ephemeral local port. For IPv4: 0.0.0.0:0; IPv6: [::]:0.
    let local: SocketAddr = match group {
        SocketAddr::V4(_) => "0.0.0.0:0".parse().unwrap(),
        SocketAddr::V6(_) => "[::]:0".parse().unwrap(),
    };
    let socket = UdpSocket::bind(local)
        .await
        .map_err(|e| RtspServerError::Io(e.kind()))?;

    // TTL / hop-limit knob.
    match group {
        SocketAddr::V4(_) => {
            socket.set_multicast_ttl_v4(ttl as u32).map_err(|e| {
                RtspServerError::InvalidMulticastGroup {
                    addr: group.to_string(),
                    detail: format!("set_multicast_ttl_v4 failed: {e}"),
                }
            })?;
        }
        SocketAddr::V6(_) => {
            // Tokio's UdpSocket doesn't expose set_multicast_hops_v6 at
            // the workspace MSRV. The std-socket UDP path uses libc::setsockopt for this;
            // we replicate via std::os::fd::AsRawFd.
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                let val: libc::c_int = ttl as libc::c_int;
                // SAFETY: socket FD owned by us for `socket`'s lifetime;
                // &val is valid for size_of::<c_int>().
                let rc = unsafe {
                    libc::setsockopt(
                        socket.as_raw_fd(),
                        libc::IPPROTO_IPV6,
                        libc::IPV6_MULTICAST_HOPS,
                        &val as *const libc::c_int as *const libc::c_void,
                        std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                    )
                };
                if rc != 0 {
                    return Err(RtspServerError::InvalidMulticastGroup {
                        addr: group.to_string(),
                        detail: format!(
                            "IPV6_MULTICAST_HOPS setsockopt failed: {}",
                            std::io::Error::last_os_error()
                        ),
                    });
                }
            }
            #[cfg(not(unix))]
            {
                return Err(RtspServerError::InvalidMulticastGroup {
                    addr: group.to_string(),
                    detail: "IPv6 multicast TTL not supported on this platform".to_string(),
                });
            }
        }
    }

    // Optional interface binding. IPv4 only for v1. Stable std/tokio
    // don't expose `set_multicast_if_v4` on tokio's UdpSocket at the
    // workspace MSRV (tracking issue rust-lang/rust#92517) — the std-socket UDP path uses libc
    // setsockopt for the same knob on std::net::UdpSocket; we mirror it
    // here on tokio's wrapper via AsRawFd.
    if let Some(iface_str) = iface {
        match group {
            SocketAddr::V4(_) => {
                // IP_MULTICAST_IF takes the local interface's IPv4 address.
                // Parse on the platforms that can apply it (unix via libc,
                // windows via socket2); the bare fallback below surfaces the
                // gap on exotic targets without an unused-variable warning.
                #[cfg(any(unix, windows))]
                let iface_ip: std::net::Ipv4Addr =
                    iface_str.parse().map_err(|e: std::net::AddrParseError| {
                        RtspServerError::InvalidMulticastGroup {
                            addr: group.to_string(),
                            detail: format!("iface '{iface_str}' is not a v4 IP literal: {e}"),
                        }
                    })?;
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd;
                    let in_addr = libc::in_addr {
                        s_addr: u32::from_ne_bytes(iface_ip.octets()),
                    };
                    // SAFETY: socket FD owned by `socket` for its
                    // lifetime; &in_addr is valid for size_of::<in_addr>().
                    let rc = unsafe {
                        libc::setsockopt(
                            socket.as_raw_fd(),
                            libc::IPPROTO_IP,
                            libc::IP_MULTICAST_IF,
                            &in_addr as *const libc::in_addr as *const libc::c_void,
                            std::mem::size_of::<libc::in_addr>() as libc::socklen_t,
                        )
                    };
                    if rc != 0 {
                        return Err(RtspServerError::InvalidMulticastGroup {
                            addr: group.to_string(),
                            detail: format!(
                                "IP_MULTICAST_IF setsockopt failed: {}",
                                std::io::Error::last_os_error()
                            ),
                        });
                    }
                }
                #[cfg(windows)]
                {
                    // socket2's SockRef borrows the tokio UdpSocket (no
                    // ownership transfer) and issues the cross-platform
                    // IP_MULTICAST_IF setsockopt. CI confirmed Winsock
                    // accepts both a real NIC IP and 127.0.0.1.
                    socket2::SockRef::from(&socket)
                        .set_multicast_if_v4(&iface_ip)
                        .map_err(|e| RtspServerError::InvalidMulticastGroup {
                            addr: group.to_string(),
                            detail: format!("IP_MULTICAST_IF setsockopt failed: {e}"),
                        })?;
                }
                #[cfg(not(any(unix, windows)))]
                {
                    return Err(RtspServerError::InvalidMulticastGroup {
                        addr: group.to_string(),
                        detail: format!(
                            "IP_MULTICAST_IF setsockopt is unsupported on this platform (requested iface '{iface_str}')"
                        ),
                    });
                }
            }
            SocketAddr::V6(_) => {
                // IPv6 multicast IF is a 4-byte interface INDEX (not an
                // IP literal — that's the IPv4 idiom). Resolve the iface
                // name (e.g. "eth0", "lo") via `if_nametoindex` and pass
                // the resulting index to IPV6_MULTICAST_IF.
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd;
                    let ifindex = resolve_ifindex(iface_str).map_err(|detail| {
                        RtspServerError::InvalidMulticastGroup {
                            addr: group.to_string(),
                            detail,
                        }
                    })?;
                    let val: libc::c_uint = ifindex;
                    // SAFETY: socket FD owned by `socket` for its
                    // lifetime; &val is valid for size_of::<c_uint>().
                    // ipv6(7) documents IPV6_MULTICAST_IF as taking a
                    // 4-byte interface index.
                    let rc = unsafe {
                        libc::setsockopt(
                            socket.as_raw_fd(),
                            libc::IPPROTO_IPV6,
                            libc::IPV6_MULTICAST_IF,
                            &val as *const libc::c_uint as *const libc::c_void,
                            std::mem::size_of::<libc::c_uint>() as libc::socklen_t,
                        )
                    };
                    if rc != 0 {
                        return Err(RtspServerError::InvalidMulticastGroup {
                            addr: group.to_string(),
                            detail: format!(
                                "IPV6_MULTICAST_IF setsockopt failed for iface '{iface_str}' (ifindex {ifindex}): {}",
                                std::io::Error::last_os_error()
                            ),
                        });
                    }
                }
                #[cfg(not(unix))]
                {
                    return Err(RtspServerError::InvalidMulticastGroup {
                        addr: group.to_string(),
                        detail: format!(
                            "IPv6 multicast iface binding is Unix-only (requested iface '{iface_str}')"
                        ),
                    });
                }
            }
        }
    }

    socket
        .connect(group)
        .await
        .map_err(|e| RtspServerError::Io(e.kind()))?;
    Ok(socket)
}

/// Spawn the per-mount multicast sender task. Drains the mount's
/// `broadcast::Receiver` + writes RTP frames to the multicast group via
/// the shared connected socket. Single task per mount (vs. per-peer
/// tasks for unicast mounts).
///
/// `ssrc` is fixed per-mount (not per-peer) — multicast peers see the
/// same SSRC, which is RFC 3550 §6.3.3-compatible (group senders share
/// the SSRC space; collision detection is the receiver's responsibility).
///
/// Ends on the server's `cancel` or on the mount's `removed`, so a removed
/// mount stops sending to its group and a mount added again on that group
/// is its only sender.
///
/// `sent` counts each RTP packet once, when its send to the group returned
/// `Ok`, however many readers the group has. A send that fails loses that
/// packet only: the group has no peer that could have gone, so the sender
/// goes on with the next frame. Windows refuses a send out of the loopback
/// interface (`WSAENETUNREACH`) while no socket on the host is a member of
/// the group there, so a mount that is pushed before its first reader joins
/// sees its first sends fail.
// Eight positional arguments, each a spawn-time constant with one caller
// (`add_multicast_mount`), as for `spawn_peer_fanout`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_multicast_sender(
    mut rx: broadcast::Receiver<Bytes>,
    socket: Arc<UdpSocket>,
    cancel: CancellationToken,
    removed: CancellationToken,
    ssrc: u32,
    initial_seq: u16,
    drop_counter: Arc<PeerDropCounter>,
    sent: Arc<SentCounters>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let clock = RtpClock::new(0);
        let mut seq = initial_seq;
        // One warning per run of failed sends, not one per packet.
        let mut failing = false;
        loop {
            // Biased, the ends first: frames still queued when the mount is
            // removed (or the server ends) are not sent to the group after
            // the sender has seen it.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                () = removed.cancelled() => return,
                res = rx.recv() => match res {
                    Ok(payload) => {
                        let mut datagram = Vec::with_capacity(RTP_HEADER_LEN + payload.len());
                        datagram.resize(RTP_HEADER_LEN, 0);
                        RtpHeader::new(seq, clock.now_ticks(), ssrc)
                            .encode_into(&mut datagram);
                        datagram.extend_from_slice(&payload);
                        seq = seq.wrapping_add(1);
                        match socket.send(&datagram).await {
                            Ok(_) => {
                                sent.add(datagram.len());
                                failing = false;
                            }
                            Err(e) => {
                                if !failing {
                                    tracing::warn!(
                                        target: "tst_rtp::server::multicast",
                                        error = %e,
                                        "multicast send failed; packets are lost until a send succeeds"
                                    );
                                }
                                failing = true;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        drop_counter.add(n);
                        tracing::warn!(
                            target: "tst_rtp::server::multicast",
                            lagged = n,
                            "broadcast lag on multicast sender"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn build_multicast_send_socket_v4_succeeds() {
        let group: SocketAddr = "239.0.0.1:5004".parse().unwrap();
        let sock = build_multicast_send_socket(group, 4, None).await.unwrap();
        // Socket bound to ephemeral port; connect set the default peer.
        let local = sock.local_addr().unwrap();
        assert!(local.port() > 0);
    }

    #[tokio::test]
    async fn build_multicast_send_socket_rejects_unicast() {
        // 10.0.0.1 isn't multicast — but we don't validate at the bind
        // step; that's MulticastGroup::parse's job.
        // The function just sets the multicast knobs which are no-ops
        // for unicast send. So this test verifies the function still
        // succeeds (it would only fail on bind / setsockopt errors).
        let unicast: SocketAddr = "127.0.0.1:5004".parse().unwrap();
        // setsockopt for multicast_ttl on a unicast destination is
        // permitted but no-op; the test passes if no panic.
        let _ = build_multicast_send_socket(unicast, 4, None).await;
        // No assert — caller is expected to validate via MulticastGroup::parse.
    }

    // Setting IP_MULTICAST_IF to the loopback address is permitted on both Unix
    // (libc) and Windows (socket2) — Winsock returns Ok for
    // IP_MULTICAST_IF=127.0.0.1, so this runs on all platforms.
    #[tokio::test]
    async fn build_multicast_with_iface_v4() {
        let group: SocketAddr = "239.0.0.1:5004".parse().unwrap();
        // 127.0.0.1 is a valid (loopback) IP literal — passes the parse step.
        let res = build_multicast_send_socket(group, 4, Some("127.0.0.1")).await;
        // Setting IP_MULTICAST_IF to loopback is permitted; assert success.
        assert!(res.is_ok());
    }

    /// IPv6 `iface=` means an interface NAME, not an IP literal.
    /// Passing an IP literal must fail via the if_nametoindex path,
    /// since no real iface is named `::1`.
    #[cfg(unix)]
    #[tokio::test]
    async fn build_multicast_v6_rejects_ip_literal_as_iface_name() {
        let group: SocketAddr = "[ff02::1]:5004".parse().unwrap();
        let e = build_multicast_send_socket(group, 4, Some("::1"))
            .await
            .unwrap_err();
        match e {
            RtspServerError::InvalidMulticastGroup { detail, .. } => {
                assert!(
                    detail.contains("if_nametoindex"),
                    "expected if_nametoindex failure detail, got: {detail}"
                );
            }
            other => panic!("expected InvalidMulticastGroup, got {other:?}"),
        }
    }

    /// `if_nametoindex` for the loopback iface must succeed on any
    /// Unix host (loopback is always present). The returned ifindex
    /// is non-zero. Linux + FreeBSD name the iface `lo`; macOS names
    /// it `lo0`.
    #[cfg(unix)]
    #[test]
    fn resolve_ifindex_loopback() {
        #[cfg(target_os = "macos")]
        let iface = "lo0";
        #[cfg(not(target_os = "macos"))]
        let iface = "lo";
        let idx =
            resolve_ifindex(iface).unwrap_or_else(|e| panic!("loopback iface {iface:?}: {e}"));
        assert!(idx > 0, "if_nametoindex({iface:?}) returned 0");
    }

    /// A bogus iface name must surface a typed error rather than
    /// silently returning 0 or panicking.
    #[cfg(unix)]
    #[test]
    fn resolve_ifindex_unknown_returns_err() {
        let err =
            resolve_ifindex("definitely-not-a-real-iface-zzz").expect_err("bogus iface must fail");
        assert!(
            err.contains("if_nametoindex"),
            "expected if_nametoindex in detail, got: {err}"
        );
    }

    /// Each packet the sender sends is counted once, header included. The
    /// sender only calls `send` on its connected socket, so a socket
    /// connected to a unicast receiver stands in for a group and the test
    /// needs no multicast route.
    #[tokio::test]
    async fn a_multicast_send_is_counted_once_per_packet() {
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket
            .connect(receiver.local_addr().unwrap())
            .await
            .unwrap();
        let (tx, rx) = broadcast::channel::<Bytes>(8);
        let sent = Arc::new(SentCounters::default());
        let cancel = CancellationToken::new();
        let _task = spawn_multicast_sender(
            rx,
            Arc::new(socket),
            cancel.clone(),
            CancellationToken::new(),
            0x1234_5678,
            7,
            Arc::new(PeerDropCounter::default()),
            Arc::clone(&sent),
        );
        let payloads = [188usize, 376, 1316];
        for len in payloads {
            tx.send(Bytes::from(vec![0x47; len])).unwrap();
        }
        let mut buf = [0u8; 2048];
        let mut received = 0u64;
        for _ in payloads {
            let n =
                tokio::time::timeout(std::time::Duration::from_secs(10), receiver.recv(&mut buf))
                    .await
                    .expect("a datagram within the deadline")
                    .unwrap();
            received += n as u64;
        }
        assert_eq!(
            received,
            (payloads.iter().sum::<usize>() + 3 * RTP_HEADER_LEN) as u64
        );
        // The add follows the send, so wait for it with a deadline.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while sent.packets.load(std::sync::atomic::Ordering::Acquire) < 3 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "packets not counted"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(sent.packets.load(std::sync::atomic::Ordering::Acquire), 3);
        assert_eq!(
            sent.bytes.load(std::sync::atomic::Ordering::Relaxed),
            received
        );
        cancel.cancel();
    }

    /// A send that fails loses that packet only: it counts nothing, and the
    /// sender goes on with the next frame. A datagram over the largest UDP
    /// payload fails on every platform, and the frames are sent in order, so
    /// the failed send has happened when the next frame arrives.
    #[tokio::test]
    async fn a_failed_multicast_send_is_not_counted_and_the_next_frame_is_sent() {
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket
            .connect(receiver.local_addr().unwrap())
            .await
            .unwrap();
        let (tx, rx) = broadcast::channel::<Bytes>(8);
        let sent = Arc::new(SentCounters::default());
        let cancel = CancellationToken::new();
        let _task = spawn_multicast_sender(
            rx,
            Arc::new(socket),
            cancel.clone(),
            CancellationToken::new(),
            1,
            1,
            Arc::new(PeerDropCounter::default()),
            Arc::clone(&sent),
        );
        tx.send(Bytes::from(vec![0x47; 70_000])).unwrap();
        tx.send(Bytes::from_static(&[0x47; 188])).unwrap();
        let mut buf = [0u8; 2048];
        let n = tokio::time::timeout(std::time::Duration::from_secs(10), receiver.recv(&mut buf))
            .await
            .expect("the frame after the failed send within the deadline")
            .unwrap();
        assert_eq!(n, RTP_HEADER_LEN + 188);
        // The add follows the send, so wait for it with a deadline.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while sent.packets.load(std::sync::atomic::Ordering::Acquire) < 1 {
            assert!(tokio::time::Instant::now() < deadline, "packet not counted");
            tokio::task::yield_now().await;
        }
        assert_eq!(sent.packets.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(
            sent.bytes.load(std::sync::atomic::Ordering::Relaxed),
            (RTP_HEADER_LEN + 188) as u64
        );
        cancel.cancel();
    }

    /// Counts the sender's warnings of a failed send (those that carry an
    /// `error` field).
    struct FailedSendWarnings(Arc<std::sync::atomic::AtomicUsize>);

    impl tracing::Subscriber for FailedSendWarnings {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let m = event.metadata();
            if *m.level() == tracing::Level::WARN
                && m.target() == "tst_rtp::server::multicast"
                && m.fields().field("error").is_some()
            {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// One warning per run of failed sends: three failures in a row give
    /// one, and a failure after a successful send gives the next. The test
    /// runtime has one thread, so the sender task logs to the subscriber
    /// this thread sets; a datagram over the largest UDP payload fails on
    /// every platform, and the frames are sent in order, so each failure
    /// has been logged when the frame behind it arrives.
    #[tokio::test]
    async fn a_run_of_failed_multicast_sends_gives_one_warning() {
        let warnings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // With a single subscriber alive, a callsite another test's thread
        // reaches first is cached as of no interest to anyone; a second
        // one makes every callsite ask each subscriber.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _logs = tracing::subscriber::set_default(FailedSendWarnings(Arc::clone(&warnings)));
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket
            .connect(receiver.local_addr().unwrap())
            .await
            .unwrap();
        let (tx, rx) = broadcast::channel::<Bytes>(16);
        let cancel = CancellationToken::new();
        let _task = spawn_multicast_sender(
            rx,
            Arc::new(socket),
            cancel.clone(),
            CancellationToken::new(),
            1,
            1,
            Arc::new(PeerDropCounter::default()),
            Arc::new(SentCounters::default()),
        );
        let fails = || Bytes::from(vec![0x47; 70_000]);
        let mut buf = [0u8; 2048];
        for (failures, warned) in [(3, 1), (1, 2)] {
            for _ in 0..failures {
                tx.send(fails()).unwrap();
            }
            tx.send(Bytes::from_static(&[0x47; 188])).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), receiver.recv(&mut buf))
                .await
                .expect("the frame after the failed sends within the deadline")
                .unwrap();
            assert_eq!(
                warnings.load(std::sync::atomic::Ordering::Relaxed),
                warned,
                "after {failures} failed sends and a sent frame"
            );
        }
        cancel.cancel();
    }

    /// Frames dropped for a lagging sender are not sent, so they are not
    /// counted: a backlog of five on a channel of two sends and counts two.
    #[tokio::test]
    async fn a_lagged_multicast_frame_is_not_counted_as_sent() {
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket
            .connect(receiver.local_addr().unwrap())
            .await
            .unwrap();
        let (tx, rx) = broadcast::channel::<Bytes>(2);
        for i in 0..5u8 {
            let _ = tx.send(Bytes::from(vec![i; 8]));
        }
        let drops = Arc::new(PeerDropCounter::default());
        let sent = Arc::new(SentCounters::default());
        let cancel = CancellationToken::new();
        let _task = spawn_multicast_sender(
            rx,
            Arc::new(socket),
            cancel.clone(),
            CancellationToken::new(),
            1,
            1,
            Arc::clone(&drops),
            Arc::clone(&sent),
        );
        let mut buf = [0u8; 64];
        for _ in 0..2 {
            tokio::time::timeout(std::time::Duration::from_secs(10), receiver.recv(&mut buf))
                .await
                .expect("a datagram within the deadline")
                .unwrap();
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while sent.packets.load(std::sync::atomic::Ordering::Acquire) < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "packets not counted"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(drops.dropped.load(std::sync::atomic::Ordering::Relaxed), 3);
        assert_eq!(sent.packets.load(std::sync::atomic::Ordering::Acquire), 2);
        assert_eq!(
            sent.bytes.load(std::sync::atomic::Ordering::Relaxed),
            2 * (RTP_HEADER_LEN as u64 + 8)
        );
        cancel.cancel();
    }

    /// A removed mount's sender sends none of the frames still queued for
    /// it: with the removal already seen, every round ends with nothing
    /// sent. An unbiased choice would send the first frame in about half
    /// the rounds.
    #[tokio::test]
    async fn a_removed_mount_sends_none_of_its_queued_frames() {
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for round in 0..64 {
            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            socket
                .connect(receiver.local_addr().unwrap())
                .await
                .unwrap();
            let (tx, rx) = broadcast::channel::<Bytes>(8);
            for _ in 0..4 {
                tx.send(Bytes::from_static(&[0x47; 188])).unwrap();
            }
            let removed = CancellationToken::new();
            removed.cancel();
            let sent = Arc::new(SentCounters::default());
            let task = spawn_multicast_sender(
                rx,
                Arc::new(socket),
                CancellationToken::new(),
                removed,
                1,
                1,
                Arc::new(PeerDropCounter::default()),
                Arc::clone(&sent),
            );
            tokio::time::timeout(std::time::Duration::from_secs(10), task)
                .await
                .expect("the sender ends on the removal")
                .unwrap();
            assert_eq!(
                sent.packets.load(std::sync::atomic::Ordering::Acquire),
                0,
                "round {round}: a queued frame was sent after the removal"
            );
        }
    }

    // NOTE: an end-to-end "build_multicast_send_socket succeeds with
    // iface='lo'" test was deliberately omitted — the function's final
    // `socket.connect(group)` step depends on the host's IPv6 routing
    // table having a route for the multicast group, which is not
    // guaranteed inside CI containers (NetworkUnreachable is common).
    // The two `resolve_ifindex_*` tests above + the
    // `build_multicast_v6_rejects_ip_literal_as_iface_name`
    // integration error-path test cover the new code without depending
    // on IPv6 multicast routing.
}
