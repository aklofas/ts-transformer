//! Loopback multicast on `239.x.x.x` over the loopback interface.
//!
//! Some CI environments don't have multicast routing enabled by default
//! on `lo` (macOS GHA runner is the historical offender). The test
//! gracefully degrades: if `join_multicast_v4` returns an error
//! (typically `EADDRINUSE` or `ENODEV`), it records a MULTICAST capability
//! skip and returns, unless the host sets `TST_REQUIRE_MULTICAST=1`.
//!
//! Runs on Windows too: `tst_core::net::udp_socket` sets IP_MULTICAST_IF
//! through socket2 (so the send-side `?iface=127.0.0.1` works there) and
//! sets IP_MULTICAST_LOOP on the receiver, where Windows applies it;
//! loopback multicast delivers on the GHA runner. The `try_listen` skip-on-error path still
//! degrades gracefully where multicast routing is genuinely absent.

use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

use tst_core::transport::{RecvTransport, Transport, TransportError};
use tst_rtp::{H264Receiver, RtpConnectError, RtpRecvTransport, RtpTransport, RtpUrl};
use tst_test_helpers::capability::skip_unless_required;
use tst_test_helpers::timing::scaled;

fn try_listen_multicast_v4(addr: &str) -> Option<RtpRecvTransport> {
    match RtpRecvTransport::listen(addr) {
        Ok(t) => Some(t),
        Err(e) => {
            skip_unless_required(
                "MULTICAST",
                format_args!(
                    "bind/join failed: {e:?}. Likely missing multicast routing \
                     on lo (common on macOS GHA runners)."
                ),
            );
            None
        }
    }
}

#[test]
fn ipv4_multicast_loopback_round_trip() {
    let Some(mut recv) = try_listen_multicast_v4("rtp://239.55.55.1:55010?iface=127.0.0.1") else {
        return;
    };
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    // Capture the cancel handle before the transport moves into the thread —
    // recv_bytes blocks until data or cancellation, so the timeout-skip arm
    // below must cancel or the thread outlives the test (same pattern as
    // two_rtp_multicast_receivers_deliver_same_datagram).
    let cancel = recv.cancel_handle();
    let _t = thread::spawn(move || {
        let mut buf = vec![0u8; recv.max_payload() + 64];
        if let Ok(n) = recv.recv_bytes(&mut buf) {
            let _ = tx.send(buf[..n].to_vec());
        }
    });

    thread::sleep(Duration::from_millis(50));
    let mut send = RtpTransport::connect("rtp://239.55.55.1:55010?ttl=1&iface=127.0.0.1").unwrap();
    let payload = [0x47u8; 188];
    send.send_bytes(&payload).unwrap();

    let got = match rx.recv_timeout(scaled(Duration::from_secs(5))) {
        Ok(v) => v,
        Err(_) => {
            if let Some(c) = &cancel {
                c.cancel();
            }
            skip_unless_required("MULTICAST", "recv timed out — kernel filter on lo");
            return;
        }
    };
    assert_eq!(got.as_slice(), &payload[..]);
}

