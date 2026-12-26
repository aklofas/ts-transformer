# Release findings ledger

One row per defect that escaped the release qualification: found during a
release-candidate cycle, or within a month of a release. Each row names the
class of test that would have caught it and the test that now covers that
class, so the question this page answers is not only whether a defect was
fixed but whether the suite would catch the next defect of the same kind.

A finding is a defect in the library, its packaging, or the harness that
judges it. Flaky CI failures are not findings; they live in the
[CI flake ledger](/docs/project/ci-flakes.md) until their fix lands.

An open row's Finding is worded in the present tense and its Workaround says
what a user can do about it; `scripts/gen/known-issues.sh` prints both into
the CHANGELOG's Known issues list. A fixed row's Workaround is a dash.

## Test classes

Each finding belongs to one of these classes. The list says where each class
is exercised today.

1. **Standards and timing conformance.** Bytes and clocks on the wire held to
   the specification by an analyzer that is not ours: the interop matrix's
   wire oracles in `crates/tst-interop/src/oracles.rs` and its
   `analyze/tsanalyze/*` cells, which gate TSDuck's per-PID PCR and PTS leap
   counters.
2. **Hostile network lifecycle.** A peer that closes mid-handshake, resets,
   stalls, or holds the port a socket needs: the `net_*` integration tests of
   each transport crate and of the C binding.
3. **Resource exhaustion.** A server held to its connection cap and its
   header, handshake and write deadlines, with a slow but well-behaved client
   that must survive the same bounds: the servers' admission tests.
4. **Packaged-consumer integration.** The shipped artefact used the way a
   consumer uses it: the JVM jar on the module path, the C package with its
   default features, the wheels in a fresh environment.
5. **Cross-binding behavioural parity.** One input judged identically through
   Rust, C, Python and the JVM: the URL corpus in `crates/tst-integration`
   and its C twin, and the kind-equivalence rails.
6. **Non-browser WebRTC interoperability.** Third-party WHEP clients beside
   the browsers. Today only browsers run in the interop matrix, so this class
   is covered by the server's own protocol tests until a non-browser client
   cell exists.

A harness finding (an oracle that judged a correct run wrong) has the class
**harness oracle**: the evidence tooling's own tests cover it. A finding in
the build that runs the tests (a task that stays up to date over a changed
input) has the class **test tooling**: the build's own configuration covers
it.

## Severity

- **high**: the definition the `severity-high` label uses in the
  [1.0 exit criteria](/docs/project/1.0-exit-criteria.md): wrong bytes on the
  wire or in a decoded record, data lost without a counter or an error saying
  so, a crash or hang in library code, or memory unsafety.
- **medium**: a feature that fails loudly or is unusable in one
  configuration, with no wrong output and no lost data.
- **low**: no effect on library output; a harness or tooling defect.

## Findings

