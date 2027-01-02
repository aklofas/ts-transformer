# Architecture

## Introduction

This document covers how `ts-transformer` is laid out: the crate graph, the
internal structure of `tst-core`, and the pipeline composition model that
ties the muxer, transport, and reconnect behaviour together. It targets
evaluators sizing up the project and contributors finding their way around;
integrators may want it as background but should start at
[start/quickstart.md](/docs/start/quickstart.md) if they just want to use the
library.

The vocabulary established here — `Transport`, `RecvTransport`, "sender
shell", "receive shell", the layering rule — is reused by the per-module
guides ([guides/srt.md](/docs/guides/srt.md), [guides/klv.md](/docs/guides/klv.md),
[guides/mpegts-mux.md](/docs/guides/mpegts-mux.md),
[guides/mpegts-demux.md](/docs/guides/mpegts-demux.md),
[guides/pipeline.md](/docs/guides/pipeline.md)). Read this first if you plan to
read more than one of those.

## Repository layout

The workspace is organized by role, not by a flat crate list. Each top-level
directory owns one concern:

| Directory | Owns | Notes |
|---|---|---|
| `crates/` | The pure-Rust core: library + transports + test-infra | `srt-sys` (published as `tstrans-srt-sys`), `rist-sys` (published as `tstrans-rist-sys`) (raw FFI); `mbedtls-src` (published as `tstrans-mbedtls-src`, the vendored mbedTLS source); `tst-core` (engine); `tst-pipeline` (shells); the transports `tst-srt` / `tst-rtp` / `tst-udp` / `tst-tcp` / `tst-hls` / `tst-rist`; `tst-webrtc` (WHEP playback server); `tst-binding-gen` (maintainer tool that renders the binding records); `tst-integration`, `tst-interop`, `tst-test-helpers` (test infra) |
| `bindings/` | Language bindings for downstream consumers | `bindings/c` (crate `tst-c` — cdylib/staticlib + `include/tstrans.h`) with its embeddable rlib at `bindings/c/core` (crate `tst-c-core`); `bindings/python` (crate `tst-py`); `bindings/jvm` (crate `tst-jni`); `bindings/apple-android` planned |
| `embedded/` | Bare-metal / QEMU firmware test harnesses (workspace-excluded) | `baremetal-qemu` (no_std muxer/pipeline QEMU smoke), `baremetal-qemu-c` (C-firmware staticlib glue), `freertos-srt` (libsrt-on-FreeRTOS) |
| `examples/` | Runnable Rust examples (crate `tst-examples`, `publish = false`) | Task-oriented subfolders; C examples mirror this taxonomy under `bindings/c/examples/` |
| `vendor/` (workspace root) | No longer used for `srt`/`librist`/`mbedtls` — each now bundles its native source inside its owning crate (crates.io requires a package to be self-contained) | `crates/srt-sys/vendor/srt` (libsrt 1.5.7), `crates/rist-sys/vendor/librist`, `crates/mbedtls-src/vendor/mbedtls` (3.6.7 LTS) |
| `scripts/` | CI ratchets + generators + dev tools | `check/{c,jvm,python,repo,rust}/` rails, `gen/` generators, `dev/` tools, `interop/` (interop, soak and stress harness drivers), `release/`, `apple/`, plus `ratchets/` (TSV-driven coverage); the embedded gates live in `embedded/scripts/check/` |
| `tests/` | Cross-cutting advisory control plane | `tests/coverage/` manifests (fixture/skip-ledger/stream-matrix) |
| `oss-fuzz/` | OSS-Fuzz packaging (options + seed corpora) | Per-crate fuzz targets live in `crates/<c>/fuzz/` |

The boundary is: `crates/` is everything a Rust consumer would depend on; `bindings/`
is everything a non-Rust consumer links against; `embedded/` is firmware test
scaffolding that is not a workspace member. All `bindings/*` and `examples` remain
Cargo workspace members; `embedded/*` are `exclude`d (separate build roots).

## Crate graph

```
tstrans-mbedtls-src ─(build)─→ tstrans-srt-sys  (raw libsrt FFI)  ──→ tst-srt
   (mbedTLS source)  ─(build)─→ tstrans-rist-sys (raw librist FFI) ──→ tst-rist

tst-core (engine: mux / demux / klv / codec + Transport traits)
   ├──→ tst-pipeline (sender / receiver shells, ManagedTransport)
   ├──→ tst-srt   (SRT;  + tstrans-srt-sys)   ┐
   ├──→ tst-rtp   (RTP / RTSP)                │ transports — each depends on
   ├──→ tst-udp   (UDP)                       │ tst-core + tst-pipeline (the
   ├──→ tst-tcp   (TCP / TLS)                 │ shared `binding` layer: error
   ├──→ tst-hls   (HLS)                       │ kinds, handles; tst-rtp also
   └──→ tst-rist  (RIST; + tstrans-rist-sys)  ┘ wraps the shells)

tst-webrtc (WHEP playback server) ──→ tst-core + tst-pipeline + tst-rtp
   (tst-rtp for the H.264 / H.265 RTP packetizers)

bindings (every one depends on tst-core + tst-pipeline + transports,
never on a *-sys crate):
   tst-c   ──→ tst-c-core ──→ tst-core + tst-pipeline + all six transports
                              (each transport behind an opt-in cargo feature;
                              no tst-webrtc)
   tst-py  ──→ tst-core + tst-pipeline + all six transports + tst-webrtc
               (default-on features)
   tst-jni ──→ tst-core + tst-pipeline + all six transports + tst-webrtc
   tst-uniffi (planned) — same shape as tst-jni

dev-only: tst-test-helpers (publish = false; shared test fixtures and
helpers consumed by tst-core / tst-pipeline / tst-srt test suites);
tst-integration (cross-binding test harness) and tst-interop (the
interop / soak / stress tool, `tst-interop`) — both publish = false;
tst-binding-gen (publish = false; renders the Python and JVM projections
of every `binding_record!`, so it depends on tst-core, tst-pipeline, every
transport and tst-webrtc)
vendored (bundled per-crate, not at the workspace root): crates/srt-sys/vendor/srt
(libsrt 1.5.7), crates/rist-sys/vendor/librist, crates/mbedtls-src/vendor/mbedtls
(3.6.7 LTS)
```

