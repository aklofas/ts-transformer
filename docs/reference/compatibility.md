# Compatibility matrix

What `ts-transformer` actually implements today, mapped to the upstream specs and
deployed protocol surfaces. Statuses are deliberate and conservative — items
not listed below are intentionally **not yet implemented**.

**Legend**

| Mark | Meaning |
| --- | --- |
| ✅ Full | Implemented and exercised by tests (synthetic + real-world fixtures). |
| ⚙️ Partial | Implemented for the curated subset listed; other parts not modelled. |
| 🔁 Pass-through | Not typed; preserved verbatim through the parser and re-emitted. |
| 🟡 Permissive | Wire format accepted; spec-mandated strictness is opt-in. |
| ⏳ Planned | On the roadmap, not yet implemented. |
| ❌ Out of scope | Deferred indefinitely. |

The `ts-transformer` workspace scopes to **MPEG-TS + MISB ST 0601 / 0102 / 0605 / 0903
KLV** over **UDP, raw TCP / TLS, RTP (incl. RTSP client + server), SRT, and RIST**.
An HLS publisher (`tst-hls`) is now **supported and ships in the Python wheels**
(default-on `hls` feature in `tst-py`). The C binding exposes HLS via the opt-in
`hls` Cargo feature; the crate is segmenter-first — the built-in HTTP server
and TLS are gated behind the `serve` and `tls` features respectively. The
built-in server serves only a known set of files it wrote (no path traversal),
binds loopback by default, and can keep serving a completed VOD/EVENT playlist
via `finish_serving`. See the [HLS guide](/docs/guides/hls.md); fMP4/CMAF and
LL-HLS remain deferred (`deferred-features.md`).
The JVM binding exposes it as `org.tstrans.hls` (`HlsPublisher` +
`MuxPublisher`).
WebRTC playback ships as `tst-webrtc` (Rust, the JVM binding as
`org.tstrans.webrtc` and the Python binding as `tstrans.webrtc`): a WHEP server whose mounts browsers pull over WebRTC,
H.264 and H.265 passed through with KLV frame-locked in an SEI message and
on a data channel, plus a reference player under `docs/webrtc/`. `wheps://`
serves the signalling over rustls under the `tls` feature (without it, bind
returns `Tls("built without the tls feature")`), and the signalling endpoint
serves one connection at a time with a 5 s request deadline, so an idle
client delays other requests by up to 5 s. See the
[WebRTC guide](/docs/guides/webrtc.md) and the
[WebRTC playback section](#webrtc-playback-tst-webrtc) below.
Other containers (MP4 / CMAF), other transports (RTMP, WebRTC ingest), and raw
elementary streams remain out of scope until a consumer asks. See
`tests/coverage/TEST_CORPUS.md` for the parsing-side compliance ledger
that this document summarises.

---

## Build targets

The `ts-transformer` workspace supports the following platforms. Tier 1
platforms are verified in CI on every PR; non-Tier-1 platforms are
deferred — see `deferred-features.md` for triggers to revisit.

| Target                       | Status                  | CI scope                          | Notes                                          |
|------------------------------|-------------------------|-----------------------------------|------------------------------------------------|
| Linux x86_64 (GNU)           | Tier 1, gating          | Every PR: all three feature passes + the rails | Reference platform                             |
| Linux aarch64 (GNU)          | Tier 1, gating          | Every PR: all-features tests; default and no-default tests on every push to main | GHA `ubuntu-24.04-arm`; native build           |
| macOS arm64 (Apple Silicon)  | Tier 1, gating          | Every PR: all-features tests; default and no-default tests on every push to main | GHA `macos-15`; native build; Intel not supported |
| Windows x86_64 (MSVC)        | Tier 1, gating          | Every PR: all-features tests; default and no-default tests on every push to main | GHA `windows-latest`; MSVC toolchain only      |
| Linux x86_64 (musl)          | Tier 2                  | `tst-core` + `tst-pipeline` only  | libsrt-bound crates not supported under musl   |
| Bare-metal `thumbv7em-none-eabihf` | Tier 2 (runtime-gate) | `tst-core`+`tst-pipeline` (sender+receiver) build + QEMU runtime | Cortex-M4F/M7F (STM32F4/F7/H7); `#![no_std]`+`alloc` |
| Bare-metal `riscv32imac-unknown-none-elf` | Tier 2 (runtime-gate) | `tst-core`+`tst-pipeline` (sender+receiver) build + QEMU runtime | RISC-V (e.g. ESP32-P4 bare-metal); `#![no_std]`+`alloc` |
| iOS / Android                | Deferred                | —                                 | See `deferred-features.md`                     |
| Windows MinGW (gcc)          | Deferred                | —                                 | See `deferred-features.md`                     |
| macOS x86_64 (Intel)         | Deferred                | —                                 | See `deferred-features.md`                     |

Cross-compiling Linux x86_64 to aarch64 is not a CI leg, but the `srt-sys`
build supports it; the toolchain recipe is in
[`crates/srt-sys/README.md`](/crates/srt-sys/README.md).

The CI legs behind the Tier 1 rows, from the `build` matrix in
`.github/workflows/ci.yml`:

<!-- BEGIN GENERATED by scripts/gen/doc-tables.sh (targets); do not edit -->
| Target | Runner | Build jobs | Tests on a PR | Tests on main only |
|---|---|---|---|---|
| `linux-x86_64` | `ubuntu-24.04` | `build (linux-x86_64)` | `default` ×3, `no-default` ×3, `all-features` ×3 | — |
| `linux-aarch64` | `ubuntu-24.04-arm` | `build (linux-aarch64)` | `all-features` ×2 | `default` ×2, `no-default` ×2 |
| `macos-arm64` | `macos-15` | `build (macos-arm64)` | `all-features` ×2 | `default` ×2, `no-default` ×2 |
| `windows-msvc` | `windows-latest` | `build (windows-msvc)`, `build (windows-msvc-features)` | `all-features` ×2 | `default` ×2, `no-default` ×2 |
<!-- END GENERATED by scripts/gen/doc-tables.sh (targets) -->

**"Gating" status meaning:** a build or test failure on the platform blocks
merge. On a pull request every platform builds in all three feature modes
and runs the all-features test pass; Linux x86_64 also runs the default and
no-default passes. The remaining passes run on every push to main and in
the nightly `ci-nightly` dispatch, so a platform-specific default-mode
regression is caught in the same push that lands it. All four Tier 1
platforms (Linux x86_64 + aarch64, macOS arm64, Windows MSVC) are gating;
the generated table above lists the exact jobs.

**Bare-metal `no_std` (compile- and runtime-gate):** `tst-core` builds under
`#![no_std]` + `alloc` with `--no-default-features` — the MPEG-TS
mux/demux engine, KLV, the in-crate codec parameter-set parsers, and the
transport traits. The `std` feature (default-on) gates the `net` helpers,
the thread/`Barrier` cancel path, and `serde_json`/`toml` export. CI
compiles the crate for `thumbv7em-none-eabihf` and
`riscv32imac-unknown-none-elf`; a `*-none-*` target has no `std`, so the
build itself is an unconditional guard. Beyond the compile gate, the
embedding binary supplies a `#[global_allocator]`, and on 32-bit cores
`portable-atomic` backs the 64-bit cancel atomic via its `fallback`
implementation (a lock shim over the target's native atomics — no
embedder-supplied hook needed; atomics-less cores such as `thumbv6m`
are not supported). The
bare-metal compile is also exercised at runtime under QEMU on both
architectures (`qemu-system-arm -machine mps2-an386`, thumbv7em; and
`qemu-system-riscv32 -machine virt`, riscv32imac) in CI as end-to-end mux
**and demux** round-trips. `embedded/freertos-srt/` is a separate, shipped
reference product: a full port of libsrt + the MPEG-TS muxer/demuxer onto
FreeRTOS + FreeRTOS-Plus-POSIX + lwIP, with SRT video egress and ingress
CI-hard-gated under QEMU — see
[`/docs/languages/embedded.md`](/docs/languages/embedded.md).

`tst-pipeline`'s sender shells (`MuxSender`/`Sender`/`RawSender`) and
receiver shells (`Receiver`/`DemuxReceiver`/`RawReceiver`) also build
`#![no_std]` + `alloc` under `--no-default-features` and are verified
against the same bare-metal targets. The `Managed*` reconnect wrappers,
`MuxPublisher`, and `ext::pairing` require the default-on `std` feature.

---

## Versions

| Component | Pinned at |
| --- | --- |
| Rust edition | 2024, MSRV **1.93** (`rust-toolchain.toml`). The pin follows a rolling rule: the stable release six behind current at the time of each minor release, re-pinned in that release's version sweep. |
| `libsrt` (Haivision) | **v1.5.7** (`crates/srt-sys/vendor/srt`, git submodule) |
| `mbedTLS` | **v3.6.7** LTS (`crates/mbedtls-src/vendor/mbedtls`, git submodule) |
| `bindgen` | 0.73 (FFI; the `tstrans-srt-sys` and `tstrans-rist-sys` builds) |
| `cbindgen` | 0.29.2 (C header generation; `tst-c` build; held below 0.29.3, whose C23 enum syntax would leave the C11 header) |
| `cc` | 1.9 (the `tstrans-rist-sys` build) |
| `cmake` | upstream-compatible; `pkg-config` discovery first, vendored fallback. A host library is accepted only when `pkg-config --static` resolves it (a `Requires.private` entry without its own `.pc`, as mbedTLS often ships, makes the probe fail), it is at least libsrt 1.5.7 / librist 0.2.20, and, with the `mbedtls` feature on, its static link set contains `mbedcrypto`. Otherwise the vendored copy is built; a build warning names the reason when a host library was found and refused, and nothing is printed when none is installed. |

**Security floors.** libsrt 1.5.7 and librist 0.2.20 are security floors: a host library older than these is never linked. The vendored librist carries four local fixes that no upstream release has: a null check on the Simple-profile RTCP peer, a status return from the PSK decrypt so that a packet that was not decrypted is dropped (upstream delivers it), a receive lockout from undecryptable packets that clears once a fresh nonce rekeys successfully (upstream keeps it until the passphrase is reset), and a per-key budget on the key derivations a received nonce triggers (upstream derives a key for every fresh nonce, so a sender that changes it on every datagram costs the receiver one PBKDF2 per packet). A host librist lacks all four. The floor rises to the first upstream release that carries the PSK fix once one exists; until then `RIST_FORCE_VENDORED=1` selects the fixed copy.

The vendored builds disable libsrt's `ENABLE_HEAVY_LOGGING` (Debug+static
init crash), and force `USE_ENCLIB=mbedtls` when the `mbedtls` feature is
on (default).

---

## SRT transport (`tst-srt`)

### Wire protocol

| Spec / Feature | Status | Notes |
| --- | --- | --- |
| `draft-sharabayko-srt` (IETF SRT v1.5) | ✅ Full | via libsrt 1.5.7; we don't reimplement the wire protocol. |
| `draft-sharabayko-srt-over-quic` | ❌ Out of scope | Upstream is exploratory. |
| Caller / Listener / Rendezvous handshake | ⚙️ Partial | Caller + Listener exposed; Rendezvous reachable via raw `tstrans-srt-sys` only. |
| Live congestion controller (`SRTO_CONGESTION=live`) | ✅ Full | `Congestion::Live` (default). |
| File congestion controller (`SRTO_CONGESTION=file`) | ✅ Full | `Congestion::File`. |
| Message API (datagram-style send/recv) | ✅ Full | `SrtSocket::send` / `SrtSocket::recv`. |
| Stream API (`SRTO_TSBPDMODE=false`, `SRTO_MESSAGEAPI=false`) | ⏳ Planned | Reachable only via `tstrans-srt-sys` today. |
| Bonded sockets / groups (`SRT_GROUP_*`) | ❌ Out of scope | No consumer demand. |
| Async / poll API (`srt_epoll_*`) | ⏳ Planned | Today's API is sync blocking. Reactor is on the roadmap. |

