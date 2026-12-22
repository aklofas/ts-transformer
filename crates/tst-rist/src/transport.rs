//! [`RistTransport`] — RIST sender impl [`Transport`].

use std::os::raw::c_char;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tst_core::transport::{BrokenCause, EndClock, Transport, TransportCancel, TransportError};

use crate::config::{EncryptionKey, RistConfig, RistProfile};
use crate::error::RistError;
use crate::init::GLOBAL_LOGGING;
use crate::stats::RistStats;
use crate::url::RistUrl;

/// Cheap cloneable handle that ends a [`crate::recv::RistRecvTransport`]
/// parked in `recv_bytes` on librist's 100 ms poll and makes the *next*
/// `send_bytes` / `recv_bytes` on the owning transport return
/// [`TransportError::ExplicitClose`], from any thread.
///
/// Obtained via [`RistTransport::cancel_handle`] /
/// [`crate::recv::RistRecvTransport::cancel_handle`] (inherent) or the
/// `Transport::cancel_handle` / `RecvTransport::cancel_handle` trait forms
/// (`Some` on both RIST transports). Cancelling does **not** destroy the
/// librist context — `close()` still does (`rist_destroy` + stats-ref
/// reclaim). Cooperative, same shape as `UdpCancelHandle`:
///
/// - a parked `recv_bytes` observes the flag when its current
///   `rist_receiver_data_read2` tick (≤ 100 ms, `POLL_TIMEOUT_MS`) returns
///   and reports `ExplicitClose` instead of the tick's `Backpressure`;
///   likewise for a block the tick dropped and for a read or write that
///   fails while the cancel is latched (`Backpressure` or `Broken` become
///   `ExplicitClose`);
/// - calls started after `cancel()` return `ExplicitClose` at their entry
///   check (`send_bytes` never parks — `rist_sender_data_write` enqueues —
///   so the entry check is its only cancel point that interrupts work; a
///   write that then fails reads the latch too);
/// - a tick that delivered a block returns it; the *next* call fails;
/// - `is_alive()` reads `false` after `cancel()`; `close()` afterwards
///   still runs `rist_destroy` exactly once (double close stays a no-op).
///
/// `close()` is a different signal: post-close calls return
/// [`TransportError::Closed`] and the handle does not read cancelled.
/// Obtain it from the owner's `cancel_handle()`; a handle built with
/// `new()` or `Default` is read by nothing.
pub type RistCancelHandle = tst_core::cancel::FlagCancel;

/// Send-side RIST transport.
///
/// Wraps a librist `rist_ctx` configured as a sender. Per-message send via
/// `rist_sender_data_write`. Drop calls `rist_destroy`.
pub struct RistTransport {
    ctx: crate::ctx::RistCtx,
    pkt_size: usize,
    alive: Arc<AtomicBool>,
    /// Set by [`RistCancelHandle::cancel`]; checked at `send_bytes` entry
    /// BEFORE `alive` so a cancelled transport reports `ExplicitClose`.
    cancel: RistCancelHandle,
    /// Set by `begin_end`: the sends are the sender's last.
    end: Option<EndClock>,
}

/// The pause between two offers of a message to a full queue in an end.
/// librist uses up a sequence number for every refused write, which a
/// receiver counts as a lost packet: at most 20 per message.
const END_RETRY_PAUSE: Duration = Duration::from_millis(50);

// librist's rist_ctx is safe to share across threads as long as we don't pass
// it concurrently to mutating ops from multiple threads — Transport's methods
// take &mut self so the borrow checker enforces single-threaded access here.
// The context, its stats cell and the leaked callback reference live in
// `RistCtx` and are reclaimed exactly once in `RistCtx::destroy` under
// `&mut self`, so they are never aliased across threads.
unsafe impl Send for RistTransport {}

impl RistTransport {
    /// Build a sender from a URL using defaults.
    pub fn connect(url: &str) -> Result<Self, RistError> {
        let parsed = RistUrl::parse(url)?;
        if parsed.is_recv_bind {
            return Err(RistError::InvalidConfig(
                "URL has '@' prefix — use RistRecvTransport::listen".into(),
            ));
        }
        Self::connect_with_config(&parsed, &parsed.config)
    }