The layering rule is one-directional: lower layers do not depend on upper
layers. `tst-core` depends on no other workspace crate and on no native
library. `tst-pipeline` depends on `tst-core` only. The transport crates
(and `tst-webrtc`, which also depends on `tst-rtp` for its packetizers)
depend on `tst-core` and on `tst-pipeline`. For most of them the edge is
`tst_pipeline::binding` only — a shell and a transport meet through the
`Transport` / `RecvTransport` traits, not through a crate dependency — and
that module is the one error-kind vocabulary and handle model every language
binding is built from. `tst-srt` is the exception: it also composes the
pipeline shells and the managed reconnect wrappers around its own
transports. Each transport crate's `opener` module opens its URL scheme
into `tst_pipeline::binding::Opened`, which the Python and JVM bindings wrap
in one shell class per shell. The Python and JVM bindings also wrap the
shells around `tst-rtp`'s RTSP publish mounts. Binding crates (`tst-c`
via `tst-c-core`, `tst-py`, `tst-jni`,
the planned `tst-uniffi`) depend on `tst-core` + `tst-pipeline` + the
transport crates (and, for Python and the JVM, `tst-webrtc`) they expose — never on a `*-sys` crate directly. This
keeps every binding's surface area defined by the same safe Rust API and
means a fix in `tst-core` reaches every binding without per-binding
patches.

`tst_pipeline::binding` stays a module of `tst-pipeline` rather than a crate
below it. It builds `no_std` + `alloc`, so the bare-metal C plane already
uses it; a separate crate would move the same lines, take `MuxSender`'s
lock seam with it, and add a published crate. The four small transports'
dependency on `tst-pipeline` is that module's error-kind table
(`binding_kind.rs` in each crate), not the shells.

`srt-sys` (published as `tstrans-srt-sys`) is the raw FFI layer — bindgen-generated against libsrt 1.5.7,
exposing roughly 72 `srt_*` functions and the full `SRT_*` constant
surface, with `mbedtls` wired in as the encryption backend by default.
`rist-sys` (published as `tstrans-rist-sys`) is its librist twin. Both
sys crates build the vendored mbedTLS tree supplied by
`tstrans-mbedtls-src` (a build-dependency only). `tst-srt` is the only
consumer of `srt-sys` and `tst-rist` the only consumer of `rist-sys`;
`tst-core` is the safe Rust API and never sees either. The vendored
libsrt, librist and mbedTLS submodules are pinned by tag (`v1.5.7`,
`v0.2.20`, `v3.6.7` LTS); submodule advances are deliberate, separate
commits. All vendored builds link statically, so `tst-c`'s shared library
has no runtime dependency on a system libsrt, librist or libmbedtls.

## Inside `tst-core`: four modules

- `klv::*` — KLV codec, generic substrate plus typed ST 0601 / ST 0605 / ST 0102 (sibling-layer Security LS) / ST 0903 (sibling-layer VMTI LS — top-level + per-target `VTargetPack`; nested LSes pass-through) / ST 0805 / ST 0806 / ST 1010 / ST 1204 layers.
- `mpegts::mux::*` — sender-side MPEG-TS muxer for H.264 / H.265 / H.266 / AV1 video + audio (MP2 / AAC ADTS / AAC LATM / AC-3) + subtitles (DVB-sub / DVB-teletext / CEA-708 / WebVTT-in-TS) + KLV.
- `mpegts::demux::*` — receiver-side MPEG-TS demuxer; bytes in, typed `DemuxEvent` out.
- `codec::*` — typed parameter-set parsers for H.264 / H.265 / H.266 / AV1 plus audio frame parsers for `mpegaudio` / `aac::adts` / `ac3`.

Each module is independently usable. A consumer who only needs KLV decode
can pull in `tst-core` and use `klv::st0601::decode` without touching the
muxer or transport. A consumer who already has their own TS muxer can
skip `mpegts::mux` and feed bytes through `tst_pipeline::Sender`. A
consumer who only wants the SRT socket — for an entirely different
streaming protocol on top — can use `tst_srt::SrtSocket` and `tst_srt::SrtListener`
directly.

## Inside `tst-srt`

The SRT-specific surface lives in its own crate so `tst-core` stays
free of any libsrt dependency. `tst-srt` re-exports the safe wrappers
at the crate root: `SrtSocket` / `SrtListener` (connected and listening
sockets), `SrtSocketBuilder` / `SrtListenerBuilder` (fluent construction over
`SrtSocketConfig` / `SrtListenerConfig`), `SrtTransport` (the canonical
`Transport` + `RecvTransport` impl), `ResourceCancel` (one-shot
pre-emptive close), and `SrtStats` (live snapshot of libsrt's internal
counters). The `url::SrtUrl` type parses `srt://host:port?key=value&…`
into a `SrtSocketConfig` using libsrt's documented option vocabulary,
and `addr::*` handles IPv4 / IPv6 sockaddr marshalling. See
[guides/srt.md](/docs/guides/srt.md) for the full surface.

