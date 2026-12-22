//! `recv` subcommand: build a live transport from a URL, drive a
//! [`DemuxReceiver`] over it until either the stream ends or a
//! wall-clock deadline passes, and check the result against a
//! [`Profile`]'s invariants — the live-capture counterpart to
//! `verify::verify_file`'s offline-file check.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tst_core::mpegts::demux::DemuxEvent;
use tst_core::transport::{BrokenCause, RecvTransport, TransportError};
use tst_pipeline::{
    DemuxReceiver, ManagedDemuxReceiver, ManagedDemuxReceiverConfig, ManagedRecvTransport,
    ReconnectPolicy, ShellError, ShellErrorKind,
};

use crate::cli::write_json;
use crate::corrupt;
use crate::oracles;
use crate::profiles::{self, Profile};
use crate::report_types::VerifyReport;
use crate::transport::{self, Teeing};
use crate::verify::{self, KlvExpect, KlvPlacementExpect, Tally, VerifyMode, WireLayout};
use tst_test_helpers::rawts::WireSummary;

/// How long to wait for the FIRST demuxed event before giving up
/// entirely — the sender never connected or never sent anything at all
/// (a genuinely broken run, not a slow-starting one). Generous on
/// purpose: connection setup time varies across schemes (e.g. a
/// retry-on-connect SRT caller, see `tests/net_loopback.rs`, can take a
/// few seconds even in the well-behaved case).
const NO_DATA_TIMEOUT: Duration = Duration::from_secs(15);

/// Once data has started arriving, how much longer than the profile's
/// `seconds` window to keep listening before closing — covers sender
/// startup jitter and in-flight packets near the end of the window.
const POST_START_GRACE: Duration = Duration::from_secs(2);

/// How far past `seconds` a `tcp://` recv's watcher lets the run go before
/// cancelling a parked accept or read: the no-data allowance plus the
/// post-start grace. When the accept returns at once, it never fires before
/// the receive loop's own latest deadline (a first event at the very end of
/// the allowance); the watcher starts before the accept, so a slow accept
/// moves the loop's deadline later and the watcher does not follow it.
const TCP_NO_DATA_SLACK: Duration = NO_DATA_TIMEOUT.saturating_add(POST_START_GRACE);

/// A thread that fires a [`transport::Watch`] once `budget` has passed,
/// unless [`Self::stop`] is called first.
struct DeadlineWatcher {
    watch: transport::Watch,
    budget: Duration,
    stop: std::sync::mpsc::Sender<()>,
    thread: thread::JoinHandle<()>,
}

impl DeadlineWatcher {
    fn spawn(budget: Duration) -> Self {
        let watch = transport::Watch::default();
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let w = watch.clone();
        let thread = thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(budget) {
                w.fire();
            }
        });
        Self {
            watch,
            budget,
            stop,
            thread,
        }
    }

    /// End the watch; returns whether it fired.
    fn stop(self) -> bool {
        drop(self.stop);
        let _ = self.thread.join();
        self.watch.fired()
    }
}

/// What a `tcp://?listen=1` recv receives from when its deadline cancelled
/// the accept: a transport that has already ended, so the capture is judged
/// as the empty one it is.
struct NoPeer;

impl RecvTransport for NoPeer {
    fn recv_bytes(&mut self, _buf: &mut [u8]) -> Result<usize, TransportError> {
        Err(TransportError::Closed)
    }

    fn max_payload(&self) -> usize {
        7 * 188
    }

    fn is_alive(&self) -> bool {
        false
    }
}

/// Factory closure type `run_managed` hands to `ManagedRecvTransport`
/// — named so the type isn't repeated inline (clippy's
/// `type_complexity` lint).
type ManagedRecvFactory =
    Box<dyn FnMut() -> Result<Teeing<Box<dyn RecvTransport>>, TransportError> + Send>;

/// The managed transport `run_managed` receives through — every
/// connection it builds teed into one shared tap.
type TeedManagedRecv = ManagedRecvTransport<Teeing<Box<dyn RecvTransport>>>;

/// Split `tee_tally`'s wire result into a usable [`WireSummary`]
/// (falling back to an empty default) and an optional trailing-bytes
/// error string, shared by [`recv_over_transport`] and [`run_managed`]
/// so callers can still run the wire-level oracles against whatever
/// packets DID parse cleanly while still surfacing a truncated final
/// packet as an explicit `rawts_trailing_bytes` failure rather than
/// losing it silently.
fn wire_and_trailing_bytes_error(
    wire_result: Result<WireSummary, String>,
) -> (WireSummary, Option<String>) {
    match wire_result {
        Ok(w) => (w, None),
        Err(e) => (WireSummary::default(), Some(e)),
    }
}