    /// Build a sender from a parsed URL + config.
    pub fn connect_with_config(url: &RistUrl, cfg: &RistConfig) -> Result<Self, RistError> {
        if cfg.source.is_some() {
            return Err(RistError::InvalidConfig(
                "source is a receive-side filter (accept data only from that IP, or from the \
                 first sender) — remove ?source= from sender URLs"
                    .into(),
            ));
        }
        // A larger budget would open fine and then latch the sender dead on the
        // first oversize write, so refuse it before the context exists.
        if cfg.pkt_size == 0 || cfg.pkt_size > RistConfig::MAX_PKT_SIZE {
            return Err(RistError::InvalidConfig(format!(
                "pkt_size must be 1..={} (librist's per-write limit), got {}",
                RistConfig::MAX_PKT_SIZE,
                cfg.pkt_size
            )));
        }
        Ok(Self {
            ctx: crate::ctx::RistCtx::open(url, cfg, crate::ctx::Role::Sender)?,
            pkt_size: cfg.pkt_size,
            alive: Arc::new(AtomicBool::new(true)),
            cancel: RistCancelHandle::new(),
            end: None,
        })
    }

    /// Peer URL the transport was built against (for diagnostics).
    pub fn peer_url(&self) -> &str {
        &self.ctx.endpoint
    }

    /// Current snapshot of cumulative stats.
    pub fn stats(&self) -> RistStats {
        self.ctx.stats.lock().map(|s| *s).unwrap_or_default()
    }

    /// Cross-thread cancel handle for this sender; see [`RistCancelHandle`].
    pub fn cancel_handle(&self) -> RistCancelHandle {
        self.cancel.clone()
    }
}

impl Transport for RistTransport {
    /// Send one block via `rist_sender_data_write`.
    ///
    /// Error mapping (librist return-code namespace, see `WriteOutcome`):
    /// - empty `msg` → [`TransportError::TooLarge`] `{ len: 0, max }` (librist
    ///   refuses zero-length blocks; an input error, the transport stays alive
    ///   and nothing was sent);
    /// - `rc == -2` (sender queue full) → [`TransportError::Backpressure`]
    ///   `{ errno_code: Some(-2) }`, transport alive, `msg` NOT consumed —
    ///   retry it later ([`TransportError::ExplicitClose`] instead when the
    ///   cancel is latched). In an end ([`Transport::begin_end`]) this call
    ///   offers it again itself, every 50 ms for up to 1 s, and a refusal is
    ///   final;
    /// - any other `rc < 0` → [`TransportError::Broken`] `{ errno_code:
    ///   Some(rc) }` and the transport is latched dead
    ///   ([`TransportError::ExplicitClose`] instead when the cancel is
    ///   latched).
    fn send_bytes(&mut self, msg: &[u8]) -> Result<(), TransportError> {
        // Cancel wins over close: a caller who fired the handle sees the
        // cancel outcome even if a close() raced in afterwards.
        if self.cancel.is_cancelled() {
            return Err(TransportError::ExplicitClose);
        }
        if !self.alive.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        // librist returns -1 for `payload_len <= 0` with the context still
        // usable. Reject it here as an input error so the -1 never reaches
        // the fatal arm below.
        if msg.is_empty() {
            return Err(TransportError::TooLarge {
                len: 0,
                max: self.pkt_size,
            });
        }
        if msg.len() > self.pkt_size {
            return Err(TransportError::TooLarge {
                len: msg.len(),
                max: self.pkt_size,
            });
        }

        let block = rist_sys::rist_data_block {
            payload: msg.as_ptr() as *const _,
            payload_len: msg.len(),
            ts_ntp: 0,
            virt_src_port: 0,
            virt_dst_port: 0,
            peer: std::ptr::null_mut(),
            flow_id: 0,
            seq: 0,
            flags: 0,
            ref_: std::ptr::null_mut(),
        };

        let write = || unsafe { rist_sys::rist_sender_data_write(self.ctx.as_ptr(), &block) };
        let rc = match &self.end {
            None => write(),
            Some(end) => {
                write_in_an_end(end, &self.cancel, std::thread::sleep, write).unwrap_or(QUEUE_FULL)
            }
        };
        match classify_write_rc(rc) {
            WriteOutcome::Sent => {}
            WriteOutcome::QueueFull => {
                if self.cancel.is_cancelled() {
                    return Err(TransportError::ExplicitClose);
                }
                if let Some(end) = &mut self.end {
                    return Err(end.refuse(Some(rc)));
                }
                // One packet dropped by librist; the context is healthy. Do
                // NOT latch `alive` — a latched Broken would make
                // ManagedTransport rist_destroy + rebuild the context, losing
                // the recovery buffer and every peer for one dropped packet.
                return Err(TransportError::Backpressure {
                    msg: "rist_sender_data_write returned -2 (sender queue full, packet dropped)"
                        .into(),
                    errno_code: Some(rc),
                });
            }
            WriteOutcome::Fatal(rc) => {
                self.alive.store(false, Ordering::Release);
                if self.cancel.is_cancelled() {
                    return Err(TransportError::ExplicitClose);
                }
                return Err(TransportError::Broken {
                    msg: format!("rist_sender_data_write returned {rc}"),
                    errno_code: Some(rc),
                    cause: BrokenCause::Unspecified,
                });
            }
        }

        if let Ok(mut s) = self.ctx.stats.lock() {
            s.bytes_sent = s.bytes_sent.wrapping_add(msg.len() as u64);
            s.packets_sent = s.packets_sent.wrapping_add(1);
        }
        Ok(())
    }

