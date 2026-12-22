//! The end of a `Sender` over UDP: every bundle goes out once.

use std::net::UdpSocket;
use std::time::Duration;

use tst_pipeline::{Sender, SenderConfig};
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