/// Open `path`'s corruption log, attach it to `tally` as the judge of
/// this capture, and put the tee's raw reader into sync-recovery mode —
/// shared by both receive loops, and called BEFORE either reads its
/// first byte. Returns the tail for the loop to keep polling.
///
/// **The log may not exist yet.** The SENDER creates it, and a receiver
/// that must be running first (so that it does not miss the start of the
/// stream — see `run`'s doc comment) will therefore reach this before
/// there is anything to open. So it retries until the file exists AND
/// carries a complete header line, bounded by the same
/// [`NO_DATA_TIMEOUT`] budget the receive loop gives the stream itself,
/// and reports the last failure if the budget runs out.
///
/// Resync mode is the load-bearing half of the attach: a capture whose
/// sender deliberately truncated packets WILL fall out of 188-byte
/// alignment, and without it the reader latches that as a
/// `rawts_sync_loss` failure — a verdict that only restates the premise.
/// In resync mode each recovery is recorded instead, and fed to the
/// attribution as evidence that the receiver noticed
/// (`corrupt::Signal::Resync`).
fn attach_corruption_log(
    tally: &mut Tally,
    tap: &Arc<Mutex<transport::TeeState>>,
    path: &Path,
    strict: bool,
) -> Result<corrupt::LogTail, String> {
    let deadline = Instant::now() + NO_DATA_TIMEOUT;
    let mut tail = loop {
        match corrupt::LogTail::open(path) {
            Ok(t) => break t,
            Err(e) if Instant::now() >= deadline => {
                return Err(format!(
                    "waited {NO_DATA_TIMEOUT:?} for the sender to write {}: {e}",
                    path.display()
                ));
            }
            Err(_) => thread::sleep(Duration::from_millis(200)),
        }
    };
    let skipped = tail.skip_history(corrupt::REATTACH_HISTORY)?;
    if skipped > 0 {
        eprintln!(
            "recv: corruption log already held {skipped} older injection(s) at attach — \
             skipped as history this receiver never listened for (kept the newest {})",
            corrupt::REATTACH_HISTORY
        );
    }
    let injections = tail.poll()?;
    // The tier is fixed here rather than at `Tally::finish`: a lossy
    // capture's excusal has to be applied as each event arrives (see
    // `corrupt::Attribution::lossy`). It must agree with the
    // `VerifyMode` this loop finishes in, which `Tally::finish` asserts.
    tally.attach_attribution(if strict {
        corrupt::Attribution::strict(injections, tail.header())
    } else {
        corrupt::Attribution::lossy(injections, tail.header())
    });
    tally.note_history_skipped(skipped);
    transport::tee_set_resync_mode(tap, true);
    Ok(tail)
}

/// Fold any injections the sender has logged since the last look into
/// `tally`'s attribution.
///
/// **Called before stamping EVERY event, not on a timer.** A periodic
/// poll looks cheaper and is wrong: the tap writes and flushes an
/// injection's log line BEFORE the corrupted bytes it describes leave the
/// sender (`corrupt::Corrupter`'s `transform` logs, then `emit` sends),
/// so a poll taken at the moment an event surfaces is guaranteed to see
/// the line that explains it, while a poll up to a second stale is not.
/// Measured, not theorised: a one-second interval made the positive
/// round-trip test fail roughly one run in five, the injection arriving
/// after the event it explained had already been judged unexplained.
/// The cost is one `read` per demux event — at soak rates a few dozen a
/// second, almost always returning zero bytes.
///
/// A log-read failure is surfaced, not swallowed: the log IS the
/// evidence, and a judgement made against half of it would be a quieter
/// kind of wrong than an error.
fn poll_corruption_log(
    tally: &mut Tally,
    tail: Option<&mut corrupt::LogTail>,
) -> Result<(), String> {
    let Some(tail) = tail else { return Ok(()) };
    tally.append_injections(tail.poll()?);
    Ok(())
}

/// Fold everything the tee's raw reader has learned since the last call
/// into `tally`'s attribution, and return the receive-side packet
/// coordinate to stamp the event that is about to be fed.
///
/// PCR bases first (they are what resolve a logged coordinate to a
/// receiver position at all), then any new sync recoveries, then the two
/// per-PES findings, prefix mismatches and leads below their level
/// (judged against the windows those two positioned).
/// All four are DRAINED, so each event reaches the attribution exactly once and the
/// reader never accumulates a history; `std::mem::take` on an empty
/// `Vec` does not allocate, so polling per event is as cheap as the
/// count poll this replaced.
fn drain_wire_evidence(tally: &mut Tally, tap: &Arc<Mutex<transport::TeeState>>) -> u64 {
    let coord = transport::tee_coord(tap);
    tally.note_pcrs(&transport::tee_drain_pcrs(tap));
    tally.note_resyncs(&transport::tee_take_resyncs(tap));
    tally.note_pes_findings(
        &transport::tee_take_prefix_mismatches(tap),
        &transport::tee_take_lead_events(tap),
    );
    coord.packets
}

/// Set the `pcr_lead` oracle's levels for `expect` on the tap's raw reader
/// before the first byte reaches it, so the reader reports every PES start
/// below one with its position (see `oracles::lead_watch`).
fn watch_leads(tap: &Arc<Mutex<transport::TeeState>>, expect: &Profile, layout: WireLayout) {
    if let Some(watch) = oracles::lead_watch(&profiles::invariants(expect), layout) {
        transport::tee_watch_leads(tap, watch);
    }
}

/// Final sweep of the same evidence once the receive loop has ended,
/// including the one recovery the reader's own list never holds (a
/// trailing partial packet — `rawts::Reader::trailing_resync`). Must run
/// before `transport::tee_tally`, which consumes the reader.
fn drain_final_wire_evidence(tally: &mut Tally, tap: &Arc<Mutex<transport::TeeState>>) {
    drain_wire_evidence(tally, tap);
    if let Some(t) = transport::tee_trailing_resync(tap) {
        tally.note_trailing_resync(&t);
    }
}

/// Build `run_managed`'s managed transport around `initial_raw`, with a
/// factory that redials through `dial` — every connection teed into ONE
/// shared tap, returned beside the transport.
///
/// The factory rebuilds a fresh raw transport on every reconnect but
/// must tee into the SAME shared tap — a factory that called
/// `Teeing::new` instead would silently start a fresh, empty byte tally
/// on every reconnect, discarding everything counted before the most
/// recent rebuild. See `Teeing::with_tap`'s own doc comment.
pub(crate) fn managed_teed_transport(
    initial_raw: Box<dyn RecvTransport>,
    mut dial: impl FnMut() -> Result<Box<dyn RecvTransport>, String> + Send + 'static,
    policy: ReconnectPolicy,
) -> Result<(TeedManagedRecv, Arc<Mutex<transport::TeeState>>), String> {
    let (initial_teed, tap) = Teeing::new(initial_raw);
    let tap_for_factory = Arc::clone(&tap);
    let factory: ManagedRecvFactory = Box::new(move || {
        let raw = dial().map_err(|e| TransportError::Broken {
            msg: e,
            errno_code: None,
            cause: BrokenCause::Unspecified,
        })?;
        // A successfully-dialed replacement transport starts delivering
        // bytes at a fresh packet boundary of its own — any partial
        // packet still sitting in the shared tap's raw-TS reader (from
        // the connection that just broke) can never be validly
        // completed by it, and a sync-loss error latched from that same
        // dead connection shouldn't follow the new one either. See
        // `transport::tee_resync`'s own doc comment.
        transport::tee_resync(&tap_for_factory);
        Ok(Teeing::with_tap(raw, Arc::clone(&tap_for_factory)))
    });
    let managed =
        ManagedRecvTransport::new(initial_teed, factory, policy).map_err(|e| e.to_string())?;
    transport::tee_watch_reconnects(&tap, managed.reconnects_handle());
    Ok((managed, tap))
}