    fn max_payload(&self) -> usize {
        self.pkt_size
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.cancel.is_cancelled()
    }

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        Some(Arc::new(self.cancel_handle()))
    }

    fn socket_stats(&self) -> Option<tst_core::transport::SocketStats> {
        Some(self.stats().to_socket_stats())
    }

    /// A message a full queue refuses is offered again every 50 ms, for up
    /// to 1 s; 5 s (or `left`) for the whole end. A cancel ends the wait.
    fn begin_end(&mut self, left: Option<Duration>) -> bool {
        let budget = left.map_or(EndClock::BUDGET, |left| left.min(EndClock::BUDGET));
        self.end = Some(EndClock::new(budget));
        true
    }

    fn close(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.ctx.destroy();
    }
}

impl Drop for RistTransport {
    fn drop(&mut self) {
        self.close();
    }
}

// ============================================================
// Helpers
// ============================================================

pub(crate) fn rist_profile_to_c(profile: RistProfile) -> rist_sys::rist_profile {
    match profile {
        RistProfile::Simple => rist_sys::rist_profile_RIST_PROFILE_SIMPLE,
        RistProfile::Main => rist_sys::rist_profile_RIST_PROFILE_MAIN,
    }
}

/// Return the global logging-settings pointer registered in init.rs, or
/// NULL if logging registration failed earlier.
pub(crate) fn global_logging_ptr() -> *mut rist_sys::rist_logging_settings {
    GLOBAL_LOGGING
        .get()
        .map(|p| p.0)
        .unwrap_or(std::ptr::null_mut())
}

/// Outcome of one `rist_sender_data_write` call, classified from its return
/// code. librist's namespace (`rist.c` `rist_sender_data_write`, `udp.c`
/// `rist_sender_enqueue`):
///
/// - `>= 0` — the block was enqueued; the value is the payload length.
/// - `-2` — the sender queue is full and THIS block was dropped. The context
///   is healthy and the next write may succeed ("decrease bitrate, buffer
///   time length or increase packet size" in librist's own log line).
/// - any other negative — fatal: null/non-sender context, zero-length or
///   oversize payload, `USE_SEQ` with split mode, no peers. After
///   `connect_with_config` neither payload case is reachable: it refuses a
///   `pkt_size` above [`RistConfig::MAX_PKT_SIZE`], and `send_bytes` rejects a
///   zero-length payload before calling librist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteOutcome {
    Sent,
    QueueFull,
    Fatal(i32),
}

/// `rist_sender_data_write`'s answer when the sender queue is full.
const QUEUE_FULL: i32 = -2;

/// Offers one message of an end until librist takes it or refuses it for
/// another reason, the wait for room is over (`QUEUE_FULL`), or the cancel is
/// latched. `None`: no send may be made any more, and none was.
fn write_in_an_end(
    end: &EndClock,
    cancel: &RistCancelHandle,
    pause: impl Fn(Duration),
    mut write: impl FnMut() -> i32,
) -> Option<i32> {
    let until = Instant::now() + end.next_wait()?;
    loop {
        let rc = write();
        let left = until.saturating_duration_since(Instant::now());
        if rc != QUEUE_FULL || left.is_zero() || cancel.is_cancelled() {
            return Some(rc);
        }
        pause(left.min(END_RETRY_PAUSE));
    }
}