| Finding | Subsystem | Severity | Found by | Why the suite missed it | Class now covered by | Fixed in | Workaround |
|---|---|---|---|---|---|---|---|
| The muxer wrote a PCR equal to the PTS of the access unit it preceded, so decoders got no decode lead, and the PCR could step back after a PCR sent with KLV, audio or data | MPEG-TS muxer | high | the pre-release code review | every player tested plays the stream; the matrix gated TSDuck's global counters only, and no wire oracle read the PCR against the DTS | standards and timing conformance: the `analyze/tsanalyze/*` cells' per-PID leap gate; muxer tests that read the PCR off the wire pin the decode lead, the monotonic clock, the restart flag and the wrap at a stream's start (`crates/tst-core/tests/mpegts/mux_pcr_clock.rs`); the `pcr_lead` wire oracle holds every interop, soak and stress capture to a 90 ms decode lead on each program's PCR PID, and `muxed_with_too_little_pcr_lead_fails_pcr_lead` shows it fails a stream muxed with less | 0.11.0 | — |
| An `rtsps://` client spun at full CPU, with no timeout, when the server closed the TCP connection during the TLS handshake | RTSP client | high | the pre-release code review | no test had the server close the connection during the handshake | hostile network lifecycle: `rtsps_trickled_handshake_hits_the_connect_timeout` in tst-rtp and `rtsps_connect_to_a_peer_closing_mid_handshake_is_rtsp_tls` in the C binding | 0.10.0 | — |
| A RIST receiver with `?profile=simple` crashed the process when its RTCP port (port + 1) was already in use | RIST | high | the pre-release code review | no test held the RTCP port before the receiver bound | hostile network lifecycle: `simple_profile_rtcp_port_collision_is_an_error_not_a_crash` in tst-rist | 0.10.0 | — |
| The clients of one address can still hold every place of the HLS server: a client that sends its requests back to back holds every connection it has (about 20 small requests a second a place at a 50 ms round trip), clients that take a few bytes within every 3 s hold theirs until `min_send_rate` judges them, or for as long as they stay just above it, and one of these can make the server's kernel hold several MB (0.6 to 7.3 MB, not ended in the 130 s measured; a check of the memory each connection holds is to follow in a later change), clients behind one NAT or reverse proxy, or on a loopback bind, are one source, so a client of theirs that reads nothing is taken by no newcomer and holds its place until `write_timeout`, and an `hlss://` client is closed during its TLS handshake by clients that read nothing and connect again. A client with many addresses is as many sources: clients that read nothing and connect again from many addresses take each place as its client is seen to have taken nothing for 3 s (about 85 new connections a second hold the default 256). A NAT or proxy is one source: its keep-alive connections waiting between two requests are the first a newcomer from elsewhere closes (with nobody else behind the address, each retry succeeded), its viewers beyond the cap close each other's idle connections (20 for 16 places: about one request in three, each retried), and a client behind it that reads nothing is taken by no viewer of the same address, so a viewer that then finds every other place busy is refused (16 viewers and 4 such clients at a cap of 16: 1 request in about 1 400 failed after one retry). On Windows, where only a connection never written to is idle, one request on each connection holds its place until `request_timeout` (about 26 new connections a second would hold the default 256). And while every place is held, a client that reads below about 1 Mbit/s over a path under about 10 ms, such as a LAN, can be taken for one that has taken nothing and reset for a newcomer of another source | HLS server | medium | the pre-release code review | the HTTP tests checked routing, authentication and shutdown, never many or silent clients | resource exhaustion: the server's admission and hardening tests hold it to a connection cap at which a newcomer takes the place of an idle connection of the client source that holds the most places, or of the stalled connection of another source that holds the most, a deadline on the TLS handshake, the request head and an idle keep-alive, a head size and line limit, a write deadline and a minimum send rate, against silent, stalled, slow and reconnecting clients from one address and from two (`crates/tst-hls/tests/net_http_admission.rs`, `net_http_hardening.rs`); none bounds a client that sends its requests back to back, one with many addresses, or one that takes a few bytes at a time, and the paced readers that a newcomer can reset on a short path were measured in network namespaces, not in a test | open | Keep its default loopback bind, or put it behind a reverse proxy whose own limits keep one client from every place, when clients are not trusted. |
| On macOS and Windows an RTSP server bounds how many bytes wait in the kernel for a connection's peer, but not the kernel memory they take, and whether a peer that opens its window in small pieces can make a connection hold several times its send size there is not measured. On Linux and Android the server resets such a connection; macOS and Windows offer no figure of that memory to act on | RTSP server | medium | measurements of the memory an RTSP connection holds | the memory was measured on Linux only, and no test makes a peer do this on macOS or Windows | resource exhaustion: on Linux the send-memory tests hold a connection to its limit (`crates/tst-rtp/src/rtsp/server/send_memory_tests.rs`), and on every system the size tests hold it to its buffer sizes (`connection_sizes_tests.rs`); none covers this on macOS or Windows | open | Set `reader_send_buffer` to a small size and `max_sessions` to the places needed when clients are not trusted. |
| The C RTSP client builder dropped the URL's credentials and options (userinfo, `?transport=`, `?rtsp_version=`, `?tcp_keepalive=`, `?recv_timeout=`) | C binding, RTSP | medium | the pre-release code review | no test ran the URL corpus's RTSP rows through the C builder | cross-binding parity: `url_corpus_rtsp_rows_match_through_c` in the C binding against the shared corpus that `url_corpus_covers_every_documented_key` keeps complete | 0.10.0 | — |
| A C RTSP session converted to a demux receiver stopped after the media already queued | C binding, RTSP | high | the pre-release code review | no C test sent media after the conversion | cross-binding parity and lifecycle: `bridged_tcp_receiver_gets_media_sent_after_the_bridge` and `bridged_udp_receiver_gets_media_sent_after_the_bridge` in the C binding | 0.10.0 | — |
| JVM `module-info` did not export `org.tstrans.shells`, `org.tstrans.hls` and `org.tstrans.webrtc`, so module-path users could not use them | JVM binding | medium | the pre-release code review | every JVM test ran on the classpath, where exports are not enforced | packaged-consumer integration: the `modulePathSmoke` Gradle task, a named module run against the assembled jar on the module path as part of `check` | 0.10.0 | — |
| The C package refused every encrypted `rist://` URL with `TST_E_RIST_ENCRYPTION_DISABLED`; it failed closed | C binding, RIST | medium | the pre-release code review | no test opened an encrypted RIST URL through the C binding built as the package ships it | packaged-consumer integration: `rist_recv_open_aes256_opens_when_mbedtls_is_on` in the C binding, with its default `mbedtls` feature | 0.10.0 | — |
| The WHEP server advertised PATCH without sending an `ETag`, so mediamtx's WHEP client took the trickle-ICE path and rejected the answer | WebRTC (WHEP) | medium | interop with mediamtx's WHEP client | the matrix's WHEP cells run browsers and the reference player only, which never take that path | non-browser WebRTC interoperability: `preflight_patch_and_unknown_mount` in tst-webrtc pins the advertised methods and the 405 for PATCH; a non-browser client cell in the matrix is still open | 0.10.0 | — |
| The AV1 carriage oracle did not excuse PES-start damage the corruption tap had injected and attributed, so a correct RIST leg failed | soak harness | low | the 0.9.0 release soak | the ADTS oracle had the excusal and the AV1 oracle did not; no test fed the AV1 oracle attributed damage | harness oracle: `av1_carriage_excuses_attributed_prefix_damage` in tst-interop | 0.10.0 | — |
| An external publisher that failed to send its closing message after end of stream was counted as a failed generation, though its media was delivered | soak harness | low | the 0.9.0 release soak | the publisher loop judged only gst-launch's exit code | harness oracle: the `interop-publish-generation.sh` rail, which drives the publisher generation with a stand-in for gst-launch | 0.10.0 | — |
| One KLV placement excursion of 2.3 ms over a sender-report interval failed the elementary publish leg, though the library applied the sender's own time mapping | soak harness | low | the 0.9.0 release soak | the placement oracle held every record to 1 ms and had no notion of a report-interval excursion | harness oracle: `klv_placement_excuses_one_sr_interval_excursion_under_10_ms` and `klv_placement_fails_a_second_excursion_or_an_excursion_over_10_ms` in tst-interop | 0.10.0 | — |
| Gradle's `:test` task did not list the shared scenario fixtures as inputs, so a changed golden left the JVM scenario tests up to date and unrun | JVM build | low | a mutation check, while the URL corpus gained its JVM leg, that passed without running | Gradle judged the task up to date from its declared inputs, and nothing changed a fixture and expected the tests to rerun | test tooling: the `:test` task in `bindings/jvm/build.gradle.kts` declares the scenario fixture directory as an input | 0.10.0 | — |
| The JVM native loader reused a predictable cache under shared temporary storage, so another local account could plant the library the JVM loaded | JVM binding | high | code review, before the change merged | the extraction tests did not exercise an untrusted cache root or same-size, same-CRC content | packaged-consumer integration: `extractionCreatesAnOwnerOnlyPerUserRoot`, `aPermissivePerUserRootIsNeverUsed`, `aSymlinkedCacheEntryIsNotReused` and `contentHashSeparatesEqualCrc32Inputs` in `NativeLoaderExtractTest` | 0.10.0 | — |
| A cancel landing between the TCP `write_loop`'s read of the cancel latch and its read of the connection's liveness was reported as `Closed`, not as the cancel | tst-tcp | medium | the macOS leg of `ci` on `main` | the cancel tests hit that window only by chance, and rarely | hostile network lifecycle: `hard_error_with_cancel_latched_but_still_live_is_explicit_close` and `zero_progress_timeout_with_cancel_latched_but_still_live_is_explicit_close` in tst-tcp, which hold the latch set and the connection live | 0.10.0 | — |
| An RTSP URL with a username and no password (`rtsp://admin@host`) never authenticated: the client sent credentials only when a password was present, although RFC 7617 allows an empty one; it now answers a challenge with the username and an empty password | RTSP client | medium | the shared URL corpus | no test sent a username-only URL to a server that asks for credentials | cross-binding parity: the URL corpus row for `rtsp://admin@127.0.0.1:31501/live` shows the user name on the wire in the C, Python and JVM legs, and the `auth::userinfo::*` tests in tst-rtp check, against a Basic and a Digest challenge, the answer for each userinfo form or that none is sent | 0.11.0 | — |
| With the corruption tap on, a strict receiver's `pcr_interval` oracle reads injected PCR damage (a flipped PCR byte, a dropped PCR) as a stream fault | interop harness | low | the review of the corruption attribution | strict mode is a receiver flag and the tap a sender flag, and no cell declares both | harness oracle: none yet; a cell that declares both stays lossy-judged until the oracle consults the tap's log, and the interop README says so | open | — |
