//! Heap an MPEG-TS publish mount's reader fan-out holds while one reader
//! has stopped reading, when the publisher puts one TS packet behind a
//! large RTP header extension.
//!
//! The binary installs a counting global allocator, so it holds only this
//! test.
#![cfg(feature = "rtsp-server")]

#[path = "fixtures/mod.rs"]
mod fixtures;

use std::alloc::{GlobalAlloc, Layout, System};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use tst_rtp::{PublishMountHandle, RtspServerBuilder};

use fixtures::raw_rtsp::{request, scaled, session_id};
use fixtures::raw_rtsp_publisher::{RawPublisher, SDP_MP2T};
use fixtures::{push_until_fanout_parks, wait_for};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded to the system allocator unchanged; the
// counter is only read by the test.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), SeqCst);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), SeqCst);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_add(new_size, SeqCst);
        let moved = unsafe { System.realloc(ptr, layout, new_size) };
        LIVE.fetch_sub(layout.size(), SeqCst);
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The server's default reader fan-out, in frames.
const FANOUT: usize = 256;
/// Header extension words of a large packet: 62 000 bytes.
const EXTENSION_WORDS: u16 = 15_500;

/// `n` TS packets of the null PID.
fn ts_packets(n: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(n * 188);
    for _ in 0..n {
        v.extend_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
        v.resize(v.len() + 184, 0xFF);
    }
    v
}

/// One PT 33 RTP packet; with `extension_words`, behind a header extension
/// of that many 32-bit words.
fn rtp(extension_words: Option<u16>, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![0x80, 33, 0, 0, 0, 0, 0, 0, 0, 0, 0xAB, 0xCD];
    if let Some(words) = extension_words {
        v[0] |= 0x10;
        v.extend_from_slice(&[0xBE, 0xDE]);
        v.extend_from_slice(&words.to_be_bytes());
        v.resize(v.len() + 4 * usize::from(words), 0xEE);
    }
    v.extend_from_slice(payload);
    v
}

/// Sends `packet` on `ch` with the next sequence number.
fn send(p: &mut RawPublisher, ch: u8, packet: &mut [u8], seq: &mut u16) {
    packet[2..4].copy_from_slice(&seq.to_be_bytes());
    *seq = seq.wrapping_add(1);
    p.send_frame(ch, packet);
}

/// Waits until the mount has emitted `frames` frames.
#[track_caller]
fn wait_for_frames(mount: &PublishMountHandle, frames: u64) {
    wait_for(scaled(Duration::from_secs(10)), || {
        (mount.stats().frames_emitted >= frames).then_some(())
    });
}

/// A reader that stopped reading pins a frame per fan-out slot. A frame
/// must keep only the TS bytes it carries allocated, not the publisher's
/// whole RTP packet: a ring of frames of one TS packet each, behind a
/// 62 000-byte header extension, holds less than the same ring of
/// seven-packet frames.
#[test]
fn a_stalled_reader_of_an_mp2t_mount_keeps_payload_bytes_only() {
    let mut b = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
    // The fan-out waits behind a full connection, however small.
    b.reader_send_buffer(64 * 1024);
    let server = b.build().unwrap();
    let mount = server.add_publish_mount("/pub").unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let base = format!("rtsp://127.0.0.1:{port}/pub");

    let reader = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    // Before connect, so the window the reader advertises stays small.
    reader.set_recv_buffer_size(4096).unwrap();
    reader
        .connect(&SocketAddr::from(([127, 0, 0, 1], port)).into())
        .unwrap();
    let mut reader: TcpStream = reader.into();
    reader
        .set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    let setup = request(
        &mut reader,
        &format!(
            "SETUP {base} RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert!(setup.starts_with("RTSP/1.0 200"), "SETUP:\n{setup}");
    let sid = session_id(&setup);
    let play = request(
        &mut reader,
        &format!("PLAY {base} RTSP/1.0\r\nCSeq: 2\r\nSession: {sid}\r\n\r\n"),
    );
    assert!(play.starts_with("RTSP/1.0 200"), "PLAY:\n{play}");
    // From here the reader never reads again.

    let mut p = RawPublisher::connect(port);
    assert_eq!(p.announce("/pub", SDP_MP2T), 200);
    let (status, ch) = p.setup_interleaved("/pub", "streamid=0");
    assert_eq!(status, 200);
    let ch = ch.expect("an interleaved channel");
    assert_eq!(p.record("/pub"), 200);

    let mut seq = 0u16;
    let mut ordinary = rtp(None, &ts_packets(7));
    push_until_fanout_parks(&server, scaled(Duration::from_secs(10)), || {
        for _ in 0..32 {
            send(&mut p, ch, &mut ordinary, &mut seq);
        }
    });
    let parked = server.interleaved_write_probe();
    // The fan-out is parked: every later frame stays in its ring, which
    // ends up holding the newest FANOUT of them.
    let mut emitted = mount.stats().frames_emitted;
    for _ in 0..FANOUT {
        send(&mut p, ch, &mut ordinary, &mut seq);
    }
    emitted += FANOUT as u64;
    wait_for_frames(&mount, emitted);
    let ring_of_ordinary = LIVE.load(SeqCst);

    let mut large = rtp(Some(EXTENSION_WORDS), &ts_packets(1));
    for _ in 0..FANOUT {
        send(&mut p, ch, &mut large, &mut seq);
    }
    emitted += FANOUT as u64;
    wait_for_frames(&mount, emitted);
    let ring_of_large = LIVE.load(SeqCst);

    // A fan-out that ended would free its ring, and both samples would
    // read low whatever the frames keep allocated.
    assert_eq!(
        server.interleaved_write_probe(),
        parked,
        "the reader's fan-out did not stay parked, so the samples do not \
         measure its ring"
    );
    let growth = ring_of_large.saturating_sub(ring_of_ordinary);
    assert!(
        growth < 1024 * 1024,
        "the heap grew by {growth} bytes when {FANOUT} frames of one TS packet \
         ({} bytes on the wire each) replaced {FANOUT} frames of seven",
        large.len()
    );
    drop(reader);
    server.stop().ok();
}