`tst-pipeline` is the composition layer; it depends on `tst-core` only and
is generic over the transport it is handed. It is deliberately thin: its job is composition, not new behaviour. The
send shells delegate framing to `mpegts::mux::Muxer` and wire transport to
a `Transport` implementation; the receive shells delegate framing recovery
to `mpegts::demux::Demuxer` and bytes-in to a `RecvTransport`
implementation. Metadata typing for both directions is `klv::st0601` /
`klv::st0605`. MPEG-TS sync-metadata AU cell carriage lives at
`mpegts::au_cell` (per ITU-T H.222.0 V9 § 2.12.4.2). The canonical
`Transport` + `RecvTransport` impl is `SrtTransport` in `tst-srt` over
`tst_srt::SrtSocket` — the same wrapper handles both directions on a connected
socket. The opt-in `tst_pipeline::ext::pairing` module ships a stateful `Pairer` for
KLV ↔ video pairing — see `docs/guides/pipeline.md` for the
nearest-PTS / sample-and-hold strategy chooser.

## The pipeline composition model

```
                   ┌────────────────────────────────┐
                   │  MuxSender / Sender / RawSender │  (3 sender shells)
                   │  generic over T: Transport      │
                   └──────────────┬─────────────────┘
                                  │ T: Transport
              ┌───────────────────┴───────────────────┐
              │  ManagedTransport<T>  (decorator)     │  (optional)
              │  reconnect + gap buffer               │
              └───────────────────┬───────────────────┘
                                  │ T: Transport
              ┌───────────────────┴───────────────────┐
              │  SrtTransport (canonical)             │
              │  Custom Transport impl (yours)        │
              └───────────────────────────────────────┘
```

Any sender shell composes with any `Transport` implementation. The shells
differ by what they accept on the input side — NAL units plus KLV blobs
(`MuxSender`), pre-muxed TS bytes (`Sender`), or arbitrary byte-blind
messages (`RawSender`). The transport differs by what it talks to on the
output side — SRT (`SrtTransport`), a custom UDP socket, a file, an
in-memory buffer for tests. The two axes are orthogonal: you pick a shell
based on what you have, a transport based on where it's going, and they
plug together.

`ManagedTransport<T>` is itself a `Transport` implementation — it
implements the trait by delegating to an inner `T` and adding reconnect
plus a gap buffer. In `ReconnectMode::Background` the gap buffer holds
messages for the whole outage while a worker reconnects; in the default
`ReconnectMode::Blocking` the caller's `send_bytes` rides out the
reconnect itself, and a send that still fails is handed back to the
caller — nothing stays queued between calls. Because it satisfies `Transport`, it slots between any sender shell and
the underlying transport without the shell needing to know about
reconnect at all. The shell sees a `Transport`; whether that `Transport`
is plain `SrtTransport` or `ManagedTransport<SrtTransport>` is a
construction-time choice.

For worked examples, see [examples/operations/managed_reconnect.rs](/examples/operations/managed_reconnect.rs)
(reconnect + gap buffer in action) and
[examples/sending/custom_transport.rs](/examples/sending/custom_transport.rs)
(implementing the `Transport` trait against something other than SRT).

## Why three sender shells

Decision tree:

- You have NAL units plus KLV blobs → `MuxSender` (auto-muxes through `Muxer`, internally synchronized).
- You have pre-muxed TS bytes → `Sender` (3-byte sync verify, 7-packet bundling, RECOVER or STRICT framing mode).
- You have arbitrary byte-blind messages → `RawSender` (one `send` call = one outbound SRT message).

There are three shells rather than one because the contracts differ.
`MuxSender` enforces NAL unit boundaries and KLV record boundaries — it
needs to know where one ends and the next begins to mux them into a TS
stream correctly. `Sender` enforces TS sync alignment — it needs to
know where each 188-byte packet starts so it can bundle them into SRT
messages of the right shape. `RawSender` enforces nothing beyond the
`SRTO_PAYLOADSIZE` size cap — the caller has already framed the bytes.
Fusing the three into one API would force a least-common-denominator
contract that satisfies none of the use cases well. The shells also
differ in what they do on transient failure. `MuxSender` carries an
in-flight buffer and replays buffered bytes on reconnect, so a brief
outage is invisible to the receiver above the transport gap-buffer
window (in `ReconnectMode::Background`; in `Blocking` mode a failed
send surfaces to the caller instead). `Sender` re-establishes sync alignment on the byte stream
after a transport failure — RECOVER mode auto-resyncs to the next sync
byte, STRICT mode fails fast. `RawSender` has no recovery contract by
construction; one `send` either lands as one SRT message or returns an
error. The full mechanics of each shell are covered in
[guides/pipeline.md](/docs/guides/pipeline.md).

## The receive pipeline

```
              ┌───────────────────────────────────────┐
              │  RawReceiver  /  Receiver             │
              │  DemuxReceiver  (full demux)          │
              │  generic over R: RecvTransport        │
              └──────────────┬────────────────────────┘
                             │ R: RecvTransport
              ┌──────────────┴────────────────────────┐
              │  ManagedRecvTransport<R>              │  (optional)
              │  reconnect on Closed/Broken           │
              └──────────────┬────────────────────────┘
                             │ R: RecvTransport
              ┌──────────────┴────────────────────────┐
              │  SrtTransport (canonical)             │
              │  Custom RecvTransport impl (yours)    │
              └───────────────────────────────────────┘
```

