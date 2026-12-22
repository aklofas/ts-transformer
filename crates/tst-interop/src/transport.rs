//! URL → transport construction, dispatched by scheme.
//!
//! [`make_send`]/[`make_recv`] switch on the URL's scheme prefix
//! (`srt://`, `udp://`, `tcp://`/`tcps://`, `rist://`) and hand off to
//! that transport crate's own `*Url`/`*Transport`/`*RecvTransport`
//! constructors — this module does not re-implement URL parsing or
//! option validation; every per-crate URL type already owns its query
//! parameters (passphrase, latency, `?listen=1`, `?mode=`, the `@`
//! recv-bind convention, etc.). The construction call form for each
//! scheme is lifted from the matching example under `examples/`: udp
//! from `sending/send_udp.rs` + `receiving/recv_udp.rs`, tcp/tcps from
//! `sending/send_tcp.rs` + `receiving/recv_tcp.rs`, rist from
//! `sending/send_rist.rs` + `receiving/recv_rist.rs`, and the SRT
//! URL-overlay pattern `srt_socket` follows from
//! `sending/sender_from_url.rs`.
//!
//! `make_send` also takes `rtsp://` / `rtsps://`: it publishes an MPEG-TS
//! stream to an RTSP server (ANNOUNCE, SETUP `mode=record`, RECORD) through
//! [`tst_rtp::RtspPush`], wrapped in [`RtspPushClose`].
//!
//! `make_recv` also takes the harness-only `rtsp-publish://host:port/mount`
//! scheme: it stands up an RTSP server with one publish mount so an
//! external publisher can RECORD into `recv` (see `RtspPublishListener`).
//! It is not a library URL. [`make_recv_probed`] additionally hands back
//! a [`PublishMountProbe`] for that scheme, so `recv` can report the
//! mount's own counters.
//!
//! # Byte-transparency tee
//!
//! `Teeing` wraps a constructed transport and hashes+counts every byte
//! it forwards into a shared tap (`tee_tally` reads the tally back
//! once the pipeline shell that owns the `Teeing` has been dropped).
//! `send.rs`/`recv.rs` use this for `CellMetrics::bytes`/`stream_sha256`
//! — the exact bytes that crossed the wire, independent of whatever the
//! muxer/demuxer parsed from them.
//!
//! # Bounded receive
//!
//! Every scheme's recv-side transport here is built so `recv_bytes`
//! periodically returns `TransportError::Backpressure` instead of
//! blocking forever — `recv::recv_over_transport` drives a wall-clock
//! deadline loop that needs that periodic control back (see that
//! function's doc comment). `tst-rist`'s receiver already does this
//! natively (librist's own ~100ms poll, see `examples/receiving/
//! recv_rist.rs`); SRT gets a modest default `SRTO_RCVTIMEO` here (the
//! URL's `x-recvtimeout` still wins if set); UDP gets `BoundedUdpRecv`,
//! which drives `UdpRecvTransport`'s own `recv_timeout` escape hatch
//! (its trait-level `recv_bytes` blocks indefinitely by design — see
//! that type's own rustdoc). `rtsp-publish` gets the same 200 ms recv
//! timeout on the publish mount's `RtpRecvTransport` (see
//! `RtspPublishListener`). **TCP has no equivalent knob anywhere in
//! its public API** (no read-timeout field on `tst_tcp::config::
//! SocketConfig`), so a TCP recv cell that never sees more data and
//! never closes/breaks the connection would hang the deadline loop.
//! Not exercised by this crate's loopback tests today (udp + srt only);
//! revisit if a future TCP interop cell needs the same bound.
//!
//! # Drain-before-close
//!
//! SRT and RIST each run their own user-space reliability engine on a
//! background thread and deliver to the *peer's* application on their
//! own schedule (SRT's TSBPD latency window; RIST's recovery buffer);
//! unlike TCP (kernel-owned buffers keep draining after `shutdown()`
//! regardless of process-level close timing) and UDP (`send_bytes` is a
//! single synchronous syscall, nothing queued on either side), tearing
//! that engine down right after the last push can cut the connection
//! before the peer has actually delivered the tail of the stream to its
//! own application. `srt_socket` sets `SRTO_LINGER` (protects the
//! *local* send-side queue — a real, distinct concern from the above;
//! see its own doc comment) and `GracefulSrtClose` additionally waits
//! past the negotiated `SRTO_LATENCY` before closing (the mechanism this
//! crate's own srt loopback test needed — confirmed by instrumenting
//! `Teeing::send_bytes`: every send returned `Ok`, so linger alone had
//! nothing left to drain). `tst-rist` exposes no linger-equivalent
//! option at all, so `GracefulRistClose` uses the same scoped grace
//! sleep for both concerns at once (see its own doc comment for the
//! caveat that this one is unverified — this crate's tests don't
//! exercise a RIST cell yet).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tst_core::transport::{
    BrokenCause, RecvTransport, SocketStats, Transport, TransportCancel, TransportError,
};
use tst_core::url::redact_url;

use crate::report_types::PublishMountReport;

/// Default `SRTO_RCVTIMEO` applied to every SRT socket/listener this
/// module builds, unless the URL's `x-recvtimeout` overrides it.
/// Without this, SRT's `recv_bytes` blocks forever (see
/// `examples/receiving/srt_listener_to_file.rs`'s doc comment on
/// `RecvError::TimedOut`) and `recv::recv_over_transport`'s deadline
/// loop could never regain control to check the wall clock.
const DEFAULT_SRT_RECV_TIMEOUT: Duration = Duration::from_millis(200);

/// Default `SRTO_CONNTIMEO` applied to every SRT caller socket this
/// module builds, unless the URL's `conntimeo`/`connect_timeout`
/// overrides it. libsrt's own default is 3s; this crate's send/recv
/// subcommands run short, finite test cells, so failing a dead connect
/// attempt faster (still generous for a real link) keeps a
/// retry-on-connect caller (see `tests/net_loopback.rs`) fast without
/// giving up too eagerly on a genuinely slow handshake.
const DEFAULT_SRT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Poll granularity for [`BoundedUdpRecv`] — see the module doc's
/// "Bounded receive" section.
const UDP_RECV_POLL: Duration = Duration::from_millis(200);

/// Default bound on `Listener::accept_timeout` for the listener-mode SRT
/// path [`srt_socket`] builds (`srt://:port?mode=listener`). libsrt's
/// plain `accept()` has no timeout at all (`SRTO_RCVTIMEO` doesn't gate
/// it — see `Listener::accept_timeout`'s own doc comment on why), so
/// without a bound here, an `srt://` listener with no peer ever
/// connecting would block forever instead of failing cleanly. Matches
/// `recv::NO_DATA_TIMEOUT` (15s) — the budget `recv::
/// recv_over_transport` already gives an entire transport to come up
/// before giving up on a connection — rather than the much shorter
/// [`DEFAULT_SRT_CONNECT_TIMEOUT`] above, which bounds a *caller's*
/// `SRTO_CONNTIMEO`, not how long a listener should wait for an
/// incoming peer; a slow-but-legitimate connecting sender shouldn't be
/// rejected here before that generous caller-side deadline would have
/// given up anyway.
///
/// The URL's `conntimeo`/`connect_timeout` overrides this
/// default when present, even in listener mode: a listener never
/// applies it to the socket (libsrt's
/// `SRTO_CONNTIMEO` is caller-only), so the parsed value would
/// otherwise go unused for a listener-mode URL — reusing it here as the
/// accept bound lets a caller (e.g. a test) ask for a short window
/// without waiting out this generous production default.
const SRT_ACCEPT_TIMEOUT: Duration = Duration::from_secs(15);

/// `SRTO_LINGER` applied to every SRT socket/listener this module
/// builds. Mirrors the value `SocketConfig::sender_defaults()` uses
/// (`crates/tst-srt/src/config.rs`'s `SENDER_DEFAULT_LINGER`) — not
/// reused directly (it's a private const, and `sender_defaults()`/
/// `merge_sender_defaults()` also forces `role = Sender`, which is
/// wrong for a socket `srt_socket` might build for a pure receiver; see
/// `srt_socket`'s doc comment).
const SRT_LINGER: Duration = Duration::from_secs(5);

/// `SRTO_LATENCY` (TSBPD delay) applied to every SRT socket/listener
/// this module builds, unless the URL overrides it. Matches
/// `examples/sending/encrypted_send_recv.rs`'s own choice. Explicit
/// (rather than relying on whatever libsrt's compiled default is)
/// because [`GracefulSrtClose`]'s drain wait needs to know it's waiting
/// longer than the negotiated delivery delay — see that wrapper's doc
/// comment.
const SRT_LATENCY: Duration = Duration::from_millis(120);

/// Grace pause [`GracefulSrtClose`] waits before tearing down an SRT
/// send-side socket — see that wrapper's doc comment. Also the pause
/// [`GracefulRistClose`] waits before tearing down the librist context.
const CLOSE_DRAIN: Duration = Duration::from_millis(300);