/// The receive-side coordinate to stamp `ev` with: folds the tee's new
/// wire evidence into `tally` first (see [`drain_wire_evidence`]).
///
/// A reconnect marker belongs where the discarded chunk began, not after
/// it: the tee fed that chunk to the raw reader before the demuxer reset
/// and yielded the marker (see [`transport::tee_take_chunk_start`]).
pub(crate) fn event_ordinal(
    tally: &mut Tally,
    tap: &Arc<Mutex<transport::TeeState>>,
    ev: &DemuxEvent,
) -> u64 {
    let at = drain_wire_evidence(tally, tap);
    if matches!(ev, DemuxEvent::ReconnectDiscontinuity) {
        transport::tee_take_chunk_start(tap).unwrap_or(at)
    } else {
        at
    }
}

/// Build a transport from `url`, receive `seconds` of `expect`'s
/// traffic from it, and check the result against `expect`'s
/// invariants. Writes the same [`VerifyReport`] as JSON to `json_out`
/// (or stdout for `"-"`) when given.
///
/// `url` takes every scheme `transport::make_recv` dispatches, including
/// the harness-only `rtsp-publish://host:port/mount`: `recv` then runs an
/// RTSP server with one publish mount and judges whatever an external
/// publisher RECORDs into it. A publisher that ends leaves the mount open
/// and silent, so the capture still ends on this loop's own deadline, and
/// a later publisher's bytes join the same capture. The report then
/// carries the mount's own counters in `publish_mount` (publishers ended,
/// packets, drops), snapshotted before the server shut down.
///
/// `no_klv_digest` skips the per-record digest accumulation
/// `CellMetrics::klv_set_sha256` needs — that field comes back `None`
/// instead. See its own doc comment for why a multi-day soak run needs
/// this.
///
/// `strict` selects `verify::VerifyMode::Strict` (a `Discontinuity` event
/// fails the check) over the default `Lossy` (a `Discontinuity` is only
/// counted) — see `VerifyMode`'s own doc comment. Either way a
/// `NonConformant` event always fails.
///
/// `corruption_log` names the JSONL log a `send --corrupt` peer is
/// writing, turning the capture into a judgement OF that corruption —
/// see `attach_corruption_log` (private) and `crate::corrupt`'s module
/// doc. The
/// file need not exist yet; the log is read incrementally for the whole
/// capture, so injections the sender records while this receive loop is
/// already running are judged too.
///
/// **Start the receiver FIRST.** A receiver that joins a stream already
/// in progress may misjudge injections the sender logged before the
/// stream's first PCR: those coordinates carry no PCR anchor and mean
/// "this many packets from the START of the stream", which is a position
/// a late joiner never saw and cannot compute. Injections appended after
/// this receiver has seen its own first PCR are stranded rather than
/// guessed at (`corrupt::Attribution::append`), so they are counted
/// `unresolved` and never judged — but ones already in the log when it
/// opened are taken at face value. `soak.sh` starts `recv` before `send`
/// for exactly this reason.
///
/// `klv` says which KLV record set the sender generated — see
/// [`crate::verify::KlvExpect`]. `KlvExpect::compact()` (the default)
/// leaves the rich decode oracles off.
///
/// `layout` says whose multiplex layout the capture is held to — see
/// [`WireLayout`]. `WireLayout::Remuxed` is for a capture that crossed a
/// re-muxer (the `rtsp-publish://` mount's elementary-stream path) and
/// skips only the oracles keyed on the generator's PIDs, naming them in
/// `VerifyReport::skipped_oracles`.
#[allow(clippy::too_many_arguments)]
pub fn run(
    url: &str,
    expect: &Profile,
    seconds: f64,
    json_out: Option<&str>,
    no_klv_digest: bool,
    strict: bool,
    klv: KlvExpect,
    corruption_log: Option<&Path>,
    layout: WireLayout,
    placement: Option<KlvPlacementExpect>,
) -> Result<VerifyReport, String> {
    let (transport, publish_mount, watcher) = if transport::is_tcp(url)? {
        // A TCP accept and a TCP read both park until something arrives, so
        // the receive loop's own deadline check never runs against a peer
        // that never connects or never sends; a watcher thread cancels them.
        let watcher = DeadlineWatcher::spawn(Duration::from_secs_f64(seconds) + TCP_NO_DATA_SLACK);
        let transport: Box<dyn RecvTransport> =
            match transport::tcp_transport_with(url, &watcher.watch) {
                Ok(t) => Box::new(t),
                Err(_) if watcher.watch.fired() => Box::new(NoPeer),
                Err(e) => return Err(e),
            };
        (transport, None, Some(watcher))
    } else {
        let (transport, probe) = transport::make_recv_probed(url)?;
        (transport, probe, None)
    };
    let mut report = recv_over_transport_with_layout(
        transport,
        expect,
        seconds,
        no_klv_digest,
        strict,
        klv,
        corruption_log,
        layout,
        placement,
    )?;
    if let Some(watcher) = watcher {
        let budget = watcher.budget;
        if watcher.stop() && report.metrics.bytes == 0 {
            let msg = format!(
                "no data before the deadline ({:.1} s)",
                budget.as_secs_f64()
            );
            eprintln!("recv: {msg}");
            report.failures.push(msg);
            report.pass = false;
        }
    }
    // The transport is gone by now, so its listener has filled the probe.
    report.publish_mount =
        publish_mount.and_then(|p| p.lock().unwrap_or_else(|e| e.into_inner()).take());
    if let Some(target) = json_out {
        write_json(target, &report)?;
    }
    Ok(report)
}

