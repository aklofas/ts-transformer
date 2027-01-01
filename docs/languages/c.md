# C bindings
<!-- compile-prelude: c
tst_mux_config_t *cfg;
tst_program_handle_t prog;
struct tst_mux_sender_t *snd;
const uint8_t *nal, *payload;
size_t len, payload_len;
int64_t pts, pts_90khz;
tst_event_t ev;
-->

> **Who this is for:** You write C (or any language that links against C) and want to embed ts-transformer in your application via a stable C ABI — for an embedded Linux target, a third-language wrapper (Go, Lua, C#, Erlang NIF), or a host application where Rust is not on the table.

> **You will learn:**
> - How to link against `libtstrans.so` (or `libtstrans.a` static) via pkg-config
> - How to write a hello-world that produces a `.ts` file with ~10 lines of C
> - How to push video + KLV through an SRT sender
> - How to drive the demux receiver on a live SRT stream
> - The C-specific gotchas: `_close` lifecycle, handle ownership, error code surface
> - Where the C surface differs from the Rust core (opaque pointers, flat enums, panic-to-error mapping)

## Install

The C ABI ships as the `tst-c` crate in the workspace; its build emits the artifacts a C consumer needs:

| Artifact | Path (after `cargo build`) | Purpose |
|---|---|---|
| `libtstrans.so` (Linux) / `libtstrans.dylib` (macOS) / `tstrans.dll` (Windows-MSVC) | `target/debug/` or `target/release/` | Shared library |
| `libtstrans.a` (`tstrans.lib` on MSVC) | same | Static library — libsrt + mbedTLS embedded; link the C++ runtime yourself (`tstrans.pc` lists it) |
| `tstrans.h` | `target/<profile>/include/` | Single-file C header (~450 KB), `cbindgen`-generated; it includes `tstrans_config.h`, so one header serves every feature set. The committed `bindings/c/include/tstrans.h` is the same file. The build renders each file into its own `OUT_DIR` first and copies it here only when tst-c's build script re-runs (the first build of a feature set, or a change to the C sources or the cbindgen config), so this copy can be stale beside a fresh library. |
| `tstrans_config.h` | same `include/` | Written by the build beside `tstrans.h`: `#define TST_HAS_<FEATURE> 1` for each feature you built. The committed `bindings/c/include/tstrans_config.h` is the bare flavour (no feature defined). The copy here is refreshed only when the build script re-runs, so it can lag the library; to compile against a coherent set, stage a package with `scripts/dev/c-package.sh` (below). |
| `tstrans.pc` | `target/<profile>/` | pkg-config file (substituted by `build.rs` from `tstrans.pc.in`); `pkg-config --variable=features tstrans` lists the built features |

### From source

```sh
git clone --recurse-submodules https://github.com/aklofas/ts-transformer
cd ts-transformer
# Transports are opt-in features: srt, rtp, udp, tcp, hls, rist.
SRT_FORCE_VENDORED=1 cargo build -p tst-c --release --features srt
# Artifacts land in target/release/ (header: target/release/include/tstrans.h)
```

The build vendors libsrt 1.5.7 + mbedTLS 3.6.x statically — your `libtstrans.so` has no external dependencies beyond the C and C++ runtimes (libc, libm, libstdc++, libgcc_s; older glibc also splits out libpthread and libdl). Verify with `ldd target/release/libtstrans.so`.

### A coherent set: `c-package.sh`

`target/<profile>/include/tstrans_config.h` and `tstrans.pc` are refreshed only when tst-c's build script re-runs (the first build of a feature set, or a change to the C sources or the cbindgen config), not on every cargo build, so they can describe a different feature set than the library beside them. `scripts/dev/c-package.sh` builds `tst-c` and stages that one build's header, config, libraries, `tstrans.pc` (its `prefix` pointing at the package) and a `manifest.json` of SHA-256 hashes into a read-only directory:

```sh
bash scripts/dev/c-package.sh --features srt,rtp --out /tmp/tstrans-pkg
# or --all-features; add --profile release for an optimised build
gcc -I /tmp/tstrans-pkg/include -L /tmp/tstrans-pkg/lib -Wl,-rpath,/tmp/tstrans-pkg/lib \
    -o myapp myapp.c -ltstrans
```

Remove a package with `chmod -R u+w /tmp/tstrans-pkg && rm -rf /tmp/tstrans-pkg`.

### Compile + link

Direct gcc/clang:

```sh
gcc -I target/release/include \
    -L target/release \
    -Wl,-rpath,target/release \
    -Wall -Werror -o myapp \
    myapp.c -ltstrans
```

With pkg-config (recommended for build systems). The generated `tstrans.pc` assumes an install under `/usr/local` (`lib/` and `include/`), so copy the library, `tstrans.h` **and** `tstrans_config.h` (the header includes it and does not compile without it) and `tstrans.pc` there first. `scripts/dev/c-package.sh` stages exactly that coherent set (see above):

```sh
export PKG_CONFIG_PATH=$PWD/target/release:$PKG_CONFIG_PATH
gcc -Wall -Werror -o myapp myapp.c $(pkg-config --cflags --libs tstrans)
```

### ABI versioning

Every release exposes two pairs of macros in `tstrans.h` plus matching runtime accessors:

<!-- compile: c-statements -->
```c
#define TST_VERSION_MAJOR        0   // package (Cargo.toml) version
#define TST_VERSION_MINOR        10
#define TST_VERSION_PATCH        0
#define TST_ABI_VERSION_MAJOR    0   // C ABI contract version
#define TST_ABI_VERSION_MINOR    39
```

The **ABI** pair is what binding consumers should pin against. Minor bumps are additive (new entry points / new enum variants); a future major bump will be breaking (none yet — sitting at `0` pre-1.0). Check at process startup:

<!-- compile: c-statements -->
```c
if (tst_get_abi_version_major() != TST_ABI_VERSION_MAJOR) {
    fprintf(stderr, "tstrans ABI major mismatch\n");
    return 1;
}
if (tst_get_abi_version_minor() < TST_ABI_VERSION_MINOR) {
    fprintf(stderr, "tstrans ABI minor too old\n");
    return 1;
}
```

See [`examples/getting-started/version_check.c`](../../bindings/c/examples/getting-started/version_check.c) for the canonical startup pattern.

In 0.10.0 the enum parameters `klv_stream_type`, `ts_framing_mode`, `reconnect_mode` and `overflow_policy` were respelled as `int32_t`. That is source- and ABI-compatible for direct calls. A caller that stored one of those functions in a **function pointer typed with the old enum** must retype the pointer.

A program that loads `libtstrans` at run time (`dlopen` / `LoadLibrary`) cannot read the `TST_HAS_*` defines of the build it loaded, so it asks the library: `tst_has_feature("udp")` returns 1 when the library was built with that cargo feature (`srt`, `rtp`, `udp`, `tcp`, `hls`, `rist` or `tls`, lower case) and 0 otherwise, including for NULL or an unknown name. Call it before resolving that feature's symbols. A program compiled against `tstrans.h` keeps using the defines.

## Hello world

Build MPEG-TS in memory using a synthetic H.264 payload and placeholder
KLV bytes. This demonstrates packet construction; the output is not
playable video or valid ST 0601 metadata. Save the code below as `hello.c`.
The full example, including error checks, is at
[`hello_world.c`](../../bindings/c/examples/getting-started/hello_world.c).

<!-- compile: c-file -->
```c
#include "tstrans.h"
#include <stdio.h>

int main(void) {
    tst_mux_config_t *cfg = tst_mux_config_new();
    tst_program_handle_t prog = tst_mux_config_add_program(cfg, 1, 0x1000);
    tst_mux_config_add_video_stream(cfg, prog, 0x100, TST_VIDEO_CODEC_H264);
    tst_mux_config_add_klv_stream(cfg, prog, 0x101, TST_KLV_STREAM_TYPE_PRIVATE_DATA, /*carries_pts=*/false);

    tst_muxer_t *mux = tst_muxer_open(cfg);
    tst_mux_config_free(cfg);

    static const uint8_t aud_nal[] = { 0x00, 0x00, 0x00, 0x01, 0x09, 0x10 };
    tst_muxer_push_video(mux, aud_nal, sizeof(aud_nal), /*pts_90khz=*/0, /*key_frame=*/true);
    static const uint8_t klv[33] = { 0x06,0x0E,0x2B,0x34,0x02,0x0B,0x01,0x01, 0x0E,0x01,0x03,0x01,0x01,0x00,0x00,0x00, 0x10 };
    tst_muxer_push_klv(mux, klv, sizeof(klv), /*pts_90khz=*/0);

    uint8_t pkt[188];
    size_t total = 0;
    while (1) { size_t n = tst_muxer_pull(mux, pkt, 188); if (n == 0) break; total += n; }
    tst_muxer_close(mux);

    printf("built %zu bytes of MPEG-TS\n", total);
    return 0;
}
```

Run it:

```sh
gcc -I target/release/include -L target/release -Wl,-rpath,target/release \
    -o /tmp/hello hello.c -ltstrans
/tmp/hello
# built 752 bytes of MPEG-TS
```

The Rust twin is [`hello_world.rs`](../../examples/getting-started/hello_world.rs): the same PIDs and the same four packets (PAT, PMT, one video PES, one KLV PES); its KLV record is an encoded ST 0601 set rather than a zero-filled one.

## First send

The C twin of [Quickstart](/docs/start/quickstart.md). Connect an SRT sender, push one access unit + one KLV record, close cleanly:

<!-- compile: c-file -->
```c
#include "tstrans.h"
#include <stdio.h>

int main(int argc, char **argv) {
    const char *url = argc > 1 ? argv[1] : "srt://127.0.0.1:9000";

    /* 1. Build the multiplex topology. */
    tst_mux_config_t *cfg = tst_mux_config_new();
    tst_program_handle_t prog = tst_mux_config_add_program(cfg, 1, 0x1000);
    tst_mux_config_add_video_stream(cfg, prog, 0x100, TST_VIDEO_CODEC_H264);
    tst_mux_config_add_klv_stream(cfg, prog, 0x101,
                                  TST_KLV_STREAM_TYPE_SYNCHRONOUS_METADATA,
                                  /*carries_pts=*/true);

    /* 2. Open an SRT-backed mux sender. The open copies the config; free it. */
    tst_mux_sender_t *snd = tst_mux_sender_open(url, cfg);
    tst_mux_config_free(cfg);
    if (!snd) {
        fprintf(stderr, "open failed: %s\n", tst_get_last_error_str());
        return 1;
    }
    int failed = 0;

    /* 3. Push one Annex-B framed NAL + one ST 0601 KLV blob. */
    static const uint8_t nal[] = { 0,0,0,1, 0x09, 0x10 };
    if (tst_mux_sender_send_video(snd, nal, sizeof(nal), 0, true) != 0) {
        fprintf(stderr, "send_video: %s\n", tst_get_last_error_str());
        failed = 1;
    }

    static const uint8_t klv[] = {
        0x06,0x0E,0x2B,0x34,0x02,0x0B,0x01,0x01, 0x0E,0x01,0x03,0x01,0x01,0x00,0x00,0x00,
        0x10,  0,0,0,0,0,0,0,0, 0,0,0,0,0,0,0,0,
    };
    if (tst_mux_sender_send_klv(snd, klv, sizeof(klv), 0) != 0) {
        fprintf(stderr, "send_klv: %s\n", tst_get_last_error_str());
        failed = 1;
    }

    /* 4. End the stream. tst_mux_sender_finish sends what is still held and
     * says whether anything was lost; _close cancels first, reports nothing
     * and frees the handle, so it comes last, whatever finish returned. */
    if (tst_mux_sender_finish(snd) != 0) {
        fprintf(stderr, "finish: %s\n", tst_get_last_error_str());
        failed = 1;
    }
    tst_mux_sender_close(snd);
    return failed;
}
```

For KLV: **pass raw MISB Local Set bytes** — the muxer auto-wraps the H.222.0 § 2.12.4.2 AU cell header for `SYNCHRONOUS_METADATA` streams. Don't pre-wrap.

A C push always names metadata service 0, which is what the muxer's own descriptor for a `SYNCHRONOUS_METADATA` stream declares. If you replace that descriptor with your own (`tst_mux_config_add_klv_descriptor` or `tst_mux_config_set_stream_descriptors_for_klv`), it must declare service 0: a synchronous push on a stream that does not is refused with `TST_E_INVALID_USAGE` and queues nothing.

Multi-stream variants (`tst_mux_sender_send_video_to(handle, ...)`, `tst_mux_sender_send_klv_to(handle, ...)`) target a specific elementary stream when you have more than one video or KLV stream configured. See [`examples/muxing/mux_dual_camera.c`](../../bindings/c/examples/muxing/mux_dual_camera.c) for the EO + IR + KLV fan-out shape.

### DTS-aware video push (offline muxer)

For B-frame-reordered streams you need to write both a presentation timestamp
(PTS) and a decode timestamp (DTS) into each PES header. Use the targeted
`_with_dts` variants on the offline `tst_muxer_t` to pass both:

<!-- compile: c-statements -->
```c
// Annex-B NAL with explicit DTS (handle-targeted):
int tst_muxer_push_video_to_with_dts(struct tst_muxer_t *p,
                                     tst_video_stream_handle_t handle,
                                     const uint8_t *nal, size_t len,
                                     int64_t pts_90khz,
                                     int64_t dts_90khz,
                                     bool key_frame);

// On-wire (byte-faithful) video AU with explicit DTS (handle-targeted):
int tst_muxer_push_video_wire_to_with_dts(struct tst_muxer_t *p,
                                          tst_video_stream_handle_t handle,
                                          const uint8_t *wire, size_t len,
                                          int64_t pts_90khz,
                                          int64_t dts_90khz,
                                          bool key_frame);
```

Both functions emit `PTS_DTS_flags = '11'` (ISO/IEC 13818-1 §2.4.3.6) in the
PES header, writing DTS as a 33-bit field immediately after the PTS field.
`handle` is obtained from `tst_mux_config_add_video_stream` at config time —
there is no single-stream DTS shorthand; use the targeted
`tst_muxer_push_video_to_with_dts` form even on a single-stream muxer.

> **B-frame note.** Most real-time EO/IR payloads use I/P-frame-only coding
> (no B frames) and need only PTS. The DTS variants are for sources that
> require a decode ordering different from presentation ordering — typically
> H.264/H.265 Baseline/Main with B frames, or AV1 with film-grain synthesis.
> When PTS and DTS are equal (also equal modulo 2^33) the muxer writes the
> PTS only, so either form gives the same PES header.

Both functions are added in **ABI 17** (additive; no existing symbol or struct
changed).

The muxer's PCR runs 100 ms behind each access unit's decode time (the DTS
when you push one, else the PTS). `tst_mux_config_set_pcr_lead_ms(cfg, ms)`
sets another lead (`0..=1000`; **ABI 30**).

A producer that replaces another on one channel can choose the PAT's transport stream id and the version its PAT and PMTs start at, so that a receiver reads its tables as new: `tst_mux_config_set_transport_stream_id(cfg, id)` (default 1, any 16-bit value) and `tst_mux_config_set_psi_version_base(cfg, v)` (default 0, `0..=31`; pick a value the previous producer did not last send; **ABI 33**).

### Private/application data streams

For opaque payloads the demuxer would surface as `TST_STREAM_KIND_UNKNOWN` (vendor telemetry, application sidecar data), declare a data stream and push raw bytes:

<!-- compile: c-statements -->
```c
tst_data_stream_handle_t ds = tst_mux_config_add_data_stream(
    cfg, prog, 0x102, /*stream_type=*/0xF0, /*carries_pts=*/true);
/* ... after tst_mux_sender_open: */
tst_mux_sender_send_data(snd, payload, payload_len, pts_90khz);
```

- **Pass-through semantics.** No AU-cell wrap, no framing, no payload inspection — the bytes land verbatim as the payload of exactly one PES packet (`stream_id` `0xBD`, `private_stream_1`) on the configured PID. Record boundaries within a payload are your convention. Payloads are capped by the `PES_packet_length` ceiling: 65532 bytes without PTS, 65527 with.
- **PTS contract.** `pts_90khz` is written into the PES header only when the stream was configured with `carries_pts = true`; it is **always** the push's time for the program clock (PSI and PCR pacing) regardless. With `carries_pts = false` the PES omits the PTS field entirely (this library's demuxer surfaces such samples with `pts == 0`).
- **`stream_type` is the raw PMT byte** (e.g. `0xF0`/`0xF1` user-private, bare `0x06`) — no enum. The `(stream_type, descriptors)` pair must still classify as Unknown under the demux cascade (you can't masquerade as a typed video/KLV/audio stream); that's validated at `_open` time, as is the rule that a data stream cannot take one of the six stream types H.222.0's Table 2-34 names as carrying sections (0x05, 0x13, 0x16, 0x2C, 0x2F, 0x30); other section-carried types (the DSM-CC types 0x0A to 0x0D and 0x17 to 0x19, SCTE 35's 0x86) are accepted and written as PES. Per-PID PMT descriptors go through `tst_mux_config_add_data_descriptor` / `tst_mux_config_set_stream_descriptors_for_data`, same contract as the video/KLV descriptor setters.
- **`_to` routing.** With more than one data stream configured, `tst_mux_sender_send_data_to(snd, ds, ...)` targets a specific one, mirroring `tst_mux_sender_send_klv_to`.