pub(crate) fn classify_write_rc(rc: i32) -> WriteOutcome {
    match rc {
        QUEUE_FULL => WriteOutcome::QueueFull,
        rc if rc < 0 => WriteOutcome::Fatal(rc),
        _ => WriteOutcome::Sent,
    }
}

/// Apply [`RistConfig`] overlays onto the parsed `rist_peer_config`. Shared
/// by [`RistTransport::connect_with_config`] and the receiver
/// (`RistRecvTransport`).
pub(crate) fn apply_peer_overrides(
    peer_config: *mut rist_sys::rist_peer_config,
    cfg: &RistConfig,
) -> Result<(), RistError> {
    if peer_config.is_null() {
        return Err(RistError::InvalidConfig("null peer_config".into()));
    }
    let pc = unsafe { &mut *peer_config };

    // `bandwidth_kbps` is an alias of `recovery_maxbitrate_kbps` — both are
    // librist's `recovery_maxbitrate`. RistUrl::parse already refuses a
    // conflicting URL; this catches the programmatic/builder route.
    let recovery_maxbitrate = match (cfg.bandwidth_kbps, cfg.recovery_maxbitrate_kbps) {
        (Some(bw), Some(rm)) if bw != rm => {
            return Err(RistError::InvalidConfig(format!(
                "bandwidth_kbps={bw} conflicts with recovery_maxbitrate_kbps={rm}; \
                 they set the same librist field (recovery_maxbitrate) — give one, or equal values"
            )));
        }
        (bw, rm) => bw.or(rm),
    };
    if let Some(kbps) = recovery_maxbitrate {
        pc.recovery_maxbitrate = kbps;
    }
    // librist divides by the buffer, and its own URL parser ignores buffer=0
    // for that reason; refuse it rather than pass it through.
    let buffer_ms = duration_millis_u32(cfg.buffer);
    if buffer_ms == 0 {
        return Err(RistError::InvalidConfig(format!(
            "buffer must be at least 1 ms, got {:?}",
            cfg.buffer
        )));
    }
    // Both bounds take the buffer so the window is fixed; with only the
    // minimum set, librist keeps its 1000 ms maximum and starts at the midpoint.
    pc.recovery_length_min = buffer_ms;
    pc.recovery_length_max = buffer_ms;
    if let Some(t) = cfg.session_timeout {
        pc.session_timeout = duration_millis_u32(t);
    }
    pc.compression = if cfg.compression { 1 } else { 0 };

    if let Some(cname) = &cfg.cname {
        write_c_string_field(&mut pc.cname, cname, "cname")?;
    }

    if let Some(enc) = &cfg.encryption {
        apply_encryption(pc, enc)?;
    }

    Ok(())
}

/// Convert a [`std::time::Duration`] to whole milliseconds as a `u32`,
/// **saturating at [`u32::MAX`]** rather than silently wrapping.
///
/// librist's `recovery_length_*` / `session_timeout` fields are `u32`
/// milliseconds, so a `Duration` longer than ~49.7 days (`u32::MAX` ms)
/// cannot be represented. A plain `as u32` cast truncates `as_millis()`
/// (a `u128`) and would wrap such a value to a small, wrong number. We clamp
/// to `u32::MAX` instead — these are buffer/timeout knobs where the largest
/// representable value is the safest fallback for an over-large request.
fn duration_millis_u32(d: std::time::Duration) -> u32 {
    d.as_millis().min(u32::MAX as u128) as u32
}

fn apply_encryption(
    pc: &mut rist_sys::rist_peer_config,
    key: &EncryptionKey,
) -> Result<(), RistError> {
    if !matches!(key.size_bits, 128 | 192 | 256) {
        return Err(RistError::InvalidConfig(format!(
            "encryption key_size must be 128/192/256, got {}",
            key.size_bits
        )));
    }
    pc.key_size = key.size_bits as i32;
    pc.key_rotation = key.rotation;
    write_c_string_field(&mut pc.secret, key.secret.expose(), "secret")?;
    Ok(())
}

