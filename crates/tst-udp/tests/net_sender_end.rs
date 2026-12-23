//! The end of a `Sender` over UDP: every bundle goes out once.

use std::net::UdpSocket;
use std::thread;
use std::time::{Duration, Instant};

use tst_pipeline::{Sender, SenderConfig, ShellErrorKind};
use tst_test_helpers::timing::scaled;
use tst_udp::UdpTransport;

/// The socket waits for room in an end, so a bundle is never offered again:
/// a receiver counts each one once.
#[test]
fn a_udp_end_sends_no_datagram_twice() {
    const PACKETS: usize = 7 * 20 + 3;
    type End = fn(Sender<UdpTransport>);
    let ends: [(&str, End); 3] = [
        ("finish", |mut s| s.finish().expect("finish")),
        ("close", |mut s| s.close()),
        ("drop", drop),
    ];
    for (name, end) in ends {
        let peer = UdpSocket::bind("127.0.0.1:0").expect("bind");
        peer.set_read_timeout(Some(Duration::from_millis(300)))
            .expect("read timeout");
        let url = format!("udp://{}", peer.local_addr().expect("address"));
        let mut sender = Sender::new(
            UdpTransport::connect(&url).expect("connect"),
            SenderConfig::default(),
        );
        // Each packet carries its number, so a repeat shows as itself.
        let ts: Vec<u8> = (0..PACKETS)
            .flat_map(|n| {
                let mut packet = [n as u8; 188];
                packet[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
                packet
            })
            .collect();
        sender.send_ts(&ts).expect("send_ts");
        end(sender);

        let mut got = Vec::new();
        let mut buf = [0u8; 2048];
        while let Ok(n) = peer.recv(&mut buf) {
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, ts, "{name}");
    }
}

/// A receiver that leaves is not seen over UDP. The system refuses a
/// broadcast on a socket that did not ask for it, and no datagram leaves.
#[test]
fn a_udp_finish_after_a_send_that_failed_is_broken() {
    for cancelled in [false, true] {
        let mut sender = Sender::new(
            UdpTransport::connect("udp://255.255.255.255:9").expect("connect"),
            SenderConfig::default(),
        );
        let ts = [0x47, 0x1f, 0xff, 0x10].iter().copied().chain([0xff; 184]);
        let ts: Vec<u8> = ts.cycle().take(7 * 188).collect();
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
                text.contains("the transport had failed before the end"),
                "{text}"
            );
            assert!(text.ends_with("; 1 bundle was not sent"), "{text}");
        }
        let again = sender.finish().expect_err("the first finish failed");
        assert_eq!(again.kind, ShellErrorKind::Closed, "{again}");
    }
}