The config entry points and the offline `tst_muxer_push_data` / `tst_muxer_push_data_to` pair are unconditional; the `tst_mux_sender_send_data` / `tst_mux_sender_send_data_to` pair lives behind `TST_HAS_SRT` like the rest of the SRT mux-sender surface (build with `--features srt`).

## First receive

Bind an SRT listener, walk typed demux events. C has no listen rules yet (see [deferred features](/docs/project/deferred-features.md)).

<!-- compile: c-file -->
```c
#include "tstrans.h"
#include <inttypes.h>
#include <stdio.h>

int main(void) {
    tst_demux_receiver_t *rx = tst_demux_receiver_open_listener("srt://:7000");
    if (!rx) {
        fprintf(stderr, "open_listener: %s\n", tst_get_last_error_str());
        return 1;
    }

    tst_event_t ev = {0};
    for (;;) {
        int rc = tst_demux_receiver_recv_event(rx, &ev);
        if (rc == 0) {
            switch (ev.kind) {
                case TST_EVENT_KIND_PROGRAM_MAP:
                    printf("PMT program=%u streams=%zu\n",
                           ev.u.program_map.program_number,
                           ev.u.program_map.stream_count);
                    break;
                case TST_EVENT_KIND_SAMPLE:
                    printf("SAMPLE pid=0x%04x pts=%" PRId64 " codec=%d len=%zu\n",
                           ev.u.sample.pid, ev.u.sample.pts,
                           ev.u.sample.codec, ev.u.sample.payload_len);
                    break;
                case TST_EVENT_KIND_METADATA:
                    printf("KLV pid=0x%04x pts=%" PRId64 " len=%zu\n",
                           ev.u.metadata.pid, ev.u.metadata.pts,
                           ev.u.metadata.payload_len);
                    break;
                default:
                    break;
            }
            continue;
        }
        if (rc == TST_E_END_OF_STREAM) break;   /* peer disconnected cleanly */
        if (rc == TST_E_CLOSED) break;          /* cancel_handle fired */
        fprintf(stderr, "recv_event rc=%d: %s\n", rc, tst_get_last_error_str());
        break;
    }
    tst_demux_receiver_close(rx);
    return 0;
}
```

