//! End-to-end RTP loopback over 127.0.0.1.
//!
//! Wires a `tst-rtp` send transport to a `tst-rtp` recv transport on
//! the same host, sends a small synthetic TS payload, and verifies the
//! recv side observes the original bytes after stripping the RTP
//! header.
//!
//! Why two threads: `RtpRecvTransport::recv_bytes` blocks until a
//! datagram arrives or the cancel handle fires; we send from the main
//! thread and recv from a child to avoid deadlocking on a single-thread
//! recv-before-send ordering.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::ports::free_rtp_port_base;
use tst_core::transport::{RecvTransport, Transport};
use tst_rtp::{RtpRecvTransport, RtpTransport};

/// 188 bytes of arbitrary payload — one MPEG-TS packet's worth.
/// Realistic enough to exercise the wire path without pulling in
/// `tst-pipeline` for this integration test.
fn synthetic_ts_packet(seq_byte: u8) -> [u8; 188] {
    let mut out = [seq_byte; 188];
    out[0] = 0x47; // TS sync byte
    out
}

#[test]
fn unicast_loopback_round_trip() {
    // 1. Bind the receiver first so the sender's send-buffer flushes
    //    immediately. An ephemeral base (with base+1 free for the RTCP
    //    companion auto-bound per RFC 3550 §11) avoids
    //    the Windows reserved-range WSAEACCES flake of fixed ports.
    let base = free_rtp_port_base();
    let url = format!("rtp://127.0.0.1:{base}");
    let mut recv = RtpRecvTransport::listen(&url).unwrap();

    // 2. Spawn a recv thread that reads N packets and pushes them to a
    //    channel.
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let _recv_thread = thread::spawn(move || {
        let mut buf = vec![0u8; recv.max_payload() + 64];
        for _ in 0..3 {
            match recv.recv_bytes(&mut buf) {
                Ok(n) => tx.send(buf[..n].to_vec()).unwrap(),
                Err(e) => {
                    eprintln!("recv error: {e:?}");
                    break;
                }
            }
        }
    });

    // 3. Send 3 packets. Tiny sleep lets the OS schedule the recv side
    //    so we don't lose to startup race.
    thread::sleep(Duration::from_millis(20));
    let mut send = RtpTransport::connect(&url).unwrap();
    // (RTCP companion: send-side uses an ephemeral local port; recv-
    // side bound base+1 above.)
    let pkts = [
        synthetic_ts_packet(0x01),
        synthetic_ts_packet(0x02),
        synthetic_ts_packet(0x03),
    ];
    for p in &pkts {
        send.send_bytes(p).unwrap();
    }

    // 4. Collect 3 recvs, assert payloads match.
    for expected in pkts.iter() {
        let got = rx.recv_timeout(Duration::from_secs(5)).expect("no recv");
        assert_eq!(got.as_slice(), expected.as_slice());
    }
}

/// A cancel from another thread ends a `recv_bytes` with `ExplicitClose`.
/// The test does not prove the recv was parked when the cancel landed; a
/// cancel before the recv ends it the same way.
#[test]
fn cancel_wakes_blocked_recv() {
    let base = free_rtp_port_base();
    let recv = RtpRecvTransport::listen(&format!("rtp://127.0.0.1:{base}")).unwrap();
    let cancel = recv.cancel_handle().expect("cancel handle");
    let handle = thread::spawn(move || {
        let mut recv = recv;
        let mut buf = vec![0u8; 4096];
        recv.recv_bytes(&mut buf)
    });
    thread::sleep(Duration::from_millis(50));
    cancel.cancel();
    let result = handle.join().unwrap();
    // ExplicitClose is the expected outcome.
    use tst_core::transport::TransportError;
    assert!(matches!(result, Err(TransportError::ExplicitClose)));
}

/// SSRC and seq advance per packet on the send side. Verified by parsing
/// the inbound RTP header from the recv side (which we don't do above —
/// the recv side strips the header before returning). To verify
/// seq-increment we'd need a custom socket bypass, so this test instead
/// confirms the SocketStats counter increments.
#[test]
fn send_stats_increment_per_packet() {
    let base = free_rtp_port_base();
    let url = format!("rtp://127.0.0.1:{base}");
    let _recv = RtpRecvTransport::listen(&url).unwrap();
    let mut send = RtpTransport::connect(&url).unwrap();
    let pkt = synthetic_ts_packet(0xFF);
    send.send_bytes(&pkt).unwrap();
    send.send_bytes(&pkt).unwrap();
    send.send_bytes(&pkt).unwrap();
    let stats = send.socket_stats().expect("alive transport");
    assert_eq!(stats.packets_sent, 3);
    assert_eq!(stats.bytes_sent, 3 * (pkt.len() + 12) as u64);
    drop(send);
    let _ = Arc::<()>::default(); // silence unused-arc lint
}

