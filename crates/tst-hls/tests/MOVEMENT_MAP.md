# tst-hls integration-test map

The tst-hls test suite uses standalone binaries — one file per domain.
This file documents what each binary covers.

## Test binaries

| Binary | Feature gates | What it covers |
|---|---|---|
| `net_hls_e2e` | `serve` | `MuxPublisher<HlsPublisher>` over TCP; three GOPs give three segments with the durations their timestamps say, each fetched; an `ffmpeg` pull client reads `/playlist.m3u8` to its end, must exit cleanly, and its copy must hold every access unit pushed (not a decode or byte-identity check). The `ffmpeg` test is skipped if `ffmpeg` is absent. Moved from `crates/tst-tcp/tests/hls_e2e.rs`. |
| `net_hls_segment_golden` | `serve` | Byte pin for `MuxPublisher<HlsPublisher>`: a fixed feed (H.264 + KLV, one keyframe cut, one explicit cut) must reproduce the committed `fixtures/hls-golden/segment_*.ts` byte for byte, and the playlist's non-duration lines. `TST_REGEN_HLS_GOLDEN=1` rewrites the fixtures; they were rendered before the segmenting transport moved into `MuxSender`, so a diff means the bytes changed. |
| `net_http_admission` | `serve` (the `hlss://` tests also `tls`) | The limits the server holds every client to, set small through `hls://` URL keys: the head deadline (a silent client, an idle keep-alive connection) and the TLS handshake's; a head over `max_header_bytes` or `max_headers` answered 431; the connection over `max_connections` closed at once, nothing sent; a client that reads nothing reset at `write_timeout`, plain and TLS, and a stalled client reset when the server stops; a deadline end closes rather than resets; a segment of many chunks arrives whole; a client that stops reading and sends on leaves little unread in the server's kernel (Linux), and a head as large as the receive buffer is answered; a connection that sent a CORS preflight held to the head deadline and to the cap like any other; each `HlsServerStats` counter, and `server_stats()` on a publisher without a server and on the serving handle. |
| `net_http_hardening` | `serve` | Serve-from-known-set security model (CWE-22 closure): traversal paths and unknown segment names → 404; only segmenter-known names serve bytes. Methods but GET and HEAD rejected. Basic-auth covers every request but a CORS preflight, whose one fixed answer names nothing. The CORS headers with and without `cors_origin`, and the cache headers of segments and of everything else. |
| `net_klv_interop` | `serve` | KLV-over-HLS client contract: `MuxPublisher<HlsPublisher>` produces segments that a fresh per-segment `Demuxer` recovers PAT-first (independent decodability), with KLV carried in the hls.js-native shape — a dedicated PES PID tagged with the `KLVA` registration descriptor, bare-SMPTE-UL payloads that round-trip byte-identically, and strictly monotonic 90 kHz PTS. Re-demuxes segment files off disk (never speaks HTTP), but serve-gated because `HlsPublisherBuilder` pulls the server in. |
| `net_output_dir_trust` | unix only | Output-directory trust: a 0777 or symlinked `output_dir` is refused with `UntrustedOutputDir`; planted symlinks named like a segment or the playlist temp file are not followed; a private directory works end to end; a known segment the server cannot open answers 503, one that is gone 404. |
| `playlist_rules` | none | RFC 8216's rules on the `playlist.m3u8` a files-only `MuxPublisher<HlsPublisher>` writes, version after version: an encoder reset is marked once, no `#EXTINF` passes the target after a producer stall, and every LIVE segment keeps its Discontinuity Sequence Number across evictions; ffmpeg, when present, reads a LIVE playlist across a discontinuity before and after `finish`. |

## Equivalence note

`hls_e2e` was originally in `crates/tst-tcp/tests/` (gated `#![cfg(feature = "hls")]`).
It was relocated here when the HLS module moved from `tst-tcp` into `tst-hls`;
the feature gate was updated from `hls` → `serve` to match tst-hls's feature names.