The receive side mirrors the send side. Three shells differ by what
they emit: `RawReceiver::recv_one` returns one byte vec per call (no
TS framing), `Receiver::next_packet` emits one 188-byte aligned TS
packet per call (sync recovery internal), `DemuxReceiver::recv_event`
emits one typed `DemuxEvent` per call (full TS sync + PSI parse + PES
reassembly + NAL split + KLV unwrap). All three are generic over the
`RecvTransport` trait — the receive-side counterpart to `Transport`,
exposing `recv_bytes`, `max_payload`, `is_alive`, and `close`.
`SrtTransport` implements both `Transport` and `RecvTransport`, so the
same wrapper handles both directions on a connected `tst_srt::SrtSocket`.

`DemuxReceiver` is the canonical full-demux shell. It composes
`Receiver → Demuxer` internally and exposes a single `recv_event`
draining loop. It also implements `Iterator<Item = Result<DemuxEvent,
DemuxReceiverError>>` so the idiomatic drain pattern is `for result in &mut rx`.
Iterator termination is the clean-EOF signal: when the underlying
`RecvTransport` returns `TransportError::Closed`, `DemuxReceiver` calls
`Demuxer::flush` (recovering any trailing PES) and returns `Ok(None)`,
which the iterator turns into `None`. Peer-disconnect or unrecoverable
link errors surface as `Err(DemuxReceiverError::Transport(Broken(_)))`;
strict-mode rejections surface as `Err(DemuxReceiverError::Demux(_))`.

`DemuxReceiver::ts_bytes_demuxed` is a lock-free count of the aligned TS
bytes fed to the demuxer; it answers while a receive is parked and keeps
its value after close. For raw access, compose instead: pull aligned
packets from a `Receiver`, write or forward each one, and feed the same
packet to a `Demuxer` with `feed_aligned`. The caller's loop owns every
consumer, so no user code runs on a library thread. The canonical use case
is a "write-to-disk + demux-for-KLV" workflow in one pass.

`ManagedRecvTransport<R>` is the receive-side reconnect decorator,
sibling to `ManagedTransport<T>`. It implements `RecvTransport`, so it
slots between any receive shell and the underlying transport
transparently. **It has no gap buffer** — receive-side bytes that
never arrived can't be replayed, so the decorator simply restarts the
recv loop on a fresh transport when the inner returns `Closed` or
`Broken`. Nothing but the gap buffer carries across a reconnect in
`ManagedTransport` / `ManagedRecvTransport`; `ManagedDemuxReceiver` resets
its per-stream demux state (sync alignment, PES reassembly) on reconnect
while aggregate counters and configuration survive, as
[`binding-authors.md`](/docs/reference/binding-authors.md) §"Receiver-side reconnect"
describes.

**Decoupled pairing.** The demuxer surfaces every video AU and every
KLV record as an independent stream-tagged event with full timing.
It does **not** pair sync-KLV with video AUs — pairing tolerance,
sample-and-hold semantics, and multi-stream routing are
consumer-domain decisions the library can't make correctly for
everyone. The canonical pairing patterns live in the cookbook's
[Pairing section](/docs/cookbook/index.md) with runnable example companions
(`pair_sync_klv.rs`, `tee_disk_and_demux.rs`).

## Cross-thread shutdown — `ResourceCancel` and `FlagCancel`