/// Build the sending (caller/push) half of `url`'s scheme.
pub fn make_send(url: &str) -> Result<Box<dyn Transport>, String> {
    let shown = redact_url(url);
    match scheme_of(url)? {
        "udp" => tst_udp::UdpTransport::connect(url)
            .map(|t| Box::new(t) as Box<dyn Transport>)
            .map_err(|e| format!("udp connect {shown}: {e}")),
        "tcp" | "tcps" => tcp_transport(url).map(|t| Box::new(t) as Box<dyn Transport>),
        "rist" => tst_rist::RistTransport::connect(url)
            .map(|t| Box::new(GracefulRistClose { inner: t }) as Box<dyn Transport>)
            .map_err(|e| format!("rist connect {shown}: {e}")),
        "srt" => srt_socket(url).map(|s| {
            Box::new(GracefulSrtClose {
                inner: tst_srt::SrtTransport::new(s),
            }) as Box<dyn Transport>
        }),
        // The close slot here is a throwaway: a caller of this generic path
        // cannot read how the push's close ended (it is printed, not
        // returned). `send --push` builds its own slot to judge it.
        "rtsp" | "rtsps" => rtsp_push_connect(url, &tst_rtp::PushDescription::Mp2t, Duration::ZERO)
            .map(|push| {
                Box::new(RtspPushClose::new(
                    push,
                    PushCloseSlot::default(),
                    Duration::ZERO,
                )) as Box<dyn Transport>
            }),
        other => Err(format!("unsupported scheme for send: {other}://")),
    }
}

/// How often [`rtsp_push_connect`] retries a refused connect.
const REFUSED_RETRY_STEP: Duration = Duration::from_millis(50);

/// The line a push prints once the server has answered RECORD:
/// `<tool>: RTSP push recording to <url> at <unix seconds>`, the URL with
/// its credentials redacted. A cell starts its reader on the line and
/// measures the reader's attach time from the push's own clock reading,
/// not from when its poll found the line.
pub fn recording_line(tool: &str, url: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "{tool}: RTSP push recording to {} at {:.6}",
        redact_url(url),
        now.as_secs_f64()
    )
}

/// Publish to the RTSP server at `url` (`rtsp://` or `rtsps://`): connect,
/// ANNOUNCE `desc`, SETUP every track with `mode=record` and RECORD.
///
/// A connect the server refuses (`ECONNREFUSED`) is tried again every
/// 50 ms until `refused_for` has passed (`Duration::ZERO`: one try). A
/// server that binds a moment after its process starts and accepts one
/// connection only, as `ffmpeg -rtsp_flags listen` does, cannot be probed
/// for readiness: the probe would spend its one accept. Every other error
/// is returned at once.
pub fn rtsp_push_connect(
    url: &str,
    desc: &tst_rtp::PushDescription,
    refused_for: Duration,
) -> Result<tst_rtp::RtspPush, String> {
    let deadline = std::time::Instant::now() + refused_for;
    loop {
        let builder = tst_rtp::RtspClientBuilder::new(url)
            .map_err(|e| format!("rtsp url {}: {e}", redact_url(url)))?;
        match tst_rtp::RtspPush::connect(builder, desc) {
            Ok(push) => return Ok(push),
            Err(tst_rtp::RtspError::Io(std::io::ErrorKind::ConnectionRefused))
                if std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(REFUSED_RETRY_STEP);
            }
            Err(e) => return Err(format!("rtsp push to {}: {e}", redact_url(url))),
        }
    }
}

/// What [`RtspPushClose`]'s `close` returned; `None` until it has run.
pub type PushCloseSlot = Arc<Mutex<Option<Result<(), tst_rtp::RtspError>>>>;

/// The status [`tst_rtp::RtspPush::close`] reports when the session had
/// expired and queued media was dropped.
const SESSION_EXPIRED: u16 = 454;

/// Whether a push's [`tst_rtp::RtspPush::close`] result counts as a
/// finished push: `Ok` (the queued media written and TEARDOWN accepted), or
/// a TEARDOWN the server refused with a status other than `454`. `close`
/// writes every queued frame before it sends TEARDOWN, so such a refusal
/// still means the whole stream was handed over; ffmpeg's RTSP listener
/// answers every TEARDOWN `501` and ends only when the connection closes.
/// `454` is the session having expired with queued media dropped, and
/// anything else (no answer within the bound, a broken connection) means
/// the tail may not have arrived.
pub fn push_close_finished(result: &Result<(), tst_rtp::RtspError>) -> bool {
    match result {
        Ok(()) => true,
        Err(tst_rtp::RtspError::Protocol { code, .. }) => *code != SESSION_EXPIRED,
        Err(_) => false,
    }
}

/// One stderr line naming how a push's `close` ended, prefixed `context:`.
pub fn push_close_line(context: &str, result: &Result<(), tst_rtp::RtspError>) -> String {
    match result {
        Ok(()) => format!("{context}: RTSP TEARDOWN accepted"),
        Err(tst_rtp::RtspError::Protocol { code, reason }) if *code == SESSION_EXPIRED => format!(
            "{context}: RTSP close failed: the session had expired ({code} {reason}); \
             queued media was lost"
        ),
        Err(tst_rtp::RtspError::Protocol { code, reason }) => format!(
            "{context}: warning: the server refused TEARDOWN ({code} {reason}); \
             every queued frame was written before it"
        ),
        Err(e) => format!("{context}: RTSP close failed: {e}"),
    }
}

/// An MPEG-TS [`tst_rtp::RtspPush`] as a send-side transport whose `close`
/// is the push's own consuming `close` (drain the queue, TEARDOWN with its
/// reply awaited, then wait for the client's thread), so the outcome can be
/// reported: `close` prints [`push_close_line`] and stores the result in the
/// slot given at construction.
///
/// `hold` is slept at the start of `close`, with the session still open
/// (the queue keeps draining meanwhile). A relay ends its readers as soon as
/// the publisher's TEARDOWN arrives (mediamtx: within a millisecond, with its
/// last packets to them 3 ms earlier), so a reader that must have the
/// stream's tail gets it in this time instead of racing that end.
pub struct RtspPushClose {
    inner: Option<tst_rtp::RtspPush>,
    outcome: PushCloseSlot,
    hold: Duration,
}

impl RtspPushClose {
    pub fn new(push: tst_rtp::RtspPush, outcome: PushCloseSlot, hold: Duration) -> Self {
        Self {
            inner: Some(push),
            outcome,
            hold,
        }
    }
}

impl Transport for RtspPushClose {
    fn send_bytes(&mut self, msg: &[u8]) -> Result<(), TransportError> {
        match self.inner.as_mut() {
            Some(push) => push.send_ts(msg),
            None => Err(TransportError::Closed),
        }
    }

    fn max_payload(&self) -> usize {
        tst_rtp::PUSH_MP2T_MAX_PAYLOAD
    }

    fn is_alive(&self) -> bool {
        self.inner.as_ref().is_some_and(Transport::is_alive)
    }

    fn begin_end(&mut self, left: Option<Duration>) -> bool {
        self.inner.as_mut().is_some_and(|push| push.begin_end(left))
    }

    fn close(&mut self) {
        let Some(push) = self.inner.take() else {
            return;
        };
        std::thread::sleep(self.hold);
        let result = push.close();
        eprintln!("{}", push_close_line("send", &result));
        *self.outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
    }

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        self.inner.as_ref().and_then(Transport::cancel_handle)
    }

    fn socket_stats(&self) -> Option<SocketStats> {
        self.inner.as_ref().and_then(Transport::socket_stats)
    }
}

/// Read-back slot for an `rtsp-publish://` capture's mount counters. The
/// listener fills it when it is dropped, while its RTSP server still runs
/// (see [`crate::report_types::PublishMountReport`] for why then), so it
/// is `Some` once the transport [`make_recv_probed`] returned is gone.
pub type PublishMountProbe = Arc<Mutex<Option<PublishMountReport>>>;

/// [`make_recv`], plus a [`PublishMountProbe`] for the `rtsp-publish://`
/// scheme (`None` for every other scheme).
pub fn make_recv_probed(
    url: &str,
) -> Result<(Box<dyn RecvTransport>, Option<PublishMountProbe>), String> {
    if scheme_of(url)? == "rtsp-publish" {
        let probe = PublishMountProbe::default();
        let listener = RtspPublishListener::start(url, Arc::clone(&probe))?;
        return Ok((Box::new(listener), Some(probe)));
    }
    make_recv(url).map(|t| (t, None))
}

/// A receive endpoint that is bound, with its address known, but may not
/// have a peer yet: what [`make_recv_bound`] returns. `tcp://?listen=1` and
/// `srt://?mode=listener` still have to accept; `udp://`, `rist://` and
/// `rtsp-publish://` are receiving as soon as they are bound.
pub struct BoundRecv {
    addr: SocketAddr,
    probe: Option<PublishMountProbe>,
    /// `udp://` only: the receive buffer the kernel granted at bind.
    recv_buffer: Option<u64>,
    stage: BoundStage,
}

enum BoundStage {
    Ready(Box<dyn RecvTransport>),
    Tcp(tst_tcp::TcpListener),
    Srt(tst_srt::SrtListener, Duration),
}