/// Core of [`run`], split out so a caller that already holds a
/// constructed transport (e.g. this crate's `tests/net_loopback.rs`, which
/// binds/listens on its own thread before spawning a sender so the two
/// sides can't race without a fixed sleep) can drive the same receive
/// loop without going through `--url` parsing twice.
///
/// Drives `rx.recv_event()` in a loop, folding every [`tst_core::
/// mpegts::demux::DemuxEvent`] into a [`Tally`], until one of:
/// - the transport reports a clean/broken end (`Ok(None)`, or an error
///   whose kind is `Closed`/`EndOfStream`/`TransportBroken` — this
///   crate runs bounded test cells, so any of these three just means
///   "the capture is over," not a process-level failure; genuine
///   problems fold into the resulting `VerifyReport.pass` instead, the
///   same way `verify::verify_file` never distinguishes "no data" from
///   an IO error),
/// - or a wall-clock deadline passes, in which case `rx.close()` is
///   called (same-thread close-then-recv — every transport this crate
///   builds maps that to a `Closed`/`EndOfStream` on the very next
///   call, see `transport.rs`'s per-scheme docs) and the loop drains to
///   `Ok(None)`.
///
/// The deadline starts at `NO_DATA_TIMEOUT` (waiting for the stream
/// to start) and is re-anchored to `seconds + POST_START_GRACE`
/// once the first event arrives, so a slow connection setup doesn't eat
/// into the profile's own capture window.
#[allow(clippy::too_many_arguments)]
pub fn recv_over_transport(
    transport: Box<dyn RecvTransport>,
    expect: &Profile,
    seconds: f64,
    no_klv_digest: bool,
    strict: bool,
    klv: KlvExpect,
    corruption_log: Option<&Path>,
) -> Result<VerifyReport, String> {
    recv_over_transport_with_layout(
        transport,
        expect,
        seconds,
        no_klv_digest,
        strict,
        klv,
        corruption_log,
        WireLayout::Generator,
        None,
    )
}

/// [`recv_over_transport`], judged against `layout` — see [`run`].
#[allow(clippy::too_many_arguments)]
pub fn recv_over_transport_with_layout(
    transport: Box<dyn RecvTransport>,
    expect: &Profile,
    seconds: f64,
    no_klv_digest: bool,
    strict: bool,
    klv: KlvExpect,
    corruption_log: Option<&Path>,
    layout: WireLayout,
    placement: Option<KlvPlacementExpect>,
) -> Result<VerifyReport, String> {
    let (teeing, tap) = Teeing::new(transport);
    watch_leads(&tap, expect, layout);
    // Built per-profile, not `DemuxReceiver::new` — see
    // `profiles::demuxer_config`'s doc comment for why a default-config
    // demuxer silently mis-tallies `av1-klv-a`.
    let mut rx = DemuxReceiver::with_demux_options(teeing, profiles::demuxer_config(expect));

    let mut streaming = false;
    let mut closed = false;
    let mut tally = Tally::new();
    tally.set_klv_expect(klv);
    tally.set_wire_layout(layout);
    if let Some(expect) = placement {
        tally.set_klv_placement(expect);
    }
    if no_klv_digest {
        tally.disable_klv_digest_tracking();
    }
    let mut tail = match corruption_log {
        Some(path) => Some(attach_corruption_log(&mut tally, &tap, path, strict)?),
        None => None,
    };
    let mut deadline = Instant::now() + NO_DATA_TIMEOUT;
    let start = Instant::now();
    let mut events_seen: u64 = 0;
    let mut last_media: Option<Instant> = None;
    let mut last_heartbeat = Instant::now();

    loop {
        if !closed && Instant::now() >= deadline {
            rx.close();
            closed = true;
        }
        // Progress heartbeat → stderr → the soak's per-process log
        // file. See `crate::HEARTBEAT_INTERVAL`'s doc comment. Runs
        // even while idle (the transport's bounded recv returns
        // Backpressure every ~200ms), so a silent stream still beats —
        // "receiving nothing" and "process wedged" look different in
        // the log.
        if last_heartbeat.elapsed() >= crate::HEARTBEAT_INTERVAL {
            last_heartbeat = Instant::now();
            eprintln!(
                "recv: heartbeat elapsed_s={} events={events_seen} wire_bytes={} disc={} nc={}",
                start.elapsed().as_secs(),
                transport::tee_bytes_so_far(&tap),
                tally.discontinuities(),
                tally.nonconformant(),
            );
        }
        match rx.recv_event() {
            Ok(Some(ev)) => {
                if !streaming {
                    streaming = true;
                    deadline = Instant::now() + Duration::from_secs_f64(seconds) + POST_START_GRACE;
                }
                events_seen += 1;
                // Media before the deadline, as `run_managed` stamps it.
                if matches!(ev, DemuxEvent::Sample { .. } | DemuxEvent::Metadata { .. })
                    && let Some(t) = media_stamp(Instant::now(), deadline)
                {
                    last_media = Some(t);
                }
                // New injections BEFORE this event is stamped — and
                // before `drain_wire_evidence` notes a PCR, so one logged
                // with no PCR anchor is still placeable (see
                // `corrupt::Attribution::append`).
                poll_corruption_log(&mut tally, tail.as_mut())?;
                let at = event_ordinal(&mut tally, &tap, &ev);
                tally.feed_at(&ev, at);
            }
            Ok(None) => break,
            Err(e) => match e.kind() {
                ShellErrorKind::Backpressure => continue,
                ShellErrorKind::Closed
                | ShellErrorKind::EndOfStream
                | ShellErrorKind::TransportBroken => break,
                other => return Err(format!("recv_event: {e} (kind {other:?})")),
            },
        }
    }
    // Everything the sender logged after the last poll, then whatever the
    // reader learned after the last event it stamped — the tail of a
    // capture is exactly where a final injection and a final recovery live.
    poll_corruption_log(&mut tally, tail.as_mut())?;
    drain_final_wire_evidence(&mut tally, &tap);
    // Explicit drop before reading the tee tally back — `tee_tally`
    // requires the `Teeing` (owned by `rx`'s inner transport state) to
    // have no other owner.
    drop(rx);

    // Read the tap BEFORE `finish` — its `wire` (the tee's own
    // `rawts::Reader`, fed every byte `recv_bytes` returned) is what
    // `finish` checks the wire-level oracles against; a captured stream
    // that fell out of 188-byte packet alignment surfaces here as
    // `reader_error`, added below as an explicit failure rather than
    // silently dropped. A trailing partial packet at the very end of the
    // capture (`wire_result` an `Err`) is handled the same way.
    let (bytes, stream_sha256, wire_result, reader_error) = transport::tee_tally(tap);
    let (wire, trailing_bytes_error) = wire_and_trailing_bytes_error(wire_result);

    let mode = if strict {
        VerifyMode::Strict
    } else {
        VerifyMode::Lossy
    };
    let mut report = tally.finish(expect, seconds, verify::NOMINAL_COUNT_SLACK, mode, &wire);
    // `Tally`'s own bytes/stream_sha256 fields were never fed (we never
    // called `note_bytes` on it) — the `Teeing` tap captured the exact
    // bytes at the transport boundary instead, which is the
    // byte-transparent ground truth this crate wants (independent of
    // the demuxer's internal packet-alignment chunking). Overwrite the
    // two fields `finish` computed from the unfed (empty) hasher with
    // the real tally.
    report.metrics.bytes = bytes;
    report.metrics.stream_sha256 = stream_sha256;
    report.media_tail_s = media_tail_s(deadline, last_media);
    // Which profile this capture was judged against, for `report soak`'s
    // `profile_declared_<leg>` check — see `VerifyReport::profile`.
    report.profile = Some(expect.name.to_string());
    if let Some(e) = reader_error {
        report.failures.push(format!("rawts_sync_loss: {e}"));
        report.pass = false;
    }
    if let Some(e) = trailing_bytes_error {
        report.failures.push(format!("rawts_trailing_bytes: {e}"));
        report.pass = false;
    }
    Ok(report)
}