// --- RTCP socket pair ---
//
// Why these tests live in the existing loopback file: they probe the
// same `listen()` / builder entry points the tests above cover. Putting
// them here keeps the per-port test grouping in one spot and avoids a
// separate test binary for two tiny tests.

#[test]
fn listen_never_binds_the_rtcp_companion_port() {
    let base = free_rtp_port_base();
    let r = RtpRecvTransport::listen(&format!("rtp://127.0.0.1:{base}")).unwrap();
    // No RTP transport emits RTCP, so nothing binds port+1: we can bind it
    // ourselves while the receiver is alive.
    let probe = std::net::UdpSocket::bind(("127.0.0.1", base + 1));
    assert!(
        probe.is_ok(),
        "RTCP port {} must stay free: the receiver binds only its RTP port",
        base + 1
    );
    drop(r);
}

#[test]
fn rtcp_stats_accessor_exists() {
    let base = free_rtp_port_base();
    let r = RtpRecvTransport::listen(&format!("rtp://127.0.0.1:{base}")).unwrap();
    let stats = r.rtcp_stats();
    // A plain rtp:// receiver ingests no RTCP: the counters stay at zero.
    assert_eq!(stats.rr_packets_received, 0);
    assert_eq!(stats.sr_packets_received, 0);
    drop(r);
}

// --- UDP-path MP2T shape validation (loopback) ---
//
// Sends a crafted raw UDP datagram carrying a valid RTP header (V=2, PT=33)
// but a non-188-aligned payload to confirm the shape guard fires on the real
// UDP recv path, not just the mpsc unit-test seam.

/// Build a raw RTP datagram: 12-byte header (V=2, P=0, X=0, CC=0, M=0,
/// PT=33, seq=1, ts=0, ssrc=0xDEAD_BEEF) followed by `payload`.
fn make_rtp_datagram(payload: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(12 + payload.len());
    pkt.push(0x80); // V=2, P=0, X=0, CC=0
    pkt.push(33); // M=0, PT=33 (MP2T)
    pkt.extend_from_slice(&1u16.to_be_bytes()); // seq
    pkt.extend_from_slice(&0u32.to_be_bytes()); // timestamp
    pkt.extend_from_slice(&0xDEAD_BEEFu32.to_be_bytes()); // ssrc
    pkt.extend_from_slice(payload);
    pkt
}