impl BoundRecv {
    /// The address a sender connects to (the port the kernel picked for a
    /// `:0` URL).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn probe(&self) -> Option<PublishMountProbe> {
        self.probe.clone()
    }

    /// The receive buffer the kernel granted (`SO_RCVBUF` read back at
    /// bind); `None` for every scheme but `udp://`, or when it could not be
    /// read.
    pub fn recv_buffer_size(&self) -> Option<u64> {
        self.recv_buffer
    }

    /// A handle that ends [`Self::into_transport`]'s wait: the listener's
    /// for `tcp://` and `srt://`, the transport's own for a scheme with
    /// nothing to wait for. `srt://` also bounds its accept by the URL's
    /// `conntimeo`.
    pub fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        match &self.stage {
            BoundStage::Ready(t) => t.cancel_handle(),
            BoundStage::Tcp(l) => Some(Arc::new(l.cancel_handle())),
            BoundStage::Srt(l, _) => Some(Arc::new(l.cancel_handle())),
        }
    }

    /// The transport to receive from. Blocks until a sender has connected
    /// for `tcp://?listen=1` and `srt://?mode=listener`.
    pub fn into_transport(self) -> Result<Box<dyn RecvTransport>, String> {
        match self.stage {
            BoundStage::Ready(t) => Ok(t),
            BoundStage::Tcp(l) => l
                .accept_blocking()
                .map(|t| Box::new(t) as Box<dyn RecvTransport>)
                .map_err(|e| format!("tcp accept: {e}")),
            BoundStage::Srt(mut l, timeout) => l
                .accept_timeout(timeout)
                .map(|(socket, _peer)| {
                    Box::new(tst_srt::SrtTransport::new(socket)) as Box<dyn RecvTransport>
                })
                .map_err(|e| format!("srt accept: {e}")),
        }
    }
}

/// The scheme's receive half, bound before anything connects, so the
/// address a sender must use is known up front. Give `host:0` and read the
/// port the kernel picked from [`BoundRecv::addr`]: that works for
/// `udp://`, `tcp://...?listen=1`, `srt://...?mode=listener` and
/// `rtsp-publish://`. For `rist://@host:0` a free even UDP port is picked
/// first, released and substituted into the URL (another process could in
/// principle take it in between): a Main-profile receiver could report the
/// port it bound through `RistRecvTransport::local_addr()`, but an even
/// port named up front also suits a Simple-profile URL, which refuses
/// port 0. The caller-mode forms of tcp and srt are refused; they have
/// nothing to bind.
pub fn make_recv_bound(url: &str) -> Result<BoundRecv, String> {
    let shown = redact_url(url);
    match scheme_of(url)? {
        "udp" => {
            let t = tst_udp::UdpRecvTransport::listen(url)
                .map_err(|e| format!("udp listen {shown}: {e}"))?;
            let addr = t.local_addr();
            let recv_buffer = t.recv_buffer_size().ok().map(|n| n as u64);
            Ok(BoundRecv {
                addr,
                probe: None,
                recv_buffer,
                stage: BoundStage::Ready(Box::new(BoundedUdpRecv { inner: t })),
            })
        }
        "tcp" => {
            let l = tst_tcp::TcpListener::from_url(url)
                .map_err(|e| format!("tcp listen {shown}: {e}"))?;
            let addr = l
                .local_addr()
                .map_err(|e| format!("tcp local address: {e}"))?;
            Ok(BoundRecv {
                addr,
                probe: None,
                recv_buffer: None,
                stage: BoundStage::Tcp(l),
            })
        }
        "srt" => {
            let parsed =
                tst_srt::SrtUrl::parse(url).map_err(|e| format!("srt url {shown}: {e}"))?;
            if !matches!(parsed.mode, tst_srt::url::Mode::Listener) {
                return Err(format!("srt url {shown}: only mode=listener can be bound"));
            }
            let (l, timeout) = srt_listener(&parsed, url)?;
            let addr = l
                .local_addr()
                .map_err(|e| format!("srt local address: {e}"))?;
            Ok(BoundRecv {
                addr,
                probe: None,
                recv_buffer: None,
                stage: BoundStage::Srt(l, timeout),
            })
        }
        "rist" => {
            // The port is picked, released and then bound: another process
            // can take it in between, so a failed bind picks again.
            let mut last = String::new();
            for _ in 0..3 {
                let (picked, addr) = rist_with_free_port(url)?;
                match tst_rist::RistRecvTransport::listen(&picked) {
                    Ok(t) => {
                        return Ok(BoundRecv {
                            addr,
                            probe: None,
                            recv_buffer: None,
                            stage: BoundStage::Ready(Box::new(t)),
                        });
                    }
                    Err(e) => last = format!("rist listen {picked}: {e}"),
                }
            }
            Err(last)
        }
        "rtsp-publish" => {
            let probe = PublishMountProbe::default();
            let l = RtspPublishListener::start(url, Arc::clone(&probe))?;
            let addr = l
                .local_addr()
                .ok_or_else(|| "rtsp-publish listener has no local address".to_string())?;
            Ok(BoundRecv {
                addr,
                probe: Some(probe),
                recv_buffer: None,
                stage: BoundStage::Ready(Box::new(l)),
            })
        }
        other => Err(format!("unsupported scheme for bound recv: {other}://")),
    }
}

/// `rist://@host:0...` with its port replaced by a free even one, and the
/// address that port is on.
fn rist_with_free_port(url: &str) -> Result<(String, SocketAddr), String> {
    let shown = redact_url(url);
    let rest = url
        .strip_prefix("rist://@")
        .ok_or_else(|| format!("rist recv url needs the '@' bind form: {shown}"))?;
    let (authority, query) = rest.split_once('?').map_or((rest, ""), |(a, q)| (a, q));
    let host = authority
        .rsplit_once(':')
        .map(|(h, _)| h)
        .ok_or_else(|| format!("rist recv url needs host:port: {shown}"))?;
    for _ in 0..50 {
        let probe = std::net::UdpSocket::bind((host, 0))
            .map_err(|e| format!("rist port probe on {host}: {e}"))?;
        let addr = probe
            .local_addr()
            .map_err(|e| format!("rist port probe address: {e}"))?;
        drop(probe);
        if addr.port() % 2 == 0 {
            let q = if query.is_empty() {
                String::new()
            } else {
                format!("?{query}")
            };
            return Ok((format!("rist://@{host}:{}{q}", addr.port()), addr));
        }
    }
    Err("rist: no free even UDP port found".to_string())
}

/// Build the receiving (listener/pull) half of `url`'s scheme.
pub fn make_recv(url: &str) -> Result<Box<dyn RecvTransport>, String> {
    let shown = redact_url(url);
    match scheme_of(url)? {
        "udp" => tst_udp::UdpRecvTransport::listen(url)
            .map(|t| Box::new(BoundedUdpRecv { inner: t }) as Box<dyn RecvTransport>)
            .map_err(|e| format!("udp listen {shown}: {e}")),
        "tcp" | "tcps" => tcp_transport(url).map(|t| Box::new(t) as Box<dyn RecvTransport>),
        "rist" => tst_rist::RistRecvTransport::listen(url)
            .map(|t| Box::new(t) as Box<dyn RecvTransport>)
            .map_err(|e| format!("rist listen {shown}: {e}")),
        "srt" => srt_socket(url)
            .map(|s| Box::new(tst_srt::SrtTransport::new(s)) as Box<dyn RecvTransport>),
        "rtsp-publish" => RtspPublishListener::start(url, PublishMountProbe::default())
            .map(|t| Box::new(t) as Box<dyn RecvTransport>),
        other => Err(format!("unsupported scheme for recv: {other}://")),
    }
}

/// Whether `url` is a `tcp://` or `tcps://` URL.
pub fn is_tcp(url: &str) -> Result<bool, String> {
    Ok(matches!(scheme_of(url)?, "tcp" | "tcps"))
}

/// Scheme prefix of a `scheme://...` URL (e.g. `"udp"`, `"tcps"`).
fn scheme_of(url: &str) -> Result<&str, String> {
    url.split_once("://")
        .map(|(scheme, _)| scheme)
        .ok_or_else(|| format!("not a URL (missing '://'): {}", redact_url(url)))
}

/// Build a connected/accepted `TcpTransport` for either mode described
/// by the URL's `?listen=1` param (default caller). Shared by
/// [`make_send`] and [`make_recv`] — `TcpTransport` implements both
/// `Transport` and `RecvTransport` regardless of how it was built, and
/// `?listen=1` (which peer binds vs. connects) is an axis independent of
/// which direction (send/recv) this crate is using the resulting
/// transport for.
fn tcp_transport(url: &str) -> Result<tst_tcp::TcpTransport, String> {
    tcp_transport_with(url, &Watch::default())
}

/// The cancel handle of whatever a `tcp(s)://` receive is blocked in —
/// the listener while it accepts, then the accepted or connected
/// transport — shared with a deadline watcher that may cancel it from
/// another thread. A handle handed over after the watch fired is
/// cancelled at once, so a deadline that lands between the accept
/// returning and the transport's handle arriving still ends the read.
#[derive(Clone, Default)]
pub struct Watch {
    slot: Arc<Mutex<WatchSlot>>,
}