/// Copy a Rust `&str` into a fixed-size `[c_char; N]` field, null-terminating.
fn write_c_string_field(
    dst: &mut [c_char],
    src: &str,
    field_name: &'static str,
) -> Result<(), RistError> {
    let bytes = src.as_bytes();
    if bytes.contains(&0) {
        return Err(RistError::InvalidConfig(format!(
            "{field_name} contains interior null byte"
        )));
    }
    if bytes.len() >= dst.len() {
        return Err(RistError::InvalidConfig(format!(
            "{field_name} exceeds {} bytes",
            dst.len() - 1
        )));
    }
    for d in dst.iter_mut() {
        *d = 0;
    }
    for (i, b) in bytes.iter().enumerate() {
        dst[i] = *b as c_char;
    }
    Ok(())
}

/// Test-only helpers for verifying close() idempotency / leak behaviour without
/// requiring a live network peer.
#[cfg(test)]
impl RistTransport {
    /// Returns true if the internal ctx pointer has been nulled (i.e. destroyed).
    pub(crate) fn ctx_is_null(&self) -> bool {
        self.ctx.is_null()
    }

    /// Force the alive flag to false, simulating what the fatal error path does
    /// (`rist_sender_data_write` returning a negative code other than `-2`).
    /// Does NOT touch ctx.
    pub(crate) fn force_dead_for_test(&self) {
        self.alive.store(false, Ordering::Release);
    }