Every long-lived pipeline shell exposes
`cancel_handle() -> Option<Arc<dyn TransportCancel>>` for cross-thread
cancellation; [`ResourceCancel`](./srt-cancel-handle.md) is the SRT
transport's implementation of that trait (an integer handle plus a closer);
UDP, RIST and both RTSP handles are a `tst_core::cancel::FlagCancel`, and
TCP and RTP wrap one: a shared flag their blocking calls poll. The
handle is `Send + Sync`, one-shot, idempotent, and `Clone` — fire it
from an ordinary thread (a signal-dispatch thread, a lifecycle observer,
a parent-process watchdog; never a raw OS signal handler, because the SRT
closer takes a mutex) and the parked `send_*` / `recv_*` on the other thread
returns once its transport observes the cancel: SRT closes the socket, the
others notice the flag at their next poll tick. How soon that is, per
transport, is in the
[cancel coverage table](/docs/reference/srt-cancel-handle.md#cancel-coverage-by-transport). Bindings expose this as
a language-native shutdown primitive (Kotlin `Job.cancel()` analog,
Swift `Task.cancel()` analog, Python `threading.Event` analog, and
per-shell `tst_*_cancel()` entries in the C ABI —
`tst_mux_sender_cancel` / `tst_sender_cancel` / `tst_raw_sender_cancel`
on the send side, `tst_demux_receiver_cancel` / `tst_receiver_cancel` /
`tst_raw_receiver_cancel` on the receive side, plus matching
`tst_managed_*_cancel` siblings on the reconnect decorators).

This is the supported shape for breaking a sync-blocking shell from
another thread. Shells return the trait-object form
`Option<Arc<dyn TransportCancel + Send + Sync>>` — pipeline-layer,
transport-agnostic. The SRT implementation lives in `tst-core`
(`ResourceCancel` wraps an integer handle plus a closer closure — for
SRT, the handle is the `SRTSOCKET` and the closer is `srt_close`) and
is re-exported as `tst_pipeline::ResourceCancel` (and as
`tst_srt::ResourceCancel`) so binding authors have a single import path.
The Rust API stays synchronous-blocking; the cancel handle is the
supported escape hatch for "end the parked call" without the caller
polling. (When async lands later as a separate crate,
`ResourceCancel` remains the sync-blocking primitive — see
**Sync vs. async** below.)

See [`srt-cancel-handle.md`](./srt-cancel-handle.md) for the full pattern,
threading guarantees, and per-language idiom table; the cookbook recipe
[Graceful shutdown from another thread](/docs/cookbook/operations/graceful-shutdown.md)
is the runnable companion.

## Sync vs. async

The public API is sync blocking. `SrtSocket::send` and `SrtSocket::recv` block
the calling thread; `MuxSender::send_video` blocks until the underlying
transport has accepted the bytes; reconnect inside `ManagedTransport`
runs on the caller's thread by default. This isn't an async runtime —
`ManagedTransport` also offers an opt-in `ReconnectMode::Background`
where a dedicated per-outage worker thread owns the reconnect loop so
`send_bytes` itself no longer waits on backoff or factory calls (it can
still block briefly on internal lock contention while the worker
drains), but that's a second thread the caller doesn't manage, not
cooperative scheduling.

Two crates own private tokio runtimes today — one per `RtspServer`
(`tst-rtp`, two worker threads) and one per serving `HlsPublisher`
(`tst-hls` owns a runtime only when it serves HTTP: one current-thread
runtime on its named server thread). Each is created in the
constructor. The explicit calls wait for them: `RtspServer::stop()`, and
on the HLS publisher either `finish()`, or `finish_serving()` then
`HlsServerHandle::shutdown()`; the table below gives each wait's give-up
point, one phase at a time, and no total. `RtspServer`'s `Drop`
waits up to 5 s for its runtime. The HLS
serving handle's `Drop` only cancels the server thread and does not join
it; the thread exits on its own after the cancel. Public methods
that touch a runtime must not be called from inside one. `tst-webrtc`'s
`WhepServer` uses no async runtime: it runs two named std threads, which
its `stop()` waits for and its `Drop` does not. The rule is
§"Runtime ownership" below.

No user code runs on a library thread: the library never calls back into
Python, JVM or C code; the bindings install their own stderr `tracing`
subscriber and hand the library only objects the library built. Three
Rust-only seams are the exceptions and are documented as such: a Rust
`RecvTransport` / `Transport` / `Publisher` implementation or a reconnect
factory runs where the shell calls it (the managed reconnect worker
included); a Rust host's own `tracing` subscriber is reached by the
libsrt and librist log bridges on their native threads; and the `Clock`
passed to the test-only `WhepServer::bind_with_clock` runs on the WHEP
media thread (see [API stability](/docs/reference/api-stability.md)).

Sync was chosen for three reasons. First, the target deployment shape
is small — a process talks to ≤10 SRT peers, so the thread-per-
connection cost is negligible. Second, sync code is simpler to reason
about and debug, especially when bridging into C / JVM / Swift / Kotlin
through the binding crates, none of which have a portable async story.
Third, the sync API mirrors `std::net::TcpStream` semantics, so a Rust
caller already knows the shape from the standard library.

Async is on the deferred-features list, not ruled out. Two viable paths
exist when a consumer asks. The lightweight path is a Tokio integration
that wraps each blocking call in `spawn_blocking` — minimal extra surface,
acceptable for low connection counts, no changes to `tst-core`'s
internals. The heavier path is a full async reactor backed by libsrt's
`srt_epoll_*` family with `tokio::io::unix::AsyncFd` or equivalent
registration — better scalability, much bigger surface to design and
test. The choice is consumer-driven; until then the sync API stays. See
[`docs/project/deferred-features.md`](/docs/project/deferred-features.md) for the current note.

Note that "sync" applies to the public API surface — internally,
`MuxSender` uses an internal mutex so the data path is safe to
call from multiple threads if a consumer wants to fan in NAL and KLV
inputs on separate producers. The synchronization is invisible to single-
threaded callers and adds no contention when only one thread is
producing.

## Runtime ownership

Rule: a long-lived object owns at most one named OS thread or one private
async runtime. It starts it in its constructor (or its `start`), signals it
through its cancel handle, joins it with a bounded wait in `close()` /
`stop()` / `finish()`, and detaches it in `Drop`. Data-path calls never
wait on that thread's I/O. New crates follow this; the table records
today's owners.

| Crate | Owner | Thread or runtime | Started | Stopped | Exit with it still running |
|---|---|---|---|---|---|
| `tst-rtp` | `RtspServer` | private multi-thread tokio runtime with two worker threads named `tst-rtp-server` | the runtime is built by `RtspServerBuilder::build`, which also spawns the task that watches the hard cancel; `start()` spawns the listener task | `stop()` runs four phases: it closes the listening socket (it waits up to 500 ms for the listener to report it closed), so no connection is accepted from the moment it begins, apart from at most the one accept already in progress; it writes the Notice 5402 ANNOUNCE to each session that completed SETUP (each write waits up to 1 s) and cancels every session; it waits for every session task to end (up to `graceful_shutdown_drain` plus 500 ms); then it shuts each session's write half (each waits up to 500 ms). The hard cancel (`cancel_handle().cancel()`) is one atomic store: the watching task reads it every 100 ms, on a started or a never-started server, fires the server's cancel token (sessions, the listener and multicast senders end on it) and closes the publish side; a `stop()` after the cancel does the same at once, sends no Notice, waits for nothing and returns `Ok(())`. A hard cancel fired while a `stop()` runs closes the publish side and ends each connection the server still reads after its last message, both within 100 ms, but does not otherwise shorten that `stop()`: its Notice writes, its drain wait and its write-half shutdowns do not read the cancel. `Drop` closes the publish side, hard-cancels and waits up to 5 s for the runtime to shut down | no exit hook; the runtime ends with the process and no Notice or TEARDOWN is sent |
| `tst-rtp` | `RtspClient` | one std thread, `tst-rtsp-client`: it owns the control connection, reads it all the time, writes the requests and keepalive pings, reads each UDP session's RTCP socket and writes its receiver reports, and hands interleaved media to the receiver; an end of the control connection ends an interleaved receiver, but a UDP receiver reads its own socket and keeps going (the reason is recorded and `is_session_alive()` turns false) | at connect, after name resolution, the TCP connect and, for `rtsps://`, the TLS handshake, which run on the caller's thread | `close()` writes a TEARDOWN if a session is open, under one 500 ms deadline over the write and the reply (it does not set the cancel, so the reply is awaited; on a client already cancelled it is not, and the TEARDOWN records `Cancelled` before it is written, as it does for `teardown()` on a cancelled client and as `Drop` does), then tells the thread to stop and waits up to 2 s for it to end; a thread still running then is left to finish on its own. Told to stop, the thread records `Cancelled` unless an end reason is already recorded, closes the control connection and returns. `Drop` sets the cancel, records `Cancelled` unless an end reason is already recorded (before its TEARDOWN, so nothing the server does next replaces it), writes a TEARDOWN if a session is open (up to 500 ms for the write; the reply is not awaited), tells the thread to stop and does not wait for it. The cancel flag alone does not stop the thread: once it is set the thread starts no keepalive ping, and it keeps reading the connection and delivering interleaved media. `teardown_within(bound)` sends TEARDOWN under one deadline over the write and the reply, and stops no thread. A TEARDOWN the server accepts on a client whose cancel is not set records `CleanTeardown`; the first recorded reason wins and the client has one reason slot, so a client reused for another session reads the first one's reason. Every binding's explicit close of a session calls `close()` (C `tst_rtsp_session_teardown_and_free` and the close of a receiver bridged from the session; the JVM `RtspSession.close()`, a failed `intoH264Receiver()` and the `close()` of an `H264Receiver` it made; Python `RtspSession.close()` and the `with` exit); a Python session collected without `close()` drops its share of the client, which is dropped once the session object and every receiver taken from it are gone | no exit hook; the thread ends with the process |
| `tst-core` | the ended connections of every `RtspServer` in the process | one std thread, `tst-ended`: it looks at each held socket every 50 ms, discards what the peer still sends, closes the socket once the peer has acknowledged everything and resets it when `undelivered_timeout` has passed since its end; at most `max_sessions` a server (Linux and Android). A live connection the server gives up, because its peer took nothing for `write_timeout` or its send side took too much memory, is reset by its own task and never reaches this thread | when a connection ends while its peer lacks bytes and no such thread runs | by itself, when it holds no socket. No call waits for it: it outlives the server and its runtime | no exit hook; the kernel then keeps what the sockets hold |
| `tst-hls` | `HlsPublisher` (only when it serves HTTP) | one std thread named `tst-hls` that owns a current-thread tokio runtime; serving is single-threaded, so a segment read or a cut delays the other connections for its duration | `HlsPublisher::with_config`, which binds the listener (skipped when built with `no_server()`) | `HlsServerHandle::shutdown()` after `finish_serving()`, or `Drop` of the publisher or handle: cancel, then a wait of up to 2 s for the thread to finish when `shutdown()` is called; `Drop` cancels and detaches. EVENT serves the growing playlist while live; VOD answers the playlist with 404 until `finish()`; both write `#EXT-X-ENDLIST` on finish | no exit hook; the thread ends with the process |
| `tst-pipeline` | `ManagedTransport` with `ReconnectMode::Background` | one std thread per outage, named `tst-reconnect` | the first send that finds the inner transport down spawns it, and so does a send that meets a backlog after a give-up | `close()` latches closed, wakes the backoff wait and the inner transport's cancel handle, then joins; the join waits for an in-flight factory call. `Drop` signals the same way and detaches | no exit hook; a worker still running ends with the process |
| `tst-srt` | libsrt itself (garbage-collector and queue worker threads); not a Rust object | libsrt's threads, process-wide | the first libsrt use (`srt_startup`) | each `SrtSocket` and `SrtListener` `close()`; `srt_cleanup()` stops the library | guarded: the `atexit` handler in `exit_guard.rs` closes every open socket (each close can take up to that socket's `SRTO_LINGER`), then waits up to 2 s for operations in flight (the 2 s bounds that wait only), then runs `srt_cleanup()` |
| `tst-rist` | `RistTransport`, `RistRecvTransport` (one librist context each) | librist's protocol thread | `RistCtx::new` calls `rist_start` | `close()` calls `rist_destroy`, which joins the thread. `Drop` calls `close()`, so it waits too | not guarded: there is no exit hook, so keep the owner alive until `close()` returns |
| `tst-webrtc` | `WhepServer` | two std threads: `tst-webrtc-media` (every viewer session and the shared UDP media socket) and `tst-webrtc-accept` (the signalling listener, one connection at a time) | both by `WhepServer::bind`; there is no separate start | `stop()` marks every mount closed, tells the media thread to stop, wakes the accept thread with a connection of its own, then waits up to 2 s for each thread; a thread that has not exited by then is left to finish on its own. `stop()` is idempotent, and only its first call waits. `Drop` cancels the same way (mounts closed, both threads told to stop, the accept thread woken by a connection bounded at 1 s) and detaches: each thread closes its port when it ends on its own | no exit hook; the threads end with the process |

