//! The MPEG-TS `rtp://` receiver takes the packets of one SSRC at a time
//! (RFC 3550 §3: a synchronization source is identified by its SSRC) and
//! counts the others in `RtpStats::ssrc_rejected`. Another SSRC is taken
//! once the latched one has been quiet for 1 s while the receiver was
//! reading; a pause in reading is not quiet time.
//!
//! Every test sends over UDP loopback from sockets of its own and waits on
//! the receiver with a deadline.

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use tst_core::transport::RecvTransport;
use tst_rtp::{RTP_HEADER_LEN, RtpRecvTransport};
use tst_test_helpers::timing::scaled;

/// One RTP datagram (RFC 3550 §5.1: V=2, PT 33) of SSRC `ssrc` carrying one
/// TS packet whose second byte is `tag`.
fn tagged_datagram(ssrc: u32, seq: u16, tag: u8) -> Vec<u8> {
    let mut pkt = vec![0x80u8, 33];
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt.extend_from_slice(&(u32::from(seq) * 3000).to_be_bytes());
    pkt.extend_from_slice(&ssrc.to_be_bytes());
    let mut ts = [0xFFu8; 188];
    ts[0] = 0x47;
    ts[1] = tag;
    pkt.extend_from_slice(&ts);
    pkt
}

fn listen(url: &str) -> (RtpRecvTransport, SocketAddr) {
    let rx = RtpRecvTransport::listen(url).unwrap();
    let to = rx.local_addr().expect("a UDP receiver has an address");
    (rx, to)
}

fn sender() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").unwrap()
}

/// The tag of the next bundle `rx` hands out within `budget`, `None` at
/// the deadline.
fn next_tag(rx: &mut RtpRecvTransport, budget: Duration) -> Option<u8> {
    let mut buf = vec![0u8; rx.max_payload()];
    rx.recv_timeout(&mut buf, budget)
        .expect("recv must not fail")
        .map(|_| buf[1])
}

/// Every tag `rx` hands out until it is quiet for `quiet`.
fn drain_tags(rx: &mut RtpRecvTransport, quiet: Duration) -> Vec<u8> {
    let mut got = Vec::new();
    while let Some(tag) = next_tag(rx, quiet) {
        got.push(tag);
    }
    got
}

/// A second sender into the port, between two packets of the first, is
/// dropped and counted; the first sender's packets are handed out.
#[test]
fn a_second_sender_on_an_rtp_port_is_dropped_and_counted() {
    let (mut rx, to) = listen("rtp://127.0.0.1:0");
    let (a, b) = (sender(), sender());
    a.send_to(&tagged_datagram(0xA, 1, b'A'), to).unwrap();
    b.send_to(&tagged_datagram(0xB, 1, b'B'), to).unwrap();
    a.send_to(&tagged_datagram(0xA, 2, b'a'), to).unwrap();
    let budget = scaled(Duration::from_secs(5));
    assert_eq!(next_tag(&mut rx, budget), Some(b'A'));
    assert_eq!(next_tag(&mut rx, budget), Some(b'a'));
    assert_eq!(next_tag(&mut rx, Duration::from_millis(200)), None);
    assert_eq!(rx.rtp_stats().ssrc_rejected, 1);
    let stats = rx.socket_stats().expect("live transport reports stats");
    assert_eq!(
        stats.packets_received, 3,
        "a dropped packet still counts as received"
    );
}

/// A packet that fails the RFC 2250 shape check, and one of another
/// payload type, never take the latch: the first valid packet does.
#[test]
fn a_malformed_packet_does_not_take_the_latch() {
    let (mut rx, to) = listen("rtp://127.0.0.1:0");
    let (a, b) = (sender(), sender());
    let mut short = tagged_datagram(0xB, 1, b'B');
    short.truncate(RTP_HEADER_LEN + 100);
    b.send_to(&short, to).unwrap();
    let mut wrong_pt = tagged_datagram(0xB, 2, b'B');
    wrong_pt[1] = 96;
    b.send_to(&wrong_pt, to).unwrap();
    a.send_to(&tagged_datagram(0xA, 1, b'A'), to).unwrap();
    b.send_to(&tagged_datagram(0xB, 3, b'B'), to).unwrap();
    a.send_to(&tagged_datagram(0xA, 2, b'a'), to).unwrap();
    let budget = scaled(Duration::from_secs(5));
    assert_eq!(next_tag(&mut rx, budget), Some(b'A'));
    assert_eq!(next_tag(&mut rx, budget), Some(b'a'));
    let stats = rx.rtp_stats();
    assert_eq!(stats.malformed_packets, 2);
    assert_eq!(stats.ssrc_rejected, 1);
}