    /// Strong references to the stats cell: 2 while librist holds the
    /// callback's leaked one, 1 once `close()` has reclaimed it.
    pub(crate) fn stats_refs_for_test(&self) -> usize {
        Arc::strong_count(&self.ctx.stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A queue that has room again after `full` refusals: the answer of the
    /// write, how often it was offered, and the pauses.
    fn end_write(
        end: &EndClock,
        cancel: &RistCancelHandle,
        full: usize,
    ) -> (Option<i32>, usize, Vec<Duration>) {
        let mut offers = 0;
        let pauses = std::cell::RefCell::new(Vec::new());
        let rc = write_in_an_end(
            end,
            cancel,
            |d| {
                pauses.borrow_mut().push(d);
                std::thread::sleep(d);
            },
            || {
                offers += 1;
                if offers > full { 0 } else { QUEUE_FULL }
            },
        );
        (rc, offers, pauses.into_inner())
    }

    #[test]
    fn a_rist_end_paces_its_retries() {
        let cancel = RistCancelHandle::new();
        let end = EndClock::new(EndClock::BUDGET);

        let (rc, offers, pauses) = end_write(&end, &cancel, 3);
        assert_eq!((rc, offers), (Some(0), 4), "sent once there is room");
        assert_eq!(pauses, [END_RETRY_PAUSE; 3]);

        let began = Instant::now();
        let (rc, offers, _) = end_write(&end, &cancel, usize::MAX);
        assert_eq!(rc, Some(QUEUE_FULL));
        assert!(began.elapsed() >= EndClock::IDLE, "{:?}", began.elapsed());
        assert!((2..=21).contains(&offers), "{offers} offers in one second");

        cancel.cancel();
        let (rc, offers, _) = end_write(&end, &cancel, usize::MAX);
        assert_eq!(
            (rc, offers),
            (Some(QUEUE_FULL), 1),
            "a cancel ends the wait"
        );
    }

    #[test]
    fn a_rist_end_out_of_time_offers_nothing() {
        let end = EndClock::new(Duration::ZERO);
        let (rc, offers, _) = end_write(&end, &RistCancelHandle::new(), 0);
        assert_eq!((rc, offers), (None, 0));

        let mut t = RistTransport::connect("rist://127.0.0.1:19020").expect("connect");
        assert!(t.begin_end(Some(Duration::ZERO)));
        for _ in 0..2 {
            let e = t.send_bytes(&[0x47; 188]).unwrap_err();
            assert!(matches!(e, TransportError::Backpressure { .. }), "{e:?}");
        }
        assert!(t.is_alive());
    }

    #[test]
    fn pkt_size_is_bounded_by_librists_write_limit() {
        assert_eq!(RistConfig::MAX_PKT_SIZE, 9968);
        for bad in ["0", "9969", "10K"] {
            let r = RistTransport::connect(&format!("rist://127.0.0.1:19016?pkt_size={bad}"));
            assert!(
                matches!(r, Err(RistError::InvalidConfig(ref m)) if m.contains("9968")),
                "{bad}"
            );
        }
        let mut t = RistTransport::connect("rist://127.0.0.1:19018?pkt_size=9968")
            .expect("9968 is in range");
        t.send_bytes(&vec![0x47u8; 9968])
            .expect("a full-budget send is accepted by librist");
        assert!(t.is_alive());
    }

    fn native_peer_config() -> *mut rist_sys::rist_peer_config {
        let url = std::ffi::CString::new("rist://127.0.0.1:9000").unwrap();
        let mut pc = std::ptr::null_mut();
        assert_eq!(
            unsafe { rist_sys::rist_parse_address2(url.as_ptr(), &mut pc) },
            0
        );
        pc
    }

    /// librist's `buffer=` sets both recovery bounds, so the window is fixed
    /// (with only the minimum set, librist starts at the midpoint).
    #[test]
    fn buffer_sets_both_recovery_bounds() {
        for ms in [200u64, 500, 1500] {
            let mut pc = native_peer_config();
            let cfg = RistConfig {
                buffer: std::time::Duration::from_millis(ms),
                ..RistConfig::default()
            };
            apply_peer_overrides(pc, &cfg).unwrap();
            let (min, max) = unsafe { ((*pc).recovery_length_min, (*pc).recovery_length_max) };
            unsafe { rist_sys::rist_peer_config_free2(&mut pc) };
            assert_eq!((min, max), (ms as u32, ms as u32));
        }
    }

    /// librist divides by the buffer, so a value that rounds to 0 ms is refused.
    #[test]
    fn zero_buffer_is_refused() {
        let mut pc = native_peer_config();
        let cfg = RistConfig {
            buffer: std::time::Duration::from_micros(500),
            ..RistConfig::default()
        };
        let r = apply_peer_overrides(pc, &cfg);
        unsafe { rist_sys::rist_peer_config_free2(&mut pc) };
        assert!(matches!(r, Err(RistError::InvalidConfig(_))));
    }

    /// Regression: after an error path sets alive=false WITHOUT destroying ctx,
    /// a subsequent close() (or Drop) MUST still destroy and null the ctx.
    ///
    /// A close() gated on `alive.swap(false) &&` would short-circuit when
    /// alive is already false, leaving ctx non-null (a leaked rist_ctx).
    #[test]
    fn close_destroys_ctx_even_when_already_dead() {
        // Attempt to construct a real sender. Port 0 on loopback is enough for
        // the context + peer setup path; actual data-path is never exercised.
        let mut t = RistTransport::connect("rist://127.0.0.1:19001")
            .expect("RistTransport::connect on a native-enabled build");
        assert!(
            !t.ctx_is_null(),
            "ctx should be non-null after construction"
        );

        // Simulate what happens when an error path fires: alive goes false, ctx
        // stays non-null.
        t.force_dead_for_test();
        assert!(!t.ctx_is_null(), "ctx still non-null after force_dead");
        assert!(!t.is_alive(), "alive is false after force_dead");

        // close() must destroy and null ctx even though alive is already false.
        t.close();
        assert!(
            t.ctx_is_null(),
            "ctx must be null after close() — rist_ctx was leaked"
        );
    }

    /// Double close must be a no-op (no double-free): calling close() twice is
    /// safe because the second call sees ctx==null and skips rist_destroy.
    #[test]
    fn double_close_is_safe() {
        let mut t = RistTransport::connect("rist://127.0.0.1:19002")
            .expect("RistTransport::connect on a native-enabled build");
        t.close();
        assert!(t.ctx_is_null());
        t.close(); // must not panic / double-free
    }

    /// Pins the [`RistCancelHandle`] doc claim that a `close()` AFTER a
    /// `cancel()` still runs `rist_destroy` exactly once and a second
    /// close stays a no-op. A cancel only latches a flag — it must not
    /// consume the context, and it must not make `close()` skip it.
    #[test]
    fn close_after_cancel_destroys_ctx_exactly_once() {
        let mut t = RistTransport::connect("rist://127.0.0.1:19006")
            .expect("RistTransport::connect on a native-enabled build");
        let h = t.cancel_handle();
        h.cancel();
        assert!(h.is_cancelled());
        assert!(!t.is_alive(), "a cancelled transport reports dead");
        assert!(
            !t.ctx_is_null(),
            "a cancel must NOT destroy the librist context"
        );
        t.close();
        assert!(
            t.ctx_is_null(),
            "close() after a cancel must still run rist_destroy"
        );
        t.close(); // must not panic / double-free
        assert!(t.ctx_is_null());
    }

    #[test]
    fn rejects_recv_bind_url() {
        // RistUrl with @ prefix means "receiver" — connect() should refuse.
        let r = RistTransport::connect("rist://@0.0.0.0:0");
        // Connect might fail earlier (port=0 / bind issues), so just check
        // the error contains "@ prefix" if it's InvalidConfig.
        match r {
            Err(RistError::InvalidConfig(msg)) => {
                assert!(msg.contains('@'), "expected '@' diagnostic, got: {msg}");
            }
            Err(_) => { /* other failure path also acceptable */ }
            Ok(_) => panic!("expected error for recv-bind URL"),
        }
    }

    #[test]
    fn rist_profile_to_c_maps_correctly() {
        assert_eq!(
            rist_profile_to_c(RistProfile::Simple),
            rist_sys::rist_profile_RIST_PROFILE_SIMPLE
        );
        assert_eq!(
            rist_profile_to_c(RistProfile::Main),
            rist_sys::rist_profile_RIST_PROFILE_MAIN
        );
    }

    #[test]
    fn duration_millis_u32_saturates_instead_of_wrapping() {
        use std::time::Duration;
        // Normal value: exact.
        assert_eq!(duration_millis_u32(Duration::from_millis(1500)), 1500);
        // Exactly u32::MAX ms: representable, no clamp.
        assert_eq!(
            duration_millis_u32(Duration::from_millis(u32::MAX as u64)),
            u32::MAX
        );
        // One past u32::MAX ms: a plain `as u32` cast would wrap to 0; we clamp.
        assert_eq!(
            duration_millis_u32(Duration::from_millis(u32::MAX as u64 + 1)),
            u32::MAX
        );
        // ~100 days (well past the ~49.7-day u32::MAX ceiling): clamps, not wraps.
        assert_eq!(
            duration_millis_u32(Duration::from_secs(100 * 24 * 60 * 60)),
            u32::MAX
        );
    }

    #[test]
    fn write_c_string_field_truncation_rejected() {
        let mut buf = [0 as c_char; 4];
        // 4 bytes of payload + need for null term = needs 5; rejected.
        let r = write_c_string_field(&mut buf, "abcd", "test");
        assert!(matches!(r, Err(RistError::InvalidConfig(_))));
    }

    #[test]
    fn write_c_string_field_null_byte_rejected() {
        let mut buf = [0 as c_char; 16];
        let r = write_c_string_field(&mut buf, "ab\0c", "test");
        assert!(matches!(r, Err(RistError::InvalidConfig(_))));
    }

    #[test]
    // `c_char` is `i8` on x86_64 (signed char) but `u8` on aarch64 (unsigned
    // char). The casts below are necessary on x86_64 to compare against `u8`
    // byte literals, but redundant on aarch64 — clippy::unnecessary_cast trips
    // on the aarch64 build of the same code. Tell clippy this is intentional.
    #[allow(clippy::unnecessary_cast)]
    fn write_c_string_field_writes_and_null_terminates() {
        let mut buf = [0xFF_u8 as c_char; 16];
        write_c_string_field(&mut buf, "hello", "test").unwrap();
        assert_eq!(buf[0] as u8, b'h');
        assert_eq!(buf[4] as u8, b'o');
        assert_eq!(buf[5], 0);
        // Verify the rest is zeroed (we explicitly zeroed before copy).
        assert_eq!(buf[15], 0);
    }

    /// librist refuses a zero-length block with `-1`. That is an
    /// INPUT error — the context is untouched — so it must surface as the
    /// `TooLarge`-class input error and leave the transport alive, not as a
    /// latched `Broken` that makes `ManagedTransport` tear the context down.
    #[test]
    fn empty_payload_is_an_input_error_not_a_broken_latch() {
        let mut t = RistTransport::connect("rist://127.0.0.1:19004")
            .expect("RistTransport::connect on a native-enabled build");
        let err = t
            .send_bytes(&[])
            .expect_err("empty payload must be refused");
        assert!(
            matches!(err, TransportError::TooLarge { len: 0, max } if max == t.max_payload()),
            "empty payload must be TooLarge {{ len: 0, max: pkt_size }}, got {err:?}"
        );
        assert!(
            t.is_alive(),
            "an input error must not latch the transport dead"
        );
        // The refusal consumed nothing: a real block is still accepted (UDP
        // send needs no peer to answer; librist returns the payload length).
        t.send_bytes(&[0x47u8; 188])
            .expect("send after the empty-payload refusal must succeed");
    }

    /// librist's `rist_sender_data_write` return-code namespace (rist.c:617-716
    /// and udp.c `rist_sender_enqueue`): `-2` = sender queue full, ONE packet
    /// dropped, context healthy; any other negative = fatal; `>= 0` = the
    /// payload length that was enqueued. `-2` cannot be forced from a test
    /// (524,288-entry queue drained by the protocol thread regardless of a
    /// peer), so the mapping is pinned here and guarded live in
    /// tests/net_loopback.rs `send_burst_without_receiver_never_latches_broken`.
    #[test]
    fn classify_write_rc_maps_librist_namespace() {
        assert_eq!(classify_write_rc(-2), WriteOutcome::QueueFull);
        assert_eq!(classify_write_rc(-1), WriteOutcome::Fatal(-1));
        assert_eq!(classify_write_rc(-3), WriteOutcome::Fatal(-3));
        assert_eq!(classify_write_rc(0), WriteOutcome::Sent);
        assert_eq!(classify_write_rc(1316), WriteOutcome::Sent);
    }

    /// The bandwidth alias conflict at the config layer: the builder / RistConfig expose both
    /// knobs, so a programmatic conflict must be refused before librist sees
    /// a last-writer-wins value.
    #[test]
    fn apply_peer_overrides_rejects_conflicting_bandwidth_and_recovery_maxbitrate() {
        let mut pc: rist_sys::rist_peer_config = unsafe { std::mem::zeroed() };
        let cfg = RistConfig {
            bandwidth_kbps: Some(1000),
            recovery_maxbitrate_kbps: Some(5000),
            ..RistConfig::default()
        };
        match apply_peer_overrides(&mut pc, &cfg) {
            Err(RistError::InvalidConfig(msg)) => {
                assert!(msg.contains("bandwidth_kbps=1000"), "got: {msg}");
                assert!(msg.contains("recovery_maxbitrate_kbps=5000"), "got: {msg}");
            }
            other => panic!("expected InvalidConfig, got {other:?}"),
        }
    }

    /// The alias on its own and the canonical knob on its own both land in
    /// `recovery_maxbitrate`; equal values are fine.
    #[test]
    fn apply_peer_overrides_bandwidth_is_an_alias_of_recovery_maxbitrate() {
        let mut pc: rist_sys::rist_peer_config = unsafe { std::mem::zeroed() };
        let cfg = RistConfig {
            bandwidth_kbps: Some(1000),
            ..RistConfig::default()
        };
        apply_peer_overrides(&mut pc, &cfg).unwrap();
        assert_eq!(pc.recovery_maxbitrate, 1000);

        let mut pc: rist_sys::rist_peer_config = unsafe { std::mem::zeroed() };
        let cfg = RistConfig {
            recovery_maxbitrate_kbps: Some(5000),
            ..RistConfig::default()
        };
        apply_peer_overrides(&mut pc, &cfg).unwrap();
        assert_eq!(pc.recovery_maxbitrate, 5000);

        let mut pc: rist_sys::rist_peer_config = unsafe { std::mem::zeroed() };
        let cfg = RistConfig {
            bandwidth_kbps: Some(4000),
            recovery_maxbitrate_kbps: Some(4000),
            ..RistConfig::default()
        };
        apply_peer_overrides(&mut pc, &cfg).unwrap();
        assert_eq!(pc.recovery_maxbitrate, 4000);
    }

    /// `close()` reclaims the stats reference handed to librist exactly once;
    /// a second close and the drop leave it alone.
    #[test]
    fn close_reclaims_the_stats_reference_exactly_once() {
        let mut t = RistTransport::connect("rist://127.0.0.1:19007")
            .expect("RistTransport::connect on a native-enabled build");
        assert_eq!(t.stats_refs_for_test(), 2);
        t.close();
        assert_eq!(t.stats_refs_for_test(), 1);
        t.close();
        assert_eq!(t.stats_refs_for_test(), 1);
    }
}