#[derive(Default)]
struct WatchSlot {
    handle: Option<tst_tcp::TcpCancelHandle>,
    fired: bool,
}

impl Watch {
    fn hold(&self, handle: tst_tcp::TcpCancelHandle) {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.fired {
            handle.cancel();
        }
        slot.handle = Some(handle);
    }

    /// Cancel whatever the receive is blocked in now, and anything handed
    /// over later.
    pub fn fire(&self) {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.fired = true;
        if let Some(handle) = &slot.handle {
            handle.cancel();
        }
    }

    /// Whether [`Self::fire`] has been called.
    pub fn fired(&self) -> bool {
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).fired
    }
}

/// `tcp_transport`, with each blocking stage's cancel handle held in
/// `watch`. A `?listen=1` URL prints `tcp: listening on <addr>` to stderr
/// once bound, so a `:0` port can be read back.
pub fn tcp_transport_with(url: &str, watch: &Watch) -> Result<tst_tcp::TcpTransport, String> {
    let shown = redact_url(url);
    let parsed = tst_tcp::url::TcpUrl::parse(url).map_err(|e| format!("tcp url {shown}: {e}"))?;
    let transport = if parsed.listen {
        let listener =
            tst_tcp::TcpListener::from_url(url).map_err(|e| format!("tcp listen {shown}: {e}"))?;
        if let Ok(addr) = listener.local_addr() {
            eprintln!("tcp: listening on {addr}");
        }
        watch.hold(listener.cancel_handle());
        listener
            .accept_blocking()
            .map_err(|e| format!("tcp accept {shown}: {e}"))?
    } else {
        tst_tcp::TcpTransport::connect(url).map_err(|e| format!("tcp connect {shown}: {e}"))?
    };
    watch.hold(transport.cancel_handle());
    Ok(transport)
}

/// Build a connected/accepted SRT `Socket` for either mode described by
/// the URL's `?mode=` param (default caller). Shared by [`make_send`]
/// and [`make_recv`] — `SrtTransport` implements both `Transport` and
/// `RecvTransport` over the same `Socket`, and SRT's caller/listener
/// axis is independent of which direction this crate is using the
/// resulting transport for. Follows the URL-overlay pattern from
/// `examples/sending/sender_from_url.rs`: build via a builder (for the
/// crate-side defaults above), clone out the config, apply the URL's
/// overlay (which wins on conflict), then connect/bind with the result.
///
/// Every socket/listener built here gets `SRTO_LINGER` set to
/// [`SRT_LINGER`] and an explicit `SRTO_LATENCY` set to [`SRT_LATENCY`].
///
/// **Linger** — without it, `close()` returns immediately and
/// **discards** any payload libsrt has accepted but not yet flushed to
/// the wire (`crates/tst-srt/src/socket.rs`'s `set_linger` doc comment).
/// `tst-srt`'s own `SocketConfig::sender_defaults()`/
/// `merge_sender_defaults()` (`crates/tst-srt/src/config.rs:109-133,
/// 157-167`) sets the identical linger value alongside `connect_timeout
/// = 15s` and `role = Sender` — not used here because this function is
/// shared by both `make_send` and `make_recv`, and forcing `role =
/// Sender` would be wrong for a socket built purely to receive (`role`
/// only affects legacy-HSv4-peer compatibility, per `SocketConfig::
/// role`'s doc, so leaving it at the default `Role::Receiver` costs
/// nothing for actual send use against this workspace's own HSv5
/// peers). Linger itself is harmless to set on a receive-only socket —
/// `merge_receiver_defaults` deliberately leaves linger unset "because
/// receivers have no outbound queue to drain" (`config.rs:176`), i.e.
/// it would simply have nothing to do, not misbehave.
///
/// **Latency + [`GracefulSrtClose`]** — linger alone did NOT fix the
/// tail-of-stream loss this crate's srt loopback test first caught
/// (confirmed by instrumenting every `send_bytes` call: 100% returned
/// `Ok`, so nothing was ever left unsent for linger to drain). SRT's
/// live mode delivers received packets to the peer's application only
/// once their TSBPD deadline (arrival + negotiated latency) has passed
/// — same mechanism `examples/sending/encrypted_send_recv.rs`'s own
/// comment describes ("sleeping more than latency lets the tail of the
/// stream get ACKed and delivered before the socket goes away"). Tearing
/// the connection down right after the last push can cut that off
/// before the peer's buffered tail packets reach their deadline. Set
/// explicitly (rather than trusting whatever libsrt's compiled default
/// is) so [`GracefulSrtClose`]'s drain wait knows it's exceeding it.
fn srt_socket(url: &str) -> Result<tst_srt::SrtSocket, String> {
    let shown = redact_url(url);
    let parsed = tst_srt::SrtUrl::parse(url).map_err(|e| format!("srt url {shown}: {e}"))?;
    match parsed.mode {
        tst_srt::url::Mode::Caller => {
            let mut b = tst_srt::SrtSocketBuilder::new();
            b.recv_timeout(DEFAULT_SRT_RECV_TIMEOUT);
            b.connect_timeout(DEFAULT_SRT_CONNECT_TIMEOUT);
            b.linger(SRT_LINGER);
            b.latency(SRT_LATENCY);
            let mut cfg = b.config();
            cfg.merge_from(&parsed.config);
            tst_srt::SrtSocket::connect_with(&cfg, (parsed.host.as_str(), parsed.port))
                .map_err(|e| format!("srt connect {shown}: {e}"))
        }
        tst_srt::url::Mode::Listener => {
            let (mut listener, accept_timeout) = srt_listener(&parsed, url)?;
            let (socket, _peer) = listener
                .accept_timeout(accept_timeout)
                .map_err(|e| format!("srt accept {shown}: {e}"))?;
            Ok(socket)
        }
    }
}

/// Bind the listener half of a `mode=listener` SRT URL and work out how
/// long its first accept may wait. Nothing connects yet: [`srt_socket`]
/// accepts straight away, [`make_recv_bound`] hands the bound address out
/// first.
fn srt_listener(
    parsed: &tst_srt::SrtUrl,
    url: &str,
) -> Result<(tst_srt::SrtListener, Duration), String> {
    let shown = redact_url(url);
    let mut b = tst_srt::SrtListenerBuilder::new();
    b.recv_timeout(DEFAULT_SRT_RECV_TIMEOUT);
    // `SrtListenerConfig`'s `linger` is a libsrt PRE option: set on
    // the listener, inherited by every socket it accepts. It is
    // needed here too, in case the accepted socket ends up on the
    // send side (a listener-mode SRT cell where the listener pushes
    // and the caller receives is just as legal as the reverse).
    b.linger(SRT_LINGER);
    b.latency(SRT_LATENCY);
    let mut cfg = b.config();
    cfg.socket.merge_from(&parsed.config);
    // Empty host (`srt://:port?mode=listener`) means "bind every
    // interface" per `Mode::Listener`'s own doc — `SrtUrl` passes
    // the raw (possibly empty) host through unresolved, so the
    // wildcard substitution happens here, at the one call site
    // that actually binds a socket.
    let bind_host = if parsed.host.is_empty() {
        "0.0.0.0"
    } else {
        parsed.host.as_str()
    };
    let bind_addr = format!("{bind_host}:{}", parsed.port);
    let listener = tst_srt::SrtListener::bind_with(&cfg, bind_addr.as_str())
        .map_err(|e| format!("srt bind {shown}: {e}"))?;
    // `accept_timeout` (not plain `accept`, which blocks
    // forever — see `SRT_ACCEPT_TIMEOUT`'s doc comment) so a
    // sender that never connects fails cleanly instead of
    // hanging this whole subcommand. `conntimeo`/`connect_timeout`
    // doubles as the accept bound here — see `SRT_ACCEPT_TIMEOUT`'s
    // doc comment for why that field is otherwise unused
    // in listener mode.
    let accept_timeout = parsed.config.connect_timeout.unwrap_or(SRT_ACCEPT_TIMEOUT);
    Ok((listener, accept_timeout))
}

/// UDP receiver adapter — see the module doc's "Bounded receive"
/// section. Drives `UdpRecvTransport::recv_timeout` (the type's own
/// documented escape hatch for cooperative shutdown) instead of the
/// trait-level `recv_bytes`, translating an idle poll into
/// `TransportError::Backpressure` so a caller-driven deadline loop
/// regains control periodically. Checks `is_alive()` up front so a
/// same-thread `close()` (see `RecvTransport::close`'s docs on the
/// same-thread-close-then-recv pattern) takes effect on the very next
/// call, rather than only after data would otherwise arrive.
struct BoundedUdpRecv {
    inner: tst_udp::UdpRecvTransport,
}

impl RecvTransport for BoundedUdpRecv {
    fn recv_bytes(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        if !self.inner.is_alive() {
            return Err(TransportError::Closed);
        }
        match self.inner.recv_timeout(buf, UDP_RECV_POLL) {
            Ok(Some(n)) => Ok(n),
            Ok(None) => Err(TransportError::Backpressure {
                msg: "udp recv poll timeout".into(),
                errno_code: None,
            }),
            Err(e) => Err(TransportError::Broken {
                msg: e.to_string(),
                errno_code: None,
                cause: BrokenCause::Unspecified,
            }),
        }
    }

