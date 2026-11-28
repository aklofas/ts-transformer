//! Heap growth of the H.264 depacketizer when a peer sends a unit larger
//! than the access-unit cap (the unit is dropped before it is copied) and
//! when the source changes (the old source's parameter sets are released
//! before the configured ones are copied back).
//!
//! The binary installs a counting global allocator, so it holds only these
//! tests. The counter is process-wide: each test holds `SERIAL` while it
//! measures, so the tests do not see each other's allocations when the whole
//! binary runs in one process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use tst_rtp::RtpHeader;
use tst_rtp::h264::{H264Depacketizer, H264DepayConfig, ParameterSetInjection};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded to the system allocator unchanged; the
// counters are only read by the tests.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let now = LIVE.fetch_add(layout.size(), SeqCst) + layout.size();
        PEAK.fetch_max(now, SeqCst);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), SeqCst);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // Old and new block are both live for an instant.
        let now = LIVE.fetch_add(new_size, SeqCst) + new_size;
        PEAK.fetch_max(now, SeqCst);
        let moved = unsafe { System.realloc(ptr, layout, new_size) };
        LIVE.fetch_sub(layout.size(), SeqCst);
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

static SERIAL: Mutex<()> = Mutex::new(());

const CAP: usize = 64 * 1024;
const OVERSIZE: usize = 1 << 20;

fn depay() -> H264Depacketizer {
    let mut config = H264DepayConfig::default();
    config.max_au_bytes = CAP;
    config.parameter_set_injection = ParameterSetInjection::None;
    H264Depacketizer::new(config)
}

fn hdr(seq: u16, marker: bool) -> RtpHeader {
    let mut h = RtpHeader::new(seq, 1000, 7);
    h.marker = marker;
    h.payload_type = 96;
    h
}

/// The most the heap grew above its level at entry while `f` ran.
fn peak_growth(f: impl FnOnce()) -> usize {
    let base = LIVE.load(SeqCst);
    PEAK.store(base, SeqCst);
    f();
    PEAK.load(SeqCst).saturating_sub(base)
}

/// An SSRC change returns the parameter-set cache to the sets given at
/// construction. The old source's sets are released before those are
/// copied, so the depacketizer never holds a third budget of parameter sets.
#[test]
fn an_ssrc_change_releases_the_old_sets_before_it_copies_the_seed() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Two sets of 30 KiB each: nearly the whole 64 KiB budget.
    let set = |header: &[u8], fill: u8| {
        let mut nal = header.to_vec();
        nal.resize(30 * 1024, fill);
        nal
    };
    let sps: &[u8] = &[0x67, 0x42, 0x00, 0x1E, 0xF4]; // seq_parameter_set_id 0
    let pps: &[u8] = &[0x68, 0xCE]; // pic_parameter_set_id 0
    let mut config = H264DepayConfig::default();
    config.max_au_bytes = CAP;
    config.initial_parameter_sets = vec![set(sps, 0x11), set(pps, 0x22)];
    let mut d = H264Depacketizer::new(config);
    // The first source sends other bodies for both ids.
    d.feed(&hdr(1, true), &set(sps, 0x33));
    d.feed(&hdr(2, true), &set(pps, 0x44));
    while d.next_au().is_some() {}
    assert_eq!(d.stats().parameter_set_updates, 2);

    let mut other_source = hdr(1, true);
    other_source.ssrc = 99;
    let grew = peak_growth(|| d.feed(&other_source, &[0x41, 0x01]));
    assert!(grew < 16 * 1024, "the heap grew by {grew} bytes");
    assert_eq!(d.stats().ssrc_changes, 1);
}

#[test]
fn an_over_cap_single_nal_is_dropped_without_copying_it() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut d = depay();
    let nal = vec![0x41u8; OVERSIZE];
    let grew = peak_growth(|| d.feed(&hdr(1, true), &nal));
    assert!(grew < CAP, "the heap grew by {grew} bytes");
    assert!(d.next_au().is_none());
    assert_eq!(d.stats().aus_dropped_oversize, 1);
    assert_eq!(d.stats().aus_dropped, 1);
}

#[test]
fn an_fu_start_past_the_cap_is_not_copied() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut d = depay();
    let mut start = vec![0x7C, 0x85]; // FU-A, S = 1, type 5
    start.resize(2 + OVERSIZE, 0xAA);
    let grew = peak_growth(|| d.feed(&hdr(1, false), &start));
    assert!(grew < CAP, "the heap grew by {grew} bytes");
    assert_eq!(d.stats().aus_dropped_oversize, 1);
}

#[test]
fn an_fu_continuation_past_the_cap_is_not_appended() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut d = depay();
    let mut start = vec![0x7C, 0x85];
    start.resize(2 + 1024, 0xAA);
    d.feed(&hdr(1, false), &start);
    let mut cont = vec![0x7C, 0x05]; // FU-A, neither S nor E, type 5
    cont.resize(2 + OVERSIZE, 0xBB);
    let grew = peak_growth(|| d.feed(&hdr(2, false), &cont));
    assert!(grew < CAP, "the heap grew by {grew} bytes");
    assert_eq!(d.stats().aus_dropped_oversize, 1);
}