/// Two receivers joining the same RTP multicast
/// group on loopback must both bind AND both receive the same datagram.
///
/// Uses a fixed group `239.55.55.4:55012` (distinct from the round-trip test
/// at `239.55.55.1:55010`).
///
/// r1 failure: graceful skip (no loopback multicast routing on this platform).
/// r2 failure with EADDRINUSE: hard panic — means SO_REUSEADDR is not applied.
/// r2 failure with anything else: graceful skip.
#[test]
fn two_rtp_multicast_receivers_deliver_same_datagram() {
    const GROUP: &str = "rtp://239.55.55.4:55012?iface=127.0.0.1";
    let parsed = RtpUrl::parse(GROUP).expect("parse test URL");

    let mut recv1 = match RtpRecvTransport::listen_with(&parsed) {
        Ok(r) => r,
        Err(e) => {
            skip_unless_required(
                "MULTICAST",
                format_args!("r1 bind/join failed: {e:?}. Likely missing multicast routing on lo."),
            );
            return;
        }
    };

    let mut recv2 = match RtpRecvTransport::listen_with(&parsed) {
        Ok(r) => r,
        Err(RtpConnectError::Io(ref io_err)) if io_err.kind() == io::ErrorKind::AddrInUse => {
            panic!(
                "r2 got EADDRINUSE on the same group:port — SO_REUSEADDR fix \
                 is not applied to the RTP recv bind path: {io_err:?}"
            );
        }
        Err(e) => {
            skip_unless_required(
                "MULTICAST",
                format_args!(
                    "r2 bind/join failed: {e:?}. Platform may not honour \
                     SO_REUSEADDR for multicast."
                ),
            );
            return;
        }
    };

    let payload = [0x47u8; 188];
    let (tx1, rx1) = std::sync::mpsc::channel::<Vec<u8>>();
    let (tx2, rx2) = std::sync::mpsc::channel::<Vec<u8>>();

    // Capture cancel handles before the transports move into the threads —
    // recv_bytes loops until data or cancellation, so the timeout/skip paths
    // below must cancel or the threads outlive the test.
    let cancel1 = recv1.cancel_handle();
    let cancel2 = recv2.cancel_handle();
    let cancel_receivers = || {
        if let Some(c) = &cancel1 {
            c.cancel();
        }
        if let Some(c) = &cancel2 {
            c.cancel();
        }
    };

    let _t1 = thread::spawn(move || {
        let mut buf = vec![0u8; recv1.max_payload() + 64];
        if let Ok(n) = recv1.recv_bytes(&mut buf) {
            let _ = tx1.send(buf[..n].to_vec());
        }
    });
    let _t2 = thread::spawn(move || {
        let mut buf = vec![0u8; recv2.max_payload() + 64];
        if let Ok(n) = recv2.recv_bytes(&mut buf) {
            let _ = tx2.send(buf[..n].to_vec());
        }
    });

    // Brief pause so both threads reach recv_bytes before the datagram is sent.
    thread::sleep(Duration::from_millis(50));

    let mut send = RtpTransport::connect("rtp://239.55.55.4:55012?ttl=1&iface=127.0.0.1").unwrap();
    send.send_bytes(&payload).unwrap();

    let got1 = match rx1.recv_timeout(scaled(Duration::from_secs(5))) {
        Ok(v) => v,
        Err(_) => {
            cancel_receivers();
            skip_unless_required(
                "MULTICAST",
                "recv1 timed out — kernel filtered loopback multicast",
            );
            return;
        }
    };
    let got2 = match rx2.recv_timeout(scaled(Duration::from_secs(5))) {
        Ok(v) => v,
        Err(_) => {
            cancel_receivers();
            skip_unless_required(
                "MULTICAST",
                "recv2 timed out — kernel filtered loopback multicast",
            );
            return;
        }
    };

    assert_eq!(
        got1.len(),
        payload.len(),
        "recv1: expected {} bytes, got {}",
        payload.len(),
        got1.len()
    );
    assert_eq!(
        got2.len(),
        payload.len(),
        "recv2: expected {} bytes, got {}",
        payload.len(),
        got2.len()
    );
    assert_eq!(&got1[..], &payload[..], "recv1 payload mismatch");
    assert_eq!(&got2[..], &payload[..], "recv2 payload mismatch");
}

/// A UDP socket that sends to multicast groups out of the loopback
/// interface, the one every receiver below joins on.
fn loopback_multicast_sender() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket2::SockRef::from(&s)
        .set_multicast_if_v4(&Ipv4Addr::LOCALHOST)
        .unwrap();
    s
}

/// One single-NAL-unit H.264 RTP packet (RFC 3550 §5.1 + RFC 6184 §5.6:
/// PT 96, marker set): an IDR slice whose last byte is `tag`, so its access
/// unit is complete on its own and reads `[0, 0, 0, 1, 0x65, tag]`.
fn h264_idr_packet(seq: u16, tag: u8) -> Vec<u8> {
    let mut pkt = vec![0x80u8, 0x80 | 96];
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt.extend_from_slice(&(u32::from(seq) * 3000).to_be_bytes());
    pkt.extend_from_slice(&0x5EED_0077u32.to_be_bytes());
    pkt.extend_from_slice(&[0x65, tag]);
    pkt
}

fn try_listen_h264(url: &str) -> Option<H264Receiver> {
    match H264Receiver::listen(url) {
        Ok(r) => Some(r),
        Err(e) => {
            skip_unless_required(
                "MULTICAST",
                format_args!(
                    "H.264 bind/join failed: {e:?}. Likely missing multicast routing on lo."
                ),
            );
            None
        }
    }
}

/// Reads `rx` until the access unit tagged `want` arrives or `budget` runs
/// out; returns the tag of every access unit read, in order.
fn h264_tags_until(rx: &mut H264Receiver, want: u8, budget: Duration) -> Vec<u8> {
    let end = Instant::now() + budget;
    let mut got = Vec::new();
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        match rx.recv_au_timeout(left) {
            Ok(Some(au)) => {
                let tag = *au.annexb.last().expect("an access unit has bytes");
                got.push(tag);
                if tag == want {
                    break;
                }
            }
            Ok(None) | Err(TransportError::Backpressure { .. }) => break,
            Err(e) => panic!("recv_au failed: {e}"),
        }
    }
    got
}