    fn max_payload(&self) -> usize {
        self.inner.max_payload()
    }

    fn is_alive(&self) -> bool {
        self.inner.is_alive()
    }

    fn close(&mut self) {
        self.inner.close();
    }

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        // Qualified: `UdpRecvTransport` has an INHERENT `cancel_handle()`
        // returning a concrete `UdpCancelHandle`, which
        // shadows the trait method in method-call position. Forwarding it
        // keeps the adapter honest — a real handle exists behind it.
        RecvTransport::cancel_handle(&self.inner)
    }

    fn socket_stats(&self) -> Option<SocketStats> {
        self.inner.socket_stats()
    }
}

/// Receive side of the harness-only `rtsp-publish://host:port/mount`
/// scheme: an `RtspServer` bound on `host:port` with one publish mount at
/// `/mount`, so an external RTSP publisher (ANNOUNCE + RECORD) can push
/// into `tst-interop recv`. Not a library URL — `tst-rtp` exposes the
/// publisher role through `RtspServer::add_publish_mount`; this scheme
/// only exists so the harness's URL-driven `recv` can stand one up.
///
/// Every `RecvTransport` call goes to the mount's application
/// transport. The server must outlive that transport, so it is held here
/// and dropped AFTER it: fields drop in declaration order, `inner` first.
/// Dropping the server closes the mount, which ends a transport still
/// held elsewhere with `Closed`.
///
/// Bounded receive (see the module doc): the transport gets the same
/// [`UDP_RECV_POLL`] recv timeout `BoundedUdpRecv` polls with, so a mount
/// with no publisher yet (or between publishers — the application
/// transport stays open across publisher churn) reports `Backpressure`
/// instead of blocking forever.
///
/// The mount handle is `Clone`; the listener keeps a clone (the original
/// is consumed by `into_recv_transport`) so `Drop` can snapshot the
/// mount's counters into `probe` before the server goes away.
struct RtspPublishListener {
    inner: tst_rtp::RtpRecvTransport,
    mount: tst_rtp::PublishMountHandle,
    probe: PublishMountProbe,
    _server: tst_rtp::RtspServer,
}

impl RtspPublishListener {
    /// The address the RTSP server bound.
    fn local_addr(&self) -> Option<SocketAddr> {
        self._server.local_addr()
    }

    fn start(url: &str, probe: PublishMountProbe) -> Result<Self, String> {
        let shown = redact_url(url);
        let rest = url
            .strip_prefix("rtsp-publish://")
            .ok_or_else(|| format!("not an rtsp-publish:// URL: {shown}"))?;
        let (authority, mount) = rest
            .split_once('/')
            .filter(|(_, m)| !m.is_empty())
            .ok_or_else(|| {
                format!("rtsp-publish URL needs a mount path (host:port/mount): {shown}")
            })?;
        let mut bind = tst_rtp::RtspUrl::parse(&format!("rtsp://{authority}"))
            .map_err(|e| format!("rtsp-publish bind {shown}: {e}"))?;
        let credential = crate::serve::Credential::of(&bind);
        bind.username = None;
        bind.password = None;
        bind.validate_for_server_bind()
            .map_err(|e| format!("rtsp-publish bind {shown}: {e}"))?;
        let mut builder = tst_rtp::RtspServerBuilder::with_url(bind);
        if let Some(credential) = credential {
            credential.require_on(&mut builder);
        }
        let server = builder
            .build()
            .map_err(|e| format!("rtsp-publish bind {shown}: {e}"))?;
        let handle = server
            .add_publish_mount(&format!("/{mount}"))
            .map_err(|e| format!("rtsp-publish mount {shown}: {e}"))?;
        server
            .start()
            .map_err(|e| format!("rtsp-publish start {shown}: {e}"))?;
        let mount = handle.clone();
        let mut inner = handle
            .into_recv_transport()
            .map_err(|e| format!("rtsp-publish transport {shown}: {e}"))?;
        inner.set_recv_timeout(Some(UDP_RECV_POLL));
        Ok(Self {
            inner,
            mount,
            probe,
            _server: server,
        })
    }
}

/// Runs before any field drops, so the server is still up: a publisher
/// still connected now has not ended, and the snapshot must not count it.
impl Drop for RtspPublishListener {
    fn drop(&mut self) {
        let s = self.mount.stats();
        *self.probe.lock().unwrap_or_else(|e| e.into_inner()) = Some(PublishMountReport {
            generation: s.generation,
            rtp_packets_received: s.rtp_packets_received,
            bytes_received: s.bytes_received,
            malformed_packets: s.malformed_packets,
            frames_emitted: s.frames_emitted,
            frames_dropped_app: s.frames_dropped_app,
            aus_emitted: s.aus_emitted,
            klv_units_emitted: s.klv_units_emitted,
            klv_units_dropped: s.klv_units_dropped,
            ssrc_changes: s.ssrc_changes,
            source_rejected: s.source_rejected,
            frames_dropped_readers: s.frames_dropped_readers,
            aus_dropped: s.aus_dropped,
            aus_reordered: s.aus_reordered,
            alignment: format!("{:?}", s.alignment),
            alignment_steps: s.alignment_steps,
        });
    }
}

impl RecvTransport for RtspPublishListener {
    fn recv_bytes(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        self.inner.recv_bytes(buf)
    }

    fn max_payload(&self) -> usize {
        self.inner.max_payload()
    }

    fn is_alive(&self) -> bool {
        self.inner.is_alive()
    }

    fn close(&mut self) {
        self.inner.close();
    }

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        RecvTransport::cancel_handle(&self.inner)
    }

    fn socket_stats(&self) -> Option<SocketStats> {
        RecvTransport::socket_stats(&self.inner)
    }
}

/// Send-side SRT adapter. `SrtTransport::close()`/`Drop` set
/// `SRTO_LINGER` (see `srt_socket`'s doc comment for what that alone
/// does and doesn't fix) but don't wait for the *peer's* TSBPD delivery
/// deadline — this wrapper adds that wait, giving the receiver's
/// buffered tail packets time to reach their scheduled delivery time
/// (`SRT_LATENCY` past arrival) before the connection goes away. Only
/// wraps the send side (`make_send`); a recv-only socket isn't the one
/// whose teardown could cut the peer's delivery off early.
struct GracefulSrtClose {
    inner: tst_srt::SrtTransport,
}

// `SrtTransport` implements both `Transport` and `RecvTransport` over
// the same methods (`close`/`cancel_handle`/`socket_stats`), so every
// delegated call here must be fully qualified to pick the `Transport`
// half — `self.inner.foo()` is ambiguous.
impl Transport for GracefulSrtClose {
    fn send_bytes(&mut self, msg: &[u8]) -> Result<(), TransportError> {
        Transport::send_bytes(&mut self.inner, msg)
    }

    fn max_payload(&self) -> usize {
        Transport::max_payload(&self.inner)
    }

    fn is_alive(&self) -> bool {
        Transport::is_alive(&self.inner)
    }

    fn begin_end(&mut self, left: Option<Duration>) -> bool {
        self.inner.begin_end(left)
    }

    fn close(&mut self) {
        std::thread::sleep(CLOSE_DRAIN);
        Transport::close(&mut self.inner);
    }

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        Transport::cancel_handle(&self.inner)
    }

    fn socket_stats(&self) -> Option<SocketStats> {
        Transport::socket_stats(&self.inner)
    }
}

/// Send-side RIST adapter — see the module doc's "Drain-before-close"
/// section. `rist_destroy` (`vendor/librist/src/rist.c`'s
/// `rist_sender_destroy`, ~line 1590) sets a shutdown flag and joins
/// librist's sender thread with no step that waits for its
/// recovery/retransmit buffer to flush first, and `tst-rist` exposes no
/// linger/drain option (unlike `tst-srt`'s `SRTO_LINGER`) to ask for
/// one. [`CLOSE_DRAIN`] is a defensive mirror of the *confirmed* SRT
/// race (see [`GracefulSrtClose`]) rather than something reproduced
/// against a live RIST peer — this crate's tests don't exercise a RIST
/// cell yet. Only wraps the send side (`make_send`); recv-only RIST has
/// no outbound buffer to drain.
struct GracefulRistClose {
    inner: tst_rist::RistTransport,
}

impl Transport for GracefulRistClose {
    fn send_bytes(&mut self, msg: &[u8]) -> Result<(), TransportError> {
        self.inner.send_bytes(msg)
    }

    fn max_payload(&self) -> usize {
        self.inner.max_payload()
    }

    fn is_alive(&self) -> bool {
        self.inner.is_alive()
    }

    fn begin_end(&mut self, left: Option<Duration>) -> bool {
        self.inner.begin_end(left)
    }

    fn close(&mut self) {
        std::thread::sleep(CLOSE_DRAIN);
        self.inner.close();
    }

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        // Qualified: `RistTransport` has an INHERENT `cancel_handle()`
        // returning a concrete `RistCancelHandle`, which
        // shadows the trait method in method-call position.
        Transport::cancel_handle(&self.inner)
    }

    fn socket_stats(&self) -> Option<SocketStats> {
        self.inner.socket_stats()
    }
}