### Encryption (AES-CTR over SRT)

| Item | Status | Notes |
| --- | --- | --- |
| Pre-shared passphrase (10–80 bytes) | ✅ Full | `Passphrase::new` enforces libsrt's range: 10 to 80 bytes of UTF-8. |
| AES-128 key length | ✅ Full | `KeyLength::Aes128`; also what `KeyLength::default()` returns. An unset `key_length` lets libsrt negotiate. |
| AES-192 key length | ✅ Full | `KeyLength::Aes192`. |
| AES-256 key length | ✅ Full | `KeyLength::Aes256`. |
| mbedTLS backend | ✅ Full | Default; statically linked from `crates/mbedtls-src/vendor/mbedtls`. |
| OpenSSL backend | ❌ Out of scope | Add only on consumer ask. |
| Built-in (libsrt's "internal" cryptolib) | ❌ Out of scope | Not used. |
| Encryption disabled (`--no-default-features`) | ✅ Full | Builds without mbedTLS; `ENABLE_ENCRYPTION=OFF`. |

**`mbedtls` vs `tls` — two distinct security mechanisms.** The workspace uses
two Cargo features with similar-sounding names that operate at different layers
and must not be confused:

- **`mbedtls`** (`srt-sys`/`tstrans-srt-sys` feature, default-on) — links the vendored mbedTLS
  3.6.x LTS library into libsrt to provide AES-128/192/256-CTR encryption of
  the SRT channel itself (data-plane wire encryption via `SRTO_PASSPHRASE` /
  `SRTO_PBKEYLEN`). Also used by `tst-rist` for RIST channel encryption. This
  is compile-time link-time crypto built into the SRT/RIST stack; it has
  nothing to do with TLS certificates or the TCP transport layer.

- **`tls`** (`tst-tcp` / `tst-rtp` / `tst-hls` feature) — wires in rustls 0.23
  to provide TLS 1.2 and TLS 1.3 on top of the raw TCP transport layer (`tcps://`,
  `rtsps://`, and HTTPS HLS serving). This is a *transport-layer* security feature — it authenticates
  the TCP connection and encrypts the TCP byte stream. It is independent of any
  SRT or RIST encryption. In `tst-tcp` the `tls` feature is **default-on**
  because TCP transport security is the crate's core value; in `tst-rtp` the
  `tls` feature is **default-off** because RTSP commonly runs plaintext
  (`rtsps://` is an explicit opt-in). The Python wheels enable all of them via
  tst-py's default-on `tls` feature. The two feature names are deliberately
  distinct; no alias links them.

**`tst-rtp`'s `rtsp-server` / `rtsp-server-tls` features — client vs. server,
tokio or not.** `tst-rtp` is a sync facade throughout, with one exception:
`RtspServer` runs an internal tokio Runtime. That Runtime is gated behind
its own feature so client-only consumers (e.g. a mobile UniFFI build
shipping RTP/RTSP client + SRT) get a tokio-free dependency tree.

| Feature | Default | Enables |
| --- | --- | --- |
| `rtsp-server` | ✅ on | `RtspServer` + mounts (the RTSP server, publisher ingest included: ANNOUNCE / RECORD into publish mounts); pulls `tokio` + `tokio-util`. |
| `tls` | ❌ off | Client `rtsps://` (`RtspClient`, and the push client `RtspPush`) via sync rustls — no tokio either way. |
| `rtsp-server-tls` | ❌ off | The server's `rtsps://` TLS acceptor (`tokio-rustls`); implies both `rtsp-server` and `tls` — Cargo has no other way to express "`tls` AND `rtsp-server`". |

`cargo build -p tst-rtp --no-default-features --features tls` is the
tokio-free client-only build (`cargo tree -e normal` has no `tokio` entry).
The C ABI (`tst-c`) enables `rtsp-server` with its `rtp` feature; its
opt-in `tls` feature adds `rtsp-server-tls` (client and server `rtsps://`,
plus `tcps://` and `hlss://` when those transports are on). The JVM and
Python bindings enable `rtsp-server-tls` (they ship the server's TLS
acceptor).

### Tunables (`SrtSocketConfig` / `SrtListenerConfig`)

Each row maps a libsrt option to its safe-Rust accessor. Accessors that
aren't yet wrapped are reachable via `tstrans-srt-sys`.

| libsrt option | Safe field / setter | Status |
| --- | --- | --- |
| `SRTO_PASSPHRASE` | `passphrase: Option<Passphrase>` | ✅ Full |
| `SRTO_PBKEYLEN` | `key_length: Option<KeyLength>` | ✅ Full (`None` leaves `SRTO_PBKEYLEN` unset so libsrt negotiates; see [deferred-features.md](/docs/project/deferred-features.md#keylength--optionkeylength-ergonomics)) |
| `SRTO_LATENCY` | `latency: Option<Duration>` | ✅ Full |
| `SRTO_PEERLATENCY` | `peer_latency` (caller) | ✅ Full |
| `SRTO_RCVLATENCY` | `recv_latency` | ✅ Full |
| `SRTO_RCVBUF` (bytes) | `recv_buf_bytes` | ✅ Full |
| `SRTO_SNDBUF` (bytes) | `send_buf_bytes` (caller) | ✅ Full |
| `SRTO_MAXBW` | `max_bandwidth: MaxBandwidth` | ✅ Full |
| `SRTO_INPUTBW` | `input_bandwidth` (caller) | ✅ Full |
| `SRTO_OHEADBW` | `overhead_bandwidth_pct` | ✅ Full |
| `SRTO_MSS` | `mss: Option<u16>` | ✅ Full |
| `SRTO_PAYLOADSIZE` | `payload_size: Option<u16>` | ✅ Full |
| `SRTO_STREAMID` | `stream_id: Option<StreamId>` | ✅ Full |
| `SRTO_LOSSMAXTTL` | `loss_max_ttl` | ✅ Full |
| `SRTO_TLPKTDROP` | `too_late_packet_drop` | ✅ Full |
| `SRTO_FC` | `flow_window_packets` | ✅ Full |
| `SRTO_PACKETFILTER` | `packet_filter: Option<PacketFilter>` | ✅ Full |
| `SRTO_CONGESTION` | `congestion: Option<Congestion>` | ✅ Full |
| `SRTO_SNDTIMEO` / `SRTO_RCVTIMEO` | `send_timeout` / `recv_timeout` | ✅ Full — with the vendored libsrt a receive timeout shorter than the latency does not hand a message out before its play time; a system libsrt found by pkg-config still does |
| `SRTO_REUSEADDR` (listener) | `reuse_addr: bool` | ✅ Full |
| Backlog (`srt_listen` arg) | `backlog: u32` | ✅ Full |
| `SRTO_PEERIDLETIMEO` | `peer_idle_timeout: Option<Duration>` | ✅ Full — refused below 1 ms and above 2 147 483 ms (libsrt's millisecond field is an i32 after ×1000); URL key `peeridletimeo`; libsrt detects a silent peer no sooner than ≈ 5.1 s |
| `SRTO_CONNTIMEO` | `connect_timeout: Option<Duration>` | ✅ Full — the budget for the whole connect, shared across the resolved addresses and starting after resolution; the dial keeps to the deadline to about 10 ms |
| `SRTO_LINGER` | `linger: Option<Duration>` | ✅ Full |
| `SRTO_SENDER` | `role: Role` (`Receiver` / `Sender`) | ✅ Full — `Sender` sets `SRTO_SENDER=1` for HSv4-peer compatibility. |
| Sender / receiver socket presets | `SrtSocketConfig::sender_defaults()` / `::receiver_defaults()` + `merge_sender_defaults()` / `merge_receiver_defaults()` + `SrtSocketBuilder::sender_defaults()` / `::receiver_defaults()` chain methods | ✅ Full — domain-tuned bundle (`connect_timeout=15s`, `linger=5s` sender / off receiver, `role=Sender` / `Receiver`). Merge-if-default semantics preserve explicit caller values. |
| Per-socket statistics (`srt_bistats`) | `SrtSocket::stats() -> SrtStats` | ⚙️ Partial — flat counter snapshot; finer windowing TBD. |
| All other `SRTO_*` options | — | 🔁 Pass-through via `tstrans-srt-sys` (raw FFI). |

### Packet filters (`SRTO_PACKETFILTER`)

| Filter | Status | Notes |
| --- | --- | --- |
| `fec` (Reed–Solomon ARQ) | ✅ Full | Filter spec passed verbatim; libsrt evaluates it. |
| Custom-name pass-through | ✅ Full | Any value accepted by libsrt 1.5.7. |
| Filter parameter validation | 🟡 Permissive | Length ≤ 512 bytes + ASCII charset enforced; semantics handed to libsrt. |

---

## Container — MPEG-TS

| Spec / Feature | Status | Notes |
| --- | --- | --- |
| MPEG-TS muxer | ✅ Full | `mpegts::mux::Muxer` — multi-program (≤16 programs), multi-stream (≤16 video + ≤16 audio + ≤16 KLV + ≤16 subtitle PIDs per program), H.264/H.265/H.266/AV1 video + MP2/AAC/AC-3 audio + DVB/teletext/CEA-708/WebVTT subtitles + ST 0601 KLV (sync + async per ST 1402), VBR; program list reconfigurable in place (`Muxer::reconfigure`). |
| MPEG-TS demuxer | ✅ Full | `mpegts::demux::Demuxer` — multi-program, lenient by default, four-tier `StrictMode` ladder. Required TS/PSI syntax (scrambling, adaptation-field, zero-length PES, PSI syntax) is validated under the ladder; multi-section PAT is reassembled, multi-section PMT is unsupported. See `mpegts::demux` block below. |
| Single PES/packet KLV embedding (ST 1402.2 Asynchronous) | ✅ Full | Default in `mpegts::mux::MuxerConfig` (`klv_stream_type = PrivateData`, `klv_carries_pts = false`). |
| ST 1402.3 Synchronous metadata stream | ✅ Full | `KlvStreamType::SynchronousMetadata` + `klv_carries_pts = true` in `MuxerConfig`. PMT carries `metadata_descriptor` (0x26, service 0) + `metadata_STD_descriptor` (0x27: input 13 109 × 400 bit/s, buffer 65 KiB, output 0) unless the caller supplies them. A push whose `metadata_service_id` no `metadata_descriptor` of the stream declares is refused (`MuxError::UndeclaredMetadataService`). |
| H.222.0 § 2.12.4.2 sync metadata AU cell wrapping | ✅ Full | `mpegts::au_cell::write_metadata_au_cell` / `read_metadata_au_cell`. Auto-wrapped inside `Muxer::push_klv` for `KlvStreamType::SynchronousMetadata` streams; PTS in PES header per § 2.12.4.1. |
| Variable-length PES splitting | ⏳ Planned | Required for ≥ 65 000-byte KLV records (rare in practice). |
| KLVA registration descriptor (`stream_type 0x06` + `0x05 "KLVA"`) | ✅ Full | Detected/recognised on decode side; emitted by muxer on the KLV PID. A caller Registration on a KLV PID must carry `KLVA` (additional identification info allowed); another format identifier is refused at build. |
| PES and adaptation-field signalling (mux side) | ✅ Full | `data_alignment_indicator` on every AV1, H.265 and H.266 PES (AV1 binding §3.4, TS 101 154 §4.1.6.9); a DTS equal to the PTS is written as PTS only (H.222.0 §2.7.5); `random_access_indicator` on video key frames and on every AAC push that starts at a random access point (TS 101 154 §4.1.5.1), with a PCR there when the AAC PID is the PCR PID; `elementary_stream_priority_indicator` on an AV1 key frame in the binding carriage when its first packet holds the start of the first frame-header or frame OBU (binding §3.4). |
| PSI repetition (mux side) | ✅ Full | PAT + every live PMT each `psi_interval_ms` (default 100) measured on each program's own clock; above 200 ms refused when a program carries KLV (ST 1402). `transport_stream_id` and `psi_version_base` configurable for a producer that replaces another. |
| Audio carriage (mux side) | ✅ Full | MP2 / AAC ADTS / AAC LATM / AC-3; `Muxer::push_audio` / `push_audio_to`; PTS-only PES headers. AC-3 streams auto-emit `registration_descriptor` `format_identifier="AC-3"` per ATSC A/53 Part 3 §5.1 (caller-Registration suppression); the auto `AC-3_audio_stream_descriptor` (tag 0x81) declares ≤ 6 channels, bsid 8, bsmod 0; override with a caller tag 0x81. Optional `iso_639_language_descriptor` auto-emit via `MuxerConfigBuilder::add_audio_with_language(pid, codec, lang)` per ISO/IEC 13818-1 §2.6.18 (caller-tag-0x0A suppression). |
| Audio carriage (demux side) | ✅ Full | Typed `AudioCodec`; raw PES bytes in `SamplePayload::Audio { frames }`. |

---

## Subtitle / caption carriage

Four subtitle / caption codecs ride alongside video / KLV / audio.
All four share PMT `stream_type = 0x06` and disambiguate via
auto-emitted PMT descriptors (`subtitling_descriptor`,
`teletext_descriptor`, or `registration_descriptor` with
`format_identifier` `"VTTC"` / `"GA94"`).

| Codec | Sender | Receiver | Verification |
|---|---|---|---|
| DVB subtitling | ✅ Full | ✅ Full | round-trip + ffprobe |
| DVB teletext | ✅ Full | ✅ Full | round-trip + ffprobe |
| CEA-708 standalone | ✅ Best-effort | ✅ Full | round-trip-only (ffmpeg's CEA-708 path is SEI-embedded) |
| WebVTT-in-TS | ✅ Full | ✅ Full | round-trip + ffprobe |
| CEA-608/708 in SEI | ❌ — | ❌ — | future SEI parsing plan |
| ARIB STD-B24 | ❌ — | ❌ — | deferred (Japan-only) |

Per-program cap: ≤16 subtitle streams (`MAX_SUBTITLE_STREAMS_PER_PROGRAM`).
Subtitle PIDs cannot serve as the PCR PID (too sparse for PCR pacing).
`push_subtitle` payload max: 65527 bytes (PES packet length budget).

### Wire-envelope and descriptor conformance

| Spec / Feature | Status | Notes |
| --- | --- | --- |
| DVB-sub PES envelope (ETSI EN 300 743 §6.2) | ✅ Full | Auto-wrapped inside `Muxer::push_subtitle_to` for `DvbSubtitling` (`data_identifier=0x20` + `subtitle_stream_id=0x00` + segments + `end_of_PES_data_field_marker=0xFF`). Caller passes raw segment bytes. |
| DVB-teletext stuffed PES header (ETSI EN 300 472 §4.2) | ✅ Full | Auto-emitted inside `Muxer::push_subtitle_to` for `DvbTeletext` (45-byte header, `PES_header_data_length=0x24`); the PES data field starts with one `data_identifier` (the caller's, or `0x10` written by the muxer); the tail up to `(N × 184) − 6` `PES_packet_length` is whole stuffing data units (EN 300 472 §4.4). |
| Multi-language single-PID `subtitling_descriptor` (ETSI EN 300 468 §6.2.41) | ✅ Full | `mpegts::descriptors::subtitling_descriptor_multi`. |
| Multi-language single-PID `teletext_descriptor` (ETSI EN 300 468 §6.2.43) | ✅ Full | `mpegts::descriptors::teletext_descriptor_multi`. |
| Subtitle auto-emit suppression on caller-supplied descriptor | ✅ Full | When `MuxerConfigBuilder::stream_descriptors_for_subtitle` supplies a recognized codec marker (`subtitling_descriptor` 0x59 / `teletext_descriptor` 0x56 / VBI teletext 0x46 / `registration_descriptor` with `VTTC` or `GA94` format_identifier), the muxer suppresses its codec-driven auto-emit (mirrors KLVA / AV01 suppression). A marker of another subtitle codec than the one configured, or a DVB subtitling / teletext descriptor that is empty or holds a partial entry, is refused at build; so is a subtitling type outside `0x10..=0x16` / `0x20..=0x26` or a teletext type outside `0x01..=0x05` (`MuxError::UnassignedSubtitleType`). |
| ISO 639 language code casing (EN 300 468) | ✅ Full | `validate_language_code` accepts both lowercase and uppercase 3-letter ASCII alphabetic codes, on audio, subtitling and teletext streams; any other byte is refused (`MuxError::InvalidLanguageCode`). |
| No-PCR-eligible-stream rejection | ✅ Full | `MuxerConfig::validate` rejects programs with no video or audio stream (`MuxError::NoPcrEligibleStream`); KLV/data/subtitle cannot carry PCR — their cadence is too sparse to anchor it. |
| Multi-descriptor `stream_type 0x06` ambiguity (demux) | ✅ Full | `NonConformantIssue::SubtitleDescriptorAmbiguous` surfaced when ≥2 distinguishing descriptors co-exist (subtitling / teletext / `VTTC` / `GA94`); cascade picks first match. |

---

## KLV substrate (`tst-core::klv`)

The generic SMPTE/MISB substrate underneath the typed layers.

| Spec / Feature | Status | Notes |
| --- | --- | --- |
| **SMPTE ST 336** — KLV encoding rules | ✅ Full | Universal Label, BER short/long, BER-OID, local-set / universal-set iterators. |
| **MISB ST 0107.5** — KLV Metadata in Motion Imagery | ✅ Full | Future-proof skip rule (`unknown: Vec<OwnedRawField>`); UL family-versioning helpers. |
| BER short-form length (≤ 127) | ✅ Full | `length::write_ber` / `read_ber`. |
| BER long-form length (1–8 octets) | ✅ Full | Indefinite-length form rejected (not allowed in KLV). |
| BER-OID length (base-128 self-terminating) | ✅ Full | `length::write_ber_oid` / `read_ber_oid`. |
| 16-bit running-sum checksum (ST 0601 §6.8) | ✅ Full | `checksum::checksum_running_sum_16`. |
| **MISB ST 1201.5** — IMAPB integer↔float mapping | ✅ Full | `imapb` matches §7.1.2 / §7.2 forward and inverse; §7.1.3 / §7.2.3 special values (±∞, quiet / signaling NaN, IMAP_BELOW_MINIMUM / IMAP_ABOVE_MAXIMUM, user-defined) modelled both directions via `DecodedImapb::Special(ImapbSpecial)` + `encode_imapb_special`. Typed ST 0903 fields read normal-range values via `DecodedImapb::value()`; a special is kept in `imapb_specials` and leaves the field unset (below minimum and above maximum leave that end of the range in it) of `VmtiLs` / `VTargetPack`, which every ST 0903 encoder writes back. |
| Universal-label introspection | ✅ Full | `UniversalLabel::oid` / `category` / `registry` / `structure` / `version_byte` / `is_st0601_family`. |
| `Iter::local_set` / `Iter::universal_set` | ✅ Full | Universal-set iterator currently exposes `tag: 0` synthetic ID; UL bytes accessor is a future tightening. |
| `OwnedRawField` pass-through | ✅ Full | Unknown / non-typed tags preserved verbatim, round-trip safe. |

### Real-world recovery shapes

Recognised "shape" wrappers the parser handles when KLV PES payloads aren't
plain `[UL][len][body]`:

| Shape | Status | Notes |
| --- | --- | --- |
| Plain ST 0601 record | ✅ Full | `decode` / `decode_unchecked` / `decode_strict` / `decode_strict_compliance`. |
| Wrapped Precision Time Stamp Pack + ST 0601 LS (TRM 0909.4 §7) | ✅ Full | First record decoded via `klv::st0605::decode`, rest via record-iter. |
| ST 1402.2 Synchronous Method 5-byte AU cell header | ✅ Full | Spec-conformant 5-byte parser ships in `mpegts::au_cell::read_metadata_au_cell` per H.222.0 V9 § 2.12.4.2 Tables 2-155+2-156. |
| Broken-checksum captures | ✅ Full | `decode_unchecked` accepts; `decode` rejects with `ChecksumMismatch`. |

---

## KLV — typed MISB ST 0601 (`tst-core::klv::st0601`)

| Spec | Status | Notes |
| --- | --- | --- |
| **MISB ST 0601.19** — UAS Datalink Local Set | ✅ Full | 142 of 143 items typed or structured (see table below); Item 66 (deprecated) stays `unknown`-passthrough by design (ST 0107.5 future-proof skip). |
| ST 0601.19 §6.4 UAS LS UL | ✅ Full | `UniversalLabel::ST_0601_LS`; family check honours version-byte evolution. |
| ST 0601.8-09 (Tag 2 first) | ⚙️ Partial | Wire format accepts any order; `decode_strict_compliance` enforces. |
| ST 0601.8-11 (Tag 1 last) | ⚙️ Partial | Wire format accepts any order; `decode_strict_compliance` enforces. |
| ST 0601.8-12 (Tag 65 required) | ⚙️ Partial | Wire format treats as `Option<u8>`; `decode_strict_compliance` enforces. |
| ST 0601 ISO 646 / 7-bit ASCII string fields (Tags 3, 4, 10–12) | 🟡 Permissive | UTF-8 accepted; corpus is plain ASCII. |
| Linear-range int↔float mapping (§7.5) | ✅ Full | INT_MIN special values produce `Ok(None)`; tag recorded in `sentinel_tags`, not `field_errors`. |
| Big-endian byte / bit ordering (§6.5.1) | ✅ Full | Throughout. |

### Typed ST 0601 items (142 of 143)

Grouped by field section — see `tst_core::klv::st0601` module docs for the
full per-tag breakdown (source of truth; this table tracks it at a
coarser grain to avoid drifting per-tag detail out of sync).

| ID(s) | Group | Status |
| --- | --- | --- |
| 1–4, 10–12, 59, 65 | Identity / time (checksum, UTF-8 identity strings, version, timestamp) | ✅ Full |
| 5–9, 50, 90–91 | Platform state (heading/pitch/roll/airspeed, angle of attack, full-range pitch/roll twins) | ✅ Full |
| 13–20, 75 | Sensor pose & position (lat/lon/altitude, ellipsoid height, FOV, relative azimuth/elevation/roll) | ✅ Full |
| 21–25, 78 | Ranging & frame center | ✅ Full |
| 26–33, 82–89 | Image corners (offset from frame center, and full lat/lon) | ✅ Full |
| 40–46 | Target location & tracking (location, track-gate width/height, CE90/LE90) | ✅ Full |
| 35–38, 49, 53–55 | Weather / atmospheric | ✅ Full |
| 51–52, 56–58, 64, 92–93 | Extended platform state (vertical speed, sideslip, ground speed/range, fuel, magnetic heading, full-range AoA/sideslip twins) | ✅ Full |
| 67–69, 71, 76 | Alternate platform | ✅ Full |
| 79–80 | Sensor velocity | ✅ Full |
| 34, 63, 77 | Coded enums (`IcingDetected`, `SensorFovName`, `OperationalMode`) | ✅ Full — `Other(code)` fallback round-trips unrecognized wire codepoints |
| 39, 60–62, 70, 72, 106–108, 129, 135 | Raw scalar & string items | ✅ Full |
| 96, 103–105, 109, 112–114, 117–120, 132, 134 | Extended-range items (ST 1201.5 IMAPB) | ✅ Full — out-of-range values under `OutOfRangePolicy::Indicator` and producer specials round-trip via `imapb_specials` |
| 110–111, 123–126, 131, 133, 136–137, 139 | Var-length int/enum items (incl. `PlatformStatus`, `SensorControlMode`) | ✅ Full |
| 47 | Generic flag bitfield | ✅ Full |
| 81, 102, 115–116, 121–122, 127–128, 130, 138, 140–143 | Pack & list items (Appendix Table C1 — `ImageHorizonPixels`, `SdccFlpField`, `ControlCommand`, id lists, `CountryCodes`, `WavelengthRecord`, `AirbaseLocations`, `PayloadList`, `WeaponsStore`, `Waypoint`, `ViewDomain`, `MetadataSubstreamId`) | ✅ Full — item 102's `SdccFlpField.bytes` is a sibling-decoded raw pack, parsed via `klv::st1010::decode_sdcc_flp` |
| 48, 73, 74, 94 | Sibling-decoded nested local sets | ✅ Bytes pass-through; typed via `klv::st0102`/`klv::st0806`/`klv::st0903`/`klv::st1204` |
| 95, 97–101 | Named nested-set byte fields (SAR MI / Range Image / Geo-Registration / Composite Imaging / Segment / Amend) | 🔁 Pass-through — dedicated struct field, interior bytes not yet decoded; Items 100 and 101 are multi-use, one entry per occurrence (`segment_local_sets`, `amend_local_sets`) |
| 66 | (deprecated placeholder) | 🔁 Pass-through via `unknown` (permanently, by design) |
| any other tag | forward-compat | 🔁 Pass-through via `unknown` (ST 0107.5 future-proof skip) |

Composite views layered on top: `GeoPoint`, `Attitude`, `FieldOfView`,
`Corners`. They surface `None` if any constituent typed field is missing.
They prefer the full-range, extended and ellipsoid items (ST 0601.8-16,
-17, ST 0601.9-20/-21), say the height's datum through
`sensor_position_datum()` / `frame_center_datum()`, decide each corner
on its own, and end at an item sent as a sentinel or IMAPB special.

### Decode entry points

| Entry point | Checksum | UL gating | Structural rules |
| --- | --- | --- | --- |
| `klv::st0601::decode` | ✅ verified: one, last | accepts any UL | ❌ |
| `klv::st0601::decode_unchecked` | ❌ skipped (width checked) | accepts any UL | ❌ |
| `klv::st0601::decode_strict` | ✅ verified: one, last | requires ST 0601 family | ❌ |
| `klv::st0601::decode_strict_compliance` | ✅ verified: one, last | requires ST 0601 family | ✅ -09/-11/-12, item profile and coded values |

---

## KLV — typed MISB ST 0605 (`tst-core::klv::st0605`)

| Spec / Feature | Status | Notes |
| --- | --- | --- |
| **MISB ST 0605.10 §7** Precision Time Stamp Pack | ✅ Full | `klv::st0605::decode` / `encode`; 26-byte fixed layout. |
| **MISB ST 0807.27** registry row 1061 (UL CRC 23259) | ✅ Full | `UniversalLabel::PRECISION_TIMESTAMP_PACK_UL`. |
| **MISB ST 0603.5 §7.1** microsecond timestamp | ✅ Full | `timestamp_us: u64` (BE). |
| **MISB ST 0603.5 §7.4** Time Status byte | ✅ Full | `TimeStatus(u8)` newtype with `is_locked` / `has_discontinuity` / `is_reverse_jump` / `reserved_bits_valid` accessors. |
| Reserved-bits enforcement (4-0 = `0b11111`) | 🟡 Permissive | `decode` does not enforce; check via `time_status.reserved_bits_valid()`. The `KlvDecodeError::ReservedBitsInvalid` variant is present but not produced by `decode`. |

---

## KLV — typed MISB ST 0903 VMTI (`tst-core::klv::st0903`)

| Spec / Feature | Status | Notes |
| --- | --- | --- |
| VMTI Local Set decode/encode (ST 0903.6) | ✅ Full | Typed top-level `VmtiLs` + per-target `VTargetPack`; 7 nested/sibling LSes (`VMask`, `VTracker`, `VChip`, `VChipSeries`, `VObjectSeries`, Algorithm Series, Ontology Series) pass-through. A zero-length item (`zero_length_tags`) and an ST 1201 special (`imapb_specials`) are kept on the record and written back. Universal Set form deferred. |
| Sibling-layer composition with `klv::st0601` | ✅ Full | ST 0601 Tag 74 stays `Option<Vec<u8>>`; consumers call `klv::st0903::decode` on inner bytes (no coupling between parent and inner decoders). |
| Standalone-PID dispatch | ✅ Full | `VMTI_LS_UL` 16-byte UL constant exposed for VMTI on its own KLV PID (separate from any ST 0601 stream); `decode_standalone` / `decode_standalone_strict` decode such a packet and verify its checksum. |
| `decode` (lenient) | ✅ Full | Tolerates missing tags, malformed sub-records (in `field_errors`), unknown tags (in `unknown` per ST 0107.5 §6). |
| `decode_strict` | ✅ Full | Rejects missing required tags (Tag 4 / Tag 6), duplicates, malformed UTF-8, malformed packs (`KlvDecodeError::St0903InvalidVTargetPack`), and the rules between items the strict encoders apply (`ComplianceViolation`). Conditional-required tags (1, 2, 11, 12, 13) NOT enforced — `decode_standalone_strict` enforces them for the standalone path. |

---

## MPEG-TS demuxer (`tst-core::mpegts::demux`)

| Feature / Type | Status | Notes |
| --- | --- | --- |
| `Demuxer` | ✅ Full | Stateful TS demuxer; `feed` bytes in, `next_event` typed events out, `flush` drains trailing PES on stream end. Bytes need not be 188-aligned. |
| `DemuxerConfigBuilder` / `DemuxerConfig` | ✅ Full | Fluent builder (via `DemuxerConfig::builder()`) + plain-struct config form. |
| `DemuxEvent::ProgramMap` | ✅ Full | Emitted on PAT/PMT discovery and version-bump; carries `program_number`, `pcr_pid`, `pmt_pid`, `streams`, `klv_links`. |
| `DemuxEvent::Sample` | ✅ Full | Generic ES sample; payload typed for video / audio / subtitle, `Unknown` for unrecognized stream_types. |
| `DemuxEvent::Metadata` | ✅ Full | Standalone metadata events; `MetadataKind::KlvSyncAuCell { metadata_service_id, sequence_number, cell_fragment_indication, decoder_config_flag, random_access_indicator, was_reassembled, cell_count }` (7 fields per H.222.0 § 2.12.4.2 Table 2-156 + multi-cell reassembly state), `KlvAsync` (bare LS), `Unknown(u8)`. |
| `DemuxEvent::Discontinuity` | ✅ Full | `ContinuityJump`, `PesOversize`, `PesTotalOversize`, `AdaptationFieldFlag`. |
| `DemuxEvent::NonConformant` | ✅ Full | Lenient-mode signal for spec violations; converts to fatal in strict modes. |
| H.264 NAL split (stream_type 0x1B) | ✅ Full | Annex-B start codes stripped; `NalUnit::H264 { nal_type, ref_idc, payload }`. Emulation-prevention bytes preserved. |
| H.265 NAL split (stream_type 0x24) | ✅ Full | `NalUnit::H265 { nal_type, layer_id, temporal_id_plus1, payload }`. |
| H.266 NAL split (stream_type 0x33) | ✅ Full | `NalUnit::H266 { nal_type, layer_id, temporal_id_plus1, payload }`. |
| AV1 OBU split (stream_type 0x06 + AV01 registration) | ✅ Full | LEB128 `obu_size` consumed; `Obu { obu_type, extension, payload }`. Disambiguates from KLV-async via `format_identifier`. |
| Async KLV (stream_type 0x06 + KLVA) | ✅ Full | Detected via registration descriptor `KLVA`; emitted as `KlvAsync`. |
| Sync KLV (stream_type 0x15) | ✅ Full | H.222.0 § 2.12.4.2 5-byte `Metadata_AU_cell` header parsed; PES PTS surfaced on the parent event (per § 2.12.4.1). |
| Stream type / shape mismatch (sync↔async fallback) | ✅ Full | When PMT and wire shape disagree (e.g. 0x15 PID with bare KLV), demuxer classifies on actual shape and emits `StreamTypeMismatch{Sync,Async}On*Pid` non-conformance. PES PTS preserved. |
| `metadata_descriptor` parser | ✅ Full | KLV→video link emitted in `ProgramMap.klv_links` as `LinkSource::Declared`. |
| KLV link inference (single video + single KLV) | ✅ Full | `LinkSource::Inferred` when no descriptor but topology is unambiguous. |
| `DemuxerConfigBuilder::link_klv` override | ✅ Full | Caller-supplied klv→video PID link (`LinkSource::Override`). |
| `DemuxerConfigBuilder::treat_as` override | ✅ Full | Caller-supplied `StreamKind` override per PID — overrides the PMT-derived kind. |
| PES reassembly cap (`pes_cap_per_pid`) | ✅ Full | Default 4 MiB per-PID; overflow surfaces as `Discontinuity::PesOversize`. |
| PES reassembly cap (`pes_cap_total`) | ✅ Full | Default 64 MiB aggregate; overflow surfaces as `Discontinuity::PesTotalOversize`. |
| Sync recovery (HUNT/VERIFY/LOCKED) | ✅ Full | Internal syncer state machine; ~6 KiB search window, then `DemuxError::Unrecoverable`. |
| `StrictMode::Off` (lenient default) | ✅ Full | `NonConformant` events surface as data; receive loop continues. |
| `StrictMode::TimingOnly` | ✅ Full | Hard-fail on `PcrAnomaly`, `PtsAnomaly`, `MissingRequiredPts` (0.7 s PTS-spacing rule; per PES for DVB subtitles and synchronous KLV), `PcrMalformed`, `PsiChecksumMismatch`; a damaged PES is dropped from delivery. `PusiMidPes` is vestigial — not currently emitted. |
| `StrictMode::DescriptorsOnly` | ✅ Full | Hard-fail on `MissingMetadataDescriptor`, `StreamTypeMismatch{Sync,Async}OnPid`; a damaged PES is dropped from delivery. |
| `StrictMode::Full` | ✅ Full | Hard-fail on every `NonConformantIssue` variant including future-added ones; except PAT multi-section (table_id 0x00), which degrades to a surface-only event ("don't blame the sender"); a damaged PES is dropped from delivery and `MalformedPes` rejects. |
| KLV-mismatch event coalescing | ✅ Full | One `StreamTypeMismatch*` event per (PID, PMT version); avoids flooding. |
| PSI version-bump detection | ✅ Full | Re-emits `ProgramMap` only on PMT/PAT version change. |
| PSI multi-section PAT (H.222.0 §2.4.4.5) | ⚙️ Partial | Multi-section PAT reassembled per §2.4.4.5; multi-section PMT is not supported (rejected with `PsiMultiSectionUnsupported`). Under `StrictMode::Full` a multi-section PAT degrades to a surface-only event (never a hard fail); PMT still hard-fails. |
| `pts_to_duration` helper | ✅ Full | 90 kHz ticks → `std::time::Duration`. |
| Multi-program TS | ✅ Full | Multi-PMT; one `ProgramMap` event per program + on PAT/PMT version bumps; `StreamInfo.program_number` on every `Sample`/`Metadata` event; PAT version diffing drops disappeared programs; `NonConformantIssue::PidReusedAcrossPrograms` on cross-program PID collision. |
| Subtitle classification on `stream_type 0x06` | ✅ Full | Cascade: subtitling/teletext/`VTTC`/`GA94` descriptors → `Subtitle` payload; KLV cases unchanged when no subtitle descriptor present. |
| AV1 / H.266 codec variants on `VideoCodec` | ✅ Full | Recognized and tagged on `SamplePayload::Video.codec`. The opt-in `split_video(&raw, codec, av1_carriage.unwrap_or_default())` returns `VideoPayload::Nals(_)` for `H266` (`stream_type=0x33`) and `VideoPayload::Obus(_)` for `Av1` (`stream_type=0x06` + AV01 registration). |
| Typed SPS/VPS/PPS payload parser | ✅ Full | `codec::h264` / `codec::h265` / `codec::h266` for NAL-shaped codecs; `codec::av1` for OBU-shaped. See `codec` block below. |
| Sync-KLV ↔ video AU pairing helper | ❌ Out of scope | Pairing is a consumer-domain decision; the cookbook's [Pairing recipes](/docs/cookbook/index.md) are the canonical patterns (the opt-in `ext::pairing::Pairer` helper is below). |

## Pipeline composition (`tst-pipeline`)

### Send side

| Feature / Type | Status | Notes |
| --- | --- | --- |
| `MuxSender<T>` | ✅ Full | Composes `Muxer` + `Transport` for the canonical NAL+KLV → TS → SRT path. Internally synchronized; transient transport failures buffer in-flight bytes, delivered by the next successful send or a fallible `finish()` (prompt `close()` and final `Drop` drains are best-effort). |
| `Sender<T>` | ✅ Full | Pre-muxed TS bytes → SRT with sync framing/recovery. 3-byte sync verify, 7-packet bundling, RECOVER + STRICT modes. |
| `RawSender<T>` | ✅ Full | Byte-blind one-shot sender. One `send` call = one SRT message; size-cap validation at construction. |
| `ManagedTransport<T>` | ✅ Full | Reconnect + gap-buffer decorator over any `Transport`. Reconnect on the caller's thread by default (`ReconnectMode::Blocking`), or opt-in to a per-outage background worker thread (`ReconnectMode::Background`) so `send_bytes` doesn't wait on backoff or factory calls; drop-oldest-message overflow policy; single-thread receiver; opt-in silent-peer detection (`with_silent_peer_timeout`, or the `x-silentpeertimeout` URL key on a managed SRT sender, Provisional): the connection is abandoned and re-dialled when the peer has answered no send for the window. |
| Multi-stream / multi-program `MuxerConfig` | ✅ Full | ≤16 programs, ≤16 video + ≤16 KLV streams per program; standalone-sub-builder shape — `MuxerProgramConfigBuilder::new(N, pmt_pid)` + `add_video(...)` / `add_klv(...)` + `build()`, then bound onto `MuxerConfigBuilder::add_program(...)`; opaque handles from `video_handles_for_program(N)` / `klv_handles_for_program(N)`; `push_video_to(handle, …)` / `push_klv_to(handle, …)` on `Muxer`; `send_video_to(handle, …)` / `send_klv_to(handle, …)` on `MuxSender`. Single-program single-stream callers keep the old flat API unchanged. |

### Receive side

| Feature / Type | Status | Notes |
| --- | --- | --- |
| `DemuxReceiver<R>` | ✅ Full | `RecvTransport → Receiver → Demuxer` shell. `recv_event` → `DemuxEvent`; auto-flushes demuxer on `Closed`. Implements `Iterator<Item = Result<DemuxEvent, DemuxReceiverError>>`. |
| `Receiver<R>` | ✅ Full | Pull bytes from a `RecvTransport`, run TS sync recovery, emit 188-byte aligned packets via `next_packet`. |
| `RawReceiver<R>` | ✅ Full | One `recv_one` call returns one owned byte vec — no TS framing or demux. |
| `ManagedRecvTransport<R>` | ✅ Full | Reconnect decorator for the receive direction. No gap buffer (recv-side bytes that never arrived can't be replayed); restarts on `Closed` / `Broken` per `ReconnectPolicy`. |
| `RecvTransport` trait | ✅ Full | Receive-side counterpart to `Transport`: `recv_bytes`, `max_payload`, `is_alive`, `close`, plus the defaulted `cancel_handle`. Implemented by `SrtTransport`, `TcpTransport`, `RtpRecvTransport`, `UdpRecvTransport`, `RistRecvTransport`, the `ManagedRecvTransport<R>` decorator, and any consumer-side mock. `cancel_handle` is overridden by every transport — on the send trait by `SrtTransport` / `RtpTransport` / `TcpTransport` / `UdpTransport` / `RistTransport` and on this receive trait by `SrtTransport` / `RtpRecvTransport` / `TcpTransport` / `UdpRecvTransport` / `RistRecvTransport`, so shells and the managed wrappers see it either way; `ManagedRecvTransport<R>` overrides it unconditionally (its own cancel latch works even around an uncancellable inner). A call parked when the handle fires returns `TransportError::ExplicitClose` on all of them. See [`srt-cancel-handle.md`](/docs/reference/srt-cancel-handle.md). |
| `SrtTransport` impl `RecvTransport` | ✅ Full | Same `SrtTransport` wrapper handles both send and receive directions on a connected SRT `SrtSocket`. |
| `DemuxReceiver::ts_bytes_demuxed` + `Receiver`/`Demuxer` composition | ✅ Full | Count of the aligned TS bytes fed to the demuxer that never waits on the receive slot (Rust, C, Python, JVM); raw access by composing `Receiver` with `Demuxer::feed_aligned`. |
| `DemuxReceiver::with_demux_options` | ✅ Full | Construct a receiver around a custom `DemuxerConfig` (e.g. strict mode, PES caps, link overrides). |
| Stream-end contract | ✅ Full | `TransportError::Closed` → iterator termination after `Demuxer::flush`. `Broken` → `DemuxReceiverError::Transport(Broken(_))`. `Demux` → strict-mode rejection or malformed PES. |
| Receive-side gap buffer | ❌ Out of scope | Receive-side bytes that never arrived can't be replayed; no symmetric counterpart to `ManagedTransport`'s gap buffer. |

### Pairing (`tst_pipeline::ext::pairing`)

| Surface | Status |
|---|---|
| Rust API (`Pairer::with_config`, `Pairer::last_before_pts`, `feed`/`flush`/`stats`) | Shipped |
| C ABI exposure | Deferred — see `deferred-features.md`, "`pipeline::ext::pairing` C ABI exposure" |
| Python exposure | Shipped — `tstrans.pipeline.Pairer` |
| JNI exposure | Shipped — `org.tstrans.pipeline.Pairer` |
| UniFFI exposure | Deferred with the planned `tst-uniffi` crate |

### Receive-side entry points

The five transports split into two models: **connectionless** transports expose
a single one-shot factory (`listen`) that binds a socket and serves as the
receive transport for its lifetime, while **connection-oriented** transports
expose a `SrtListener` that loops over `accept` / `accept_blocking` to hand back
one dedicated transport per inbound peer. There is deliberately no
`TcpRecvTransport::listen` convenience wrapper: such a wrapper would accept
only the first connection and discard the listener, which is almost never the
right behaviour for a TCP server. `TcpListener::from_url` is the URL-style
constructor for the TCP listener; callers call `accept_blocking` once per peer.

| Transport | Model | Constructor | Argument | Yields |
|-----------|-------|-------------|----------|--------|
| UDP | Connectionless | `UdpRecvTransport::listen` | `url: &str` (`udp://@host:port`) | `UdpRecvTransport` |
| RTP | Connectionless | `RtpRecvTransport::listen` | `url: &str` (`rtp://host:port`) | `RtpRecvTransport` |
| RIST | Connectionless | `RistRecvTransport::listen` | `url: &str` (`rist://@host:port`) | `RistRecvTransport` |
| TCP | Connection-oriented | `TcpListener::from_url` / `TcpListener::bind` → `accept_blocking` | url (`tcp://…?listen=1`) / `SocketAddr` | one `TcpTransport` per accepted peer |
| SRT | Connection-oriented | `SrtListenerBuilder::bind` / `SrtListener::bind_with` → `accept` → `SrtTransport::new` | addr / config+addr | one `SrtTransport` per accepted peer |

---

## Codec parameter set parsing (`tst-core::codec`)

Stateless typed parsers for codec parameter sets. The demuxer event surface
is unchanged — NAL bytes surface as `NalUnit` with raw RBSP. Consumers call
these parsers explicitly when they need typed fields (resolution, profile,
level, color, frame rate). See [`guide-codec.md`](/docs/guides/codec.md).

| Codec | Rust core | C ABI |
| --- | --- | --- |
| H.264 SPS / PPS (`codec::h264`) | ✅ Full | ❌ Deferred |
| H.265 VPS / SPS / PPS (`codec::h265`) | ⚙️ Partial | ❌ Deferred |
| H.266 VPS / SPS / PPS (`codec::h266`) | ⚙️ Partial (VPS+SPS+PPS) | ❌ Deferred |
| AV1 Sequence Header + Frame Header light (`codec::av1`) | ⚙️ Partial | ❌ Deferred |

**H.264 notes:** hand-rolled per spec; `parse_sps` / `parse_pps` /
`parse_parameter_sets`; partial-success-tolerant on combined call; strict on
per-set functions. 13/13 corpus fixtures matched ffprobe.

**H.265 notes:** hand-rolled per spec; `parse_vps` / `parse_sps` / `parse_pps` /
`parse_parameter_sets`. Full short-term RPS walker per H.265 §7.3.7 / §7.4.8
(mirrors ffmpeg's `ff_hevc_decode_short_term_rps`) walks past
`num_short_term_ref_pic_sets > 0` SPSes; tracks `NumDeltaPocs[]` for
`inter_ref_pic_set_prediction_flag` inheritance. VUI timing (§E.2.1) is
fully walked — `frame_rate` is recovered from `num_units_in_tick` /
`time_scale` when `vui_timing_info_present_flag = 1`, and divided by
`vui_num_ticks_poc_diff_one_minus1 + 1` (then reduced) when
`vui_poc_proportional_to_timing_flag` signals more than one clock tick per
POC step (§E.3.1; this takes POC to advance by 1 per output picture); a zero
timing field, or a reduced pair that does not fit 32 bits, gives no rate.
Known limitation:
bails with `CodecParseError::EngineError` on
`sps_scaling_list_data_present_flag = 1` SPSes — a parser gap (the
`scaling_list_data()` syntax at H.265 §7.3.4 is not yet walked), not a
profile-level rejection; conformant Main 10 HDR streams routinely set
this flag.

**H.266 notes:** hand-rolled per H.266 V4 §7.3 / §7.4; `parse_vps` /
`parse_sps` / `parse_pps` / `parse_parameter_sets`. Full SPS body walk
(entropy_coding_sync, POC config, partition constraints, ref_pic_list_struct,
virtual boundaries, general_timing_hrd_parameters) recovers `frame_rate`
(from `num_units_in_tick` + `time_scale` in `general_timing_hrd_parameters`
— H.266 moves timing OUT of VUI vs. H.265; divided by the highest sublayer's
`elemental_duration_in_tc_minus1 + 1`, then reduced, when that sublayer has a
fixed picture rate and the value is above 0), and `parse_h266_vui` walks the
VUI syntax H.266 takes from H.274 §7.2 to recover `ColorInfo` (primaries +
transfer + matrix via H.273). Long-term entries coded in the SPS's reference
picture lists are read. The VUI is read inside its declared
`sps_vui_payload_size_minus1 + 1` RBSP bytes; a `sps_vui_payload_size_minus1`
above 1023 (a VUI over 1 024 bytes), a set
`sps_vui_alignment_zero_bit` or a tail without its marker bit is refused. The
light slice header reports no `pic_order_cnt_lsb` (the POC is in the picture
header) and refuses a `nal_unit_type` above 31. APS NALs (types 17 / 18), Picture Header
NALs (type 19), and multi-layer streams (`nuh_layer_id != 0`) pass through
unparsed. Bails `UnsupportedProfile` on
`sps_subpic_info_present_flag = 1` / `sps_scaling_list_data_present_flag = 1`
(rare; not in reference encoder defaults). Empirical note: real VVenC
default-preset output does NOT emit a VUI block — `color_info` stays `None`
on those fixtures (recovery happens via the SPS body, not VUI); with `-vui 1`
VVenC 1.14.0 writes one (fixture `h266_320x240_vvenc_vui_sps.bin`: BT.709,
full range, chroma location 0, SAR 12:11).

**AV1 notes:** OBU-shaped (not NAL-shaped); `parse_sequence_header` /
`parse_frame_header_light` / `parse_obu_stream`. `Av1FrameHeaderLight`
surfaces `frame_type` + `show_frame` + `show_existing_frame` only
(`frame_type` is 255, `Av1FrameHeaderLight::FRAME_TYPE_UNKNOWN`, for a
`show_existing_frame` header);
`frame_size` is always `None` (full per-frame decode requires reference-
frame management beyond this parser's scope). Operating points beyond 0
walked but not surfaced. Tile Group / Metadata / Padding OBUs pass through
as `Obu { obu_type, payload, .. }` without further parsing.

### Audio frame parsing

| Codec | Status | Module |
|---|---|---|
| MPEG-1/2/2.5 Layer I/II/III | ✅ Full (Rust core) | `codec::mpegaudio` |
| AAC ADTS | ✅ Full (Rust core) | `codec::aac` |
| AAC LATM | ⚙️ Partial | `codec::aac::latm` — LOAS/LATM sync validator (`validate_latm_sync`); full `audioMuxElement` decode deferred. |
| AC-3 | ✅ Full (Rust core) | `codec::ac3` — syncframe parser (`parse_syncframe` / `Ac3SyncInfo`). E-AC-3 (Annex E, `bsid ≥ 11`) rejected as unsupported. |

The frame parsers surface header-level metadata (sample rate, channel
count, layer/profile, frame length, samples per frame, has-CRC). They
do not decode audio content or verify CRCs. C ABI exposure is deferred.

---

## C ABI (`tst-c`)

| Feature | Status | Notes |
| --- | --- | --- |
| `tst_muxer_t` standalone utility | ✅ Full | open/push_video/push_klv/pull/close. Internally synchronized; data-path callable from multiple threads. |
| `tst_mux_sender_t` (plain L1) | ✅ Full | NAL+KLV in, TS+SRT out via `SrtTransport`. Internally synchronized. |
| `tst_managed_mux_sender_t` (managed L2) | ✅ Full | reconnect + gap buffer over `ManagedTransport<SrtTransport>`; retries on the caller's thread by default, or on a background worker with `tst_reconnect_policy_set_mode(.., TST_RECONNECT_MODE_BACKGROUND)`. |
| `tst_sender_t` / `tst_managed_sender_t` | ✅ Full | pre-muxed TS bytes in; sync framing/recovery (RECOVER auto-resync + STRICT fail-fast); `_get_stats` accessor. |
| `tst_raw_sender_t` / `tst_managed_raw_sender_t` | ✅ Full | one `_send` call = one outbound SRT message. `TST_E_TOO_LARGE` on `len > SRTO_PAYLOADSIZE`. |
| Opaque builder configs | ✅ Full | `tst_mux_config_t`, `tst_sender_config_t`, `tst_raw_sender_config_t`, `tst_reconnect_policy_t`. Internally cloned by `_open`; caller frees independently. |
| Thread-local last-error idiom | ✅ Full | `tst_get_last_error()` + `tst_get_last_error_str()`; one `TST_E_*` code per failure shape (the `TstError` enum in `tstrans.h`; see [`binding-authors.md`](/docs/reference/binding-authors.md) for the mapping contract). |
| `TST_VERSION_MAJOR` / `MINOR` / `PATCH` macros | ✅ Full | Compile-time `#define`s in `tstrans.h`. |
| Lifecycle (`_open` / `_close`) | ✅ Full | `_open` returns NULL on failure with last-error set; `_close` is NULL-safe (no-op on NULL); after a successful close the pointer is invalid and calling close again on the same non-null pointer is undefined behavior. Concurrent close-from-multiple-threads on the same live pointer is also UB — bindings must coordinate close against data-path use. |
| URL parsing | ✅ Full | `srt://host:port?key=value&...` — IPv4 / DNS / bracketed IPv6 hosts plus the libsrt-URL Group 1 vocabulary (`streamid` / `passphrase` / `latency` / `payloadsize` / `congestion` / `conntimeo` / `linger` / `udprcvbuf` / `udpsndbuf` / etc.) plus a handful of ffmpeg-style aliases (`pkt_size`, `payload_size`, `srt_streamid`, `tsbpddelay`, `smoother`, `ffs`, `connect_timeout`, `recv_buffer_size`, `send_buffer_size`). See "FFmpeg URL interop quirks" below for unit divergence. |
| Stats accessors | ✅ Full | Sender side: `tst_muxer_get_stats` / `_reset_stats`; `tst_mux_sender_*` and `tst_managed_mux_sender_*` (get + reset); `tst_sender_*` and `tst_managed_sender_*` (get + reset); `tst_raw_sender_*` and `tst_managed_raw_sender_*` (get + reset). Receiver side: `tst_raw_receiver_get_stats`, `tst_receiver_get_stats`, `tst_demux_receiver_get_stats` + `tst_demux_receiver_get_stream_codec_stats`, plus `_get_socket_stats` for SRT-level counters. `tst_sender_stats_t` + `tst_muxer_stats_t` + `tst_raw_send_stats_t` + `tst_raw_recv_stats_t` + `tst_receiver_stats_t` + `tst_demux_receiver_stats_t` + `tst_stream_codec_stats_t` + `tst_socket_stats_t` `repr(C)` types. |
| Multi-stream `mpegts::mux` fan-out | ✅ Full | `tst_video_stream_handle_t` / `tst_klv_stream_handle_t` typedefs (transparent `uint32_t`); `tst_mux_config_add_video_stream` / `_add_klv_stream` return handles at config time; `_video_to(handle, ...)` / `_klv_to(handle, ...)` siblings on `tst_muxer_t`, `tst_mux_sender_t`, and `tst_managed_mux_sender_t` (≤16 video + ≤16 KLV streams per program — same caps as the Rust core). Single-target entry points (`tst_*_send_video` / `_send_klv`) keep their signatures and surface `MuxError::AmbiguousTarget` as `TST_E_INVALID_USAGE` on multi-stream muxers. The `Sender` / `RawSender` variants don't carry a `Muxer`, so multi-stream is N/A there. |
| Multi-program `mpegts::mux` config | ✅ Full | `tst_program_handle_t` (transparent `uint32_t`); `tst_mux_config_add_program` returns a handle; `tst_mux_config_add_video_stream` / `_add_klv_stream` (and the audio, subtitle and data siblings) take that handle as their `program` argument to scope a stream to a program; ≤16 programs per muxer config. |
| Multi-program demux at the C ABI | ✅ Full | `tst_demux_receiver_t` ships today (`tst_demux_receiver_open` / `_recv_event` / `_get_stats` / `_get_stream_codec_stats` / `_close`); typed `tst_event_t` carries the same `DemuxEvent` shapes the Rust API emits, including multi-program PAT/PMT events. Pairs with `tst_raw_receiver_*` and `tst_receiver_*` for callers that want bytes or TS packets without the demux step. |
| cbindgen-generated `tstrans.h` | ✅ Full | Committed at `bindings/c/include/tstrans.h`; CI verifies no drift via `bindings/c/tests/abi/header_drift.rs`. |
| Exported-symbol list | ✅ Full | `bindings/c/abi-symbols.txt` lists every exported symbol; `scripts/check/c/abi-symbols.sh` diffs it against the build's `nm -D` output, so an unprefixed name or a leaked `srt_*` / `SRT_*` symbol (the statically linked libsrt stays hidden) fails CI. Against the previous release tag it also refuses removed names and names added without a minor-version bump. |
| `pkg-config` metadata | ✅ Full | `tstrans.pc` generated by `build.rs` from `tstrans.pc.in`; substitutes `@VERSION@` and `@PREFIX@`. |
| Static-link discipline | ✅ Full | libsrt + mbedTLS (and librist when enabled) statically embedded into `libtstrans.so` and `libtstrans.a`; the C++ runtime stays dynamic (`ldd libtstrans.so` shows libstdc++ / libgcc_s / libm / libc; a static-archive consumer links the C++ runtime — `-lstdc++`, or `-lc++` on macOS — as the `Libs:` line of `tstrans.pc` says). |
| Distribution artifacts | ✅ Full | `libtstrans.so` + `libtstrans.a` + `tstrans.h` + `tstrans.pc`. The qualification run (`release-qualify.yml`) builds `tstrans-c-<version>-linux-x86_64.tar.gz` and, on a `v*` tag push with a GO record, attaches it to the draft GitHub Release with the rest of the qualification bundle. |
| End-to-end C smoke test | ✅ Full | `bindings/c/tests/smoke.c` compiled by `cc` and linked against the cdylib at test time; exercises muxer push/pull + every NULL-close path + invalid-URL last-error. |
| Live-socket roundtrip test | ✅ Full | `bindings/c/tests/receiving/live_pair.rs` binds a real `SrtListener` on 127.0.0.1, connects `tst_mux_sender_t`, sends a NAL, asserts the listener receives a TS sync byte. |
| Multi-platform Tier 1 | ✅ Full — Linux x86_64 + aarch64 + macOS arm64 + Windows MSVC all gating | See "Build targets" section at top of this document. |
| Pre-emptive close cancellation while parked in libsrt | ✅ Full | `Sender::close()` (and the underlying `SrtSocket::cancel_handle()`) atomically closes the SRT handle from any thread, unblocking a peer thread parked in `srt_sendmsg`/`srt_recvmsg`. See [`pipeline.md`](/docs/guides/pipeline.md). |

---

## FFmpeg URL interop quirks

`ts-transformer` follows the libsrt-URL canonical conventions
(`srt-live-transmit`, OBS, mediamtx, gstreamer's `srtsink`/`srtsrc`,
Haivision Connect). FFmpeg's `srt://` protocol diverges in a few unit
conventions; users copying URLs between tools should be aware.

| URL key | FFmpeg unit | ts-transformer unit | Notes |
| --- | --- | --- | --- |
| `latency` | µs | ms | ts-transformer warns when value ≥ 10 s (likely paste from ffmpeg URL). |
| `rcvlatency` | µs | ms | Same warning. |
| `peerlatency` | µs | ms | Same warning. |
| `snddropdelay` | µs | (deferred) | Currently rejected as unsupported. |

When migrating an ffmpeg pipeline URL to ts-transformer, divide the latency
values by 1000.

ffmpeg-style key aliases honored by ts-transformer (zero new functionality —
just alternate spellings of existing keys): `pkt_size` / `payload_size`
(→ `payloadsize`), `srt_streamid` (→ `streamid`), `tsbpddelay` (→
`latency`), `smoother` (→ `congestion`), `ffs` (→ `fc`),
`recv_buffer_size` / `send_buffer_size` (→ `udprcvbuf` / `udpsndbuf`),
`connect_timeout` (→ `conntimeo`).

---

## Standards reference — what we cite vs. what we implement

The MISB / SMPTE / IETF documents that bear on `ts-transformer`. The
"Implemented?" column reflects what `ts-transformer` does, not what the spec
covers.

| Spec | Title | Implemented? |
| --- | --- | --- |
| **SMPTE ST 336** | Data Encoding Protocol Using Key-Length-Value | ✅ KLV substrate in `klv::pack` / `klv::length` / `klv::universal_label` |
| **MISB ST 0102.12** | Security Metadata Universal & Local Sets | ✅ LS form — typed decode + encode (`klv::st0102`); Universal Set form deferred |
| **MISB ST 0107.5** | KLV Metadata in Motion Imagery | ✅ Future-proof skip rule, UL family helpers |
| **MISB ST 0601.19** | UAS Datalink Local Set | ✅ 142 of 143 items typed or structured (see table above) |
| **MISB ST 0603.5** | Time Stamping Motion Imagery | ✅ For ST 0605 Time Status byte |
| **MISB ST 0604.6** | Time Stamping & Transport in MISB Motion Imagery | ⚙️ Opt-in — `Muxer::push_video_misp_to` / `MuxSender::send_video_misp_to` splice the MISP SEI (H.264 + H.265); `codec::misp_time::extract` recovers it. Commercial Time Stamp (UTC wall-clock SEI) and H.262/AV1/H.266 variants deferred. See [`stanag-4609.md`](/docs/reference/stanag-4609.md). |
| **MISB ST 0605.10** | Encoding & Inserting Time Codes / Stamps | ✅ Precision Time Stamp Pack |
| **MISB ST 0607.5** | UAS Datalink LS Time-Stamped Records | 🔁 Pass-through; not exercised by corpus |
| **MISB ST 0805.1** | KLV to Cursor-on-Target (CoT) Conversions | ✅ `klv::st0805::{platform_position_xml, sensor_point_of_interest_xml}` — Platform Position + Sensor Point of Interest CoT events from a decoded ST 0601 LS; deterministic `uid`s (`platform_uid`/`spi_uid`) and fixed attribute order for byte-stable replay. Rust, Python, and JVM (the C ABI types ST 0601 only — the `tst_st0601_*` family, ABI 0.21 — so this set is Rust / Python / JVM). |
| **MISB ST 0806.4** | Remote Video Terminal (RVT) Local Set | ✅ `klv::st0806::{decode, decode_standalone, encode_to_vec, encode_to_vec_standalone}` — RVT LS + POI/AOI/User-Defined nested LSs; embedded via ST 0601 Tag 73 and standalone UL + CRC-32/MPEG-2 form. Rust, Python, and JVM (the C ABI types ST 0601 only — the `tst_st0601_*` family, ABI 0.21 — so this set is Rust / Python / JVM). |
| **MISB ST 0807.27** | KLV Metadata Registry | ⚙️ Used as canonical source for UL constants |
| **MISB ST 0902.8** | Motion Imagery Sensor Minimum Metadata Set | ⚙️ Opt-in validator — `klv::st0601::validate_mismms` returns a `Vec<MismmsViolation>` per record; stream-level cadence tracker deferred. See [`stanag-4609.md`](/docs/reference/stanag-4609.md). |
| **MISB ST 0903.6** | Video Moving Target Indicator (VMTI) | ✅ LS form — typed top-level (`VmtiLs`) + per-target (`VTargetPack`) decode + encode (`klv::st0903`); 7 nested/sibling LSes pass-through (typed layers deferred); Universal Set form deferred |
| **MISB ST 1010.3** | Standard Deviation and Correlation Coefficient, Floating-Point (SDCC-FLP) | ✅ `klv::st1010::{decode_sdcc_flp, encode_sdcc_flp_mode2}` — Mode 1 (foreign/defensive parse) and Mode 2 (encode) + sparse bit-vector; general-purpose, also used by ST 0601 Tag 102 (`sdcc_flps`) |
| **MISB ST 1201.5** | IMAPB / IMAPA Floating-Point Mapping | ✅ §7.1.2 / §7.2 + §7.1.3 / §7.2.3 special values (`ImapbSpecial`, encode + decode); IMAPA form deferred |
| **MISB ST 1204.3** | Motion Imagery Identification System (MIIS) Core Identifier | ✅ `klv::st1204::{decode, encode_to_vec}` + ST 0601 Tag 94 (`miis_core_id`). Rust, Python, and JVM (the C ABI types ST 0601 only — the `tst_st0601_*` family, ABI 0.21 — so this set is Rust / Python / JVM). See [`stanag-4609.md`](/docs/reference/stanag-4609.md). |
| **MISB ST 1303.2** | Multi-Dimensional Array Pack (MDAP) | ❌ Out of scope (no ST 0903 consumer) |
| **MISB ST 1402.2** | KLV in MPEG-2 Transport Streams | ✅ Async (0x06) + sync (0x15) modes in both `mpegts::mux` (encode) and `mpegts::demux` (decode) |
| **MISB ST 1607.2** | Constructs to Amend / Segment KLV | ❌ Out of scope (no multi-PES KLV in corpus) |
| **MISB ST 1910.1** | KLV in CMAF emsg boxes (HLS/DASH delivery) | ❌ Deferred — unrelated to MPEG-TS carriage; trigger on first CMAF/HLS consumer ask |
| **MISB TRM 0909.4** | Motion Imagery Quality Metadata | ⚙️ §7 multi-record PES pattern handled |
| **MISB RP 0802.2** | UAS Streaming Pipeline Recommendation | 📖 Reference reading |
| **MISB RP 1011.1** | Local Set Inheritance Recommendation | 📖 Reference reading |
| **MISP-2025.1** | Motion Imagery Standards Profile | 📖 Roadmap reference |
| **MISP-2025.1 Handbook** | MIS Handbook (companion to MISP) | 📖 Reference reading |
| **MISP-2023.2** | Motion Imagery Standards Profile (prior) | 📖 Reference reading |
| `draft-sharabayko-srt` (IETF) | Secure Reliable Transport Protocol | ✅ via `crates/srt-sys/vendor/srt` |
| `draft-sharabayko-srt-over-quic` | SRT over QUIC | ❌ Out of scope |

📖 = read for context; nothing to implement directly.

---

## Bindings & FFI presentation

| Crate | Status | Target |
| --- | --- | --- |
| `tstrans-srt-sys` | ✅ Full | Bindgen-generated FFI to libsrt 1.5.7; encryption via mbedTLS. |
| `tst-core` | ✅ Full | Safe Rust API — MPEG-TS mux/demux, KLV substrate + typed sets (ST 0601 / 0102 / 0605 / 0903 / 0806 / 1010 / 1204) + the ST 0805 KLV→CoT conversion layer, codec parsers (H.264 / H.265 / H.266 / AV1 / AAC / AC-3 / MPEG-2 audio), `Transport` + `RecvTransport` traits. No SRT dependency. |
| `tst-srt` | ✅ Full | SRT-specific safe wrapper — `SrtSocket`, `SrtListener`, `SrtSocketBuilder`, `SrtTransport` (implements both `Transport` and `RecvTransport`), `ResourceCancel`, URL parsing. Wraps libsrt 1.5.7. |
| `tst-pipeline` | ✅ Full | Composition layer — `MuxSender<T>` / `Sender<T>` / `RawSender<T>` / `DemuxReceiver<R>` / `Receiver<R>` / `RawReceiver<R>` shells; `ManagedTransport` reconnect wrapper; `Pairer` KLV↔video alignment. Decoupled from libsrt via the `Transport`/`RecvTransport` traits. |
| `tst-c` | ✅ Full | cdylib + staticlib + cbindgen-generated `tstrans.h` (C11 and C++11-compatible; gcc, clang) + pkg-config. ABI version **0.38** (additive minor bumps). Multi-platform Tier 1 (Linux x86_64 + aarch64 + macOS arm64 + Windows MSVC all gating). |
| `tst-py` | ✅ Full | PyO3 bindings, published to PyPI as **`tstrans`** (0.10.0). File I/O (inspect + offline build of `.ts`); typed KLV decode/encode for the core MISB sets (ST 0601 / 0102 / 0605 / 0903) plus ST 0806 / 1010 / 1204 and the ST 0805 KLV→CoT conversion layer; codec parsers; live UDP / TCP / RTP (incl. RTSP) / SRT / HLS / RIST transports + Pairer; TLS variants ship in the wheels (`tcps://` caller + listener, `rtsps://` client + server, HTTPS HLS) as does RIST PSK encryption; optional `[pandas]` extra for DataFrame + NumPy adapters. |
| `tst-jni` | ✅ Full | JVM JAR for JDK 17+ consumers, distributed as `org.tstrans:tstrans-jvm` on Maven Central. Mirrors the Python surface package-for-package (`org.tstrans.{io,codec,klv,mpegts,rtp,srt,hls,pipeline}`); RTP (incl. RTSP client + server) + SRT transports + HLS publishing (`org.tstrans.hls`); UDP, TCP and RIST through the `org.tstrans.shells` classes, and `org.tstrans.tcp` adds a TCP listener whose accepted connections become shells and a connect to addresses the caller gives, which becomes one too (not a raw transport, and not a mirror of Python's `tstrans.tcp`). |
| `tst-uniffi` | ⏳ Planned | iOS / Android via UniFFI (Swift / Kotlin). |

For full build-target / CI gating coverage see "Build targets" at the top of this document.

**JVM temp directory.** The JVM binding extracts its native library under
`java.io.tmpdir`, into a per-user, owner-only cache (see the `NativeLoader`
Javadoc). It checks the directories it creates, not `java.io.tmpdir`
itself, so that directory must be private to the user or carry the sticky
bit (`/tmp` with mode `1777` qualifies). A `java.io.tmpdir` that other users
can write to without the sticky bit is unsupported; on such a host, point
`java.io.tmpdir` at a private directory.

### H.264-over-RTP ingest (RFC 6184) — per-binding status

| Binding | Status | Notes |
|---|---|---|
| Rust (`tst-rtp`) | ✅ Full | `H264Depacketizer` / `H264Receiver` / `H264DepayConfig` / `H264Au` / `H264DepayStats`. Single-NALU, STAP-A, FU-A (modes 0 and 1). RTSP path via `setup_h264_auto` → `into_h264_receiver`. |
| Python (`tstrans.rtp`) | ✅ Full | `H264Receiver`, `H264AccessUnit`, `H264DepayConfig`, `ParameterSetInjection`, `H264DepayStats`, `RtpStats`. RTSP path via `RtspClient.connect_h264` → `session.into_h264_receiver()`. Ships in published wheels. |
| JVM (`org.tstrans.rtp`) | ✅ Full | `H264Receiver`, `H264AccessUnit`, `H264DepayConfig`, `ParameterSetInjection`, `H264DepayStats`, `RtpStats`. RTSP path via `RtspClient.connectH264` → `session.intoH264Receiver()`. Note: `intoH264Receiver()` consumes the session (differs from Python). Ships in the published JAR. |
| C (`tst-c`) | ❌ Deferred | No C-ABI `H264Receiver` family yet. Would be the next additive ABI minor bump. Trigger: a C/embedded consumer asks. See [`/docs/project/deferred-features.md`](/docs/project/deferred-features.md). |

### RTSP push client (ANNOUNCE / RECORD) — per-binding status

Publishing to an RTSP server: ANNOUNCE, SETUP `mode=record` per track,
RECORD, then RTP interleaved on the control connection. The recipe is
[Push to an RTSP server](/docs/cookbook/sending/rtsp-push.md).

| Binding | Status | Notes |
|---|---|---|
| Rust (`tst-rtp`) | ✅ Full | `RtspPush` (`connect`, `send_ts` / `send_video` / `send_klv`, `pause` / `resume`, `close`, `cancel_handle`, `stats`), `PushDescription`, `VideoTrack`, `PushStats`; `RtspClient::announce` / `setup_record` / `record`. `RtspPush` is a `Transport`, so `MuxSender` and `Sender` run over an MPEG-TS push. No feature needed; `rtsps://` needs `tls`. |
| Python (`tstrans.rtp`) | ✅ Full | `RtspClient.push`, `PushDescription`, `RtspPushSession` (`into_mux_sender`, `into_sender`), `RtspPushStats`. |
| JVM (`org.tstrans.rtp`) | ✅ Full | `RtspClient.push`, `PushDescription`, `RtspPushSession` (`intoMuxSender`, `intoSender`), `RtspPushStats`. |
| C (`tst-c`) | ❌ Deferred | No C-ABI push surface. The C binding pulls from and serves RTSP. See [`/docs/project/deferred-features.md`](/docs/project/deferred-features.md#the-rtsp-push-client-in-the-c-api). |

| Feature / Peer | Status | Notes |
|---|---|---|
| MPEG-TS track (RFC 2250) | ✅ | Whole TS packets, at most 1 316 bytes per RTP packet. |
| H.264 (RFC 6184, mode 1) / H.265 (RFC 7798) track | ✅ | One access unit per call; NAL units over 1 400 bytes fragmented. |
| KLV track (RFC 6597) | ✅ | Beside a video track; one RTP packet per unit up to 65 523 bytes. RTCP sender reports pair both tracks with one clock. |
| Audio tracks | ❌ | Deferred; audio travels inside an MPEG-TS push. See [deferred features](/docs/project/deferred-features.md#audio-tracks-in-the-rtsp-push-client). |
| TCP-interleaved | ✅ | The only transport. |
| UDP RECORD | ❌ | `?transport=udp` is refused; see [deferred features](/docs/project/deferred-features.md#udp-record-for-the-rtsp-push-client). |
| RTSP 2.0 | ❌ | RTSP 2.0 has no ANNOUNCE or RECORD; refused before the ANNOUNCE is written. |
| `rtsps://` | ✅ | Rust with `tls`; the Python and JVM bindings build with it. |
| This library's `RtspServer` | ✅ | MPEG-TS, H.264, H.264 + KLV; an H.265 track or KLV without video answers `415`. |
| mediamtx 1.21.4 | ✅ | In the interop matrix (MPEG-TS, and H.264 + KLV, read back by GStreamer). Sends no receiver reports to a TCP publisher; closes a recording publisher after 10 s without a byte, and the connection on any frame after PAUSE. |
| ffmpeg 6.1, `-rtsp_flags listen` | ⚠️ | In the interop matrix (MPEG-TS). Answers TEARDOWN `501`, which `close()` reports as a refused TEARDOWN; no credentials, no TLS in listen mode; its MPEG-TS output misses the last access unit. |

### RTSP server: clients with credentials and TLS

What this library's `RtspServer` does with other clients when it asks for a
credential or serves `rtsps://`. The credential and challenge rules are in
the [publish-ingest recipe](/docs/cookbook/receiving/rtsp-publish-ingest.md#per-name-credentials-and-refusing-a-publisher).

| Client / case | Status | Notes |
|---|---|---|
| GStreamer 1.24 `rtspsrc` / `rtspclientsink`, Basic | ✅ | Pull and push authenticate. |
| GStreamer 1.24, Digest MD5 | ⚙️ | Opt-in: GStreamer answers without `qop` (the RFC 2069 form), which the server takes only with `accept_digest_without_qop(true)`; then pull and push authenticate (interop cells `rtsp-serve/gst-pull-digest`, `rtsp-publish/gst-push-digest`). Without it every answer is refused. |
| GStreamer 1.24, Digest SHA-256 | ❌ | GStreamer answers a SHA-256 challenge with an MD5 response, which no option accepts. Use Basic over `rtsps://`, or Digest MD5. |
| UDP media on an `rtsps://` server | ⚙️ | Off by default: every SETUP that offers no TCP-interleaved transport, a reader's or a publisher's, is answered `461`, and a multicast mount is refused. `allow_udp_media(true)` turns it on; the media then travels unencrypted. GStreamer's `rtspsrc` asks for UDP first and falls back to TCP-interleaved on the `461`; ffmpeg 6.1 asks for TCP on `rtsps://`; this library's client asks for TCP-interleaved on `rtsps://` unless told otherwise. |
| A client that keeps an authenticated connection with no session | ⚠️ | Closed 30 s after its request loop starts unless it sets up a session; only a session keeps a connection past that deadline. |

**Intentional per-language conveniences.** A small set of APIs exist only in
one binding by design: `transmux` (Python-only convenience that bridges a
`Demuxer` and `Muxer` in one call; Rust callers compose them directly);
`split_video` (Rust/C API, not exposed in Python/JVM — callers there receive
`VideoSample.raw` bytes); `Pts90khz` wrapper type (Rust + Python, not in C/JVM
where ticks are passed as plain integers). These are not parity gaps but
deliberate ergonomic adaptations for each language's idiom.

---

## Sanitizers

Nightly GitHub Actions workflow `.github/workflows/sanitizers.yml`
(on-demand through `workflow_dispatch` as well) runs its sanitizer jobs,
all hard-gating:

<!-- BEGIN GENERATED by scripts/gen/doc-tables.sh (sanitizers); do not edit -->
Schedule: `0 3 * * *` (UTC). 4 jobs: `asan`, `asan-native`, `tsan-native`, `tsan`.
<!-- END GENERATED by scripts/gen/doc-tables.sh (sanitizers) -->

Pull requests to `main` that
touch `tst-srt`, `tst-rist`, `tst-tcp`, the reconnect module, the sys
crates or the suppressions also trigger it, but only the `tsan-native`
job runs there; every other job is skipped on `pull_request`. The workflow file is the
source of truth for this section; the current scope is:

- **AddressSanitizer + ThreadSanitizer, pure-Rust crates:** the six
  pure-Rust crates — `tst-core`, `tst-pipeline`, `tst-rtp`, `tst-udp`,
  `tst-tcp`, `tst-hls` — run their test suites under ASan and under
  TSan in separate jobs (sanitizers can't combine in a single binary).
- **Native AddressSanitizer + ThreadSanitizer, native-linking crates:**
  `tst-srt`, `tst-rist`, and `tst-c` run under ASan and under TSan with
  the vendored native libraries (libsrt, librist, mbedTLS) themselves
  compiled `-fsanitize=address` / `-fsanitize=thread` via the
  `TST_NATIVE_SANITIZER` build hook. Known librist-internal races are suppressed by exact
  function name in `.sanitizer-suppressions/tsan.txt`, with the
  harvest evidence recorded inline.
- JVM and Python memory-sanitizer coverage is deferred; see
  [deferred-features](/docs/project/deferred-features.md).

## Fuzzing

<!-- BEGIN GENERATED by scripts/gen/doc-tables.sh (fuzz); do not edit -->
41 cargo-fuzz harnesses live in-tree (28 in `tst-core`, 9 in `tst-rtp`, 1 in `tst-srt`, 3 in `tst-webrtc`).
<!-- END GENERATED by scripts/gen/doc-tables.sh (fuzz) -->

Inventory ground truth is `tests/coverage/fuzz-targets.toml`. CI compile-checks the harnesses
nightly. A qualification run (`release-qualify`, through `fuzz.yml`) runs every one of them
for 60 s, and for 600 s when it qualifies a release; a run by hand is
`cargo +nightly fuzz run <target>`.

Continuous fuzzing runs in this repository's own CI through
**ClusterFuzzLite** (`.clusterfuzzlite/`, workflows `clusterfuzzlite-pr`
and `clusterfuzzlite-batch`): every harness is built with libFuzzer +
AddressSanitizer in the OSS-Fuzz builder image, pull requests that touch
library or binding code get a bounded fuzz run, and a daily batch run,
corpus prune and coverage report run on `main`. Rust gets no other engine
or sanitizer from that toolchain. The enrollment PR to the hosted
`google/oss-fuzz` fleet (2026-10-01) was declined on 2026-10-06 for the
project's user base, not for the bundle, which passed every check; the
bundle under `oss-fuzz/` stays current (see `oss-fuzz/README.md`).

---

## WebRTC playback (`tst-webrtc`)

A WHEP (WebRTC-HTTP Egress Protocol) server: browsers POST an SDP offer to a
mount's path and pull H.264 or H.265 over WebRTC with the KLV frame-locked
to each access unit, in a `user_data_unregistered` SEI message and on a
`klv` data channel the server opens. ICE-lite on one UDP port for every
viewer, DTLS-SRTP and RTX from str0m, no TURN or STUN, no ingest. The
[WebRTC guide](/docs/guides/webrtc.md) has the endpoint table, the wire
layouts and the mount rules; the JVM binding is `org.tstrans.webrtc`, the
Python binding is `tstrans.webrtc`
([Python guide](/docs/languages/python.md#webrtc-playback-tstranswebrtc)),
and the C binding does not expose it in this release.

| Feature | Default | Enables |
| --- | --- | --- |
| `tls` | ✅ on | `wheps://` signalling via rustls (feature `tst-core/tls` for the PEM loader). Media is DTLS-SRTP on UDP with or without it. |

| Feature / Type | Status | Notes |
| --- | --- | --- |
| H.264 pass-through | ✅ | RFC 6184, packetization mode 1 (single NAL + FU-A); SPS/PPS cached and prepended to every keyframe; Constrained High listed for Safari. |
| H.265 pass-through | ✅ | RFC 7798 (single NAL + FU); VPS/SPS/PPS cached the same way. |
| H.266, AV1 | ❌ | Refused by `MountConfig::validate`. |
| KLV in SEI | ✅ | One SEI per record, UUID `tstKLV…`, version 1, 8-byte PTS, record bytes; per-access-unit budget (default 64 KiB). |
| KLV data channel | ✅ | Label `klv`, opened by the server (DCEP), reliable and unordered; version, 4-byte RTP timestamp, 8-byte PTS, record; records up to 256 KiB. |
| MPEG-TS mounts | ✅ | `MountKind::Mp2t` + `push_ts`: one video stream of the mount's codec and its program's KLV; runs one frame behind. |
| Audio | ⚠️ | `AudioPolicy::Drop` (default; the browser's audio section is rejected) or `PassthroughOpus` on elementary mounts (RFC 7587). No transcoding; Opus in TS not demuxed. |
| B-frames | ❌ | Counted in `MountStats::frames_pts_reordered`; sources must deliver decode order = presentation order. |
| Trickle ICE | ❌ | Not supported (ICE-lite answers carry every candidate); PATCH is not advertised and answers `405`; no ICE restart. |
| mediamtx as a WHEP client | ⚠️ | Expected to work: `PATCH` is no longer advertised, so its client sends a complete offer; not yet in the interop matrix. |
| TURN / STUN / ICE over TCP | ❌ | Viewers must reach an offered address on `media_port` over UDP. |
| WHIP ingest | ❌ | Deferred (see [deferred features](/docs/project/deferred-features.md)). |
| Simulcast | ❌ | Out of scope. |

The server's test suite answers an offer captured from Chrome and offers
reconstructed for Firefox and Safari, and plays to a WebRTC client in the
same process; the interop matrix adds the reference player in headless
Chromium.

**Browser support (reference player).** The player reads the KLV SEI from
each encoded frame where the browser gives it the frame, and emits records
when their frame is painted where the browser exposes the painted frame's
RTP timestamp; elsewhere it emits on arrival. A browser with neither
encoded-frame API still plays the video and receives KLV on the data
channel.

| Capability | Chrome / Edge | Firefox | Safari |
| --- | --- | --- | --- |
| `RTCRtpScriptTransform` (SEI read in a worker) | 141 | 117 | 15.4 |
| `createEncodedStreams` (SEI read on the main thread) | 86 | no | no |
| `RTCEncodedVideoFrame.getMetadata().rtpTimestamp` | 127 | no (`timestamp` attribute used) | 26 |
| `requestVideoFrameCallback` | 83 | 132 | 15.4 |
| `rtpTimestamp` in the paint callback's metadata (paint-locked KLV) | yes | no | no |
| data channel `max-message-size` | 256 KiB | any | 256 KiB |

**Native dependency.** `str0m`'s DTLS certificate path builds `aws-lc-sys`
(a BoringSSL fork, C and assembly) under every crypto backend, so
`tst-webrtc` adds the first aws-lc build to the tree on all four Tier 1
platforms (every Rust build with `tst-webrtc`), to the JVM JAR and to the
Python wheels, whose `webrtc` feature is on by default; the C library does
not link it. The Windows MSVC build uses the crate's prebuilt NASM
objects, so no NASM install is needed. TLS for
`wheps://`, like every other `tls` feature in the workspace, stays on
rustls with the `ring` provider; aws-lc backs only str0m's DTLS certificate
generation.

---

## Out of scope

These items appear in nearby specs but are explicitly **not** on the
roadmap. They are revisitable on consumer ask — not philosophical refusals.

- Containers other than MPEG-TS (MP4 / fMP4 / CMAF, Matroska / WebM).
- Metadata sets other than the typed MISB family already shipped (ST 1303 MDAP; ST 0902 MISMMS is an opt-in validator — see [`stanag-4609.md`](/docs/reference/stanag-4609.md)).
- WebRTC ingest / RTMP transports (UDP, raw TCP / TLS, RTP, SRT, and RIST all ship — see top-of-document scope note).
- ST 1607 segmented multi-PES KLV reassembly.
- Async / reactor SRT API.
- Bonded / grouped sockets.