/// One RTP datagram of one TS packet whose second byte is `tag`.
#[cfg(not(target_os = "windows"))] // used by the tests Windows cannot run
fn tagged_ts_packet(tag: u8) -> [u8; 188] {
    let mut p = [0xFFu8; 188];
    p[0] = 0x47;
    p[1] = tag;
    p
}

/// Reads `rx` until the bundle tagged `want` arrives or `budget` runs out;
/// returns the tag of every bundle read, in order.
#[cfg(not(target_os = "windows"))] // used by the tests Windows cannot run
fn mp2t_tags_until(rx: &mut RtpRecvTransport, want: u8, budget: Duration) -> Vec<u8> {
    let end = Instant::now() + budget;
    let mut buf = vec![0u8; rx.max_payload()];
    let mut got = Vec::new();
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(&mut buf, left) {
            Ok(Some(_)) => {
                got.push(buf[1]);
                if buf[1] == want {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => panic!("recv failed: {e}"),
        }
    }
    got
}

/// An H.264 receiver on a multicast URL joins the group: a datagram sent to
/// the group reaches it.
#[test]
fn h264_multicast_listen_joins_the_group() {
    let Some(mut rx) = try_listen_h264("rtp://239.255.77.1:0?pt=96&iface=127.0.0.1") else {
        return;
    };
    let port = rx
        .local_addr()
        .expect("a UDP receiver has an address")
        .port();
    loopback_multicast_sender()
        .send_to(&h264_idr_packet(1, 0xA1), ("239.255.77.1", port))
        .unwrap();
    match rx.recv_au_timeout(scaled(Duration::from_secs(5))) {
        Ok(Some(au)) => assert_eq!(au.annexb, [0, 0, 0, 1, 0x65, 0xA1]),
        other => skip_unless_required(
            "MULTICAST",
            format_args!("the group's datagram did not reach the H.264 receiver: {other:?}"),
        ),
    }
}

/// An `iface` that is not an IPv4 literal is refused for an H.264 multicast
/// receiver, as for the MPEG-TS one.
#[test]
fn h264_multicast_refuses_an_iface_that_is_not_an_address() {
    let err = H264Receiver::listen("rtp://239.255.77.2:0?pt=96&iface=not-an-ip")
        .map(|_| ())
        .expect_err("an iface that is not an address must be refused");
    assert!(
        matches!(err, RtpConnectError::IfaceUnsupported { .. }),
        "expected IfaceUnsupported, got {err:?}"
    );
}

/// The MPEG-TS multicast receiver refuses an `iface` that is not an IPv4
/// literal.
#[test]
fn mp2t_multicast_refuses_an_iface_that_is_not_an_address() {
    let err = RtpRecvTransport::listen("rtp://239.255.77.10:0?iface=not-an-ip")
        .map(|_| ())
        .expect_err("an iface that is not an address must be refused");
    assert!(
        matches!(err, RtpConnectError::IfaceUnsupported { .. }),
        "expected IfaceUnsupported, got {err:?}"
    );
}

/// Two H.264 receivers share one group and port, and both get its datagram.
#[test]
fn two_h264_receivers_share_a_group_port() {
    let Some(mut rx1) = try_listen_h264("rtp://239.255.77.3:0?pt=96&iface=127.0.0.1") else {
        return;
    };
    let port = rx1
        .local_addr()
        .expect("a UDP receiver has an address")
        .port();
    let mut rx2 =
        match H264Receiver::listen(&format!("rtp://239.255.77.3:{port}?pt=96&iface=127.0.0.1")) {
            Ok(r) => r,
            Err(RtpConnectError::Io(ref e)) if e.kind() == io::ErrorKind::AddrInUse => {
                panic!("a second H.264 receiver on the group's port must bind: {e:?}")
            }
            Err(e) => {
                skip_unless_required("MULTICAST", format_args!("rx2 bind/join failed: {e:?}"));
                return;
            }
        };
    loopback_multicast_sender()
        .send_to(&h264_idr_packet(1, 0xB1), ("239.255.77.3", port))
        .unwrap();
    let budget = scaled(Duration::from_secs(5));
    let (got1, got2) = (
        h264_tags_until(&mut rx1, 0xB1, budget),
        h264_tags_until(&mut rx2, 0xB1, budget),
    );
    if got1.is_empty() || got2.is_empty() {
        skip_unless_required(
            "MULTICAST",
            format_args!("the group's datagram did not reach both receivers: {got1:?} {got2:?}"),
        );
        return;
    }
    assert_eq!((got1, got2), (vec![0xB1], vec![0xB1]));
}

/// Off Windows an MPEG-TS multicast receiver binds its group's address (the
/// kernel then drops datagrams to the port that are not for the group).
#[test]
#[cfg(not(target_os = "windows"))] // Windows cannot bind a multicast address
fn mp2t_multicast_listen_binds_the_group_address() {
    let Some(rx) = try_listen_multicast_v4("rtp://239.255.77.4:0?iface=127.0.0.1") else {
        return;
    };
    let local = rx.local_addr().expect("a UDP receiver has an address");
    assert_eq!(
        local.ip(),
        "239.255.77.4".parse::<std::net::IpAddr>().unwrap()
    );
}

/// An MPEG-TS multicast receiver alone on its port takes no unicast sent to
/// that port. Both datagrams are queued before the read, unicast first;
/// loopback keeps the send order.
#[test]
#[cfg(not(target_os = "windows"))] // Windows binds the wildcard and cannot filter
fn a_multicast_mp2t_receiver_alone_on_its_port_takes_no_unicast() {
    let Some(mut rx) = try_listen_multicast_v4("rtp://239.255.77.5:0?iface=127.0.0.1") else {
        return;
    };
    let port = rx
        .local_addr()
        .expect("a UDP receiver has an address")
        .port();
    RtpTransport::connect(&format!("rtp://127.0.0.1:{port}"))
        .unwrap()
        .send_bytes(&tagged_ts_packet(b'U'))
        .unwrap();
    RtpTransport::connect(&format!("rtp://239.255.77.5:{port}?ttl=1&iface=127.0.0.1"))
        .unwrap()
        .send_bytes(&tagged_ts_packet(b'A'))
        .unwrap();
    let got = mp2t_tags_until(&mut rx, b'A', scaled(Duration::from_secs(5)));
    if got.is_empty() {
        skip_unless_required("MULTICAST", "the group's datagram did not arrive");
        return;
    }
    assert_eq!(
        got,
        vec![b'A'],
        "the receiver must read only its group's datagram"
    );
}

/// An MPEG-TS multicast receiver takes no datagram of another group joined
/// on the same port by another receiver (ip(7) `IP_MULTICAST_ALL`).
#[test]
#[cfg(not(target_os = "windows"))] // Windows binds the wildcard and cannot filter
fn a_multicast_mp2t_receiver_takes_no_other_groups_traffic() {
    let Some(mut rx_a) = try_listen_multicast_v4("rtp://239.255.77.6:0?iface=127.0.0.1") else {
        return;
    };
    let port = rx_a
        .local_addr()
        .expect("a UDP receiver has an address")
        .port();
    let Some(_rx_b) =
        try_listen_multicast_v4(&format!("rtp://239.255.77.7:{port}?iface=127.0.0.1"))
    else {
        return;
    };
    RtpTransport::connect(&format!("rtp://239.255.77.7:{port}?ttl=1&iface=127.0.0.1"))
        .unwrap()
        .send_bytes(&tagged_ts_packet(b'B'))
        .unwrap();
    RtpTransport::connect(&format!("rtp://239.255.77.6:{port}?ttl=1&iface=127.0.0.1"))
        .unwrap()
        .send_bytes(&tagged_ts_packet(b'A'))
        .unwrap();
    let got = mp2t_tags_until(&mut rx_a, b'A', scaled(Duration::from_secs(5)));
    if got.is_empty() {
        skip_unless_required("MULTICAST", "the group's datagram did not arrive");
        return;
    }
    assert_eq!(got, vec![b'A'], "rx_a must read only its group's datagram");
}

/// The H.264 multicast receiver takes neither unicast to its port nor
/// another group's datagram on it (an MPEG-TS receiver joins that group on
/// the same port).
#[test]
#[cfg(not(target_os = "windows"))] // Windows binds the wildcard and cannot filter
fn h264_multicast_receiver_ignores_unicast_and_other_groups() {
    let Some(mut rx_a) = try_listen_h264("rtp://239.255.77.8:0?pt=96&iface=127.0.0.1") else {
        return;
    };
    let port = rx_a
        .local_addr()
        .expect("a UDP receiver has an address")
        .port();
    let Some(_rx_b) =
        try_listen_multicast_v4(&format!("rtp://239.255.77.9:{port}?iface=127.0.0.1"))
    else {
        return;
    };
    let send = loopback_multicast_sender();
    send.send_to(&h264_idr_packet(1, b'U'), ("127.0.0.1", port))
        .unwrap();
    send.send_to(&h264_idr_packet(2, b'B'), ("239.255.77.9", port))
        .unwrap();
    send.send_to(&h264_idr_packet(3, b'A'), ("239.255.77.8", port))
        .unwrap();
    let got = h264_tags_until(&mut rx_a, b'A', scaled(Duration::from_secs(5)));
    if got.is_empty() {
        skip_unless_required("MULTICAST", "the group's datagram did not arrive");
        return;
    }
    assert_eq!(got, vec![b'A'], "rx_a must read only its group's datagram");
}