/// Shared running tally a [`Teeing`] wrapper accumulates.
///
/// `reader`/`reader_error` are only ever fed on the [`RecvTransport`]
/// side (see that impl's `recv_bytes`) — a send-side `Teeing` (`send.rs`)
/// never touches them, so [`tee_tally`]'s returned
/// [`WireSummary`](tst_test_helpers::rawts::WireSummary) comes back empty (zero
/// packets) for a send-side tap, which is fine: nothing reads it there.
pub(crate) struct TeeState {
    bytes: u64,
    hasher: Sha256,
    /// Shared across every reconnect of a `recv --managed` session (one
    /// `TeeState`, rebuilt transports — see [`Teeing::with_tap`]'s own
    /// doc comment), so a broken connection's leftover partial-packet
    /// `carry` must never bleed into the replacement connection's bytes.
    /// `recv.rs`'s managed factory calls [`tst_test_helpers::rawts::Reader::
    /// resync`] on this field (and clears `reader_error` below) right
    /// after building each fresh transport, before its first byte is
    /// fed — the accumulated `WireSummary` and PAT-learned PID map carry
    /// forward untouched; only the in-flight carry and the last PCR of
    /// each PID are reset.
    reader: tst_test_helpers::rawts::Reader,
    /// First error `reader.feed` returned, if any — a captured stream
    /// that fell out of 188-byte packet alignment (sync loss) partway
    /// through. Recorded rather than propagated immediately so the tee
    /// keeps counting bytes/hashing normally; the caller (`recv.rs`)
    /// surfaces it as a `rawts_sync_loss` failure once the capture ends.
    /// Cleared on every managed reconnect alongside `reader.resync()` —
    /// a fresh connection deserves a fresh chance to stay in sync, not a
    /// sticky failure carried over from the connection that just broke.
    reader_error: Option<String>,
    /// The managed transport's successful-rebuild counter, when this tap
    /// sits under one (`recv --managed`; see [`tee_watch_reconnects`]).
    reconnects: Option<Arc<AtomicU64>>,
    /// That counter's value at the previous `recv_bytes`.
    reconnects_seen: u64,
    /// The reader's packet count when the first `recv_bytes` after a
    /// rebuild began — the ordinal of the first packet the fresh
    /// connection delivered, which is where the demuxer's reconnect marker
    /// belongs. Held until [`tee_take_chunk_start`] takes it for that
    /// marker; a second rebuild before the marker keeps the first value,
    /// since the demuxer folds both into one marker.
    chunk_start: Option<u64>,
}

impl TeeState {
    fn new() -> Self {
        Self {
            bytes: 0,
            hasher: Sha256::new(),
            // A tee only ever wraps a LIVE transport, and a live capture
            // can run for days — so its per-PID timestamp series keep a
            // bounded sample rather than every value
            // (`tst_test_helpers::rawts::Retention`). Counts, wrap counts and the
            // interval min/max stay exact; only a median becomes a
            // sample median, which no oracle's tolerance can tell apart.
            reader: tst_test_helpers::rawts::Reader::with_retention(
                tst_test_helpers::rawts::Retention::Bounded,
            ),
            reader_error: None,
            reconnects: None,
            reconnects_seen: 0,
            chunk_start: None,
        }
    }
}

/// Transport/RecvTransport wrapper that tees every byte it forwards
/// into a shared, running byte-count + sha256 hash — `send.rs`/
/// `recv.rs`'s ground truth for `CellMetrics::bytes`/`stream_sha256`,
/// computed at the transport boundary rather than derived from whatever
/// the muxer/demuxer parsed. `Arc<Mutex<..>>` rather than
/// `Rc<RefCell<..>>` because `Transport`/`RecvTransport` require `Send`
/// (the pipeline shells that own the wrapped transport must be movable
/// across threads in the general case), even though every caller in
/// this crate reads the tap back on the same thread that wrote it.
///
/// [`Self::new`] returns the wrapper plus a clone of its tap; hand the
/// wrapper to a pipeline shell (`MuxSender`/`DemuxReceiver`), then once
/// that shell has been dropped (releasing its clone), pass the tap to
/// [`tee_tally`] to read the final `(bytes, sha256_hex)`.
pub(crate) struct Teeing<T> {
    inner: T,
    tap: Arc<Mutex<TeeState>>,
}

impl<T> Teeing<T> {
    pub(crate) fn new(inner: T) -> (Self, Arc<Mutex<TeeState>>) {
        let tap = Arc::new(Mutex::new(TeeState::new()));
        (
            Self {
                inner,
                tap: Arc::clone(&tap),
            },
            tap,
        )
    }

    /// Like [`Self::new`], but tees into an ALREADY-EXISTING `tap`
    /// rather than allocating a fresh one. Needed for `recv --managed`:
    /// `ManagedRecvTransport<R>`'s factory rebuilds a brand-new `R` on
    /// every reconnect, and if that `R` were `Teeing<..>` built via
    /// plain `new()`, each rebuild would start a fresh, empty tally —
    /// silently discarding every byte tallied before the most recent
    /// reconnect. Wrapping the factory's freshly-built raw transport
    /// with this constructor, reusing the ONE tap captured before the
    /// `ManagedRecvTransport` was ever constructed, keeps
    /// `bytes`/`stream_sha256` accumulating across the whole session
    /// regardless of how many times the inner transport gets rebuilt.
    pub(crate) fn with_tap(inner: T, tap: Arc<Mutex<TeeState>>) -> Self {
        Self { inner, tap }
    }
}

impl<T: Transport> Transport for Teeing<T> {
    fn send_bytes(&mut self, msg: &[u8]) -> Result<(), TransportError> {
        // Tally only on success: a rejected send never reached the wire,
        // so counting it would inflate the sent-side ground truth beyond
        // what a receiver could ever actually see.
        let r = self.inner.send_bytes(msg);
        if r.is_ok() {
            let mut s = self.tap.lock().expect("tee mutex poisoned");
            s.bytes += msg.len() as u64;
            s.hasher.update(msg);
        }
        r
    }
    fn max_payload(&self) -> usize {
        self.inner.max_payload()
    }
    fn is_alive(&self) -> bool {
        self.inner.is_alive()
    }
    fn begin_end(&mut self, left: Option<Duration>) -> bool {
        self.inner.begin_end(left)
    }
    fn close(&mut self) {
        self.inner.close();
    }
    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        self.inner.cancel_handle()
    }
    fn socket_stats(&self) -> Option<SocketStats> {
        self.inner.socket_stats()
    }
}

impl<T: RecvTransport> RecvTransport for Teeing<T> {
    fn recv_bytes(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        // Note where this chunk begins if the managed transport rebuilt
        // its connection since the last call: it bumps the counter after
        // installing the fresh inner and before this, that inner's first
        // read. Locked and released before the inner call, which can park.
        {
            let mut s = self.tap.lock().expect("tee mutex poisoned");
            if let Some(now) = s.reconnects.as_ref().map(|c| c.load(Ordering::Acquire))
                && now > s.reconnects_seen
            {
                s.reconnects_seen = now;
                if s.chunk_start.is_none() {
                    s.chunk_start = Some(s.reader.packets());
                }
            }
        }
        let n = self.inner.recv_bytes(buf)?;
        let mut s = self.tap.lock().expect("tee mutex poisoned");
        s.bytes += n as u64;
        s.hasher.update(&buf[..n]);
        if s.reader_error.is_none()
            && let Err(e) = s.reader.feed(&buf[..n])
        {
            s.reader_error = Some(e);
        }
        Ok(n)
    }
    fn max_payload(&self) -> usize {
        self.inner.max_payload()
    }
    fn is_alive(&self) -> bool {
        self.inner.is_alive()
    }
    fn close(&mut self) {
        self.inner.close();
    }
    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        self.inner.cancel_handle()
    }
    fn socket_stats(&self) -> Option<SocketStats> {
        self.inner.socket_stats()
    }
}

/// Bytes tallied into `tap` so far — the live, non-consuming
/// counterpart to [`tee_tally`], for `send`/`recv`'s periodic heartbeat
/// lines. Safe to call while the pipeline shell still owns its clone
/// (unlike `tee_tally`): it only locks and reads the counter.
pub(crate) fn tee_bytes_so_far(tap: &Arc<Mutex<TeeState>>) -> u64 {
    tap.lock().expect("tee mutex poisoned").bytes
}

/// Where the tap's raw-TS reader currently stands — the receive-side
/// coordinate `recv.rs` stamps every demux event with, so an error event
/// can be placed against a corruption log's packet coordinates (see
/// `crate::corrupt`'s module doc). Read live, between `recv_event` calls;
/// like [`tee_bytes_so_far`] it only locks briefly and doesn't consume
/// the tap.
pub(crate) struct TeeCoord {
    /// Packets the reader has accepted so far — the event's coordinate.
    pub packets: u64,
}

pub(crate) fn tee_coord(tap: &Arc<Mutex<TeeState>>) -> TeeCoord {
    let s = tap.lock().expect("tee mutex poisoned");
    TeeCoord {
        packets: s.reader.packets(),
    }
}