/// Like [`run`], but drives the capture through a
/// [`ManagedDemuxReceiver`] wrapping a [`ManagedRecvTransport`] instead
/// of a plain [`DemuxReceiver`] — the underlying transport rebuilds
/// (re-binds + re-accepts, for a listener-mode SRT URL; reconnects, for
/// a caller-mode URL) whenever it breaks, instead of ending the
/// capture there.
///
/// `soak.sh`'s SRT leg needs this: `transport::srt_socket`'s listener-
/// mode path binds, accepts exactly ONE connection, and drops the
/// `Listener` (see that function's own doc comment) — once that single
/// accepted socket dies, which every scheduled outage window
/// guarantees via libsrt's own peer-idle timeout, a plain (unmanaged)
/// recv has no way to accept a second connection and the capture ends
/// there permanently, while the managed SEND side keeps retrying
/// forever against a recv that will never accept again — the
/// combination wedges a multi-day soak permanently at its first outage
/// window (`soak.sh`'s own `wait` on both sides never returns).
/// Calling `transport::make_recv(url)` again inside the factory is
/// sufficient to recover: for a listener-mode SRT URL it binds a fresh
/// `Listener` on the same now-freed port and accepts a new connection
/// from whichever peer re-dials it (the managed sender, once the
/// outage clears); for a caller-mode URL it just reconnects.
///
/// Uses `max_attempts: None` (retry forever) for the identical reason
/// `send::run_managed` does — see that function's doc comment. A
/// bounded budget here risks the SAME failure mode this function
/// exists to fix, just moved from "zero attempts" to "some attempts
/// that might not be enough."
///
/// **A `--managed` recv treats ANY transport break as reconnectable —
/// including the SEND side's own ordinary, successful end-of-capture
/// close.** `ManagedRecvTransport::recv_bytes` cannot tell "the peer's
/// connection just broke, still worth reconnecting" apart from "the
/// peer finished normally and is never coming back" (the underlying
/// transport reports the same `Closed`/`Broken` either way) — with
/// `max_attempts: None` it will therefore try to reconnect FOREVER
/// after a perfectly normal capture too, not just after a scheduled
/// outage. Confirmed by hand while developing this function: without
/// the watcher thread below, a managed recv against a sender that had
/// already finished and exited cleanly never returned at all. The
/// wall-clock deadline (same `seconds + POST_START_GRACE` budget the
/// plain, unmanaged path already uses) is what actually ends the
/// capture — not a peer-initiated signal.
///
/// **Why a background thread, not the same single-threaded deadline
/// poll `recv_over_transport` uses.** That poll only gets a chance to
/// run BETWEEN calls to `rx.recv_event()` — fine for a plain transport,
/// whose `recv_bytes` returns every ~200ms regardless of outcome
/// (`transport.rs`'s per-scheme recv timeouts). `ManagedRecvTransport::
/// recv_bytes`'s reconnect loop, by contrast, does NOT return to its
/// caller between failed attempts — with an unbounded policy, a single
/// `recv_event()` call can block indefinitely, and a same-thread
/// deadline check sitting outside that call never gets to run. The
/// cross-thread `cancel_handle` both `ManagedRecvTransport` and
/// `ManagedDemuxReceiver` expose exists exactly for this: the reconnect
/// loop checks its cancelled flag at the top of every retry iteration,
/// so a `.cancel()` call from another thread eventually unblocks it
/// even mid-loop (bounded by one backoff sleep, capped at 10s by
/// `ReconnectPolicy::default`, plus one in-flight factory call, e.g. up
/// to `transport::SRT_ACCEPT_TIMEOUT` — NOT instant, but bounded,
/// unlike waiting for the loop to return control on its own).
///
/// `VerifyReport::reconnects` comes back `Some(n)`,
/// `ManagedDemuxReceiver::reconnects_count()`'s value at the end of the
/// capture — see that field's own doc comment (`report_types.rs`) for
/// exactly what it does and doesn't count.
#[allow(clippy::too_many_arguments)]
pub fn run_managed(
    url: &str,
    expect: &Profile,
    seconds: f64,
    json_out: Option<&str>,
    no_klv_digest: bool,
    strict: bool,
    klv: KlvExpect,
    corruption_log: Option<&Path>,
    placement: Option<KlvPlacementExpect>,
) -> Result<VerifyReport, String> {
    run_managed_with(
        transport::make_recv(url)?,
        url,
        expect,
        seconds,
        json_out,
        no_klv_digest,
        strict,
        klv,
        corruption_log,
        placement,
        &Arc::default(),
    )
}