The receiver is the higher-level of three concentric shapes. Pick by what you actually need:

| Shape | C type | Returns |
|---|---|---|
| Raw socket bytes | `tst_raw_receiver_t` | One SRT message per `_recv` call |
| 188-byte aligned TS packets | `tst_receiver_t` | One TS packet per `_recv_packet` call |
| Typed demux events | `tst_demux_receiver_t` | One `tst_event_t` per `_recv_event` call |

Add the `tst_managed_*` prefix for any of the three to get automatic reconnect — see [Pipeline guide](/docs/guides/pipeline.md). Full receiver examples in [`examples/receiving/`](../../bindings/c/examples/receiving/).

For a progress watchdog, read a demux receiver's lifetime count of aligned
TS bytes fed to its demuxer with
`tst_demux_receiver_get_ts_bytes_demuxed(rx, &bytes)` (plain SRT),
`tst_managed_demux_receiver_get_ts_bytes_demuxed` (managed SRT), or the
`tst_{rist,rtp,tcp,udp}_demux_receiver_get_ts_bytes_demuxed` family. The RTP
getter also covers receivers taken from RTSP sessions and publish mounts.
These getters never wait on the receive slot, are not reset by a stats
reset, and stay readable after `_cancel`, but they need a live handle:
`_close` frees it. To
record and demux the same stream, compose a packet receiver with a demuxer
as described in the [Pipeline guide](/docs/guides/pipeline.md).

`tst_rtp_receiver_get_source_rejected` and
`tst_rtp_demux_receiver_get_source_rejected` (ABI 34) read what a source
pin turned away: an `rtp://` URL's `source` key, or an RTSP session's media
source on a receiver from `tst_rtsp_session_into_demux_receiver`. They
read a handle kept beside the receiver, so they never wait behind a receive
parked on another thread.

## HLS publisher (`TST_HAS_HLS`)

The HLS publisher segments MPEG-TS to `.ts` files and serves them (plus a rolling `.m3u8`) over an optional built-in HTTP server. It is a supported feature, opt-in at build time: `tstrans.h` exposes the surface only when built with `--features hls`, guarded by `#ifdef TST_HAS_HLS`. The surface (`tst_hls_publisher_builder_*`, `tst_mux_publisher_*`) mirrors the Rust `tst-hls` crate.

The ABI-18 additions harden the terminal-playlist story:

- `tst_hls_publisher_finish_serving` returns an opaque `TstHlsServerHandle` (`tst_hls_server_handle_local_addr` / `_shutdown` / `_free`) that keeps the built-in server up so a completed VOD/EVENT playlist and its segments stay fetchable after the stream ends.
- `tst_hls_publisher_builder_max_segment_duration_ms` sets how long a segment of a raw relay that cuts by itself may stay open before it is cut without it (`0` leaves the `2 × segment_duration` default; a mux publisher with video does not use it, and the warning the library logs then has no output in a C program); `tst_hls_publisher_get_forced_cuts` reads how many segments were cut on the clock, that way or because video stopped.

ABI 35 adds the built-in server's limits and statistics. One setter per limit changes that limit and keeps the others, those a `from_url` named included: `tst_hls_publisher_builder_max_connections`, `_request_timeout_ms`, `_write_timeout_ms`, `_min_send_rate`, `_send_buffer`, `_max_header_bytes` and `_max_headers` (each takes a `uint64_t`; the defaults are described in the [HLS guide](/docs/guides/hls.md#what-the-built-in-server-bounds)). The later call wins: a `from_url` after them replaces them all, and a setter after a `from_url` changes its one limit. A getter per limit reads the value in effect into a `uint64_t`: `tst_hls_publisher_builder_get_max_connections`, `_get_request_timeout_ms`, `_get_write_timeout_ms`, `_get_min_send_rate`, `_get_send_buffer`, `_get_max_header_bytes` and `_get_max_headers`. A value the server cannot run with makes `tst_hls_publisher_builder_build` fail with `TST_E_HLS_CONFIG`. `tst_hls_publisher_builder_no_server` builds a files-only publisher: no server starts, and the server settings it was given are ignored. `tst_hls_publisher_get_server_stats`, `tst_mux_publisher_get_server_stats` and `tst_hls_server_handle_get_server_stats` fill a `TstHlsServerStats` (nine counters; `TST_E_HLS_CONFIG` when the publisher is finished or the handle shut down, `TST_E_HLS_FINISHED` from a retired mux publisher). The publisher's and the mux publisher's read never waits for a push or cut on another thread, so a monitoring thread can read them while the stream runs.