/// Watch a managed transport's successful-rebuild counter
/// (`ManagedRecvTransport::reconnects_handle`) so the tee can note where
/// each rebuilt connection's first chunk began — see
/// [`tee_take_chunk_start`].
pub(crate) fn tee_watch_reconnects(tap: &Arc<Mutex<TeeState>>, reconnects: Arc<AtomicU64>) {
    let mut s = tap.lock().expect("tee mutex poisoned");
    s.reconnects_seen = reconnects.load(Ordering::Acquire);
    s.reconnects = Some(reconnects);
}

/// The packet ordinal where the first chunk after the latest unmarked
/// rebuild began, taken (so each rebuild's value stamps one marker).
/// `None` when the tap watches no reconnect counter or no rebuild has
/// happened since the last take.
///
/// The demuxer discards that chunk and only then yields
/// `DemuxEvent::ReconnectDiscontinuity`, but the tee has already fed it
/// to the raw reader; stamping the marker with the reader's count at the
/// event would put every PCR decoded from the discarded chunk before the
/// marker.
pub(crate) fn tee_take_chunk_start(tap: &Arc<Mutex<TeeState>>) -> Option<u64> {
    tap.lock().expect("tee mutex poisoned").chunk_start.take()
}

/// Turn the tap reader's sync-recovery mode on or off — see
/// [`tst_test_helpers::rawts::Reader::set_resync_mode`]. `recv.rs` turns it on for a
/// capture being judged against a corruption log, BEFORE the first byte:
/// deliberately-corrupted packets are exactly what would otherwise latch
/// `reader_error` and fail the whole capture as `rawts_sync_loss`,
/// whereas here each recovery is evidence to be attributed instead.
pub(crate) fn tee_set_resync_mode(tap: &Arc<Mutex<TeeState>>, on: bool) {
    tap.lock()
        .expect("tee mutex poisoned")
        .reader
        .set_resync_mode(on);
}

/// PCR bases the tap's reader decoded since the last call, each with the
/// packet ordinal it was carried at — see
/// [`tst_test_helpers::rawts::Reader::take_pcr_events`]. Drained (not peeked), so a
/// caller must fold every returned pair into its attribution.
pub(crate) fn tee_drain_pcrs(tap: &Arc<Mutex<TeeState>>) -> Vec<(u64, u64)> {
    tap.lock()
        .expect("tee mutex poisoned")
        .reader
        .take_pcr_events()
}

/// The tap reader's sync-recovery events since the last call — populated
/// only in resync mode (see [`tee_set_resync_mode`]). Drained, like
/// [`tee_drain_pcrs`]; every returned event must be fed to the
/// attribution exactly once.
pub(crate) fn tee_take_resyncs(tap: &Arc<Mutex<TeeState>>) -> Vec<tst_test_helpers::rawts::Resync> {
    tap.lock()
        .expect("tee mutex poisoned")
        .reader
        .take_resyncs()
}

/// The tap reader's PES starts below their watched lead since the last
/// call — see [`tst_test_helpers::rawts::Reader::take_lead_events`].
/// Drained, like [`tee_drain_pcrs`]; empty until [`tee_watch_leads`].
pub(crate) fn tee_take_lead_events(
    tap: &Arc<Mutex<TeeState>>,
) -> Vec<tst_test_helpers::rawts::LeadEvent> {
    tap.lock()
        .expect("tee mutex poisoned")
        .reader
        .take_lead_events()
}

/// Set the lead levels the tap's raw reader reports PES starts below
/// ([`tst_test_helpers::rawts::Reader::watch_leads`]). `recv.rs` sets the
/// `pcr_lead` oracle's own levels before the first byte arrives.
pub(crate) fn tee_watch_leads(
    tap: &Arc<Mutex<TeeState>>,
    watch: tst_test_helpers::rawts::LeadWatch,
) {
    tap.lock()
        .expect("tee mutex poisoned")
        .reader
        .watch_leads(watch);
}

/// The tap reader's PES prefix mismatches since the last call, each with
/// the packet ordinal of its PES start — see
/// [`tst_test_helpers::rawts::Reader::take_prefix_mismatches`]. Drained,
/// like [`tee_drain_pcrs`].
pub(crate) fn tee_take_prefix_mismatches(tap: &Arc<Mutex<TeeState>>) -> Vec<(u16, u64)> {
    tap.lock()
        .expect("tee mutex poisoned")
        .reader
        .take_prefix_mismatches()
}

/// The tap reader's trailing-partial-packet recovery, if any — see
/// [`tst_test_helpers::rawts::Reader::trailing_resync`]. Must be read BEFORE
/// [`tee_tally`], which consumes the reader.
pub(crate) fn tee_trailing_resync(
    tap: &Arc<Mutex<TeeState>>,
) -> Option<tst_test_helpers::rawts::Resync> {
    tap.lock()
        .expect("tee mutex poisoned")
        .reader
        .trailing_resync()
}

/// Reset the tap's raw-TS reader for a fresh reconnect — see
/// [`TeeState`]'s own doc comment on its `reader` field for exactly what
/// this does (clears the in-flight `carry`, the last PCR of each PID and
/// any sticky `reader_error`; keeps the accumulated `WireSummary` and
/// PAT-learned PID map) and why.
/// `recv.rs`'s managed factory calls this once per reconnect, right
/// after building the replacement transport and before its first byte
/// is fed. Safe to call while the pipeline shell still owns its clone —
/// like `tee_bytes_so_far`, it only locks briefly, it doesn't consume
/// the tap.
pub(crate) fn tee_resync(tap: &Arc<Mutex<TeeState>>) {
    let mut s = tap.lock().expect("tee mutex poisoned");
    s.reader.resync();
    s.reader_error = None;
}