Where today's code differs from the rule, the difference stays until the
owner's next structural change:

- The two RIST transports join in `Drop`; the rule says detach.
- `RtspServer`'s `Drop` waits up to 5 s for its runtime to shut down; the
  rule says detach.
- `RtspServer::stop()` quiesces sessions but does not release the runtime;
  `Drop` does.
- A WHEP push never waits on a viewer's media queue (bounded,
  `try_send`) but does take the mount's lock, so it serialises with the
  mount's other pushes and with event dispatch.
- `WhepServer` owns two threads; the rule says one. Its `Drop` cancels
  and detaches as the rule says.

## Mount lifecycle

What ends a mount, per mount family. "Handle" is the application's
`MountHandle` / `PublishMountHandle`. A session "completes SETUP on" a
mount when its SETUP is answered `200`; only those sessions receive the
Notice 5402 ANNOUNCE. Plain and TLS sessions share one session writer, so
`rtsps://` sessions receive it too.

| Event | Local mount (`add_mount`) | Publish mount (`add_publish_mount`, on-demand) | WebRTC mount (`WhepServer::add_mount`) |
|---|---|---|---|
| The application drops its handle | Nothing. `MountHandle` has no `Drop`; the server's table keeps the mount, readers keep playing, and later PLAYs still find it. No ANNOUNCE. | Nothing. The table keeps the mount, and an on-demand mount stays registered until `remove_mount`. A transport already taken from the handle is unaffected. No ANNOUNCE. | Nothing. `MountHandle` has no `Drop`; the server keeps the mount, attached viewers stay connected but receive no new media, and later offers still find it. |
| `remove_mount(path)` | The entry leaves the table. Every reader session that is set up on the mount when its turn comes gets the Notice 5402 ANNOUNCE and is cancelled. A session that has not completed SETUP is left alone, and so is a connection that has meanwhile set up another mount or whose session has ended; one whose Notice was begun and could not be finished is ended even when it has left the mount meanwhile. The mount is closed: a kept handle's `push_*` and `flush()` return `MountError::Closed` at once, decided before the muxer is touched, while its getters, `stats()` and `reset_stats()` still answer, and a multicast mount's sender task ends. A mount added again at the path is a new mount, which the old handle does not feed. | The mount is closed first: the application transport reads `Closed`, the publisher slot is emptied and refuses every later claim (ANNOUNCE `403`, RECORD `455`). Then every reader and publisher session that is set up on the mount when its turn comes gets the ANNOUNCE and is cancelled; a connection that has meanwhile set up another mount, or whose session has ended, is left alone, and one whose Notice was begun and could not be finished is ended even when it has left the mount meanwhile. An on-demand handle still queued for `next_publisher` is not withdrawn; its transport reads `Closed` at once. The on-demand cap slot is freed. | The entry leaves the server's map and is marked closed: every handle's push returns `PushError::Closed`, the mount's viewer gauges read 0, and the media thread drops every viewer session on the mount. Nothing is sent to the browser; it sees the media stop. A later offer to the path is answered `404`. |
| `RtspServer::stop()` | The listening socket is closed first: from the moment `stop()` begins no new connection is accepted (apart from at most the one accept already in progress, which is ended with the sessions unless it is still in its TLS handshake), and one still waiting in the socket's backlog is reset. Then the queue of on-demand handles is closed, and every session that completed SETUP on any mount gets the ANNOUNCE and is cancelled; a session the listener accepted just before, that had not started yet, can miss it, and one still in its TLS handshake is not ended by `stop()`: it lives until the handshake ends (at most `tls_handshake_timeout`, 30 s by default) or the server is dropped. A multicast mount's sender task ends. The mounts stay in the table; every handle's `push_*` and `flush()` return `MountError::Closed`, decided before the muxer is touched. On a server that was never started, `stop()` returns `NotStarted` and ends nothing, unless the hard cancel has fired (next row). | The same for sessions, publishers included. Also every publish mount is closed: transports read `Closed`, a parked `next_publisher` wakes with `Shutdown`, and an ANNOUNCE that would create an on-demand mount answers `503`. | `WhepServer::stop()`: every mount is marked closed, so every push returns `PushError::Closed`; the media thread stops, which ends every viewer session; a request being read is answered `503` or its connection is closed, the accept thread exits and the signalling port stops accepting, and `add_mount` returns `Shutdown`. The mounts stay in the map. `stop()` waits up to 2 s for each of the server's two threads; only the first call waits. |
| The hard cancel (`RtspServer::cancel_handle().cancel()`), on a started or a never-started server | Every handle's `push_*` and `flush()` return `MountError::Closed` at once. Within 100 ms the server's watching task fires its cancel token: a started server's listening socket is closed, sessions end with no ANNOUNCE and a multicast mount's sender task ends. The mounts stay in the table. A `stop()` after the cancel ends the same at once and returns `Ok(())`. | A parked or later `next_publisher` returns `Shutdown` (a parked call within 100 ms), and every ANNOUNCE answers `503` at once. Within 100 ms the on-demand queue is closed and every publish mount is closed: transports read `Closed`. Sessions end with no ANNOUNCE. A never-started server's publish mounts end the same way. | `WhepServer` has no cancel handle: `stop()` or `Drop` ends it. |
| The last reader or publisher session ends | A reader leaving drops only its own fanout subscription. The mount is untouched and `peer_count` falls. No ANNOUNCE (the peer ended it). | A reader leaving changes nothing. A publisher leaving (TEARDOWN, disconnect or drop) flushes its adapter, stops its UDP ingest and empties the publisher slot. By default the application transport stays open and silent for the next publisher. On a mount whose end-on-exit option resolves true (`PublishMountConfig::end_on_publisher_exit`, server default `RtspServerBuilder::end_publish_mount_on_publisher_exit`), a publisher that reached RECORD closes the mount as it leaves: the transport reads `Closed`, later ANNOUNCEs answer `403`, and the mount must be removed and added again. An on-demand mount stays in the table either way, and a closed one counts toward the on-demand cap until it is removed. No ANNOUNCE. | A viewer leaving (DELETE of its session resource, or closed after 10 s without connecting, or 30 s disconnected) ends only its own session and lowers the mount's `viewers` gauge. The mount stays for the next viewer. |
| `Drop` of the server | The server hard-cancels and waits up to 5 s for its runtime to shut down. Sessions end with no ANNOUNCE. Handles outlive the server, and their `push_*` and `flush()` return `MountError::Closed`. | The on-demand queue is closed and every publish mount is closed before the runtime shuts down, so transports read `Closed`, on a started or a never-started server. Sessions end with no ANNOUNCE. | `Drop` cancels as `stop()` does and does not wait: when it returns every mount is marked closed and every push returns `PushError::Closed`. The media thread then ends every viewer session, and each thread closes its port when it ends on its own. |