ABI 37 adds `tst_hls_publisher_builder_cors_origin(builder, "https://ui.example")`, which lets pages of that web origin (or of every one, with `"*"`) play the stream from another origin; see the [HLS guide](/docs/guides/hls.md#pages-on-another-origin-cors). Text that is not an origin written exactly as a browser serializes it (the guide has the rule) makes `tst_hls_publisher_builder_build` fail with `TST_E_HLS_CONFIG` (it is ignored when `tst_hls_publisher_builder_no_server` is called too, in either order).

The ABI-19 additions carry MISB ST 0604 MISP timestamps through the C ABI:

- `tst_muxer_push_video_misp_to` / `tst_muxer_push_video_misp_to_with_dts` push an access unit and splice a MISP Precision (or Nano Precision) Time Stamp SEI immediately before its first VCL NAL.
- `tst_misp_time_extract` scans an Annex-B access unit and returns the first MISP timestamp found.
- Error codes `TST_E_MISP_TIME` (−45, SEI build/splice failure) and `TST_E_MISP_TIME_MALFORMED` (−46, present-but-malformed timestamp).

On the decode side the C ABI carries one typed KLV set: ST 0601, through `tst_st0601_decode`, the curated `tst_st0601_geometry` getter and the per-tag `tst_st0601_get_f64` / `_get_u64` / `_state` accessors (ABI 21). Every other typed set (including the ST 1204 Core ID codec) and all typed encode stay out of the C ABI — C carries raw KLV bytes via the `push_klv` families; see the [STANAG 4609 reference](/docs/reference/stanag-4609.md).

`tst_mux_publisher_with_config_hls` consumes `hls` on every return, including when it returns NULL for a rejected or null mux config; do not free `hls` afterwards.

See the [HLS guide](/docs/guides/hls.md) for serving guidance, the KLV ride-along carriage modes, and latency tuning.

## RTSP publisher ingest (`TST_HAS_RTP`)

The RTSP server's publisher role (ABI 23) lets an encoder push into the server with ANNOUNCE / SETUP `mode=record` / RECORD, and hands each pushed stream to the application as MPEG-TS through an ordinary `TstRtpDemuxReceiver`. The same mount keeps serving PLAY readers from the published bytes. A publish mount accepts one publisher at a time, in either of two shapes: one MPEG-TS-over-RTP track (`TST_RTSP_PUBLISH_SHAPE_MP2T`, bytes pass through), or elementary H.264 with an optional KLV track (`TST_RTSP_PUBLISH_SHAPE_ELEMENTARY`, re-muxed by the server into one program, video PID 0x100, KLV PID 0x101).

C has no mount rules yet (see [deferred features](/docs/project/deferred-features.md)).

Server entry points:

<!-- compile: c-statements -->
```c
void tst_rtsp_server_builder_accept_unregistered_publishers(struct TstRtspServerBuilder *builder, bool accept);
void tst_rtsp_server_builder_end_publish_mount_on_publisher_exit(struct TstRtspServerBuilder *builder, bool end);
void tst_rtsp_server_builder_publish_idle_timeout(struct TstRtspServerBuilder *builder, uint32_t secs);
void tst_rtsp_server_builder_undelivered_timeout_ms(struct TstRtspServerBuilder *builder, uint32_t ms);
void tst_rtsp_server_builder_write_timeout_ms(struct TstRtspServerBuilder *builder, uint32_t ms);
void tst_rtsp_server_builder_publisher_recv_buffer(struct TstRtspServerBuilder *builder, uint64_t bytes);
void tst_rtsp_server_builder_reader_send_buffer(struct TstRtspServerBuilder *builder, uint64_t bytes);
struct tst_rtsp_publish_mount_t *tst_rtsp_server_add_publish_mount(struct TstRtspServer *server, const char *path);
int tst_rtsp_server_next_publisher(struct TstRtspServer *server, uint64_t timeout_ms, struct tst_rtsp_publish_mount_t **out);
int tst_rtsp_server_remove_mount(struct TstRtspServer *server, const char *path);
int tst_rtsp_server_local_addr(const struct TstRtspServer *server, char *buf, size_t buf_len);
int tst_rtsp_server_active_publishers(struct TstRtspServer *server, uint64_t *out);
int tst_rtsp_server_total_rtp_packets_received(struct TstRtspServer *server, uint64_t *out);
int tst_rtsp_server_total_rtp_bytes_received(struct TstRtspServer *server, uint64_t *out);
int tst_rtsp_server_connections_reset_undelivered(struct TstRtspServer *server, uint64_t *out);
int tst_rtsp_server_write_timeouts(struct TstRtspServer *server, uint64_t *out);
int tst_rtsp_server_connections_reset_send_memory(struct TstRtspServer *server, uint64_t *out);
```

`tst_rtsp_server_builder_end_publish_mount_on_publisher_exit(builder, true)`
ends a mount when a publisher that reached RECORD leaves (default false).
Its receiver then reaches `TST_E_END_OF_STREAM`; remove and re-add the mount
to accept another publisher. The setting is server-wide in C; there are no
per-mount options. `tst_rtsp_server_builder_publish_idle_timeout(builder, secs)`
takes seconds, and zero (the default) leaves it unset. It applies after
RECORD and is re-armed only by a valid RTP packet of an announced payload
type, never by RTSP keepalives or RTCP.
`tst_rtsp_server_builder_undelivered_timeout_ms(builder, ms)` (1000 to 60000,
10000 by default; `tst_rtsp_server_builder_start` reports a value outside the
range as `TST_E_INVALID_CONFIG`) is how long an ended connection, a reader's
or a publisher's, may hold bytes its peer has not acknowledged. When it has
passed since the end the server resets the connection and logs one warning,
and `tst_rtsp_server_connections_reset_undelivered` counts it. That getter
also reads a stopped server, and `tst_rtsp_server_stop` does not wait for the
timeout. At most as many ended connections are followed at once as there may
be sessions. For one more, those whose peer has caught up or is gone are let
go; if that makes no room, the oldest of the source with the most is reset
before its time and counted; that can be a healthy end whose acknowledgement
was still on the way. Above 256 sessions the first step waits for the next
look at the connections, within about 50 ms, so another can be reset in the
place of one whose peer has just caught up. Linux and Android only: elsewhere
the value is checked and has no effect.

`tst_rtsp_server_builder_fanout_capacity(builder, frames)` sets how many
frames a mount queues for its readers (256 by default; 0 is taken as 1). A
value above 8192 makes `tst_rtsp_server_builder_start` return NULL with
`TST_E_INVALID_CONFIG`. A reader that falls behind by more loses the oldest
frames. A frame carries up to 1 316 bytes and one push queues all its frames at
once, so set more than the largest key frame takes (about 390 for one of
500 000 bytes).

Three more settings bound a live connection (C ABI 0.39; a value outside a
range is reported by `tst_rtsp_server_builder_start` as
`TST_E_INVALID_CONFIG`).
`tst_rtsp_server_builder_write_timeout_ms(builder, ms)` (1000 to 300000, 30000
by default; it cannot be turned off) is how long a peer may take nothing while
a write to it waits; the server then resets the connection, logs one warning,
and `tst_rtsp_server_write_timeouts` counts it. Linux, Android and macOS go by
what the peer has acknowledged; elsewhere, on Windows too, the connection is
reset when a write has waited and none was taken for this long, and so is that
of a reader too slow for one write in that time. A player that pauses by not
reading, without a `PAUSE`, meets it; for a long pause raise the session
timeout too.
`tst_rtsp_server_builder_publisher_recv_buffer(builder, bytes)` and
`tst_rtsp_server_builder_reader_send_buffer(builder, bytes)` (65536 to
268435456, or 0, the default) size the kernel buffer of a connection that
carries media itself (TCP-interleaved), from the RECORD or the PLAY on. 0 is
the system's own sizing on Linux and Android with kernel 5.15 or later, 1 MiB
there with an older kernel and 2 MiB on every other system.

On Linux and Android a connection of any size whose send side takes more
kernel memory than the largest size the system has reported for its send
buffer (Linux reports twice the size asked) plus 256 KiB, at three checks in a
row, each at least a second after the one before, is reset, warned of once and
counted by `tst_rtsp_server_connections_reset_send_memory`; elsewhere that
count reads 0. Both getters also read a stopped server. See [the resource
policy](/docs/reference/resource-policy.md#live-connections-of-the-rtsp-server).

Publish-mount handle:

<!-- compile: c-statements -->
```c
const char *tst_rtsp_publish_mount_path(const struct tst_rtsp_publish_mount_t *mount);
int tst_rtsp_publish_mount_peer_count(const struct tst_rtsp_publish_mount_t *mount, uint64_t *out);
int tst_rtsp_publish_mount_generation(const struct tst_rtsp_publish_mount_t *mount, uint64_t *out);
int tst_rtsp_publish_mount_get_stats(const struct tst_rtsp_publish_mount_t *mount, struct tst_rtsp_publish_mount_stats_t *out);
int tst_rtsp_publish_mount_publisher_info(const struct tst_rtsp_publish_mount_t *mount, struct tst_rtsp_publisher_info_t *out);
int tst_rtsp_publish_mount_cancel(struct tst_rtsp_publish_mount_t *mount);
struct TstRtpDemuxReceiver *tst_rtsp_publish_mount_into_demux_receiver(struct tst_rtsp_publish_mount_t *mount, const struct tst_demux_config_t *demux_cfg);
void tst_rtsp_publish_mount_free(struct tst_rtsp_publish_mount_t *mount);
```

Two ways to get a mount:

- **Registered names.** `tst_rtsp_server_add_publish_mount` registers a path up front (`TST_E_RTSP_MOUNT` for a duplicate or invalid path). An ANNOUNCE to any other path answers `404`.
- **On demand.** With `tst_rtsp_server_builder_accept_unregistered_publishers(builder, true)`, an ANNOUNCE to an unregistered path creates a publish mount and queues its handle. `tst_rtsp_server_next_publisher` hands each one out, in ANNOUNCE order, to exactly one caller. Up to 64 handles wait in that queue and the server holds up to 256 on-demand mounts; an ANNOUNCE past either bound answers `503`. Anyone who can reach the port can create mounts, so add `tst_rtsp_server_builder_auth_basic` or `_auth_digest_*` where that matters.

Return codes worth branching on:

| Code | Where | Meaning |
|---|---|---|
| `TST_E_BUFFER_FULL` (−4) | `tst_rtsp_server_next_publisher` | No mount arrived before the timeout; `*out` is NULL. Retry. Always the result when on-demand publishers are off. |
| `TST_E_CLOSED` (−7) | every publisher-role server entry point (`add_publish_mount`, `next_publisher`, `remove_mount`) | The server is stopped or hard-cancelled. A `next_publisher` call parked on another thread wakes with it when `tst_rtsp_server_stop` runs or the hard cancel fires. |
| `TST_E_CLOSED` (−7) | `_into_demux_receiver`, then `tst_rtp_demux_receiver_next_event` | A second take of the mount's transport; or, on the receiver, an explicit cancel (`tst_rtsp_publish_mount_cancel` or `tst_rtp_demux_receiver_cancel`). |
| `TST_E_CLOSED` (−7) | `tst_rtsp_mount_push_*`, `tst_rtsp_mount_flush` | The mount was removed with `tst_rtsp_server_remove_mount`, or the server ended; the handle's getters still answer. |
| `TST_E_END_OF_STREAM` (−12) | `tst_rtp_demux_receiver_next_event` | The mount ended after its recording publisher left with end-on-exit on, or was closed by `tst_rtsp_server_remove_mount`, `tst_rtsp_server_stop` or the hard cancel; what was already queued is delivered first. |
| `TST_E_RTSP_MOUNT` (−25) | `_add_publish_mount`, `_remove_mount` | Duplicate or invalid path, or no mount registered at the path. |
| `TST_E_INVALID_CONFIG` (−1) | `tst_rtsp_server_builder_start` (NULL) | A setting of the server that its build refuses: a bind URL that carries a user name or a password, a path other than `/` or a query (`_new` and `_bind` take a query of a client's own keys, such as `?transport=tcp`, and refuse any other key themselves), an empty `_auth_*` user name, a `_auth_basic` user name that contains `:`, or a capacity, timeout or buffer size outside its range. The text contains "invalid server config" and names the field, never the value. |
| `TST_E_RTSP_MOUNT` (−25) | `tst_rtsp_server_add_multicast_mount` (NULL) | The server does not allow UDP media (an `rtsps://` server unless `tst_rtsp_server_builder_allow_udp_media(builder, true)`). |

Rules the types do not enforce:

- **Take-once transport.** `tst_rtsp_publish_mount_into_demux_receiver` takes the mount's transport once across every handle to that mount; later calls return NULL with `TST_E_CLOSED`. By default the receiver outlives publisher churn: between publishers it stays open and silent, and the next publisher's bytes feed the same receiver. A next publisher with the same track layout arrives as ordinary continuity discontinuities; one with another track layout arrives as a new `TST_EVENT_KIND_PROGRAM_MAP` event, also at the same PMT version number: the previous publisher's units on the PIDs that leave come before it, and the next publisher's units follow on its own PIDs (on a PID both use for the same kind of stream, the unit left in flight comes after it). To give each publisher a receiver of its own instead, turn end-on-exit on (`tst_rtsp_server_builder_end_publish_mount_on_publisher_exit(builder, true)`, server-wide in C): when a recording publisher leaves, the mount ends, its receiver reads `TST_E_END_OF_STREAM` and later publishers are refused until the application calls `tst_rtsp_server_remove_mount` and `tst_rtsp_server_add_publish_mount` for the path again, which gives a new mount (its `generation` starts at 0) and a new receiver. Removing a mount that has not ended disconnects the publisher it holds.
- **Freeing a handle never closes the mount.** `tst_rtsp_publish_mount_free` releases the handle only. An on-demand mount stays registered after its publisher leaves until `tst_rtsp_server_remove_mount` removes it, which also sends a live publisher RTSP Notice 5402 and disconnects it.
- **Every shutdown ends the mounts.** `tst_rtsp_server_stop` and the hard cancel (`tst_rtsp_cancel_handle_cancel`) close every publish mount, so each bound receiver reads `TST_E_END_OF_STREAM`, and both wake a parked `next_publisher`; only the hard cancel skips the Notice 5402 teardown. From the moment `tst_rtsp_server_stop` begins, and after the hard cancel or `tst_rtsp_server_free`, a local mount's `tst_rtsp_mount_push_*` and `tst_rtsp_mount_flush` return `TST_E_CLOSED`. Shut down with stop, join the threads reading the receivers, then close the receivers, free the mount handles, and free the server last. Never call `tst_rtsp_server_free` while another thread is inside one of the server's calls.
- **Expired handles.** `next_publisher` can return a handle whose mount was removed while it waited in the queue. Its receiver reads `TST_E_END_OF_STREAM` at once.
- **One `next_publisher` caller at a time.** Concurrent callers are served one at a time, so a call made while another waits can overrun its own timeout.
- **Counters ride getters.** `tst_server_stats_t` keeps its layout; the publisher counters are out-parameter getters, and per-mount numbers are in `tst_rtsp_publish_mount_stats_t` (`alignment` is one of the four `tst_rtsp_clock_alignment` values). The mount getters keep working after the mount is closed.
- **Port 0.** `tst_rtsp_server_local_addr` writes the bound address NUL-terminated and returns the bytes written, so a server built on port 0 can report the port the kernel picked. A buffer too small for the address plus its NUL is `TST_E_INVALID_CONFIG` ("buffer too small") and nothing is written; 64 bytes holds any address. `tst_hls_publisher_local_addr` and `tst_hls_server_handle_local_addr` write the same way, but answer `TST_E_HLS_CONFIG` for a buffer that is too small. They answer it too when there is no address to give: a publisher without a server, a finished publisher, a server handle that was shut down. A stopped RTSP server answers `TST_E_CLOSED`. A null pointer is `TST_E_INVALID_CONFIG` in all three.

ffmpeg pushes elementary tracks and cannot push KLV over RTSP; GStreamer's `rtspclientsink` can push MPEG-TS or H.264 + KLV. The C example [`recv_rtsp_publish.c`](/bindings/c/examples/receiving/recv_rtsp_publish.c) runs the whole loop, with push commands in its header; the [publisher ingest recipe](/docs/cookbook/receiving/rtsp-publish-ingest.md) covers the same flow from Rust.

The other direction, publishing to an RTSP server with ANNOUNCE / RECORD, is not in the C API yet: Rust, Python and the JVM have the push client ([Push to an RTSP server](/docs/cookbook/sending/rtsp-push.md); [deferred features](/docs/project/deferred-features.md#the-rtsp-push-client-in-the-c-api)).

### Server options: UDP media, Digest answers, a reader cap (ABI 32)

<!-- compile: c-statements -->
```c
void tst_rtsp_server_builder_allow_udp_media(struct TstRtspServerBuilder *builder, bool yes);
void tst_rtsp_server_builder_accept_digest_without_qop(struct TstRtspServerBuilder *builder, bool yes);
void tst_rtsp_server_builder_max_readers(struct TstRtspServerBuilder *builder, uint32_t n);
```

- **UDP media.** A server that does not allow media over UDP answers `461 Unsupported Transport` to every SETUP, reader or publisher, that offers no TCP-interleaved transport, and `tst_rtsp_server_add_multicast_mount` returns NULL with `TST_E_RTSP_MOUNT` (a multicast mount sends to its group without any session); an interleaved SETUP is served as before. Left uncalled, an `rtsp://` server allows it and an `rtsps://` server does NOT, so an `rtsps://` server sends and takes media only inside the TLS connection. `yes = true` on an `rtsps://` server brings back the unencrypted UDP media of 0.10.0; `yes = false` makes a plain server TCP-only.
- **Digest answers without `qop`.** GStreamer 1.24's `rtspsrc` and `rtspclientsink` answer a Digest challenge in the RFC 2069 form, without `qop`, and the server refuses that with `401` by default. With `tst_rtsp_server_builder_accept_digest_without_qop(builder, true)` it is accepted, for Digest MD5 and SHA-256 alike; the challenge is unchanged and an answer with `qop` is checked as before. What is given up, only for such clients: replay protection inside one connection (the nonce is still per connection and never accepted on another). GStreamer 1.24 authenticates with Basic, or with Digest MD5 under this option, never with Digest SHA-256.
- **A reader cap.** `tst_rtsp_server_builder_max_readers(builder, n)` lets at most `n` reader sessions hold a slot at once, from a reader's SETUP to the end of its role (TEARDOWN, a refusal on its own mount, the end of its connection); readers of a multicast mount count, publishers do not. A reader's SETUP over the cap is answered `453 Not Enough Bandwidth` and its connection is closed; a C client's `tst_rtsp_client_builder_connect` then returns NULL with `TST_E_RTSP_PROTOCOL`. Not calling it leaves no cap besides `_max_sessions`; `n = 0` admits no reader at all (an ingest-only server), whereas `_max_sessions` floors 0 to 1. With `n` below `max_sessions` readers cannot take every connection of a server that also takes publishers; a cap at or above `max_sessions` protects nothing, and a connection without a session still holds one of the `max_sessions` for up to 30 s (on an `rtsps://` server up to 30 s more before that, for its TLS handshake).

The client side follows the same rule: an `rtsps://` pull whose builder never calls `tst_rtsp_client_builder_transport_pref` asks for TCP-interleaved only, so its media stays inside the TLS connection; `?transport=udp` on the URL, or the setter with `0` (UDP first) or `1` (UDP only), asks for UDP, and a server that grants it then sends the media unencrypted.

## UDP and RIST ingest: the publisher's address (`TST_HAS_UDP`, `TST_HAS_RIST`)

A server that takes UDP or RIST ingest on its own ports can ask each receiver who is publishing to it and keep it to one address (ABI 31). Each of `tst_udp_receiver`, `tst_udp_demux_receiver`, `tst_rist_receiver` and `tst_rist_demux_receiver` has the same two getters:

<!-- compile: c-statements -->
```c
int tst_udp_receiver_peer_addr(struct TstUdpReceiver *p, char *buf, size_t buf_len);
int tst_udp_receiver_get_source_rejected(struct TstUdpReceiver *p, uint64_t *out);
```

- **`_peer_addr`** writes the address of the sender of the datagram (UDP) or block (RIST) delivered last, where that address is known, as NUL-terminated `ip:port` (`[v6]:port` for IPv6), and returns its length. It returns 0 and writes `""` until the first one from a known address is delivered. An IPv4 sender on a dual-stack (`[::]`) bind is written in IPv4 form. On UDP a link-local IPv6 sender's address carries its interface index inside the brackets (`[fe80::1%2]:port`); a RIST address never carries one. A buffer too small for the text plus its NUL (`buf_len == 0` included) is `TST_E_INVALID_CONFIG` ("buffer too small") and nothing is written; 64 bytes hold any address.
- **`_get_source_rejected`** reads what the `source` pin below turned away; 0 without a pin. On UDP it counts datagrams. On RIST it counts each time librist reported a sender the pin refuses or whose address could not be read, and each block it refused before delivery.
- Both read a record kept beside the receiver, so they never wait behind a receive parked on another thread. Like the demux receivers' `_get_ts_bytes_demuxed` counters, they still answer after `_cancel`, after a receive ended with an error, and after a caught panic emptied the handle. `_close` frees the handle, as for every getter.

**The address is not proof.** It is the source address of the datagrams, and nothing proves the sender can receive there: it can be forged. SRT, RTSP and TCP addresses are proven by a handshake; UDP and RIST ones are not, and on RIST a pre-shared key does not prove it either (a recording replayed one way from another address was accepted and delivered). Use it for logging and per-address rules, not as an identity.

**The `source` key.** A `udp://` or `rist://@…` receiver URL takes `?source=<ip>` or `?source=first`; data from any other IP is dropped and counted in `_get_source_rejected`, and neither sender is told. On UDP a dropped datagram is in no received counter. Without the key a receiver delivers every sender that reaches it, interleaved, and `_peer_addr` names whichever delivered last.

- The pin compares the IP address only, never the port: a sender that restarts, or whose NAT changes its port, continues.
- `source=first` latches the IP of the first delivered datagram or block and holds it until the receiver is closed; there is no release. On UDP any first datagram with a payload takes it, whoever sent it (an empty datagram does not); on a RIST receiver with a pre-shared key only a sender whose data decrypts can, and that includes a recording of the publisher's earlier data replayed from any address.
- If the publisher's IP changes under a pin, its datagrams are rejected and counted, and the receiver delivers nothing until it is closed and reopened.
- An IPv4 sender on a dual-stack bind is compared in IPv4 form.
- A sender URL with the key is refused, and so is a value that is neither an IP literal nor `first`; an IPv6 pin on a `udp://` receiver bound to an IPv4 address is refused at open. A misspelt key (`?sourse=`) is ignored like any unknown key, which leaves the receiver without a pin.

[`recv_udp.c`](/bindings/c/examples/receiving/recv_udp.c) prints the publisher's address after its first packet.

## Language-specific gotchas

**`_close` lifecycle contract.** Every handle has a `tst_<thing>_close()` function. The contract:

- Calling `_close(NULL)` is a safe no-op.
- After a successful close the pointer is invalid; **calling close again on the same non-null pointer is undefined behavior.**
- Concurrent close-from-multiple-threads on the same live pointer is also UB. Bindings must coordinate close against data-path use.

Treat handles as moved-into the close call: set your local variable to `NULL` immediately after, or wrap close in an `if (handle) { ...close...; handle = NULL; }` guard.

**C++.** `tstrans.h` compiles as C++ (C++11 and later) and carries its own `extern "C"` guards, so `#include "tstrans.h"` is all a C++ translation unit needs.

**End of stream versus failure.** `TST_E_END_OF_STREAM` (-12) is the **peer's** end of the stream: the TCP FIN, an SRT peer close, a removed mount or a stopped server. `_cancel` gives `TST_E_CLOSED` (-7) on every transport; it is terminal, every later receive, send, flush or finish returns it, and the handle stays valid until `_close`, which frees it. Getters, stats and reset calls still answer after a `_cancel`. A caught panic in a mutating call empties the handle, so after it every call, getters included, returns `TST_E_CLOSED` (see below). On plain SRT receivers (`tst_receiver_*`, `tst_raw_receiver_*`, `tst_demux_receiver_*`) a lost connection is also -12, because libsrt cannot tell a peer close from an abort. On TCP, UDP, RIST and RTP a reset or read failure is `TST_E_TRANSPORT` (-8), with the transport's message in `tst_get_last_error_str()`.

**Configs are copied, not consumed, by `_open`.** `tst_mux_sender_open(url, cfg)`, `tst_muxer_open(cfg)`, and their managed variants copy what they need from the config; the caller still owns it and frees it with `tst_mux_config_free(cfg)`, right after the open or after reusing it for further opens.

**`?pkt_size=` on `tcp://` and `rist://`.** A `tcp://` or `tcps://` URL accepts `?pkt_size=` (bytes, with the `K` and `M` suffixes) as the largest payload chunk one send takes, as a `udp://` URL does. A `rist://` sender URL accepts it as its per-send payload cap, from 1 to 9968 bytes; a receiver ignores it.

**Error surface.** Errors are flat negative `TST_E_*` integers returned directly by the function. The most recent error is also written to a thread-local slot:

<!-- compile: c-statements -->
```c
int rc = tst_mux_sender_send_video(snd, nal, len, pts, true);
if (rc != 0) {
    fprintf(stderr, "rc=%d (%s)\n", rc, tst_get_last_error_str());
    // tst_get_last_error() also returns rc; tst_clear_last_error() zeros the slot.
}
```

The full code table is in `tstrans.h` (search `TST_E_`). Key transient-vs-persistent distinction:

- `TST_E_NOT_AVAILABLE` (-13) — **transient**. The next call may succeed (e.g., a managed transport is mid-reconnect).
- `TST_E_NOT_FOUND` (-14) — **persistent**. The next call with the same key will return the same error (e.g., asking for stream stats on a PID the demuxer never saw).
- `TST_E_INVALID_USAGE` (-9) — **programmer bug**. The call does not fit the handle's configuration (e.g., `tst_mux_sender_send_klv` on a sender with no KLV stream, or the single-stream form when two KLV streams are configured). A closed handle is not one of these cases: `_close` frees the allocation, so any later call on that pointer is undefined behaviour, not an error code.

See [Binding-authors guide](/docs/reference/binding-authors.md#transient-vs-persistent-error-codes) for the full mapping recipe.

**Panics are mapped, not propagated.** Every `extern "C"` entry point wraps the Rust call in a `ffi_catch` shim. A Rust panic returns the function's own failure shape — NULL for constructors, a negative code for int-returning calls (`TST_E_INTERNAL` -10 or `TST_E_PANIC_CAUGHT` -11, per function), the documented sentinel for the rest — and the last error is `TST_E_PANIC_CAUGHT` with the panic message in `tst_get_last_error_str()` — never as a `std::abort` or a stack-unwind into your C runtime. A panic while a MUTATING call is working on the handle's shell also retires it (a panic earlier, in the call's own argument handling, is caught without retiring the handle), so every later call that needs the shell, the statistics getters included, returns `TST_E_CLOSED`. On a receiver the getters that read a record kept beside the shell still answer: `_get_ts_bytes_demuxed`, `_end_reason`, `_peer_addr`, `_get_source_rejected` and `tst_managed_demux_receiver_get_reconnect_stats`. The handle stays valid until `_close`, which frees it; a panic inside a read-only accessor (`_get_stats`, `_is_alive`) reports the code and leaves the handle usable. The muxing senders (`tst_*mux_sender_*`) are the exception: a panic in one of their sends, in `_finish` or in `_reset_stats` leaves the handle in place, and a later statistics call can return 0 with every counter at zero. Close such a sender after `TST_E_PANIC_CAUGHT`.

**Stream handles are `uint32_t` with packed metadata.** `tst_mux_config_add_video_stream` returns a `tst_video_stream_handle_t` whose high bits encode program/stream indices. The library validates these at every push-time call; **don't fabricate them by hand** — bit-twiddled values are rejected with `TST_E_INVALID_USAGE`. `TST_INVALID_STREAM_HANDLE` (`UINT32_MAX`) is the failure sentinel returned from the add-stream calls.

**No `#[non_exhaustive]` on C enums.** Enums are stable `int32_t` constants; new variants get assigned the next integer. Write switches with a safe `default:` arm for forward-compat:

<!-- compile: c-statements -->
```c
switch (ev.kind) {
    case TST_EVENT_KIND_PROGRAM_MAP:  /* ... */ break;
    case TST_EVENT_KIND_SAMPLE:       /* ... */ break;
    /* ... */
    default: /* future variant — log and skip */ break;
}
```

**Threading.** Pipeline shells (`tst_mux_sender_t`, `tst_demux_receiver_t`, etc.) are internally synchronized — the data-path methods (`_send_*`, `_recv_*`, `_pull`) are callable from multiple threads concurrently. That holds only while the handle is live. `_close` is not a data-path call and not an interrupter: it must not run while any call on the handle is in flight, because a call that enters at the same moment, or after, uses freed memory. The supported sequence is `_cancel` (from any thread), wait for the parked call to return, then `_close` from the owning thread; on a TCP sender it resets the connection when bytes it wrote have not left the machine (the in-order end is under **Cancellation** below). `_close` is implemented cancel-first as a defence against mistakes, not as a contract. Serialize `_close` against every other use of the handle: cancel, join the threads that use it, then close. **Configs (`tst_mux_config_t`, `tst_sender_config_t`, etc.) are NOT.** Build a config on one thread, hand it to `_open`, then never touch it again.

**What answers while another thread is parked.** Statistics getters (`_get_stats`, `_get_mux_sender_stats`, `_get_socket_stats`, `_get_stream_stats`, `_get_stream_codec_stats`, `_get_stream_last_seen_micros`, and `_get_reconnect_stats` on the three managed senders) take the same lock as the data-path calls, so each waits for a send, a receive or a `_finish` in progress on another thread. The HLS publisher's `tst_publisher_get_stats`, `tst_hls_publisher_get_hls_stats`, `tst_hls_publisher_get_forced_cuts` and `tst_hls_publisher_render_playlist`, and `tst_mux_publisher_get_publisher_stats`, wait for a push or a cut in the same way. A thread that watches for a stalled sender must therefore not poll them to decide on a `_cancel`: let the sending thread record its progress in a variable of your own. These never wait for a call in progress: `_cancel` (on an SRT sender it can itself take up to the linger time, see **Cancellation** below), the receivers' `_end_reason`, `_peer_addr` and `_get_source_rejected`, the demux receivers' `_get_ts_bytes_demuxed`, `tst_managed_demux_receiver_get_reconnect_stats` (the call for a watchdog that looks for an outage), `tst_hls_publisher_get_server_stats`, `tst_hls_publisher_local_addr`, `tst_mux_publisher_get_stats` and `tst_mux_publisher_get_server_stats`. On an RTSP server, calls wait for a `tst_rtsp_server_stop` in progress, but for `tst_rtsp_server_cancel_handle` and the three counters of reset connections (`tst_rtsp_server_connections_reset_undelivered`, `tst_rtsp_server_write_timeouts`, `tst_rtsp_server_connections_reset_send_memory`), which also answer after the stop; `tst_rtsp_server_get_stats` then returns `TST_E_CLOSED`.

**Cancellation.** Every shell, on every transport (SRT, RTP, UDP, TCP, RIST), has a `_cancel` (`tst_mux_sender_cancel`, `tst_demux_receiver_cancel`, `tst_udp_receiver_cancel`, `tst_rist_receiver_cancel`, …): it waits for no call in progress and is callable from any thread, idempotent, and the only call that interrupts another thread's parked call. It closes the underlying socket (SRT) or flags the transport (the others) so a thread parked in `_send` / `_recv` returns promptly (on an SRT sender with data the receiver has not acknowledged, libsrt first lingers for it, up to 5 s by default, and both the cancel and the parked call can take that long); a UDP receive notices it within its 100 ms poll. What that call returns: `TST_E_CLOSED` (-7) on every shell, managed or plain, for the call that observes the cancel and every call after it, including a receive, send, `_flush` or `_finish` that finds packets or a partial bundle still buffered. libsrt reports the closed socket as a broken connection, but `SrtTransport` reads its own cancel latch afterwards and reports the cancel the caller asked for. A RIST receive does not park: `tst_rist_*_recv_ts` / `_next_event` is a single ~100 ms librist poll that returns `TST_E_BUFFER_FULL` when nothing arrived, so callers poll in a loop and stop the loop themselves. To shut a handle down, `_cancel` it, join the threads that use it, then call `_close`, which frees it. On a TCP sender (`tst_tcp_sender_*`, `tst_tcp_mux_sender_*`) that shutdown resets the connection when bytes it wrote have not left the machine. To end one in order, stop its sending thread with a flag of your own instead: a send returns `TST_E_BUFFER_FULL` after about 100 ms in which the kernel took none of it, and otherwise once all of it is written. That thread then calls `_flush`, again while it returns `TST_E_BUFFER_FULL` (what a flush could not send stays held for the next one), and `_close`, with no `_cancel`. A mux sender calls `_finish` and `_close` instead: a `_finish` that returns `TST_E_BUFFER_FULL` has dropped what it still held, and the connection still closes in order. A `_finish` that failed is final: every later one returns `TST_E_CLOSED`, so do not call it again. Against a receiver that takes nothing at all, only `_cancel` ends a send, and the reset is then the end. See [A cancelled TCP sender resets](/docs/reference/srt-cancel-handle.md#a-cancelled-tcp-sender-resets) and [SRT cancel handle](/docs/reference/srt-cancel-handle.md) for the Rust-layer pattern.

**Silent-peer detection (managed SRT senders, Provisional).** `x-silentpeertimeout=<ms>` (1 000 to 2 147 483) on the URL of `tst_managed_sender_open`, `tst_managed_raw_sender_open` or `tst_managed_mux_sender_open` makes the sender abandon its connection and reconnect when the peer has answered none of its sends for that window, instead of waiting for libsrt's own break (about 5 s). Every other SRT open (a plain sender, every receiver, caller or listener) refuses the key with `TST_E_INVALID_CONFIG` and a message naming it, as it refuses a value outside the range. The window must be longer than the link's round trip plus its jitter: with a shorter one every new connection is abandoned before its first answer arrives, and a working link reconnects for ever (or gives up at `max_attempts`); a window at or above libsrt's own break (about 5 s) never fires first. The C statistics show a trip only as a reconnect (`reconnect_attempts`). What a trip loses and the limits are in [Detecting a silent peer](/docs/guides/srt.md#detecting-a-silent-peer).

**Ending a plain sender.** A plain sender (`tst_sender_*`, `tst_managed_sender_*`, `tst_udp_sender_*`, `tst_tcp_sender_*`, `tst_rist_sender_*`, `tst_rtp_sender_*`) sends in bundles of seven TS packets and holds a stream's first packets back until it is sure of their alignment. C has no `_finish` for it, and `_close` is cancel-first and sends nothing it still holds, so the end that sends everything a flush can verify is `_flush`, then `_close`. What a flush cannot verify is lost without a report, because C has no end-of-stream pass for a plain sender: a partial last packet, bytes that are not TS, and packets behind skipped bytes that fewer than three consecutive sync bytes confirm. A `_flush` sends the whole packets held, including a stream of only one or two packets, as long as no byte has been skipped and every packet boundary it holds reads the TS sync byte (`0x47`); once bytes were skipped it sends nothing until three consecutive sync bytes confirm the alignment again. A flush is therefore your word that the bytes sent so far are a stream: bytes that only look aligned (`0x47` at offset 0, and at 188) are sent as packets too, before a third boundary could refute them. When they were the head of a real stream lying off that 188-byte grid, every real packet that starts inside them is lost with them (one for 188 bytes, two for 376). A later send or flush can then put a further 188 bytes that are not a packet on the wire, each costing the real packet that starts inside it, until a boundary fails and the sender resyncs. A flush of such a start with fewer than 188 bytes held sends nothing. A TCP sender (`tst_tcp_sender_*`, `tst_tcp_mux_sender_*`) that you `_cancel`ed before its `_close` resets the connection at the `_close` when bytes it wrote have not left the machine, so the cancel-join-close shutdown above discards them; `_flush` (again while it returns `TST_E_BUFFER_FULL`) then `_close`, with no `_cancel`, closes in order and delivers what the receiver takes within the close's bound (twice the round trip, 250 ms to 5 s, and 250 ms on Android, counted over `tcps://` from the last bytes the kernel took); `_close` blocks 5 s at most. See [A cancelled TCP sender resets](/docs/reference/srt-cancel-handle.md#a-cancelled-tcp-sender-resets).

The library never runs your code on its threads: no callback of yours is ever invoked from a thread the library owns. See [Architecture](/docs/reference/architecture.md) for the rule.

**RTSP client credentials.** `tst_rtsp_client_builder_new` takes the URL's userinfo as the credentials and a `tst_rtsp_client_builder_auth_*` setter overrides it; a user name without a password (`rtsp://admin@cam/live`) answers a challenge with an empty password, as `rtsp://admin:@cam/live` does. An empty user name (a `tst_rtsp_client_builder_auth_*` setter given `""`, or `rtsp://:pw@cam/live`) is no credentials: a challenge then fails with `TST_E_RTSP_AUTH_FAILED`.

**RTSP client URL, media source (Provisional) and UDP ports (ABI 34).** A query key of an `rtsp://` URL that the client does not know (`?channel=1&subtype=0` on a camera) is the server's and is sent in every request as written, so a misspelt client key goes to the server too; a raw `@` behind the `?` fails `tst_rtsp_client_builder_new` with `TST_E_RTSP_PROTOCOL` (write `%40`), and a fragment in the path or the query is never sent. A session over UDP takes its media only from the server's own address and from the address its SETUP reply names in `source=`; `tst_rtsp_client_builder_media_source(builder, kind, ip)` changes it: `TST_RTSP_MEDIA_SOURCE_IP` with an IPv4 or IPv6 literal in `ip` (one no datagram can come from, unspecified, multicast or broadcast, is refused), or `TST_RTSP_MEDIA_SOURCE_ANY` for every sender, every SSRC merged, as before 0.11.0 (`TST_RTSP_MEDIA_SOURCE_SETUP_REPLY` is the default). What the pin drops is read with `tst_rtp_demux_receiver_get_source_rejected` on the receiver the session becomes; pinned, the receiver takes nothing before the client's first PLAY. A `source=` host name that gives the client no address of the control connection's family by the request's deadline is ignored with no error (the C library has no view of the Rust library's log), and the server's own address is the one taken. The media ports are an even pair the operating system picks, in the control connection's address family; `tst_rtsp_client_builder_udp_port_range(builder, lo, hi)` keeps them inside a range (an even RTP port and the next one). Both setters return 0, or `TST_E_INVALID_CONFIG` with the builder unchanged for a bad value; a session over TCP-interleaved is affected by neither.

**RTSP client: the addresses to dial (Provisional, ABI 36).** `tst_rtsp_client_builder_connect_to(builder, addrs, n)` gives the client `n` IPv4 or IPv6 literals to dial, in order and within the one connect timeout, in place of resolving the URL's host, which stays the name in the request and the TLS check. An empty list, a text that is no address literal and an address that names no single host fail with `TST_E_INVALID_CONFIG` and leave the builder as it was. A client given addresses resolves no `source=` host name and joins no multicast group a SETUP reply names. The `tcp://` and `tcps://` opens take a URL alone and have no such setting. See [Send to an address a stranger named](/docs/cookbook/sending/dial-a-checked-address.md).

**RTSP client receive.** The receiver returned by `tst_rtsp_session_into_demux_receiver` owns the RTSP control connection until `tst_rtp_demux_receiver_close`, which writes TEARDOWN and waits for its reply under one 500 ms bound, then stops the RTSP client's thread and waits up to 2 s for it, so the close can take up to about 2.5 s. A non-NULL return frees the session pointer; a NULL return leaves it with the caller to free with `tst_rtsp_session_teardown_and_free`. That call returns 0 for a 2xx reply and for `454 Session Not Found` (the session is already gone); a TEARDOWN the server refuses with another status returns that status's code (`TST_E_RTSP_PROTOCOL`, or `TST_E_RTSP_NOT_FOUND` for a 404). A first 401 is answered once with the credentials, unless it carries no `WWW-Authenticate` header (`TST_E_RTSP_PROTOCOL`), the client has no credentials (`TST_E_RTSP_AUTH_FAILED`) or its challenge offers no scheme the client may answer (`TST_E_RTSP_AUTH_REQUIRED`); a 401 to that retry returns `TST_E_RTSP_AUTH_FAILED`. It bounds its TEARDOWN exchange (the write and the reply) to 500 ms and returns `TST_E_RTSP_TIMEOUT` when the bound passes; a session cancelled with `tst_rtsp_session_cancel` before the call still writes its TEARDOWN, does not wait for the reply and returns `TST_E_CLOSED`. After the TEARDOWN it waits up to 2 s for the client's thread, as the receiver's close does. The handle is freed in every case.

**Process exit with a call still parked.** Cancel, join and `_close` before
the process exits — that is still the shape to write (for a TCP sender
whose last bytes must arrive, the in-order end under **Cancellation**
above). If a thread is
nevertheless inside an SRT call when `exit()` runs (or `main` returns), the
library gets it out: its exit handler refuses every SRT call that has not
started yet, closes every SRT socket that is still open, waits for the calls
in flight to return — the whole call, not only the part that blocks — and
only then runs libsrt's own cleanup. Before 0.7.0 a thread left in an accept
made that cleanup wait forever and the process never terminated.

Two limits. The wait is bounded at 2 s; if a call is still in flight after
that, libsrt's cleanup runs anyway and that thread may crash or hang the
exiting process, which is what every such program risked before the guard
existed. And the 2 s does not bound exit as a whole: closing a connected
sender that still has unsent data takes up to that socket's linger time
(`?linger=` on the URL; 5 s by default on the sender opens), and the handler
closes the open sockets one after the other before the wait starts. A call
made after the handler has started — from a thread that is still running
while the process exits — returns `TST_E_CLOSED` without entering libsrt.

This matters most
for the listener-mode opens (`tst_demux_receiver_open_listener`,
`tst_managed_demux_receiver_open_listener`, …): they block in their first
accept BEFORE returning a handle, so there is nothing to `_cancel` while they
wait for a peer. The unparked call reports `TST_E_CLOSED` (a listener-mode
open returns `NULL` with that code), but the process is already on its way
out — treat it as a way to leave, not as an event to handle. A program that
closed everything pays nothing at exit.

## Where this binding differs from the Rust core

The C surface is `tst_pipeline` + `tst_srt` mechanically projected through `cbindgen`, with these structural deviations:

- **Opaque pointers, not typed references.** Rust uses `&mut MuxSender<SrtTransport>`; C uses `tst_mux_sender_t *` — a pointer to an opaque struct. You can't reach inside the struct or compose handles structurally.
- **Stable integer enums.** Rust's `#[non_exhaustive]` enums become flat `int32_t`-backed C enums; new variants land at the next integer. The Rust-side wildcard arm requirement is invisible at the C ABI.
- **No iterator types.** Rust's `Iterator<Item = DemuxEvent>` becomes a poll-style `tst_demux_receiver_recv_event(rx, &out_event)` — call in a loop, terminate on `TST_E_END_OF_STREAM`.
- **No generics.** Rust's `MuxSender<T: Transport>` collapses to one concrete `tst_mux_sender_t` (SRT-backed). No `RecvTransport` mock at the C ABI — wire-up tests use real SRT loopback.
- **Panic mapping.** A Rust panic is caught at the boundary instead of unwinding into your C runtime: the last error is `TST_E_PANIC_CAUGHT`, and the return value is the function's own failure shape, which differs per function (see "Panics are mapped, not propagated" above).
- **Explicit lifecycle.** Every handle needs an explicit `_close` / `_free` call — no `Drop` semantics. NULL-safe on the way in, UB on double-close of a non-null pointer.
- **Stream handles are validated `uint32_t`s.** Rust's `VideoStreamHandle` is a newtype enforcing program/stream indices at the type level; the C ABI smuggles the same metadata through the high bits of a `uint32_t` and validates at every push call.

If you're wrapping `tst-c` to build a higher-language binding (Java, Go, C#, Erlang NIF), start with [Binding-authors guide](/docs/reference/binding-authors.md) — it has per-language idiomatic-shape patterns and the full error-mapping contract.
