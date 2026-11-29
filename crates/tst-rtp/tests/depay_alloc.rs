//! Heap growth of the H.264 depacketizer when a peer sends a unit larger
//! than the access-unit cap (the unit is dropped before it is copied) and
//! when the source changes (the old source's parameter sets are released,
//! and nothing is allocated for the configured ones).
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
/// Every byte ever asked for, freed or not.
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded to the system allocator unchanged; the
// counters are only read by the tests.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let now = LIVE.fetch_add(layout.size(), SeqCst) + layout.size();
        PEAK.fetch_max(now, SeqCst);
        ALLOCATED.fetch_add(layout.size(), SeqCst);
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
        ALLOCATED.fetch_add(new_size, SeqCst);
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

/// The bytes asked of the allocator while `f` ran, freed again or not.
fn allocated_during(f: impl FnOnce()) -> usize {
    let before = ALLOCATED.load(SeqCst);
    f();
    ALLOCATED.load(SeqCst) - before
}

/// A parameter set of 30 KiB: two of them nearly fill the 64 KiB budget.
fn big_set(header: &[u8], fill: u8) -> Vec<u8> {
    let mut nal = header.to_vec();
    nal.resize(30 * 1024, fill);
    nal
}

const SPS0: &[u8] = &[0x67, 0x42, 0x00, 0x1E, 0xF4]; // seq_parameter_set_id 0
const PPS0: &[u8] = &[0x68, 0xCE]; // pic_parameter_set_id 0
const PPS1: &[u8] = &[0x68, 0x5E, 0x38, 0x80]; // pic_parameter_set_id 1

/// A depacketizer that was given two parameter sets of 30 KiB each.
fn depay_with_big_sets() -> H264Depacketizer {
    let mut config = H264DepayConfig::default();
    config.max_au_bytes = CAP;
    config.initial_parameter_sets = vec![big_set(SPS0, 0x11), big_set(PPS0, 0x22)];
    H264Depacketizer::new(config)
}

fn hdr_of(ssrc: u32, seq: u16) -> RtpHeader {
    let mut h = hdr(seq, true);
    h.ssrc = ssrc;
    h
}

/// An SSRC change goes back to the parameter sets given at construction
/// without copying them: a peer that changes its SSRC on every packet must
/// not make each packet cost a copy of sets it announced itself.
#[test]
fn an_ssrc_change_allocates_nothing_for_the_configured_sets() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut d = depay_with_big_sets();
    d.feed(&hdr_of(1, 1), &[0x41, 0x01]);
    while d.next_au().is_some() {}
    for seq in 2..10 {
        let header = hdr_of(u32::from(seq % 2), seq);
        let allocated = allocated_during(|| d.feed(&header, &[0x41, 0x01]));
        assert!(
            allocated < 1024,
            "packet {seq}: {allocated} bytes allocated"
        );
        while d.next_au().is_some() {}
    }
    assert_eq!(d.stats().ssrc_changes, 8);
}

/// The same when each source sends a small parameter set of its own between
/// the changes: what a change costs follows what was learned in-band, never
/// the configured sets.
#[test]
fn an_ssrc_change_after_an_in_band_set_allocates_nothing_for_the_configured_sets() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut d = depay_with_big_sets();
    d.feed(&hdr_of(7, 1), &[0x41, 0x01]);
    while d.next_au().is_some() {}
    for seq in (2..18).step_by(2) {
        let ssrc = u32::from(seq % 4 / 2);
        let change = hdr_of(ssrc, seq);
        let allocated = allocated_during(|| d.feed(&change, &[0x41, 0x01]));
        assert!(
            allocated < 1024,
            "packet {seq}: {allocated} bytes allocated"
        );
        d.feed(&hdr_of(ssrc, seq + 1), PPS1);
        while d.next_au().is_some() {}
    }
    assert_eq!(d.stats().ssrc_changes, 8);
    assert_eq!(d.stats().parameter_set_updates, 8);
}

/// An SSRC change releases the parameter sets the old source sent in-band:
/// from then on the depacketizer holds the configured sets only.
#[test]
fn an_ssrc_change_releases_the_old_sources_sets() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut d = depay_with_big_sets();
    // The first source sends other bodies for both ids.
    d.feed(&hdr(1, true), &big_set(SPS0, 0x33));
    d.feed(&hdr(2, true), &big_set(PPS0, 0x44));
    while d.next_au().is_some() {}
    assert_eq!(d.stats().parameter_set_updates, 2);

    let held = LIVE.load(SeqCst);
    let grew = peak_growth(|| d.feed(&hdr_of(99, 1), &[0x41, 0x01]));
    assert!(grew < 1024, "the heap grew by {grew} bytes");
    let released = held.saturating_sub(LIVE.load(SeqCst));
    assert!(released > 59 * 1024, "{released} bytes released");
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