**What is still sent to a unicast reader after a reply.** Over
TCP-interleaved, no media frame follows the reply to a TEARDOWN. After a
PAUSE at most one more packet is sent, the one the server had already taken
from the mount's queue and numbered; it belongs to the same session, with
the same SSRC and the next sequence number, and it normally leaves before
the reply. Frames queued behind it are not sent, and a later PLAY starts
with what the mount sends from then on. A PLAY while the stream plays that
is answered `200` changes nothing: no frame is repeated or skipped, and
`RTP-Info` names the next sequence number at that moment. A PLAY to a mount
that was removed is answered `404` and ends the session. Over UDP a datagram
already taken can leave just after the reply to a PAUSE or a TEARDOWN, and
the network can deliver it later still. After the Notice 5402 of a removal,
media frames can still be sent to the reader until its connection is ended.
A multicast mount's group is sent the stream from the moment the mount is
added until it is removed or the server ends: no reader's PLAY, PAUSE or
TEARDOWN starts or stops it.

## What's deferred

The summary below points at the canonical list once; each item maps to
an entry in [`docs/project/deferred-features.md`](/docs/project/deferred-features.md).

- AV1 / H.266 carriage ships; explicit non-goals remain — full AV1 Frame Header (decoder-scope), AV1 multi-OP, `AV1_video_descriptor`, AVIF helper, H.266 APS / Picture Header NAL parsing, multi-layer H.266, `stream_type 0x32`, AV1 on `0x80`.
- Audio frame parsers — `codec::mpegaudio` (Layer I/II/III), `codec::aac::adts`, and `codec::ac3` (syncframe parser) ship; `codec::aac::latm` is a sync validator only (full `audioMuxElement` decode deferred); E-AC-3 (Annex E) is deferred.
- Reactor / async / `srt_epoll_*` — see the sync-vs-async section above.
- Bonding / connection groups (`SRTO_GROUP*`) — no consumer demand.
- Other typed MISB sets — ST 0102 (Security LS), ST 0903 (top-level VMTI + per-target `VTargetPack`), and ST 0806 (RVT, plus nested POI/AOI/User Defined sub-sets) ship as sibling-layer typed views over the substrate; nested VMTI sets (VMask / VTracker / VChip / Algorithm Series / Ontology Series) remain pass-through.
- Owned-projection variants on borrowed iterator types — `VTargetSeriesIter`, `KlvIterator`, and the indexed NAL iterator are borrow-coupled today; cross-language wrappability needs owned-by-value variants.
- `serde` for typed KLV records — pure additive; behind a feature flag when added. (`klv` is already `no_std`-capable with the rest of `tst-core`.)
- `tst-c` receiver surface — fully shipped (`tst_raw_receiver_t`, `tst_receiver_t`, `tst_demux_receiver_t` + typed `tst_event_t` tagged union + multi-program demux), not deferred. Listed here for cross-reference only. The C ABI has no `tst_pairer_t`; the Pairer gap is tracked in `docs/project/deferred-features.md` ("`pipeline::ext::pairing` C ABI exposure").
- Mirroring the `docs/` guide tree into rustdoc — not planned; each published crate's README is already rendered on crates.io / docs.rs, and the transport crates lift it into their crate-level rustdoc.

See [`docs/project/deferred-features.md`](/docs/project/deferred-features.md) for the
canonical list and the rationale for each entry.

## See also

- [Resource policy](/docs/reference/resource-policy.md) — the bounds, reservations and full-queue policies of the RTSP server.
- [Binding-author starter](/docs/reference/binding-authors.md) — entry point for `tst-jni` and `tst-uniffi` authors (plus the existing `tst-c` ABI).
