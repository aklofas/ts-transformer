//! The end of a `Sender` over `rtp://` whose receiver has left.

use std::net::UdpSocket;
use std::thread;
use std::time::{Duration, Instant};

use tst_pipeline::{Sender, SenderConfig, ShellErrorKind};
use tst_rtp::RtpTransport;
use tst_test_helpers::timing::scaled;

/// A send to a port nobody holds fails on a connected socket. Windows
/// reports that on a receive, never on a send.
#[test]
fn an_rtp_finish_after_a_send_met_the_loss_is_broken() {
    for cancelled in [false, true] {
        let peer = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let url = format!("rtp://{}", peer.local_addr().expect("address"));
        let mut sender = Sender::new(
            RtpTransport::connect(&url).expect("connect"),
            SenderConfig::default(),
        );
        drop(peer);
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