/// What a caller in the same process shares with a running
/// [`run_managed_with`].
#[derive(Debug, Default)]
pub struct CaptureControl {
    /// Set by the caller: end the capture now, before its deadline.
    pub stop: AtomicBool,
    /// `reconnects_count` as of the last event delivered, so a count above
    /// zero means the rebuilt connection has carried bytes, not only that
    /// it was accepted.
    pub reconnects: AtomicU64,
}

/// [`run_managed`] with a [`CaptureControl`] shared with the caller;
/// `seconds` is then the most the capture lasts. `first` is the connection
/// the capture starts on; every later one is made from `url`.
#[allow(clippy::too_many_arguments)]
pub fn run_managed_with(
    first: Box<dyn RecvTransport>,
    url: &str,
    expect: &Profile,
    seconds: f64,
    json_out: Option<&str>,
    no_klv_digest: bool,
    strict: bool,
    klv: KlvExpect,
    corruption_log: Option<&Path>,
    placement: Option<KlvPlacementExpect>,
    control: &Arc<CaptureControl>,
) -> Result<VerifyReport, String> {
    let dial_url = url.to_string();
    let policy = ReconnectPolicy::default().with_max_attempts(None);
    let (managed, tap) =
        managed_teed_transport(first, move || transport::make_recv(&dial_url), policy)?;
    // A managed capture is always judged in the generator's layout (the
    // `Tally` default): `--remuxed` has no managed form.
    watch_leads(&tap, expect, WireLayout::Generator);
    // Built per-profile, not `ManagedDemuxReceiver::new` — see
    // `profiles::demuxer_config`'s doc comment.
    let mut rx = ManagedDemuxReceiver::with_demux_options(
        managed,
        profiles::demuxer_config(expect),
        ManagedDemuxReceiverConfig::default(),
    );

    let mut streaming = false;
    let mut tally = Tally::new();
    tally.set_klv_expect(klv);
    if let Some(expect) = placement {
        tally.set_klv_placement(expect);
    }
    if no_klv_digest {
        tally.disable_klv_digest_tracking();
    }
    // Before the first byte — and it survives every reconnect: the
    // factory's `tee_resync` clears the in-flight carry and the last PCR
    // the lead is measured against, never the reader's recovery mode, its
    // recovery list or its packet count (see `rawts::Reader::resync`), so
    // coordinates stay continuous across an outage. A reconnect itself is
    // deliberately NOT recorded as a recovery: the sender's corruption is
    // not what broke the link.
    let mut tail = match corruption_log {
        Some(path) => Some(attach_corruption_log(&mut tally, &tap, path, strict)?),
        None => None,
    };
    // Armed only now, AFTER the corruption log is attached: the attach's own
    // file-appears budget and the stream's no-data budget used to run
    // concurrently, so a long reattach (a restarted leg reading a large log)
    // ate the no-data window and the watcher cancelled a healthy accept.
    let deadline: Arc<Mutex<Instant>> = Arc::new(Mutex::new(Instant::now() + NO_DATA_TIMEOUT));
    // A `None` cancel_handle would mean this managed transport can
    // never be cancelled at all — `ManagedRecvTransport::cancel_handle`
    // always returns `Some`, so this branch is unreachable in practice;
    // not treated as a hard error since a future transport that
    // legitimately has none shouldn't crash this function, just lose
    // the safety net (the loop below would then rely solely on a
    // reconnect eventually succeeding or the policy's own budget, and
    // `max_attempts: None` never exhausts — a real regression, but one
    // that would surface as an actual test hang, not a silent bug).
    if let Some(cancel) = rx.cancel_handle() {
        let watcher_deadline = Arc::clone(&deadline);
        let watcher_control = Arc::clone(control);
        thread::spawn(move || {
            loop {
                let d = {
                    let mut d = watcher_deadline.lock().expect("deadline mutex poisoned");
                    if watcher_control.stop.load(Ordering::Relaxed) {
                        *d = Instant::now().min(*d);
                    }
                    *d
                };
                if Instant::now() >= d {
                    cancel.cancel();
                    return;
                }
                // 100ms poll granularity — matches this crate's other
                // short polling intervals (e.g. `transport.rs`'s
                // `UDP_RECV_POLL`); fine-grained enough that the extra
                // shutdown latency it adds is negligible next to the
                // backoff-sleep/accept-timeout bound described above,
                // coarse enough not to spin.
                thread::sleep(Duration::from_millis(100));
            }
        });
    }
    let start = Instant::now();
    let mut events_seen: u64 = 0;
    let mut last_media: Option<Instant> = None;
    let mut last_heartbeat = Instant::now();

    loop {
        // Same heartbeat as `recv_over_transport`, plus the managed
        // wrapper's reconnect counter — a beat whose `reconnects` is
        // climbing while `events` stalls is the log signature of a
        // reconnect storm (vs. a quiet-but-healthy link). Checked
        // between `recv_event` calls only, so during one long blocking
        // reconnect attempt the beat pauses too — a HEARTBEAT GAP in
        // the log is itself diagnostic (the loop is stuck inside the
        // managed transport, not spinning).
        if last_heartbeat.elapsed() >= crate::HEARTBEAT_INTERVAL {
            last_heartbeat = Instant::now();
            eprintln!(
                "recv: heartbeat elapsed_s={} events={events_seen} wire_bytes={} disc={} nc={} \
                 reconnects={}",
                start.elapsed().as_secs(),
                transport::tee_bytes_so_far(&tap),
                tally.discontinuities(),
                tally.nonconformant(),
                rx.reconnects_count(),
            );
        }
        match rx.recv_event() {
            Ok(Some(ev)) => {
                if !streaming {
                    streaming = true;
                    let mut d = deadline.lock().expect("deadline mutex poisoned");
                    *d = Instant::now() + Duration::from_secs_f64(seconds) + POST_START_GRACE;
                }
                events_seen += 1;
                control
                    .reconnects
                    .store(rx.reconnects_count(), Ordering::Relaxed);
                // Media, not any event: a reconnect marker or a table
                // after a reconnect is no sign the stream came back.
                // Nothing delivered at or after the deadline refreshes
                // liveness, the watcher's cancel flush included (it hands
                // over the demuxer's last buffered PES as a final sample,
                // which is still tallied).
                if matches!(ev, DemuxEvent::Sample { .. } | DemuxEvent::Metadata { .. }) {
                    let d = *deadline.lock().expect("deadline mutex poisoned");
                    if let Some(t) = media_stamp(Instant::now(), d) {
                        last_media = Some(t);
                    }
                }
                // See `recv_over_transport`'s loop for why the tail is
                // polled before the event is stamped.
                poll_corruption_log(&mut tally, tail.as_mut())?;
                let at = event_ordinal(&mut tally, &tap, &ev);
                tally.feed_at(&ev, at);
            }
            Ok(None) => break,
            Err(e) => match e.kind() {
                ShellErrorKind::Backpressure => continue,
                ShellErrorKind::Closed
                | ShellErrorKind::EndOfStream
                | ShellErrorKind::TransportBroken => break,
                other => return Err(format!("recv_event: {e} (kind {other:?})")),
            },
        }
    }
    poll_corruption_log(&mut tally, tail.as_mut())?;
    drain_final_wire_evidence(&mut tally, &tap);

    let reconnects = rx.reconnects_count();
    // The deadline, not the moment the loop returned: the watcher's cancel
    // can land a backoff sleep and an accept timeout after it.
    let deadline_at = *deadline.lock().expect("deadline mutex poisoned");
    // Explicit drop before reading the tee tally back — `tee_tally`
    // requires sole ownership of `tap`, which `rx` (via the managed
    // transport's inner Teeing AND the factory closure's own clone,
    // both dropped along with `rx`) is the last other holder of. The
    // watcher thread holds no clone of `tap` at all (only the cancel
    // handle), so it's never in the way here.
    drop(rx);

    // Read the tap BEFORE `finish` — see `recv_over_transport`'s doc
    // comment for why.
    let (bytes, stream_sha256, wire_result, reader_error) = transport::tee_tally(tap);
    let (wire, trailing_bytes_error) = wire_and_trailing_bytes_error(wire_result);

    let mode = if strict {
        VerifyMode::Strict
    } else {
        VerifyMode::Lossy
    };
    let mut report = tally.finish(expect, seconds, verify::NOMINAL_COUNT_SLACK, mode, &wire);
    report.metrics.bytes = bytes;
    report.metrics.stream_sha256 = stream_sha256;
    report.reconnects = Some(reconnects);
    report.media_tail_s = media_tail_s(deadline_at, last_media);
    // See `recv_over_transport`'s own stamp above.
    report.profile = Some(expect.name.to_string());
    if let Some(e) = reader_error {
        report.failures.push(format!("rawts_sync_loss: {e}"));
        report.pass = false;
    }
    if let Some(e) = trailing_bytes_error {
        report.failures.push(format!("rawts_trailing_bytes: {e}"));
        report.pass = false;
    }

    if let Some(target) = json_out {
        write_json(target, &report)?;
    }
    Ok(report)
}

