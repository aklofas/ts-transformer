# tst-rtp integration-test movement map

The 27 former top-level `tests/*.rs` integration binaries were consolidated
into **3 domain harnesses** (`net_rtp`, `net_rtsp_client`, `net_rtsp_server`),
same `#[path] mod` pattern as the other crates: `tests/<domain>.rs` includes
its members from `tests/<domain>/`. A fourth, single-file binary,
`net_rtsp_server_runtime`, holds the server's thread-count and stop-drain
probes: a thread-count delta is only reliable with no sibling test building a
server in the same process, so it keeps its own binary.

This history predates the binaries added later, so the counts above describe
the consolidation as it happened; the "Current binaries" list is the
authority.

## Current binaries

- `depay_alloc` (no network: a counting allocator shows that the depacketizer drops an over-cap unit without copying it)
- `net_conformance`
- `net_h264`
- `net_rtp`
- `net_rtsp_client`
- `net_rtsp_push`
- `net_rtsp_server`
- `net_rtsp_server_runtime`
- `net_rtsp_server_alloc` (a counting allocator shows what an MPEG-TS publish mount's reader fan-out keeps allocated while a reader has stopped reading)
- `net_rtsp_undelivered`

The rest of this file records the consolidation that produced them; it is history, and the list above is the current layout.

## What changed (and what did not)

- **Test bodies are unchanged.** Pure relocation.
- The `rtcp_` / `rtsp_client_` / `rtsp_server_` filename prefixes (redundant
  with the domain dir) were dropped; the `rtp` members kept their names.
- Fully-qualified paths gained a `<domain>::<file>::` prefix. Filtering still
  works: `cargo test -p tst-rtp --test net_rtsp_server mount::`.
- The shared fixtures (`fixtures/rtsp_loopback_server.rs`,
  `fixtures/tls_certs.rs`) are now declared once at each domain binary's root
  (`#[path = "fixtures/mod.rs"] mod fixtures;`) instead of per-file; member
  imports changed from `use fixtures::…` to `use crate::fixtures::…`. (The
  `rtp` domain doesn't use fixtures, so it has none. `tls_certs` stays
  `#[cfg(feature = "tls")]`, so no-default-features builds are unaffected.)

## Equivalence check

No test added/dropped/renamed: tst-rtp's `cargo test -- --list` count is
unchanged (310) and the test leaf-name multiset is byte-identical before/after
(active + `--ignored`, both feature modes).

## Movement table

### `rtp/` — raw RTP-over-UDP unicast + multicast loopback

| old `tests/…` | new `tests/…` |
| --- | --- |
| `loopback_multicast.rs` | `rtp/loopback_multicast.rs` |
| `loopback_unicast.rs` | `rtp/loopback_unicast.rs` |
| (new) | `rtp/signal_interrupt.rs` (Unix only) |

### `rtsp_client/` — RTSP client: SETUP/PLAY/TEARDOWN, auth, fallback, TLS, keepalive, interleaved

| old `tests/…` | new `tests/…` |
| --- | --- |
| `rtsp_client_auth.rs` | `rtsp_client/auth.rs` |
| (new) | `rtsp_client/default_transport.rs` |
| `rtsp_client_fallback.rs` | `rtsp_client/fallback.rs` |
| `rtsp_client_interleaved_e2e.rs` | `rtsp_client/interleaved_e2e.rs` |
| (new) | `rtsp_client/interleaved_rtcp.rs` |
| (new) | `rtsp_client/request_failures.rs` |
| `rtsp_client_keepalive.rs` | `rtsp_client/keepalive.rs` |
| `rtsp_client_setup_play.rs` | `rtsp_client/setup_play.rs` |
| (new) | `rtsp_client/control_url.rs` |
| `rtsp_client_teardown.rs` | `rtsp_client/teardown.rs` |
| `rtsp_client_tls_keepalive.rs` | `rtsp_client/tls_keepalive.rs` |
| (new) | `rtsp_client/tls_handshake.rs` |
| (new) | `rtsp_client/setup_reply.rs` |
| (new) | `rtsp_client/udp_session.rs` |
| (new) | `rtsp_client/loopback_fixture.rs` (the shared loopback fixture's own behaviour) |
| (new) | `rtsp_client/udp_rtcp.rs` |
| (new) | `rtsp_client/server_requests.rs` (the client answers the server's requests) |
| (new) | `rtsp_client/connect_to.rs` (the client dials the addresses it is given) |

### `h264/` — RFC 6184 H.264-over-RTP: UDP loopback round-trips + RTSP session

| new `tests/…` | description |
| --- | --- |
| `h264/common.rs` | LCG PRNG for the loss soak; re-exports the RFC 6184 packetizer wrapper + `expected_annexb` from `fixtures/rtp_packets.rs` |
| `h264/udp_loopback.rs` | Multi-AU roundtrip + randomized-loss soak (p=0.2, 200 AUs, fixed seed) |
| `h264/rtsp_session.rs` | `setup_h264_auto` mode-1 roundtrip + mode-2 pre-SETUP rejection |

### `rtsp_server/` — RTSP server: mounts, auth, multicast, TLS, shutdown, interleaved/UDP transports

| old `tests/…` | new `tests/…` |
| --- | --- |
| `rtsp_server_auth_basic.rs` | `rtsp_server/auth_basic.rs` |
| `rtsp_server_auth_digest.rs` | `rtsp_server/auth_digest.rs` |
| `rtsp_server_bind.rs` | `rtsp_server/bind.rs` |
| `rtsp_server_concurrent.rs` | `rtsp_server/concurrent.rs` |
| `rtsp_server_lagging_peer.rs` | `rtsp_server/lagging_peer.rs` |
| `rtsp_server_loopback_interleaved.rs` | `rtsp_server/loopback_interleaved.rs` |
| `rtsp_server_loopback_udp.rs` | `rtsp_server/loopback_udp.rs` |
| `rtsp_server_mixed_transports.rs` | DELETED — was an empty no-op placeholder for a mixed UDP+multicast assertion; both legs are covered in isolation (`loopback_udp.rs`, `multicast.rs`) and the scenario adds no new server behavior |
| `rtsp_server_mount.rs` | `rtsp_server/mount.rs` |
| (new) | `rtsp_server/auth_table.rs` |
| (new) | `rtsp_server/mount_rules.rs` |
| `rtsp_server_multicast.rs` | `rtsp_server/multicast.rs` |
| `rtsp_server_notice_5402.rs` | `rtsp_server/notice_5402.rs` |
| `rtsp_server_session_keepalive.rs` | `rtsp_server/session_keepalive.rs` |
| `rtsp_server_shutdown.rs` | `rtsp_server/shutdown.rs` |
| `rtsp_server_tls.rs` | `rtsp_server/tls.rs` |
| (new) | `rtsp_server/tls_handshake_timeout.rs` |
| (new) | `rtsp_server/common_headers.rs` (the headers every request shares: `Require` answered `551` with `Unsupported`, `Proxy-Require` ignored, `Timestamp` echoed, `Connection: close`, a `Session` that names another session answered `454`; admission before both refusals) |
| (new) | `rtsp_server/udp_media.rs` |
| (new) | `rtsp_server/describe_sdp.rs` (the DESCRIBE body's `o=` and `c=` name the connection's address: wildcard, IPv6 and dual-stack binds) |
| (new) | `rtsp_server/ended.rs` (a connection that ends while its peer lacks bytes is reset when `undelivered_timeout` has passed since its end, on every way a connection ends, plain and TLS, and is counted; meanwhile it holds no session; a peer that catches up or resets is no cut; Linux only) |
| (new) | `rtsp_server/interleaved_channels.rs` (two connections of one server are each given the channel pair they ask for, one that names none gets `0-1`; the media rides on the pair the reply names, and a reader's RTCP on its second channel is taken) |
| (new) | `rtsp_server/setup_ssrc.rs` (the SETUP reply names the reader session's `ssrc=`: a raw reader over UDP and over TCP-interleaved reads that SSRC in the RTP after PLAY and after PAUSE and PLAY; this library's client takes only that source beside a second stream from the server's address; a multicast mount's reply names none) |
| (new) | `rtsp_server/no_delay.rs` (an accepted connection has `TCP_NODELAY` before the client has sent a byte, plain and TLS, on every system) |
| (new) | `rtsp_server/lingering_close.rs` (after its last message on a connection the server reads on, discarding, until the client's end, 250 ms or 1 MiB: each exit that writes a last message ends without a reset for a client still sending; the bound, the cap, the hard cancel, nothing served behind a closing reply) |

### `rtsp_server/publish/` — RTSP publisher role (ANNOUNCE / SETUP `mode=record` / RECORD), MP2T

New members (no former top-level file), registered at the `net_rtsp_server.rs`
root as `#[path = "rtsp_server/publish/<file>.rs"] mod publish_<file>;` — one
`#[path] mod` per file, no `publish/mod.rs`. Filter with
`cargo test -p tst-rtp --test net_rtsp_server publish_`.

| file | covers |
| --- | --- |
| `rtsp_server/publish/mp2t_interleaved.rs` | TCP-interleaved publisher → app transport + PLAY reader, byte-identical |
| `rtsp_server/publish/mp2t_udp.rs` | UDP publisher (source latched from the first datagram) → app transport |
| `rtsp_server/publish/second_publisher.rs` | second ANNOUNCE on a live mount is 403 |
| `rtsp_server/publish/malformed_sdp.rs` | a malformed ANNOUNCE SDP is 400; the same connection then answers OPTIONS and publishes |
| `rtsp_server/publish/republish.rs` | mount outlives publishers (TEARDOWN, dropped connection), `generation` |
| `rtsp_server/publish/rtsps_record.rs` | interleaved RECORD over `rtsps://` (`rtsp-server-tls`) |
| `rtsp_server/publish/lifecycle.rs` | cancel, publisher TEARDOWN, server stop Notice 5402, idle reaping vs media liveness |
| `rtsp_server/publish/es_h264.rs` | ffmpeg-shaped H.264 publisher (sprop SDP, `Range: npt=0.000-`, SR first), interleaved → app `DemuxReceiver` + PLAY reader; UDP → app |
| `rtsp_server/publish/es_h264_klv.rs` | GStreamer-shaped H.264 + KLV publisher: KLV PTS from sender reports (spec §2 formula, ±1 tick), `Provisional` fallback without them |
| `rtsp_server/publish/on_demand.rs` | `accept_unregistered_publishers`: ANNOUNCE on an unknown path queues a mount for `next_publisher`; 404 without the flag; `stop()` wakes a parked `next_publisher` |
| `rtsp_server/publish/stats.rs` | `PublishMountStats` + `PublisherInfo` for an interleaved publisher; `ServerStats` publisher counters across TEARDOWN, disconnect, `remove_mount`, `stop()` |
| `rtsp_server/publish/interleaved_framing.rs` | `$` frames pipelined with requests (split frame, unknown channel, before/behind RECORD, CRLFCRLF in a payload, requested channels) — moved from the inline `rtsp::server::session` tests |
| `rtsp_server/publish/conformance.rs` | shared receive-side conformance kit on the app transport |
| `rtsp_server/publish/control_uri.rs` | which media a publisher's SETUP URI names when its URL has a query: the control in the path (a `/` in the query behind it) or joined behind the query; the path's is read first; a control that was not announced is read in the path only |
| `fixtures/raw_rtsp_publisher.rs` | raw-socket publisher (`RawPublisher`, plain + TLS), `SDP_MP2T`, `rtp_wrap`, `ts_fixture_packets`; elementary shapes `SDP_H264`, `SDP_H264_KLV`, `h264_rtp_packets`, `klv_rtp_packet`, `klv_unit`, `sr_packet`, `demux_until_quiet` |
| `fixtures/rtp_packets.rs` | RTP packet builder over the library packetizer (`packetize`, `expected_annexb`, `build_rtp_packet`), re-exported by `h264/common.rs` |
| `fixtures/raw_rtsp_server.rs` | hand-rolled blocking RTSP server peer for client tests (`read_request` with a persistent `leftover` buffer, `answer_describe_and_setup`, `force_reset` RST close, `SDP_BODY`) |
| `fixtures/ports.rs` | `free_rtp_port_base`, `#[path]`-included by the `rtp` and `conformance` binaries |
| `fixtures/tcp_reader.rs` | raw TCP-interleaved reader (`playing`, `playing_tls`, `read_out`) and the server's side of its connection in the kernel's table (`kernel`, `queues`, `until_gone`); lifted from `rtsp_server/ended.rs`, used by the unit tests in `src/rtsp/server/` too, through `test_support.rs` there |
| `fixtures/own_socket.rs` | `on_servers_side`: the options of the server's own socket of a connection, found among the process's descriptors by its addresses; used by `rtsp_server/no_delay.rs` and the unit tests in `src/rtsp/server/`, through `test_support.rs` there |
| `fixtures/mod.rs` | `wait_for` (poll-with-budget) beside the module declarations |
| `fixtures/publish_mount.rs` | what a test reads back from a publish mount: `video_samples`, `klv_events`, `contains` and the video / KLV PIDs (lifted from `publish/es_h264.rs` and `publish/es_h264_klv.rs`, which use them from here) |
| `fixtures/tcp_relay.rs` | `TcpRelay`: a one-connection relay that keeps both directions' bytes and can read from the client slowly (a server that reads slowly but never stalls) |

### `rtsp_push/` — the RTSP push client (`RtspPush`) against `RtspServer`'s publisher role

Binary `net_rtsp_push` (`#![cfg(feature = "rtsp-server")]`: empty under
`--no-default-features`), members `#[path]`-included as `rtsp_push/<file>.rs`,
shared helpers in `rtsp_push/common.rs`. Filter with
`cargo nextest run -p tst-rtp -E 'binary(=net_rtsp_push)'`.

| file | covers |
| --- | --- |
| `rtsp_push/common.rs` | `Served` (a started server with a publish mount on `/pub`, stopped on drop), the elementary fixtures, reading the mount back, `assert_same_bytes` (length and SHA-256) |
| `rtsp_push/mp2t.rs` | `send_ts` reaches the mount byte for byte; `close` frees the mount (moved from `rtsp_server/publish/push_client.rs`) |
| `rtsp_push/es_h264.rs` | an H.264 push: every access unit, its slices and PTS step, the description's parameter sets before the key frame |
| `rtsp_push/es_h264_klv.rs` | H.264 + KLV: sender-report alignment, KLV PTS on the video line (also with KLV sent first), a 60 000-byte KLV unit whole; the access-unit and KLV-unit counts (moved from `rtsp_server/publish/push_client.rs`) |
| `rtsp_push/refusals.rs` | `415` H.265, `403` second publisher and mount rule, `404` no mount, `461` local mount, no server after `stop()`, a rule set during RECORD refusing the TEARDOWN |
| `rtsp_push/auth.rs` | Basic, Digest MD5 and SHA-256 through the builder credential, a mount rule's credential, each refusing a push without credentials, Digest-only against a Basic challenge (through a relay), a wrong password |
| `rtsp_push/ends.rs` | `stop()` (Notice, then `Broken { CleanEof }`), the hard cancel, the publish idle timeout (pings and a pause do not keep a push), a mount ending with its publisher, a cancel ending a close that waits on a server that reads slowly |
| `rtsp_push/shells.rs` | `MuxSender` and `Sender` over a push, byte for byte; a dropped `MuxSender` closes the push, which writes its queue |
| `rtsp_push/publisher_change.rs` | a mount whose publisher changes, read through one `DemuxReceiver`: an MPEG-TS publisher then an elementary one (other PIDs: a second program map, every unit of the first handed out before it), video only then video and KLV (a second program map, the KLV from it on), the same tracks twice (one program map, one discontinuity per PID) |
| `rtsp_push/tls.rs` | pushes over `rtsps://` (included only with `rtsp-server-tls`): MPEG-TS byte for byte, H.264 + KLV aligned from the sender reports, a server whose certificate the client does not trust sees no request; the `#[ignore]`d measurement `tls_push_throughput` (Linux) |
| `rtsp_push/resource_query.rs` | a push URL with a query: ANNOUNCE, each SETUP (the control joined behind the query) and RECORD carry it against a scripted peer; an H.264 + KLV push and an MPEG-TS push with a query reach this library's publish mount |

`rtsp_server/publish/push_client.rs` is gone: its two tests moved to
`rtsp_push/mp2t.rs` and `rtsp_push/es_h264_klv.rs` under their names. The
transport conformance kit runs an MPEG-TS push in `net_conformance.rs`
(`rtsp_push_send_contract`).