/// A sender restarted with a new SSRC is taken once the old one has been
/// quiet for 1 s: the new sender sends until it is received or a deadline
/// passes, and it is received no sooner than 1 s after the old sender's
/// last packet.
#[test]
fn a_restarted_sender_is_taken_after_one_quiet_second() {
    let (mut rx, to) = listen("rtp://127.0.0.1:0");
    let (a, b) = (sender(), sender());
    let before_a = Instant::now();
    a.send_to(&tagged_datagram(0xA, 1, b'A'), to).unwrap();
    assert_eq!(
        next_tag(&mut rx, scaled(Duration::from_secs(5))),
        Some(b'A')
    );
    let deadline = Instant::now() + scaled(Duration::from_secs(5));
    let mut seq = 1u16;
    let taken_at = loop {
        assert!(Instant::now() < deadline, "the new sender was never taken");
        b.send_to(&tagged_datagram(0xB, seq, b'B'), to).unwrap();
        seq += 1;
        if next_tag(&mut rx, Duration::from_millis(100)) == Some(b'B') {
            break Instant::now();
        }
    };
    assert!(
        taken_at.duration_since(before_a) >= Duration::from_secs(1),
        "taken after {:?}",
        taken_at.duration_since(before_a)
    );
    assert!(rx.rtp_stats().ssrc_rejected >= 1);
}

/// The latched sender's malformed packets do not keep its latch: a second
/// sender is taken after 1 s although the first one keeps sending packets
/// that fail the shape check.
#[test]
fn a_malformed_packet_of_the_latched_sender_does_not_keep_the_latch() {
    let (mut rx, to) = listen("rtp://127.0.0.1:0");
    let (a, b) = (sender(), sender());
    let before_a = Instant::now();
    a.send_to(&tagged_datagram(0xA, 1, b'A'), to).unwrap();
    assert_eq!(
        next_tag(&mut rx, scaled(Duration::from_secs(5))),
        Some(b'A')
    );
    let deadline = Instant::now() + scaled(Duration::from_secs(5));
    let mut seq = 2u16;
    let taken_at = loop {
        assert!(
            Instant::now() < deadline,
            "the second sender was never taken"
        );
        let mut short = tagged_datagram(0xA, seq, b'A');
        short.truncate(RTP_HEADER_LEN + 100);
        a.send_to(&short, to).unwrap();
        b.send_to(&tagged_datagram(0xB, seq, b'B'), to).unwrap();
        seq += 1;
        if next_tag(&mut rx, Duration::from_millis(100)) == Some(b'B') {
            break Instant::now();
        }
    };
    assert!(taken_at.duration_since(before_a) >= Duration::from_secs(1));
    assert!(rx.rtp_stats().malformed_packets >= 1);
}

/// A pause in reading is not quiet time. Sender A is taken; then the
/// application reads nothing for 1.3 s while B and A each send every
/// 100 ms, B first. Reading again hands out only A's packets: the time
/// outside a receive call does not count toward A's quiet second.
#[test]
fn a_reading_pause_does_not_hand_the_latch_to_a_second_sender() {
    let (mut rx, to) = listen("rtp://127.0.0.1:0");
    let (a, b) = (sender(), sender());
    a.send_to(&tagged_datagram(0xA, 1, b'A'), to).unwrap();
    assert_eq!(
        next_tag(&mut rx, scaled(Duration::from_secs(5))),
        Some(b'A')
    );
    let pause_start = Instant::now();
    let mut seq = 2u16;
    let mut b_sent = 0u64;
    // The pause itself is what this test is about: nothing reads while the
    // two senders go on.
    while pause_start.elapsed() < Duration::from_millis(1300) {
        b.send_to(&tagged_datagram(0xB, seq, b'B'), to).unwrap();
        a.send_to(&tagged_datagram(0xA, seq, b'a'), to).unwrap();
        b_sent += 1;
        seq += 1;
        std::thread::sleep(Duration::from_millis(100));
    }
    let got = drain_tags(&mut rx, Duration::from_millis(300));
    assert!(!got.is_empty(), "the latched sender's packets must arrive");
    assert!(
        got.iter().all(|&t| t == b'a'),
        "only A's packets may be handed out, got {:?}",
        String::from_utf8_lossy(&got)
    );
    assert_eq!(rx.rtp_stats().ssrc_rejected, b_sent);
}

/// The `?source=` pin filters before the latch: a datagram from another IP
/// is counted in `source_rejected` and takes nothing, and the pinned
/// sender's SSRC is latched (a third SSRC from the pinned IP is refused).
/// The other IP is 127.0.0.2, which only Linux answers on by default.
#[test]
fn a_pinned_out_ip_never_takes_the_latch() {
    let (mut rx, to) = listen("rtp://127.0.0.1:0?source=127.0.0.1");
    #[cfg(target_os = "linux")]
    {
        let foreign = UdpSocket::bind("127.0.0.2:0").expect("bind 127.0.0.2");
        foreign
            .send_to(&tagged_datagram(0xB, 1, b'B'), to)
            .expect("send from 127.0.0.2");
    }
    let pinned = sender();
    pinned.send_to(&tagged_datagram(0xA, 1, b'A'), to).unwrap();
    pinned.send_to(&tagged_datagram(0xC, 1, b'C'), to).unwrap();
    pinned.send_to(&tagged_datagram(0xA, 2, b'a'), to).unwrap();
    let budget = scaled(Duration::from_secs(5));
    assert_eq!(next_tag(&mut rx, budget), Some(b'A'));
    assert_eq!(next_tag(&mut rx, budget), Some(b'a'));
    let stats = rx.rtp_stats();
    let expected_pinned_out = if cfg!(target_os = "linux") { 1 } else { 0 };
    assert_eq!(stats.source_rejected, expected_pinned_out);
    assert_eq!(stats.ssrc_rejected, 1);
}