/// Read back the final `(bytes, sha256_hex, wire_result, reader_error)`
/// from a tap handle returned by [`Teeing::new`]. Call only after the
/// pipeline shell that owned the `Teeing` has been dropped (releasing
/// its clone of the tap) — panics otherwise, since a live writer means
/// the tally isn't final yet.
///
/// `wire_result` is the [`tst_test_helpers::rawts::Reader`]'s summary of the same
/// bytes — `Ok` with an empty (zero-packet) summary for a send-side tap,
/// which never feeds it (see [`TeeState`]'s doc comment); `Err` iff the
/// capture ended with a trailing partial packet still in the reader's
/// carry (`tst_test_helpers::rawts::Reader::finish`'s own contract). `reader_error`
/// is `Some` iff that reader ever fell out of 188-byte packet alignment
/// mid-capture — a distinct failure from a trailing partial packet, and
/// the two can both be `Some`/`Err` at once (a feed error leaves
/// whatever it hadn't yet drained sitting in `carry` too).
pub(crate) fn tee_tally(
    tap: Arc<Mutex<TeeState>>,
) -> (
    u64,
    String,
    Result<tst_test_helpers::rawts::WireSummary, String>,
    Option<String>,
) {
    let state = Arc::try_unwrap(tap)
        .unwrap_or_else(|_| panic!("tee_tally: tap still has another owner (shell not dropped?)"))
        .into_inner()
        .expect("tee mutex poisoned");
    (
        state.bytes,
        crate::verify::to_hex(&state.hasher.finalize()),
        state.reader.finish(),
        state.reader_error,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A loopback port nothing listens on: bound by the kernel, then
    /// released.
    fn closed_tcp_port() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        l.local_addr().expect("local address").port()
    }

    #[test]
    fn make_send_takes_rtsp_and_still_refuses_an_unknown_scheme() {
        let port = closed_tcp_port();
        for scheme in ["rtsp", "rtsps"] {
            let err = make_send(&format!("{scheme}://127.0.0.1:{port}/live"))
                .err()
                .expect("nothing listens there");
            assert!(err.starts_with("rtsp push to "), "{scheme}: {err}");
            assert!(!err.contains("unsupported scheme"), "{scheme}: {err}");
        }
        let err = make_send("ftp://127.0.0.1:21/x")
            .err()
            .expect("ftp is no send scheme");
        assert_eq!(err, "unsupported scheme for send: ftp://");
    }

    /// The status line and `WWW-Authenticate` header the publish listener
    /// answers to an ANNOUNCE that carries no credential.
    fn announce_without_credential(url: &str) -> (String, Option<String>) {
        use std::io::{Read, Write};
        let listener = RtspPublishListener::start(url, PublishMountProbe::default()).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut conn = std::net::TcpStream::connect(addr).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            conn,
            "ANNOUNCE rtsp://{addr}/mount RTSP/1.0\r\nCSeq: 1\r\n\
             Content-Type: application/sdp\r\nContent-Length: 0\r\n\r\n"
        )
        .unwrap();
        let mut buf = [0u8; 1024];
        let n = conn.read(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
        let status = text.lines().next().unwrap_or_default().to_string();
        let challenge = text
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("www-authenticate:"))
            .map(str::to_string);
        (status, challenge)
    }

    /// A user name in the publish URL makes the server ask for it: the
    /// bind URL given to the library carries none (the library refuses
    /// that), so the credential has to reach the builder.
    #[test]
    fn a_credentialled_publish_url_asks_for_a_digest_credential() {
        let (status, challenge) =
            announce_without_credential("rtsp-publish://admin:s3cret@127.0.0.1:0/mount");
        assert!(status.contains("401"), "{status}");
        let challenge = challenge.expect("a 401 carries a challenge");
        assert!(challenge.contains("Digest"), "{challenge}");
        assert!(!challenge.contains("s3cret"), "{challenge}");
    }

    /// The same URL without a user name serves an open mount: the same
    /// request is not asked for a credential.
    #[test]
    fn a_publish_url_without_a_user_name_asks_for_nothing() {
        let (status, challenge) = announce_without_credential("rtsp-publish://127.0.0.1:0/mount");
        assert!(!status.contains("401"), "{status}");
        assert!(challenge.is_none(), "{challenge:?}");
    }

    /// The error text of a refused open, whatever the Ok type.
    fn refused<T>(what: &str, r: Result<T, String>) -> (String, String) {
        match r {
            Err(e) => (what.to_string(), e),
            Ok(_) => panic!("{what}: the open was expected to fail"),
        }
    }

    /// A secret in a caller's URL reaches no error text: the SRT and RIST
    /// keys and the RTSP password go through the open paths that can refuse
    /// them without a peer (a bad value, a port already bound, a refused
    /// connection, a 500 ms connect or accept timeout) in this module and in
    /// the serve modes. Not reached, as they fail only against a live peer
    /// or a cancel: the TCP accept site and the RTSP publish mount, start
    /// and transport sites.
    #[test]
    fn a_failing_open_does_not_print_the_urls_secrets() {
        use crate::fixtures::{AuSizeMode, KlvSet};
        let port = closed_tcp_port();
        // Ports that are bound for the whole test, so a bind on them fails.
        let tcp_held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let held = tcp_held.local_addr().unwrap().port();
        let udp_held = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let held_udp = udp_held.local_addr().unwrap().port();
        let srt = "srt://127.0.0.1:9?mode=bogus&passphrase=secret-phrase-1";
        let free_udp = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let srt_connect = format!(
            "srt://127.0.0.1:{free_udp}?mode=caller&connect_timeout=500&passphrase=secret-phrase-1"
        );
        let srt_accept = format!(
            "srt://127.0.0.1:{free_udp}?mode=listener&connect_timeout=500&passphrase=secret-phrase-1"
        );
        let srt_caller = "srt://127.0.0.1:9?mode=caller&passphrase=secret-phrase-1";
        let srt_bind =
            format!("srt://127.0.0.1:{held_udp}?mode=listener&passphrase=secret-phrase-1");
        let rtsp = format!("rtsp://user:pw-2@127.0.0.1:{port}/live");
        let publish = "rtsp-publish://user:pw-2@127.0.0.1:0";
        let publish_bind = format!("rtsp-publish://user:pw-2@127.0.0.1:{held}/mount");
        let rist_bind_form = "rist://127.0.0.1:0?secret=secret-phrase-1";
        let rist_bad = "rist://127.0.0.1:9000?aes-type=99&secret=secret-phrase-1";
        let rist_recv_bad = "rist://@127.0.0.1:9000?aes-type=99&secret=secret-phrase-1";
        let udp_bad = "udp://@127.0.0.1:99999?passphrase=secret-phrase-1";
        let tcp = format!("tcp://127.0.0.1:{port}?passphrase=secret-phrase-1");
        let tcp_bad = "tcp://127.0.0.1:99999?passphrase=secret-phrase-1";
        let tcp_listen_bad = "tcp://127.0.0.1:99999?listen=1&passphrase=secret-phrase-1";
        let p = &crate::profiles::all()[0];
        let serve_hls = |url: &str| {
            crate::serve::run_hls_url(p, url, 0.1, KlvSet::Compact, 0, AuSizeMode::Compact)
        };
        let serve_rtsp = |url: &str| {
            crate::serve::run_rtsp_url(p, url, 0.1, KlvSet::Compact, 0, AuSizeMode::Compact)
        };
        let errors: Vec<(String, String)> = vec![
            refused("make_send srt", make_send(srt)),
            refused("make_recv srt", make_recv(srt)),
            refused("make_recv_bound srt", make_recv_bound(srt)),
            refused("make_recv_bound srt caller", make_recv_bound(srt_caller)),
            refused("make_recv_bound srt bind", make_recv_bound(&srt_bind)),
            refused("make_send srt connect", make_send(&srt_connect)),
            refused("make_recv srt accept", make_recv(&srt_accept)),
            refused("make_send rtsp", make_send(&rtsp)),
            refused("make_recv rtsp-publish", make_recv(publish)),
            refused("make_recv rtsp-publish bind", make_recv(&publish_bind)),
            refused("rist_with_free_port", rist_with_free_port(rist_bind_form)),
            refused("make_send rist", make_send(rist_bad)),
            refused("make_recv rist", make_recv(rist_recv_bad)),
            refused("make_send udp", make_send(udp_bad)),
            refused("make_recv udp", make_recv(udp_bad)),
            refused("make_recv_bound udp", make_recv_bound(udp_bad)),
            refused("make_send tcp refused", make_send(&tcp)),
            refused("make_recv tcp refused", make_recv(&tcp)),
            refused("make_send tcp url", make_send(tcp_bad)),
            refused(
                "make_recv_bound tcp listen",
                make_recv_bound(tcp_listen_bad),
            ),
            refused(
                "scheme_of",
                scheme_of("no-scheme?passphrase=secret-phrase-1"),
            ),
            refused(
                "run_hls_url parse",
                serve_hls("hls://127.0.0.1:99999?auth_pass=secret-phrase-1"),
            ),
            refused(
                "run_rtsp_url parse",
                serve_rtsp("rtsp://user:pw-2@127.0.0.1:99999/x"),
            ),
            refused(
                "run_rtsp_url no mount",
                serve_rtsp("rtsp://user:pw-2@127.0.0.1:1"),
            ),
            refused(
                "run_rtsp_url host",
                serve_rtsp("rtsp://user:pw-2@example.invalid:554/x"),
            ),
        ];
        for (what, err) in errors {
            assert!(!err.contains("secret-phrase-1"), "{what}: {err}");
            assert!(!err.contains("pw-2"), "{what}: {err}");
        }
    }

    /// What the matrix script's `recorded_at` reads from the line: the
    /// tool, the fixed words, and seconds with a fractional part at the end.
    fn recorded_at(line: &str) -> Option<f64> {
        let rest = line.strip_prefix("send: RTSP push recording to ")?;
        let (_, secs) = rest.rsplit_once(" at ")?;
        let (whole, frac) = secs.split_once('.')?;
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        (digits(whole) && digits(frac)).then(|| secs.parse().ok())?
    }

    #[test]
    fn the_recording_line_hides_the_urls_credentials() {
        let line = recording_line("send", "rtsp://user:secret@127.0.0.1:8554/live");
        assert!(!line.contains("secret"), "{line}");
        assert!(
            line.contains("rtsp://user:<redacted>@127.0.0.1:8554/live"),
            "{line}"
        );
        assert!(recorded_at(&line).is_some_and(|t| t > 0.0), "{line}");
    }

    #[test]
    fn a_push_connect_error_hides_the_urls_credentials() {
        let port = closed_tcp_port();
        let url = format!("rtsp://user:secret@127.0.0.1:{port}/live");
        let err = rtsp_push_connect(&url, &tst_rtp::PushDescription::Mp2t, Duration::ZERO)
            .expect_err("nothing listens there");
        assert!(err.contains("rtsp push to"), "{err}");
        assert!(!err.contains("secret"), "{err}");
    }

    #[test]
    fn a_refused_push_connect_is_retried_until_its_window_ends() {
        let port = closed_tcp_port();
        let url = format!("rtsp://127.0.0.1:{port}/live");
        let window = Duration::from_millis(300);
        let started = std::time::Instant::now();
        let err = rtsp_push_connect(&url, &tst_rtp::PushDescription::Mp2t, window)
            .expect_err("nothing listens there");
        assert!(
            started.elapsed() >= window,
            "gave up after {:?}",
            started.elapsed()
        );
        assert!(err.contains("rtsp push to"), "{err}");
    }

    #[test]
    fn a_push_close_that_lost_media_to_an_expired_session_is_not_finished() {
        let expired = Err(tst_rtp::RtspError::Protocol {
            code: 454,
            reason: "Session Not Found".into(),
        });
        assert!(!push_close_finished(&expired));
        let line = push_close_line("send", &expired);
        assert!(
            line.contains("close failed") && line.contains("queued media was lost"),
            "{line}"
        );
        assert!(!line.contains("warning"), "{line}");
    }

    #[test]
    fn a_push_close_is_finished_when_teardown_was_answered() {
        assert!(push_close_finished(&Ok(())));
        let refused = Err(tst_rtp::RtspError::Protocol {
            code: 501,
            reason: "Not Implemented".into(),
        });
        assert!(push_close_finished(&refused));
        assert!(push_close_line("send", &refused).contains("refused TEARDOWN (501"));
        assert!(!push_close_finished(&Err(tst_rtp::RtspError::Timeout)));
        assert!(!push_close_finished(&Err(tst_rtp::RtspError::Io(
            std::io::ErrorKind::ConnectionReset
        ))));
    }
}