/// A datagram with a valid RTP header (PT=33) but a 100-byte
/// non-0x47 payload must be dropped. The recv transport returns only the
/// subsequent valid packet and ticks malformed_packets=1.
#[test]
fn udp_path_malformed_mp2t_payload_dropped_and_counted() {
    use std::net::UdpSocket;
    use tst_core::transport::RecvTransport;

    let base = free_rtp_port_base();
    let url = format!("rtp://127.0.0.1:{base}");
    let mut recv = RtpRecvTransport::listen(&url).unwrap();
    let cancel = recv.cancel_handle().expect("cancel handle");

    // Recv thread: wait for exactly one valid payload.
    let (result_tx, result_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let recv_thread = thread::spawn(move || {
        let mut buf = vec![0u8; 4096];
        // Block until one packet arrives (or an error). The shape guard
        // drops the malformed datagram internally and continues the inner
        // loop; recv_bytes only returns once a valid packet passes.
        if let Ok(n) = recv.recv_bytes(&mut buf) {
            result_tx.send(buf[..n].to_vec()).ok();
        }
        recv // return transport so caller can inspect stats
    });

    // Allow the recv thread to enter the socket.
    thread::sleep(Duration::from_millis(20));

    // Send 1: crafted raw RTP with 100-byte non-0x47 payload — should be
    // dropped by the shape guard.
    let malformed_payload = vec![0xAAu8; 100];
    let malformed_dgram = make_rtp_datagram(&malformed_payload);
    let raw = UdpSocket::bind("127.0.0.1:0").unwrap();
    raw.send_to(&malformed_dgram, format!("127.0.0.1:{base}"))
        .expect("send malformed datagram");

    // Send 2: valid 188-byte TS packet via the real RtpTransport (which
    // always emits PT=33 + correct 188-byte aligned payloads).
    thread::sleep(Duration::from_millis(5));
    let mut send = RtpTransport::connect(&url).unwrap();
    let valid_pkt = synthetic_ts_packet(0x42);
    send.send_bytes(&valid_pkt).unwrap();

    // Wait for the recv thread to surface the valid packet.
    let got = result_rx.recv_timeout(Duration::from_secs(5));

    // Cancel the recv transport before joining so the thread is reaped on
    // every code path — including a timeout where recv_bytes is still blocked.
    cancel.cancel();
    let recv_transport = recv_thread.join().expect("recv thread panicked");

    let got = got.expect("recv timed out — valid packet not delivered");
    assert_eq!(got.as_slice(), valid_pkt.as_slice(), "payload mismatch");
    assert_eq!(
        recv_transport.rtp_stats().malformed_packets,
        1,
        "malformed_packets must be 1 after one shape-invalid UDP datagram"
    );
}

/// Foreign senders (gst/ffmpeg defaults) pack 7×188 = 1316-byte MP2T
/// payloads — a 1328-byte datagram with the RTP header. Before the
/// recv-ceiling fix, the pipeline shells sized their receive buffer from
/// max_payload() = pkt_size − 12 = 1304, so this conformant bundle
/// surfaced as Broken("recv buf too small: 1304 < 1316") (v0.2.0
/// silently truncated it instead). Regression: the whole bundle must
/// flow through a `Receiver` shell intact, and the recv-side ceiling
/// must be the deliverable ceiling, not the send budget.
#[test]
fn full_mtu_foreign_bundle_through_receiver_shell() {
    use tst_pipeline::{Receiver, ReceiverConfig};

    let base = free_rtp_port_base();
    let url = format!("rtp://127.0.0.1:{base}");
    let recv = RtpRecvTransport::listen(&url).unwrap();
    assert_eq!(
        RecvTransport::max_payload(&recv),
        65535 - 12,
        "recv-side ceiling must be RECV_SCRATCH_LEN - RTP_HEADER_LEN, \
         not the pkt_size send budget"
    );

    // The Receiver shell sizes its internal buffer from max_payload()
    // at construction — that sizing is exactly what this test pins.
    let (tx, rx) = std::sync::mpsc::channel::<[u8; 188]>();
    let recv_thread = thread::spawn(move || {
        let mut shell = Receiver::new(recv, ReceiverConfig::default());
        for _ in 0..7 {
            match shell.next_packet() {
                Ok(p) => {
                    if tx.send(p).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("shell error: {e:?}");
                    break;
                }
            }
        }
    });

    // Hand-craft the foreign datagram: 12-byte RTP header (V=2, PT=33)
    // + 7 × 188-byte TS packets, from a raw std socket so the receive path
    // is tested apart from our own sender.
    thread::sleep(Duration::from_millis(20));
    let mut datagram = vec![
        0x80, // V=2, P=0, X=0, CC=0
        33,   // M=0, PT=33 (MP2T)
        0x12, 0x34, // sequence number
        0x00, 0x00, 0x00, 0x01, // timestamp
        0xde, 0xad, 0xbe, 0xef, // SSRC
    ];
    let pkts: Vec<[u8; 188]> = (1..=7).map(|i| synthetic_ts_packet(i as u8)).collect();
    for p in &pkts {
        datagram.extend_from_slice(p);
    }
    assert_eq!(datagram.len(), 1328);
    let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.send_to(&datagram, ("127.0.0.1", base)).unwrap();

    for expected in pkts.iter() {
        let got = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("full-MTU bundle packet not delivered through the shell");
        assert_eq!(&got[..], &expected[..]);
    }
    recv_thread.join().unwrap();
}

/// Recv-side URL rejection: `?pkt_size=` is a send-side knob since the
/// recv-ceiling change; receive entry points reject it with a teaching
/// error rather than silently ignoring it.
#[test]
fn recv_url_pkt_size_rejected_with_teaching_error() {
    let result = tst_rtp::RtpRecvTransport::listen("rtp://127.0.0.1:0?pkt_size=1316");
    let err = match result {
        Err(e) => e,
        Ok(_) => panic!("recv URL with ?pkt_size= must be rejected"),
    };
    assert!(
        matches!(
            err,
            tst_rtp::RtpConnectError::Url(tst_rtp::RtpUrlError::RecvPktSize)
        ),
        "wrong error variant: {err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("send-side knob"),
        "teaching text missing: {msg}"
    );
}

/// Send-side URL `?pkt_size=` drives the send budget: `max_payload()` is
/// the `pkt_size` itself (the 12-byte RTP header goes on top of it).
#[test]
fn send_url_pkt_size_still_drives_send_budget() {
    use tst_core::transport::Transport;
    let url = tst_rtp::RtpUrl::parse("rtp://127.0.0.1:5004?pkt_size=376")
        .expect("send URL with ?pkt_size= must still parse");
    let t = tst_rtp::RtpTransport::connect_with(&url).expect("unicast connect");
    assert_eq!(t.max_payload(), 376, "explicit pkt_size drives send budget");

    let url = tst_rtp::RtpUrl::parse("rtp://127.0.0.1:5004").expect("bare send URL");
    let t = tst_rtp::RtpTransport::connect_with(&url).expect("unicast connect");
    assert_eq!(
        t.max_payload(),
        1316,
        "absent pkt_size resolves the 1316 default"
    );
}

/// A `pkt_size` set on the struct (as the Python and JVM bindings do) is
/// held to the same ceiling as the URL key, before anything is sized from
/// it. Before the bound, `1 << 40` reached `Vec::with_capacity` and the
/// failed allocation aborted the process; run it only with the fix in.
#[test]
fn connect_with_refuses_pkt_size_above_ceiling() {
    let mut url = tst_rtp::RtpUrl::parse("rtp://127.0.0.1:5004").expect("bare send URL");
    url.pkt_size = Some(tst_rtp::MAX_PKT_SIZE);
    tst_rtp::RtpTransport::connect_with(&url).expect("the ceiling itself connects");

    for n in [tst_rtp::MAX_PKT_SIZE + 188, 1usize << 40] {
        url.pkt_size = Some(n);
        let err = match tst_rtp::RtpTransport::connect_with(&url) {
            Ok(_) => panic!("pkt_size {n} must be refused"),
            Err(e) => e,
        };
        assert!(
            matches!(
                err,
                tst_rtp::RtpConnectError::Url(tst_rtp::RtpUrlError::BadQuery { ref key, ref value })
                    if key == "pkt_size"
                        && value.starts_with(&n.to_string())
                        && value.contains("no larger than 65424")
            ),
            "got {err:?}"
        );
    }
}

/// A `pkt_size` set on the struct is held to the URL key's rule: zero and a
/// value that is not a multiple of 188 are refused like the ceiling, with the
/// URL parser's error, before the host is read or a socket is bound (the
/// host here is a name, which a later step would refuse).
#[test]
fn a_struct_path_pkt_size_that_is_not_a_positive_multiple_of_188_is_refused() {
    let mut url = tst_rtp::RtpUrl::parse("rtp://127.0.0.1:5004").expect("bare send URL");
    for n in [188, 1316, tst_rtp::MAX_PKT_SIZE] {
        url.pkt_size = Some(n);
        tst_rtp::RtpTransport::connect_with(&url)
            .unwrap_or_else(|e| panic!("pkt_size {n} must connect: {e:?}"));
    }

    url.host = "localhost".to_string();
    for n in [0, 100, 200, 1000, tst_rtp::MAX_PKT_SIZE + 1] {
        url.pkt_size = Some(n);
        let err = match tst_rtp::RtpTransport::connect_with(&url) {
            Ok(_) => panic!("pkt_size {n} must be refused"),
            Err(e) => e,
        };
        assert!(
            matches!(
                err,
                tst_rtp::RtpConnectError::Url(tst_rtp::RtpUrlError::BadQuery { ref key, ref value })
                    if key == "pkt_size"
                        && *value == format!(
                            "{n} (must be a positive multiple of 188 no larger than 65424)"
                        )
            ),
            "pkt_size {n}: {err:?}"
        );
    }
}

// --- the datagram: `pkt_size` TS payload bytes behind a 12-byte header ---
//
// RFC 2250 §2: the RTP payload of an MPEG-TS stream is "an integral number
// of MPEG transport packets"; RFC 3550 §5.1: the fixed RTP header ahead of
// it is 12 bytes. `pkt_size` counts the payload, so a datagram is
// `pkt_size + 12` bytes.

/// A raw UDP socket the sender under test targets, read with a deadline so a
/// datagram that never comes fails the test instead of hanging it.
fn datagram_sink() -> (std::net::UdpSocket, String) {
    let sink = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind the sink");
    sink.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("sink read deadline");
    let url = format!("rtp://127.0.0.1:{}", sink.local_addr().unwrap().port());
    (sink, url)
}

/// The next datagram the sink holds, whole.
fn next_datagram(sink: &std::net::UdpSocket) -> Vec<u8> {
    let mut buf = vec![0u8; 65_536];
    let n = sink.recv(&mut buf).expect("a datagram before the deadline");
    buf.truncate(n);
    buf
}

/// The sizes of the datagrams that carry `ts_bytes` bytes of TS payload.
fn datagram_sizes_carrying(sink: &std::net::UdpSocket, ts_bytes: usize) -> Vec<usize> {
    let mut sizes = Vec::new();
    let mut carried = 0;
    while carried < ts_bytes {
        let d = next_datagram(sink);
        carried += d.len() - 12;
        sizes.push(d.len());
    }
    sizes
}

/// `count` TS packets, each with its own continuity byte so a reordering or
/// a cut shows in the comparison.
fn ts_bundle(count: u8) -> Vec<u8> {
    (0..count).flat_map(synthetic_ts_packet).collect()
}

/// A default `rtp://` sender takes seven TS packets in one send and puts them
/// in one 1 328-byte datagram: the 12-byte RTP header, then the 1 316 bytes
/// as given (RFC 2250 §2, RFC 3550 §5.1).
#[test]
fn the_default_datagram_carries_seven_ts_packets() {
    let (sink, url) = datagram_sink();
    let mut send = RtpTransport::connect(&url).unwrap();
    let bundle = ts_bundle(7);
    send.send_bytes(&bundle)
        .expect("seven TS packets fit the default pkt_size");
    assert_eq!(
        send.max_payload(),
        1316,
        "the default pkt_size is the payload"
    );

    let d = next_datagram(&sink);
    assert_eq!(d.len(), 1328, "12-byte header + 7 x 188");
    assert_eq!(d[0], 0x80, "V=2, no padding, no extension, no CSRC");
    assert_eq!(d[1] & 0x7F, 33, "PT 33, MPEG-TS");
    assert_eq!(&d[12..], bundle.as_slice(), "the payload is the bundle");

    let err = send
        .send_bytes(&[0x47; 1317])
        .expect_err("one byte over the default pkt_size");
    assert!(
        matches!(
            err,
            tst_core::transport::TransportError::TooLarge {
                len: 1317,
                max: 1316
            }
        ),
        "got {err:?}"
    );
}

/// `?pkt_size=188` sends one TS packet per 200-byte datagram and refuses two
/// (RFC 2250 §2, RFC 3550 §5.1).
#[test]
fn pkt_size_188_sends_one_ts_packet_per_datagram() {
    let (sink, url) = datagram_sink();
    let mut send = RtpTransport::connect(&format!("{url}?pkt_size=188")).unwrap();
    let one = ts_bundle(1);
    send.send_bytes(&one)
        .expect("one TS packet fits pkt_size=188");
    assert_eq!(send.max_payload(), 188);
    let d = next_datagram(&sink);
    assert_eq!(d.len(), 200);
    assert_eq!(&d[12..], one.as_slice());

    for len in [189, 376] {
        let err = send
            .send_bytes(&vec![0x47; len])
            .expect_err("a payload over pkt_size=188");
        assert!(
            matches!(
                err,
                tst_core::transport::TransportError::TooLarge { len: l, max: 188 } if l == len
            ),
            "{len} bytes: {err:?}"
        );
    }
}

/// The plain pipeline `Sender` bundles seven TS packets and hands each bundle
/// to the transport whole when it fits `max_payload()`: fourteen packets over
/// a default `rtp://` leave as two 1 328-byte datagrams (RFC 2250 §2,
/// RFC 3550 §5.1).
#[test]
fn a_plain_sender_over_rtp_sends_seven_packets_per_datagram() {
    use tst_pipeline::{Sender, SenderConfig};

    let (sink, url) = datagram_sink();
    let mut sender = Sender::new(
        RtpTransport::connect(&url).unwrap(),
        SenderConfig::default(),
    );
    let ts = ts_bundle(14);
    sender.send_ts(&ts).expect("send_ts");
    sender.flush().expect("flush");

    assert_eq!(datagram_sizes_carrying(&sink, ts.len()), [1328, 1328]);
}

/// A `MuxSender` over a default `rtp://` pulls `max_payload()` bytes of muxer
/// output per send: every datagram but the last carries seven TS packets in
/// 1 328 bytes (RFC 2250 §2, RFC 3550 §5.1).
#[test]
fn a_mux_sender_over_rtp_fills_seven_packet_datagrams() {
    use tst_core::mpegts::common::Pts90khz;
    use tst_core::mpegts::mux::{MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
    use tst_pipeline::MuxSender;

    let (sink, url) = datagram_sink();
    let mut prog = MuxerProgramConfigBuilder::new(1, 0x1000);
    prog.add_video(0x1011, VideoCodec::H264);
    let mut config = MuxerConfig::builder();
    config.add_program(prog.build());
    let sender = MuxSender::new(
        RtpTransport::connect(&url).unwrap(),
        config.build().unwrap(),
    )
    .expect("mux sender");
    // An IDR slice of about 22 TS packets: with the PSI and the PCR it takes
    // several datagrams.
    let mut idr = vec![0, 0, 0, 1, 0x65];
    idr.resize(4_000, 0xAB);
    sender
        .send_video(&idr, Pts90khz::new(90_000), true)
        .expect("send_video");
    let sends = sender.stats().packets_sent as usize;
    assert!(
        sends >= 3,
        "the access unit takes several datagrams: {sends}"
    );

    let sizes: Vec<usize> = (0..sends).map(|_| next_datagram(&sink).len()).collect();
    for s in &sizes {
        assert_eq!(
            (s - 12) % 188,
            0,
            "whole TS packets in every datagram: {sizes:?}"
        );
    }
    assert!(
        sizes[..sends - 1].iter().all(|&s| s == 1328),
        "every datagram but the last carries seven TS packets: {sizes:?}"
    );
}

// --- rcvbuf / sndbuf / source side rules (bind-time) ---

/// `?sndbuf=` is a send-side knob: a receive URL carrying it is refused at
/// bind time, the same way `?pkt_size=` is.
#[test]
fn recv_url_sndbuf_rejected() {
    let err = match RtpRecvTransport::listen("rtp://127.0.0.1:0?sndbuf=1M") {
        Err(e) => e,
        Ok(_) => panic!("recv URL with ?sndbuf= must be rejected"),
    };
    assert!(
        matches!(
            err,
            tst_rtp::RtpConnectError::Url(tst_rtp::RtpUrlError::RecvSndbuf)
        ),
        "wrong error variant: {err:?}"
    );
}

/// `?rcvbuf=` is a receive-side knob: a send URL carrying it is refused.
#[test]
fn send_url_rcvbuf_rejected() {
    let err = match RtpTransport::connect("rtp://127.0.0.1:5004?rcvbuf=1M") {
        Err(e) => e,
        Ok(_) => panic!("send URL with ?rcvbuf= must be rejected"),
    };
    assert!(
        matches!(
            err,
            tst_rtp::RtpConnectError::Url(tst_rtp::RtpUrlError::SendRcvbuf)
        ),
        "wrong error variant: {err:?}"
    );
}

/// `?source=` filters what a receiver accepts; a send URL carrying it is
/// refused.
#[test]
fn send_url_source_rejected() {
    let err = match RtpTransport::connect("rtp://127.0.0.1:5004?source=127.0.0.1") {
        Err(e) => e,
        Ok(_) => panic!("send URL with ?source= must be rejected"),
    };
    assert!(
        matches!(
            err,
            tst_rtp::RtpConnectError::Url(tst_rtp::RtpUrlError::SendSource)
        ),
        "wrong error variant: {err:?}"
    );
}

/// `?source=127.0.0.1` pins the peer IP: a datagram from 127.0.0.1 is
/// delivered; one from 127.0.0.2 is dropped silently and counted in
/// `RtpStats::source_rejected`.
///
/// Both datagrams are queued on the receive socket before `recv_bytes`
/// runs, the mismatching one first, so a single call has to skip it to
/// return the matching one. The mismatch half needs a second loopback
/// address: Linux answers on all of 127.0.0.0/8, macOS and Windows only
/// bind 127.0.0.1 by default, so that half runs on Linux only.
#[test]
fn source_pin_drops_and_counts_other_peers() {
    use std::net::UdpSocket;

    let base = free_rtp_port_base();
    let mut recv =
        RtpRecvTransport::listen(&format!("rtp://127.0.0.1:{base}?source=127.0.0.1")).unwrap();

    #[cfg(target_os = "linux")]
    {
        let foreign = UdpSocket::bind("127.0.0.2:0").expect("bind 127.0.0.2");
        foreign
            .send_to(
                &make_rtp_datagram(&synthetic_ts_packet(0x66)),
                ("127.0.0.1", base),
            )
            .expect("send from 127.0.0.2");
    }

    let pinned = UdpSocket::bind("127.0.0.1:0").expect("bind 127.0.0.1");
    let expected = synthetic_ts_packet(0x42);
    pinned
        .send_to(&make_rtp_datagram(&expected), ("127.0.0.1", base))
        .expect("send from 127.0.0.1");

    let mut buf = vec![0u8; 4096];
    let n = recv
        .recv_timeout(&mut buf, Duration::from_secs(5))
        .expect("recv must not fail")
        .expect("datagram from the pinned source must be delivered");
    assert_eq!(&buf[..n], &expected[..], "payload mismatch");

    let expected_rejected = if cfg!(target_os = "linux") { 1 } else { 0 };
    assert_eq!(recv.rtp_stats().source_rejected, expected_rejected);
    assert_eq!(recv.rtp_stats().malformed_packets, 0);
    let stats = recv.socket_stats().expect("live transport reports stats");
    assert_eq!(
        stats.packets_received, 1,
        "only the pinned-source datagram is delivered"
    );
}

/// Without `?source=`, every peer is accepted and the counter stays 0.
#[test]
fn no_source_pin_accepts_any_peer() {
    use std::net::UdpSocket;

    let base = free_rtp_port_base();
    let mut recv = RtpRecvTransport::listen(&format!("rtp://127.0.0.1:{base}")).unwrap();
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let expected = synthetic_ts_packet(0x17);
    peer.send_to(&make_rtp_datagram(&expected), ("127.0.0.1", base))
        .unwrap();
    let mut buf = vec![0u8; 4096];
    let n = recv
        .recv_timeout(&mut buf, Duration::from_secs(5))
        .expect("recv must not fail")
        .expect("delivered");
    assert_eq!(&buf[..n], &expected[..]);
    assert_eq!(recv.rtp_stats().source_rejected, 0);
}

#[test]
fn opener_round_trips_one_datagram_and_its_cancel_ends_a_parked_recv() {
    use tst_core::transport::TransportError;
    use tst_pipeline::binding::Domain;

    let base = free_rtp_port_base();
    let url = format!("rtp://127.0.0.1:{base}");
    let rx = tst_rtp::opener::open_recv(&url).expect("open_recv");
    assert_eq!(rx.domain, Domain::Rtp);
    let mut tx = tst_rtp::opener::open_sender(&url).expect("open_sender");
    assert_eq!(tx.domain, Domain::Rtp);
    tx.transport
        .send_bytes(&synthetic_ts_packet(0x01))
        .expect("send");

    let mut rx_t = rx.transport;
    let mut buf = vec![0u8; rx_t.max_payload() + 64];
    assert_eq!(rx_t.recv_bytes(&mut buf).expect("recv"), 188);
    assert_eq!(&buf[..188], &synthetic_ts_packet(0x01)[..]);

    // A cancel from another thread ends the call with `ExplicitClose`
    // (parked or not yet entered — both end the same way). The join is
    // watched: a recv the cancel failed to end fails the test within 5 s
    // instead of hanging the binary.
    let cancel = rx.cancel.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = done_tx.send(rx_t.recv_bytes(&mut buf));
    });
    thread::sleep(Duration::from_millis(50));
    cancel.cancel();
    let r = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the recv ended within 5 s of the cancel");
    assert!(matches!(r, Err(TransportError::ExplicitClose)), "got {r:?}");

    // A bad URL is the RtpUrl kind.
    let e = tst_rtp::opener::open_sender("udp://127.0.0.1:1")
        .err()
        .expect("wrong scheme");
    assert_eq!(e.kind, tst_pipeline::binding::BindingErrorKind::RtpUrl);
}