/// The liveness stamp for a media event seen at `now`: only an event before
/// the receiver's deadline counts as the stream still being alive.
fn media_stamp(now: Instant, deadline: Instant) -> Option<Instant> {
    (now < deadline).then_some(now)
}

/// Seconds between the last media event and the receiver's deadline; `None`
/// when none arrived. The zero case (media at or after the deadline) is
/// defensive: neither receive loop stamps such events.
fn media_tail_s(deadline: Instant, last_media: Option<Instant>) -> Option<f64> {
    last_media.map(|t| deadline.saturating_duration_since(t).as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_stamp_refuses_at_or_after_the_deadline() {
        let d = Instant::now() + Duration::from_secs(100);
        let before = d - Duration::from_millis(1);
        assert_eq!(media_stamp(before, d), Some(before));
        assert_eq!(media_stamp(d, d), None);
        assert_eq!(media_stamp(d + Duration::from_secs(1), d), None);
    }

    /// Hands out a generated stream one 1316-byte chunk every `pace`,
    /// starting over at its end, until `media_until`; then `after` the same
    /// way, or, when `after` is empty, reports a quiet link (`Backpressure`
    /// every `pace`, as a real transport's bounded receive does) until it
    /// is closed.
    struct Scripted {
        bytes: Vec<u8>,
        at: usize,
        media_until: Instant,
        pace: Duration,
        closed: bool,
        after: Vec<u8>,
        after_at: usize,
    }

    /// The next chunk of `bytes` from `*at`, starting over at its end.
    fn next_chunk(bytes: &[u8], at: &mut usize, buf: &mut [u8]) -> usize {
        if *at == bytes.len() {
            *at = 0;
        }
        let n = (bytes.len() - *at).min(buf.len()).min(1316);
        buf[..n].copy_from_slice(&bytes[*at..*at + n]);
        *at += n;
        n
    }

    impl RecvTransport for Scripted {
        fn recv_bytes(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
            if self.closed {
                return Err(TransportError::Closed);
            }
            thread::sleep(self.pace);
            if Instant::now() < self.media_until {
                return Ok(next_chunk(&self.bytes, &mut self.at, buf));
            }
            if self.after.is_empty() {
                return Err(TransportError::Backpressure {
                    msg: "quiet".to_string(),
                    errno_code: None,
                });
            }
            Ok(next_chunk(&self.after, &mut self.after_at, buf))
        }

        fn max_payload(&self) -> usize {
            1316
        }

        fn is_alive(&self) -> bool {
            !self.closed
        }

        fn close(&mut self) {
            self.closed = true;
        }
    }

    /// The plain loop's tail, for a stream that carries media for
    /// `media_for` and then falls quiet, judged over `seconds`.
    fn plain_tail(media_for: Duration, seconds: f64) -> Option<f64> {
        plain_tail_then(media_for, seconds, |_| Vec::new())
    }

    /// [`plain_tail`], for a stream followed by `after(stream)` once its
    /// media stops.
    fn plain_tail_then(
        media_for: Duration,
        seconds: f64,
        after: impl Fn(&[u8]) -> Vec<u8>,
    ) -> Option<f64> {
        let profile = profiles::by_name("baseline").unwrap();
        let path = std::env::temp_dir().join(format!(
            "tst-interop-plain-tail-{}-{}.ts",
            std::process::id(),
            media_for.as_millis()
        ));
        crate::r#gen::run(
            profile,
            2.0,
            &path,
            crate::fixtures::KlvSet::Compact,
            0,
            crate::fixtures::AuSizeMode::Compact,
        )
        .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let transport = Scripted {
            after: after(&bytes),
            bytes,
            at: 0,
            media_until: Instant::now() + media_for,
            pace: Duration::from_millis(5),
            closed: false,
            after_at: 0,
        };
        let report = recv_over_transport(
            Box::new(transport),
            profile,
            seconds,
            false,
            false,
            KlvExpect::compact(),
            None,
        )
        .unwrap();
        report.media_tail_s
    }

    #[test]
    fn the_plain_loop_records_the_media_tail() {
        // The deadline is the first event plus `seconds` plus the 2 s
        // grace: media for the run's 1 s leaves the grace, plus however
        // late the first event came, as quiet.
        let quiet = plain_tail(Duration::from_secs(1), 1.0).expect("media arrived");
        assert!((1.8..3.5).contains(&quiet), "{quiet}");
        // Media up to the deadline: almost no tail.
        let busy = plain_tail(Duration::from_secs(60), 0.5).expect("media arrived");
        assert!(busy < 1.0, "{busy}");
    }

    /// The packets of `pid` in `stream`, in order.
    fn packets_of(stream: &[u8], pid: u16) -> Vec<&[u8]> {
        stream
            .chunks_exact(188)
            .filter(|p| u16::from(p[1] & 0x1F) << 8 | u16::from(p[2]) == pid)
            .collect()
    }

    /// The stream's first PMT, sent again under each of the 31 other
    /// version numbers and then its own: every packet is a new PMT, so
    /// each one is a `ProgramMap` event, and none carries media.
    fn new_pmt_versions(stream: &[u8]) -> Vec<u8> {
        let first = packets_of(stream, crate::mux_setup::PROG1_PMT_PID)
            .into_iter()
            .find(|p| p[1] & 0x40 != 0)
            .expect("the stream has a PMT");
        assert_eq!(first[3] & 0x30, 0x10, "a PMT packet of payload only");
        let start = 5 + usize::from(first[4]);
        let len = 3 + (usize::from(first[start + 1] & 0x0F) << 8 | usize::from(first[start + 2]));
        let version = (first[start + 5] >> 1) & 0x1F;
        let mut out = Vec::new();
        for k in 1..=32u8 {
            let mut p = first.to_vec();
            p[3] = (p[3] & 0xF0) | (k & 0x0F);
            p[start + 5] = (p[start + 5] & 0xC1) | ((version + k) & 0x1F) << 1;
            let crc = tst_core::mpegts::common::crc32::crc32_mpeg2(&p[start..start + len - 4]);
            p[start + len - 4..start + len].copy_from_slice(&crc.to_be_bytes());
            out.extend_from_slice(&p);
        }
        out
    }

    #[test]
    fn tables_after_the_media_stops_leave_the_tail_growing() {
        // As `the_plain_loop_records_the_media_tail`'s quiet case, but the
        // link carries a new PMT every few milliseconds instead of nothing.
        let quiet =
            plain_tail_then(Duration::from_secs(1), 1.0, new_pmt_versions).expect("media arrived");
        assert!((1.8..3.5).contains(&quiet), "{quiet}");
    }

    #[test]
    fn metadata_alone_after_the_video_stops_is_media() {
        // The video stops after 1 s; the KLV goes on to the deadline.
        let tail = plain_tail_then(Duration::from_secs(1), 1.0, |stream| {
            packets_of(stream, crate::mux_setup::PROG1_KLV_PID).concat()
        })
        .expect("media arrived");
        assert!(tail < 1.0, "{tail}");
    }

    #[test]
    fn media_tail_is_the_quiet_time_before_the_deadline() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(100);
        assert_eq!(media_tail_s(deadline, None), None);
        assert_eq!(media_tail_s(deadline, Some(t0)), Some(100.0));
        assert_eq!(media_tail_s(deadline, Some(deadline)), Some(0.0));
        assert_eq!(
            media_tail_s(deadline, Some(deadline + Duration::from_secs(1))),
            Some(0.0)
        );
    }
}