/// The stats handle reads the counters without the transport: one thread
/// parks in `recv_timeout` (nothing valid ever arrives), a version-1
/// datagram is sent, and another thread sees `malformed_packets` reach 1
/// while the receive call is still running. On Linux a datagram from
/// 127.0.0.2 is also dropped by the `?source=` pin, and `source_rejected`
/// reaches 1 the same way.
#[test]
fn a_stats_handle_counts_a_malformed_datagram_while_the_receiver_is_parked() {
    use std::net::UdpSocket;
    use std::time::Instant;

    let base = free_rtp_port_base();
    let mut recv =
        RtpRecvTransport::listen(&format!("rtp://127.0.0.1:{base}?source=127.0.0.1")).unwrap();
    let handle = recv.stats_handle();
    let cancel = recv.cancel_handle().expect("cancel handle");
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let parked = thread::spawn(move || {
        let mut buf = vec![0u8; 4096];
        let r = recv.recv_timeout(&mut buf, Duration::from_secs(30));
        let _ = done_tx.send(());
        (r.map(|o| o.is_some()), recv)
    });

    let mut v1 = make_rtp_datagram(&synthetic_ts_packet(0x01));
    v1[0] = 0x40; // V=1
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    peer.send_to(&v1, ("127.0.0.1", base)).unwrap();
    #[cfg(target_os = "linux")]
    {
        let foreign = UdpSocket::bind("127.0.0.2:0").expect("bind 127.0.0.2");
        foreign
            .send_to(
                &make_rtp_datagram(&synthetic_ts_packet(0x66)),
                ("127.0.0.1", base),
            )
            .unwrap();
    }
    let rejected = if cfg!(target_os = "linux") { 1 } else { 0 };

    let deadline = Instant::now() + Duration::from_secs(10);
    while handle.stats().malformed_packets < 1 || handle.stats().source_rejected < rejected {
        assert!(
            Instant::now() < deadline,
            "the handle never saw the dropped datagrams: {:?}",
            handle.stats()
        );
        thread::yield_now();
    }
    assert_eq!(handle.stats().malformed_packets, 1);
    assert_eq!(handle.stats().source_rejected, rejected);
    assert!(
        done_rx.try_recv().is_err(),
        "the receive call must still be running"
    );

    cancel.cancel();
    done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the parked recv ended after the cancel");
    let (_, recv) = parked.join().expect("recv thread");
    assert_eq!(recv.rtp_stats(), handle.stats());
}

/// A port-0 URL binds a kernel-chosen port; `local_addr` reports it, the
/// opener records it, and a datagram sent there arrives.
#[test]
fn local_addr_reports_the_kernel_port_for_port_zero() {
    use std::net::{Ipv4Addr, UdpSocket};

    let mut recv = RtpRecvTransport::listen("rtp://127.0.0.1:0").unwrap();
    let addr = recv
        .local_addr()
        .expect("a UDP receiver has a local address");
    assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(addr.port(), 0, "the kernel's port, not the URL's 0");

    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let expected = synthetic_ts_packet(0x33);
    peer.send_to(&make_rtp_datagram(&expected), addr).unwrap();
    let mut buf = vec![0u8; 4096];
    let n = recv
        .recv_timeout(&mut buf, Duration::from_secs(5))
        .expect("recv must not fail")
        .expect("delivered to the reported port");
    assert_eq!(&buf[..n], &expected[..]);

    recv.close();
    assert_eq!(
        recv.local_addr(),
        Some(addr),
        "the bound address is kept after close"
    );

    let opened = tst_rtp::opener::open_recv("rtp://127.0.0.1:0").expect("open_recv");
    let at = opened
        .local_addr
        .expect("the opener records the local address");
    assert_ne!(at.port(), 0);
    let (opened, handle) =
        tst_rtp::opener::open_recv_with_stats("rtp://127.0.0.1:0").expect("open_recv_with_stats");
    assert_ne!(opened.local_addr.expect("recorded").port(), 0);
    assert_eq!(handle.stats(), tst_rtp::RtpStats::default());
}

/// `rtp_stats()` and the handle read the same counters, also after the
/// transport is gone; the opener's handle counts what its transport drops.
#[test]
fn rtp_stats_and_the_handle_agree() {
    use std::net::UdpSocket;

    let base = free_rtp_port_base();
    let mut recv =
        RtpRecvTransport::listen(&format!("rtp://127.0.0.1:{base}?source=127.0.0.1")).unwrap();
    let handle = recv.stats_handle();
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    #[cfg(target_os = "linux")]
    {
        let foreign = UdpSocket::bind("127.0.0.2:0").expect("bind 127.0.0.2");
        foreign
            .send_to(
                &make_rtp_datagram(&synthetic_ts_packet(0x66)),
                ("127.0.0.1", base),
            )
            .unwrap();
    }
    peer.send_to(&make_rtp_datagram(&[0xAA; 100]), ("127.0.0.1", base))
        .unwrap();
    let expected = synthetic_ts_packet(0x42);
    peer.send_to(&make_rtp_datagram(&expected), ("127.0.0.1", base))
        .unwrap();
    let mut buf = vec![0u8; 4096];
    let n = recv
        .recv_timeout(&mut buf, Duration::from_secs(5))
        .expect("recv must not fail")
        .expect("delivered");
    assert_eq!(&buf[..n], &expected[..]);

    let rejected = if cfg!(target_os = "linux") { 1 } else { 0 };
    let st = recv.rtp_stats();
    assert_eq!(st.malformed_packets, 1);
    assert_eq!(st.source_rejected, rejected);
    assert_eq!(handle.stats(), st);
    assert_eq!(
        recv.stats_handle().stats(),
        st,
        "every handle reads the same"
    );
    drop(recv);
    assert_eq!(handle.stats(), st, "the last values outlive the transport");

    let (opened, handle) =
        tst_rtp::opener::open_recv_with_stats("rtp://127.0.0.1:0").expect("open_recv_with_stats");
    let at = opened.local_addr.expect("recorded");
    let mut rx = opened.transport;
    peer.send_to(&make_rtp_datagram(&[0xAA; 100]), at).unwrap();
    peer.send_to(&make_rtp_datagram(&expected), at).unwrap();
    assert_eq!(rx.recv_bytes(&mut buf).expect("recv"), 188);
    assert_eq!(handle.stats().malformed_packets, 1);
}
