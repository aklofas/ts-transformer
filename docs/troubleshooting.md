# Troubleshooting

Common failure modes you'll hit when building or running this library, with diagnoses and fixes. If you're not finding your symptom here, check the per-module guide for the relevant area, or open an issue at https://github.com/aklofas/ts-transformer/issues.

## Build failures

**"could not find python3"**

mbedTLS's build system uses Python for code generation during the encrypted build path. The `mbedtls` cargo feature is on by default, so this trips first-time builders without Python on PATH.

Fix: `sudo apt-get install -y python3` on Debian/Ubuntu; on macOS Python 3 is preinstalled. If you don't need encryption, build with `--no-default-features` to skip the mbedTLS step entirely.

**"submodule X is empty" / "fatal: no submodule mapping"**

You cloned without submodules. `crates/srt-sys/vendor/srt`, `crates/mbedtls-src/vendor/mbedtls`, and `crates/rist-sys/vendor/librist` (if you're building the `rist` feature) are git submodules pinned to specific upstream tags, and the build script needs their contents.

Fix: from the repo root, run `git submodule update --init --recursive`.

**"could not find cmake"**

libsrt's build is CMake-based; the build script invokes it when the vendored fallback path is taken.

Fix: `sudo apt-get install cmake` on Debian/Ubuntu, `brew install cmake` on macOS.

**"could not find pkg-config"**

By default the build script tries `pkg-config --static srt` first to detect a system libsrt before falling back to the vendored build. The pkg-config probe itself needs the `pkg-config` binary on PATH.

Fix: install pkg-config, or set `SRT_FORCE_VENDORED=1` to skip the probe and go straight to the vendored compile.

**First build hangs at "Compiling tstrans-srt-sys"**

Not actually hung. libsrt and mbedTLS compile from source on a cold build, which takes 3-5 minutes on a typical workstation. Subsequent builds reuse the artifacts and finish in seconds.

Fix: wait it out. Run `cargo build -v` if you want to see what's actually executing.

**Linker error: undefined reference to libstdc++ symbols**

The cdylib needs C++ runtime linkage because libsrt is C++. For `cargo build -p tst-c` this is handled automatically.

Fix: if you're consuming `tstrans.h` from another build system, add `-lstdc++` (Linux) or `-lc++` (macOS) to your link line. The generated `tstrans.pc` already lists the C++ runtime on its `Libs:` line; using `pkg-config --libs tstrans` is the safest way to get the right flags.

## Connection failures

**Caller hangs on `connect()`**

Three usual suspects: the listener side isn't actually bound yet, a firewall is dropping UDP (SRT runs over UDP, not TCP), or the peer rejected the handshake but is taking a while to surface that.

Fix: confirm the listener is up with `ss -ulpn | grep <port>`; verify both sides agree on passphrase and key length; if you need a hard upper bound on `connect()`, set `connect_timeout(Duration::from_secs(N))` on the `SrtSocketBuilder`. It maps to `SRTO_CONNTIMEO`, libsrt's handshake deadline, and is shared across every address the host resolves to. The budget starts after name resolution, which runs first and is not bounded by it, and a failed connect returns within about 10 ms of the deadline. `send_timeout` bounds a send only, not the connect.

**`SrtListener::accept` blocks forever**

`accept()` is blocking by design and has no built-in deadline. Contrary to what you might expect, `SrtListenerBuilder::recv_timeout` / `SrtListener::set_recv_timeout` does *not* gate the accept call — libsrt's `srt_accept` ignores `SRTO_RCVTIMEO`. The recv timeout only applies to accepted sockets (it is inherited as their per-socket read deadline).

Fix: use `SrtListener::accept_timeout(Duration)` instead of `accept()`. It returns `Err(AcceptError::TimedOut)` when the duration elapses with no incoming connection, and `Ok((socket, peer))` on success:

```rust
use std::time::Duration;
use tst_srt::AcceptError;

loop {
    match listener.accept_timeout(Duration::from_secs(1)) {
        Ok((socket, peer)) => { /* handle */ }
        Err(AcceptError::TimedOut) => { /* check shutdown flag, retry */ }
        Err(AcceptError::ListenerClosed) => break,
        Err(e) => return Err(e.into()),
    }
}
```

Alternatively, take `let cancel = listener.cancel_handle();` before moving the listener into a dedicated accept thread, and call `cancel.cancel()` from your shutdown path: the blocked `accept()` returns `AcceptError::ListenerClosed`, and the owning thread then drops the listener.

**Connection establishes but no data arrives**

Call `socket.stats()` on both sides. If `bytes_sent` is increasing on the sender but `bytes_received` isn't moving on the listener, the link is up but packets are being dropped on the path. Most often this is an MTU / path-MTU issue.

Fix: confirm both sides are using SRT defaults (1316-byte payload), or set explicit `payload_size(...)` on both builders matching the actual path MTU minus the SRT/UDP/IP overhead.
(The receive side sizes its buffer to the SRT live-mode maximum, so a
peer with a larger `payload_size` no longer breaks the receiver — the
matching-sizes advice is about send-path MTU fit, not receiver limits.)

**`SrtConnectError::BadEncryption`**

Encryption configuration was rejected before the handshake even ran. Usually one side has a malformed passphrase (the `Passphrase::new` constructor enforces 10 to 80 bytes of UTF-8, but raw FFI users can sometimes bypass that).

Fix: build the `Passphrase` through `Passphrase::new` and let the constructor validate.

**RIST: `RistError::InvalidConfig` "encryption needs the Main profile"**

An encryption key is set together with `RistProfile::Simple`. The Simple profile sends RTP straight to UDP, so a key would go unused, and the connect or listen is refused before librist is called. This happens when `.profile(RistProfile::Simple)` follows `.encryption(...)`, and when a `RistConfig` sets both fields.

Fix: use `RistProfile::Main` with the key, or drop the key for Simple. A URL with `secret=` (optionally with `aes-type=`) selects Main by itself, in either parameter order.

**`SrtConnectError::Rejected { reason: RejectReason::BadSecret, .. }`**

Passphrase strings don't match between caller and listener. libsrt rejects with `SRT_REJ_BADSECRET` after the handshake confirms the keying material doesn't agree.

Fix: verify both sides pass byte-identical passphrase strings — mind shell quoting, trailing newlines from heredocs, and environment variables that include leading whitespace.

**`SrtConnectError::Rejected { reason: RejectReason::Unsecure, .. }` or `AcceptError::PeerRejected { reason: RejectReason::Unsecure, .. }`**

Caller and listener disagree on whether encryption is in use at all. Most common cause: one side built with `--no-default-features` (no `mbedtls` feature, encryption disabled) and the other built with the default feature set.

Fix: build both sides with the same feature configuration. If you need encryption on the link, neither side may be built `--no-default-features`.

**A caller is rejected at once (SRT `NotFound` / `Conflict`) or a publisher gets 403 / 404 / 453 / 503 from the RTSP server**

A rules table can refuse these requests without a challenge. RTSP 403 also
occurs when a publish mount already has a publisher or has ended, and a
non-canonical on-demand ANNOUNCE can get 404; check the mount's lifecycle and
the request path before changing its rule. For SRT, read
the live rule for the caller's raw stream ID and the default rule on
`ListenRules` (`set` / `remove`); `NotFound` and `Conflict`, for example, are
reject reasons an application's own rule sets. For RTSP, read the mount's `publish`
or `read` policy on `MountRules`: a `Refuse(RefuseStatus)` answers `403`,
`404`, `453` or `503` with no challenge. Retrying or changing the encryption
does not help; edit the rule. See the
[SRT listen-rules recipe](/docs/cookbook/receiving/srt-listen-rules.md) and the
[RTSP publish-ingest recipe](/docs/cookbook/receiving/rtsp-publish-ingest.md).

**A new publisher gets 403 after the previous publisher left**

With `end_publish_mount_on_publisher_exit` on (server-wide or per mount), a
publisher that reached RECORD ends its mount as it leaves, and the ended
mount refuses every later ANNOUNCE with `403`.

Fix: remove the mount and add it again before accepting another publisher.
An ended on-demand mount keeps counting toward the 256-mount cap until it is
removed.

**`InvalidMountPath`, or an on-demand ANNOUNCE gets 404**

Mount paths are canonical: no trailing slash, no empty segment, no trailing
track-control segment.

Fix: use the same canonical path for registration, rules and ANNOUNCE, for
example `/live`, not `/live/`, `/live//` or `/live/trackID=0`.

**A passphrase listener closes a legacy encoder during connect**

A listener with a passphrase, or a listen rule that sets one, refuses every
handshake-v4 caller (libsrt before 1.3.0), including one that holds the
right passphrase. No reject
code reaches a v4 caller; it sees the connection close.

Fix: upgrade the caller's libsrt to 1.3 or later.

**`DigestAuth` fails against an RTSP server that offers only Basic**

Python and JVM `DigestAuth` never fall back to Basic, and Rust's
`AuthSchemes::DigestOnly` behaves the same; the connect fails with an
auth-unsupported error. The C digest setters keep the automatic fallback.

Fix: enable Digest on the server, or use `BasicAuth` (Rust:
`AuthSchemes::Automatic`) where Basic is intended.

**Sender hangs when dropping a `SrtSocket`**

`SrtSocket::Drop` blocks the calling thread for as long as `SrtSocketConfig::linger` is set to. This is not libsrt's out-of-the-box behavior: its own default is `l_onoff=0` (linger off) — `srt_close` returns immediately and discards what the peer has not acknowledged. (The commonly-cited 180-second linger default belongs to libsrt's *file*-mode `DEF_LINGER_S`, which this library never reaches — every transport here is message/live mode.) A hang happens only if you (or a builder default) set a non-zero linger and the peer never ACKs the pending sends.

Fix: leave `linger` unset (`None`) for libsrt's immediate-return default, or set `SrtSocketConfig::linger = Some(Duration::ZERO)` explicitly, or use the `SrtSocketBuilder::linger(Duration)` setter to bound the wait. The C sender opens (`tst_mux_sender_open`, `tst_sender_open`, `tst_raw_sender_open`) and every managed sender (`tst_srt::shells`, which the C, Python and JVM managed senders use) open through `SrtUrl::connect`, which applies `SrtSocketConfig::merge_sender_defaults`: an unset linger becomes 5 seconds — long enough to drain a small backlog, short enough to never block reconnect noticeably. The plain Python and JVM senders open through `SrtUrl::connect_recv` with no preset, so they keep libsrt's linger-off default: end them with `finish()`, which waits for delivery, not with `close()`, when the tail of the stream matters.

**A caller keeps sending for about 5 s after the listener closed its connection, or misses the first messages the listener sent**

A listener that closes a connection within about 1 ms of its handshake (a listener already waiting in `accept` gets the connection at that moment) can leave the caller unaware of the close until the caller's peer idle timeout (libsrt's default: 5 s). Until then the caller's sends succeed, a receive waits, and `SrtSocket::state()` reads `Connected`. Measured on a local link with a listener waiting in `accept`: every close at 0 and 100 µs after `accept` returned and most closes at 1 ms reached the caller only 5.11 to 5.13 s after its connect returned; a close 5 ms or more after it reached the caller at its next send. It hits a caller that connected in libsrt's blocking mode, such as another libsrt application that dials with `srt_connect` in its default mode. The dials of this library run in libsrt's non-blocking mode and are not affected (`SrtSocket::connect_with`, `SrtSocketBuilder::connect`, a caller-mode `srt://` URL, and the SRT senders and receivers of every binding): they see such a close at the dial or at their first call, within about 10 ms, and the message the listener sent right after `accept` arrives. The cause is in libsrt: the listener's close sends one shutdown packet, and a blocking connect that is completing when it arrives discards it. libsrt sends that packet only once, so a shutdown packet lost on the network leaves the caller waiting for its idle timeout in the same way, however late the close comes. The same window can lose data. Measured on a local link with a blocking-mode caller, a single message the listener sent as soon as `accept` returned never reached such a caller, one sent 1 ms later usually did not, one sent 2 ms later sometimes did not, and every one sent 8 ms or more later arrived. A lost message came through when another message followed it within 300 ms (the caller asked for it again) and stayed lost when the next one came 1.2 s later; a burst of five messages sent right after `accept`, with nothing after it, was often lost whole. This library's own listener closes that early when `SrtListener::accept` or `accept_timeout` finds that an accepted connection's stream ID differs from the one the listen rules decided on (see the listen rules in the [SRT guide](/docs/guides/srt.md)).

Fix, in this order:

1. Refuse the caller at the handshake instead of accepting it and closing it: a listen rule that rejects it (see the [SRT listen-rules recipe](/docs/cookbook/receiving/srt-listen-rules.md)). The caller's connect then fails at once with the reject reason.
2. If the listener must accept before it can decide, close the connection after the first message from the caller has arrived. The caller then sees the close at its next send (measured: about 130 ms after its connect returned, with a 120 ms latency, which the first message waits out). A caller that only receives sends no first message: refuse it as in 1, or close no sooner than about 10 ms after `accept` (on a local link a close 5 ms or more after `accept` reached such a caller at once).
3. On the caller's side, a managed SRT sender opened with `x-silentpeertimeout=1000` (`ManagedTransport::with_silent_peer_timeout`) notices the silent link and dials again after about 1 s instead of 5.

For the data: a listener that sends a continuous stream needs nothing. One that sends a single message or a short burst right after `accept` and then pauses should wait about 10 ms after `accept` first (on a local link every message sent 8 ms or more after `accept` arrived), or wait for the caller's first message where the caller sends one.

## TCP / TLS (`tcps://`)

**`tcps://` fails with a certificate error**

TLS verifies the server certificate against exactly what you dialed:

- If you dialed a **hostname** (`tcps://relay.example.com:7001`), the
  certificate must carry a `dnsName` SubjectAltName for that hostname.
- If you dialed an **IP literal** (`tcps://192.168.1.10:7001`), the
  certificate must carry an `iPAddress` SubjectAltName for that address.

A common mistake is generating a cert with only an `iPAddress` SAN and then
dialing a hostname (or vice versa). The fix is to dial what the cert says, or
regenerate the cert to match what you want to dial. When the name does not
resolve to the address you need, keep the certificate's name in the URL and
give the address to `connect_to`
([recipe](/docs/cookbook/sending/dial-a-checked-address.md)).

Generate a cert for hostname dialing:
```bash
openssl req -x509 -nodes -newkey rsa:2048 -subj "/CN=relay.example.com" \
  -addext "subjectAltName=DNS:relay.example.com" -out server.crt -keyout server.key
```

Generate a cert for IP-literal dialing:
```bash
openssl req -x509 -nodes -newkey rsa:2048 -subj "/CN=server" \
  -addext "subjectAltName=IP:192.168.1.10" -out server.crt -keyout server.key
```

Reference this certificate with `?cert=server.crt&key=server.key` on the
listener URL, and add the CA to the caller's trust store (`?ca=ca.crt`) or to
the OS native trust store. Listener bind addresses still require IP literals
(`0.0.0.0` / `::`); the listener-vs-caller asymmetry is intentional.

**The receiver reads a connection reset at the end of a TCP stream**

The sender's caller cancelled it (a cancel handle's `cancel()`, or a
`tst_*_cancel` in C) before its `close()` or drop, while bytes it wrote had
not left the machine. A `tcp://` or `tcps://` sender then resets the
connection instead of closing it in order, so a receiver that stopped reading
does not keep those bytes in the sender's kernel for minutes (see
[A cancelled TCP sender resets](/docs/reference/srt-cancel-handle.md#a-cancelled-tcp-sender-resets)).

Even a healthy connection on a slow path holds part of the stream in the
kernel for about one round trip after the last send, so cancelling a healthy
sender there will usually lose what the kernel had not yet sent. To give the
receiver time to take everything, end the sender without a cancel: `finish()`,
or `flush()` then `close()`. The close then waits for the receiver: up to twice
the round trip (250 ms to 5 s; 250 ms on Android), counted over `tcps://` from
the last bytes
the kernel took, and 5 s at most in all. Those 5 s do not count the sends
`finish()` or `flush()` makes before the close, which a slow receiver holds
longer. A receiver that takes nothing for that
bound, or has not taken everything 5 s into the close, still loses what TLS
had not written, and `finish()` says so. `finish()` never resets. Neither does
a binding's own `close()`, a drop or collection without `close()` or (in
Python) interpreter exit, unless your code had cancelled the sender before it.

A receiver that sends data after the sender's close has ended (after its
bound, below) is answered with a reset too, and loses what the sender's
kernel had not yet sent. `finish()` has returned `Ok` by then, so over TCP an
`Ok` does not confirm that the receiver has everything. Only the receiver can
avoid the loss: read to the end of the stream before writing, or write nothing.

**A close or drop of a TCP sender takes 250 ms or more**

The receiver is slow, stalled, or keeps its socket open after the sender's
end. An ordinary close of a `tcp://` or `tcps://` sender waits for the
receiver to take what was sent and to end its side, up to twice the
connection's round trip (250 ms to 5 s; 250 ms on Android), so that data the
receiver sends
meanwhile does not reset the connection. Over `tcps://` that bound counts
from the last bytes the kernel took, so a receiver that still reads slowly
holds the close longer, 5 s at most in all. A receiver that reads the
stream to its end and closes ends the wait at once on a local network. A
cancel fired during the wait ends it within 100 ms (the connection still
closes in order); a sender that sent nothing closes at once.

## A sender's end

**`finish()` answers `BACKPRESSURE`** (Rust `Backpressure`, C
`TST_E_BUFFER_FULL`)

The time of the end ran out while the connection was in place: the receiver
reads too slowly, or not at all. The text has up to two counts. "12 bundles
were not sent" (or "queued messages", from a managed sender) are lost with
the sender. "90352 bytes were not acknowledged before the connection closed"
were sent or held for the receiver, which did not confirm them: they are lost
too, except for what arrived in the last moment. Over `srt://` it is also the
answer when nothing was acknowledged for 1 s and the sender has no `linger`. The error is final: do not
call `finish()` again, it answers `CLOSED` from then on.

The receiver has to read to the end of the stream. One that stops reading
before it leaves the sender with data nobody takes.

**`finish()` fails with a receiver that is healthy but slow**

Over `srt://`, `udp://` and `rist://` an end takes 5 s at most by default (over
`srt://` up to 1 s more; a managed sender's connection that is still taking the
gap buffer then is closed with its own linger on top). Give it what your slowest receiver needs for the data
that is still on its way: over `srt://` a longer
`linger=<seconds>`, which a managed sender opened from a URL follows too. In
Rust a managed transport has `ManagedTransport::with_end_timeout`.

Over `tcp://` and `tcps://` those 5 s bound the close only. The sends `finish()`
makes before it do not follow `end_timeout` yet, and once the kernel has taken
part of a message the sender goes on until it has taken the rest, however long
the receiver needs. A cancel from another thread ends the wait.

**`finish()` over `srt://` answers `BROKEN` although the receiver has everything**

"The connection was lost before the end, and what the receiver got is not
known": the receiver closed first. At once to about a second later libsrt
removes the connection, and its count of acknowledged data with it. End the
sender while the receiver is still connected, or read this answer as
"delivery not confirmed".

A text that also counts bundles comes when something was still waiting to be
sent. After a send that answered `BROKEN`, `finish()` answers `BROKEN` over
every transport that does not reconnect: "the transport had failed before the
end; 1 bundle was not sent", or the transport's own reason with the count. A
managed sender may dial again, and then answers by the new connection.

**`finish()` blocks an async task**

An end waits on the calling thread, for seconds with a slow receiver. In
async Rust, end a sender inside `spawn_blocking`, or fire its cancel first
when the rest of the stream does not matter.

## HLS publishing

**`HlsError::UntrustedOutputDir` (an invalid-config error in the bindings)**

On Unix the output directory must be owned by the process user, must not be
writable by group or others, and must not be a symbolic link. A missing
directory is created with mode 0700.

Fix: point `output_dir` at a private directory (for example mode 0700 or
0750) that the publisher's user owns.

## KLV decode rejection

**`decode_strict_compliance` rejects**

The record violates one of ST 0601.8-09 / -11 / -12's mandatory rules: Tag 2 (timestamp) must be the first element, Tag 1 (checksum) must be the last element, Tag 65 (UAS LS Version) must be present. The corresponding `KlvDecodeError` variants are `Tag2NotFirst`, `Tag1NotLast`, and `MissingTag65`. `KlvDecodeError::ComplianceViolation { tag, offset, reason }` (Python and JVM kind `MALFORMED_BYTES`) names an item that breaks its profile or coded values (an Item 2 that is not 8 bytes, an undefined code, a Control Command time that is present and not 8 bytes, …); `reason` says which rule.

Fix: walk the strictness ladder — fall back to `decode_strict` (validates UL family + checksum but not ordering) or plain `decode` (validates checksum only) to inspect the record despite non-compliance. If the producer is yours, fix the producer to emit the mandatory tags in the correct order. Worked example: [../examples/klv-metadata/klv_decode_file.rs](../examples/klv-metadata/klv_decode_file.rs).

**`decode` rejects with `KlvDecodeError::ChecksumMismatch`**

The producer wrote a wrong checksum, or the bytes were corrupted in transit.

Fix: try `decode_unchecked` to get a parsed record without checksum validation. If `decode_unchecked` returns sensible values, transit corruption is the likely cause. If it returns nonsense values (out-of-range coordinates, truncated strings), the producer is broken — investigate that side instead.

**`decode` rejects with `MissingChecksum`, `Tag1NotLast`, `DuplicateTag { tag: 1 }` or `MalformedChecksum`**

`decode` and `decode_strict` require exactly one checksum (Tag 1), two bytes wide, as the set's last item. `MissingChecksum { offset }`: the producer wrote none (Python and JVM kind `MISSING_REQUIRED_TAG`). `Tag1NotLast`: an item follows the checksum; the bindings read it as `MISSING_REQUIRED_TAG` too, and it carries no offset. `DuplicateTag { tag: 1, offset }`: a second checksum, at its start (`DUPLICATE_TAG`). `MalformedChecksum { offset, got }`: a checksum of `got` bytes (`MALFORMED_BYTES`), refused by `decode_unchecked` as well. C reports all of them as `TST_E_KLV_DECODE`; its last-error message says which.

Fix: this is a producer bug. In Rust, `decode_unchecked` still reads a set whose checksum is missing, repeated or followed by other items. A standalone VMTI packet (`st0903::decode_standalone`) and a standalone RVT set (`st0806::decode_standalone`) follow the same rule for their own checksum; a standalone RVT set without a CRC item is accepted.

**`decode_strict` rejects with `KlvDecodeError::UnexpectedUniversalLabel`**

The record's 16-byte universal label isn't in the ST 0601 family that `decode_strict` accepts.

Fix: use plain `decode` (no UL family check) if you're handling non-ST-0601 records, or validate the UL upstream before dispatching.

**`KlvDecodeError::DuplicateTag`**

The record repeats a tag in its top-level list. For ST 0601, only `decode_strict_compliance` refuses a repeated single-use tag (Tags 102 and 115 allow several); `decode_strict`, `decode` and `decode_unchecked` keep the last occurrence, except for the checksum (Tag 1), which `decode` and `decode_strict` refuse a second time. ST 0102 and ST 0903 strict decode refuse a repeated defined tag too; ST 0102's accepts a repeated unknown tag, ST 0903's refuses any repeat inside a VTarget Pack (`St0903InvalidVTargetPack`).

Fix: this is almost always a producer bug; fix the producer.

**A decoded KLV record is refused on re-encode**

The lenient decoders keep some values the encoders refuse, so that the decoded record shows what the producer sent: a VMTI `target_id` of 2^63 or more (from a ten-byte targetId: `OutOfRange` with tag 0), non-ASCII text in an RVT ISO 7 item, an RVT MGRS zone outside 1 to 60 or a band and grid square the standard does not define (`InvalidFieldValue` or `OutOfRange` naming the item).

Fix: forward the original bytes, or clear the field (drop the target, clear the zone, the band or the text) before the encode.

**CoT conversion refuses with `MissingField { tag: 104 }` although Item 75 is set**

The record sends Item 104 as an IMAPB special. The CoT heights follow the composite views' chain (Item 104, then 75, then 15), and an item sent as "no value" ends it instead of falling back.

Fix: skip the packet, or, when Item 75 is the height you want, convert a copy of the record with `sensor_ellipsoid_height_extended_m` set to `None` and Item 104's entry removed from `imapb_specials` (a below-minimum or above-maximum signal leaves the field at its range end).

**`NonConformantIssue::MultiCellAu` events on a sync KLV PID**

A multi-cell AU reassembly attempt failed on the named PID. `reason` discriminates the failure mode:

- `Orphan` — a `Middle` or `Last` cell arrived without a prior `First`. Either the stream started mid-AU (e.g. seek into a recording) or a `First` cell was lost upstream. (Note: the producer-side CFI malformation pattern — encoders shipping `0b00` (Middle) on single-cell AUs — is rescued by the default-on `cfi_tolerance` knob and does NOT produce an Orphan event under default config. You will only see Orphan here for legitimate fragmentation losses or if you explicitly set `cfi_tolerance: false`.)
- `SequenceGap` — continuity within a PES broke while an AU was in progress, or packet or PES loss, or a signalled discontinuity, invalidated that AU. A `First` or `Complete` cell whose number jumps while an AU is in progress reports this too, instead of `ConcurrentFirst`. Numbering restarts at each PES; its first cell alone is never a gap.
- `ConcurrentFirst` — a new `First` or `Complete` cell replaced an AU still buffering for that PID and service, with no sequence gap before it. The partial AU is dropped and the new cell is processed again.
- `Overflow` — the accumulated inner-byte total would exceed `DemuxerConfig::au_cell_cap_per_pid` (default 1 MiB). Tune the cap via `DemuxerConfigBuilder::au_cell_cap_per_pid(bytes)`.
- `OverflowTotal` — the AU-cell bytes buffered across all PIDs would exceed the demuxer's aggregate cap.
- `TooManyPids` — too many PIDs have an AU in flight at once.

Fix: for `SequenceGap` and the three overflow reasons, investigate the upstream sender. If `ts-transformer`'s muxer is the sender, this is automatic — `Muxer::push_klv*` always emits `Complete` cells. Legitimate multi-cell streams reassemble transparently into a single `MetadataKind::KlvSyncAuCell` event with `was_reassembled = true` and `cell_count = N`.

**I see `MultiCellAu{Orphan}` events but zero typed KLV from a malformed encoder**

This shouldn't happen under default configuration — the producer-side CFI malformation (encoders shipping `0b00` (Middle) on what are actually single complete KLV records) is rescued by the default-on `cfi_tolerance` knob. If you are seeing `Orphan` events with zero KLV, check whether you have explicitly opted into strict mode:

```rust,ignore
Demuxer::with_config(DemuxerConfig::builder().cfi_tolerance(false).build())  // strict — disables the rescue
```

To restore tolerance, either remove the `.cfi_tolerance(false)` call or set it back to `true`. The demuxer then payload-validates the orphan cell as one complete KLV unit (SMPTE 336M UL prefix + BER length match) and, if it passes, emits the cell as `KlvSyncAuCell{Complete}` plus a `NonConformantIssue::CfiTolerated { pid, observed_cfi, treated_as }` diagnostic so the malformation remains visible to telemetry. See [guides/mpegts-demux.md](/docs/guides/mpegts-demux.md#malformed-cell_fragment_indication-tolerance-default-on) for the full contract.

**I'm running a conformance suite and want spec-strict CFI handling**

Set `cfi_tolerance: false` on the `DemuxerConfig`. Orphan Middle/Last cells then surface as `NonConformantIssue::MultiCellAu { reason: MultiCellAuReason::Orphan }` per H.222.0 V9 §2.12.4.2 Table 2-157 with no metadata event.

## TS framing issues

**`Sender` in `TsFramingMode::Strict` errors on the first push**

Strict mode requires the input bytes to start with a TS sync byte (`0x47`) at offset 0 with the standard 188-byte cadence. If your upstream producer emits a partial packet at the boundary or has any byte-level offset, strict mode rejects rather than realigning.

Fix: switch to `TsFramingMode::Recover` to auto-resync, or fix the producer to emit aligned bytes from the start. See [guides/pipeline.md](/docs/guides/pipeline.md) for the framing state machine details.

**`Sender` in `TsFramingMode::Recover` (the default) returns `TsFramingError::NoSyncAfterLimit`**

RECOVER mode scanned more than `SenderConfig::max_unsynced_bytes` bytes (default 18,800, ≈100 packets' worth) without finding a TS sync byte — the input doesn't look like a TS stream at all, not just misaligned. The count accumulates across `send_ts` calls until sync is acquired OR the watchdog fires, resetting to zero either way — so it can fire mid-stream on a producer that goes silent or starts emitting non-TS bytes, and a persistently non-TS source trips it again every `max_unsynced_bytes`, not just once at startup.

Fix: check the upstream producer is actually emitting MPEG-TS (188-byte-aligned packets starting with `0x47`) on this connection. If the threshold is simply too tight for a legitimately noisy startup, raise `SenderConfig::max_unsynced_bytes`, or set it to `usize::MAX` to disable the watchdog. `send_ts`'s `input_consumed` on this error is `Some(true)` — do not resend the same bytes (the garbage is already in the framing scan buffer; resending duplicates it and re-trips the watchdog sooner). `flush()` does **not** help recover here: it only emits a buffered bundle once sync has been acquired, and `NoSyncAfterLimit` only fires while still scanning for sync, so there is nothing queued for it to drain. If the source keeps emitting non-TS bytes, pushing more of them just fires the watchdog again every `max_unsynced_bytes` — the actual fix is correcting or disconnecting the upstream producer, not retrying.

**Receiver gets garbled TS**

After the run, check `Sender::stats()` and inspect `bytes_skipped_for_sync` and `resync_events`. If either is nonzero in production, the producer is emitting non-aligned bytes intermittently. In `Recover` mode the sender still emits a clean stream (it realigns silently), so the receiver should be fine; in `Strict` mode you'd have already errored.

Fix: if the receiver is still seeing garble despite zero stats, the corruption is happening downstream of the sender — check the network path and any intermediate transcoders.

**`Receiver` / `DemuxReceiver` loses the last packets after a corruption, or emits a stray packet at the end**

The receive-side syncer locks only after it has seen four aligned TS packets (four `0x47` bytes at 188-byte strides — 752 bytes) and emits nothing before that while the stream goes on. The confirmation is peek-only, so on a healthy stream nothing is lost. When the transport ends, the one to three whole packets still waiting are delivered before the end, but only when every byte one packet apart that is present reads `0x47`, the first byte of a trailing partial packet included: so a stream shorter than four packets arrives, and so does the tail after a mid-stream resync. Still lost: a tail in which one boundary fails (a single stray trailing byte that is not `0x47` refuses the whole tail) and a single good packet behind damage that itself holds a `0x47` within the 187 bytes before it; on `DemuxReceiver` that can be the final access unit. The other way round, before the first lock or after a resync, a junk tail with a `0x47` exactly one, two or three packets before its last byte is handed to the demuxer as up to three packets, which in lenient mode is at most a `NonConformant` event. `Backpressure` and a managed reconnect release nothing. `ReceiverStats::resync_events` counts each lock (initial, re-locks, and one for a release at the end); `bytes_skipped_for_sync` counts HUNT and failed-VERIFY drops combined.

Fix: treat the final packets after a mid-stream corruption as best-effort. If you drive a `Syncer` yourself, it has no way to know that the input ended: use `Receiver`, which does. If you need every packet of a finite capture, feed the bytes to `tst_core::mpegts::demux::Demuxer::feed` directly — it accepts an initial `0x47` with no confirmation and only demands a 5-of-7 stride check after a sync loss.

**Receiver sees double-wrapped KLV (legacy callers from older library versions)**

If you previously passed pre-wrapped bytes to `Muxer::push_klv` for a `KlvStreamType::SynchronousMetadata` stream (older library versions where the caller had to wrap), the muxer now double-wraps. Strip the outer wrapper and let the muxer wrap once.

Fix: pass raw KLV LS bytes (16-byte SMPTE UL + BER length + body) to `Muxer::push_klv` / `MuxSender::send_klv`; the muxer auto-prepends a 5-byte `Metadata_AU_cell` header per ITU-T H.222.0 V9 § 2.12.4.2 (Tables 2-155+2-156). PTS lives in the PES header (§ 2.12.4.1). Asynchronous KLV streams (`KlvStreamType::PrivateData`) pass the raw 0601 LS bytes through unchanged. See [guides/mpegts-mux.md](/docs/guides/mpegts-mux.md) for the synchronous vs. asynchronous distinction.

**`MuxError::KlvTooLarge`**

Your KLV blob exceeds the PES_packet_length ceiling (65532 bytes without PTS, 65527 with PTS). ST 0601 packs are typically <2 KB so this is a sanity check, not a normal failure mode.

Fix: investigate why your producer emitted a multi-KB metadata blob; this is almost always a bug.

## Reconnect loops

**`ManagedTransport` keeps reconnecting fast in a tight loop**

Backoff is set to `BackoffStrategy::Constant(Duration::ZERO)`, or `Exponential` with a too-low base.

Fix: use the default `BackoffStrategy::Exponential { base: Duration::from_millis(100), max: Duration::from_secs(10) }` (this is what `ReconnectPolicy::default()` returns), or tune the base up if your transport factory is itself expensive.

**Reconnect appears to succeed but no data flows after**

Under `ReconnectMode::Background`: the gap buffer overflowed during the disconnect window. With the default `OverflowPolicy::DropOldest` newer messages displace older ones; with `OverflowPolicy::Reject` new sends fail outright. Either way, some messages were lost between the break and the reconnect. (Under the default `ReconnectMode::Blocking` the gap buffer cannot overflow — it holds only the message whose send found the link broken, and the caller is blocked for the rest of the outage — so look at the producer instead: whatever it could not hand over while `send_bytes` was blocked was lost upstream of the wrapper.)

Fix (`Background`): size `gap_buffer_capacity` to your worst-case disconnect window times your send rate. The default of 256 messages is fine for a 1 Hz KLV stream over a 4-minute outage; for higher-rate video you'll want to budget more aggressively. See [guides/pipeline.md](/docs/guides/pipeline.md) for the sizing math.

**`max_attempts` exhausted; a send returns `TransportError::Broken`**

The policy's retry budget for this outage is spent. On the send side (`ManagedTransport`) this is not a dead end: the wrapper doesn't latch closed, so the very next `send_bytes` call starts a fresh reconnect cycle (with a fresh attempt budget). The message whose send returned the error is not kept in the gap buffer: the caller owns it and decides whether to send it again (`MuxSender` and `Sender` retain it and re-offer it on the next call by themselves). Under `ReconnectMode::Background`, the give-up itself surfaces exactly once — as a `Broken` on the *following* `send_bytes` call after the worker quits, and that call's own bytes are not queued. (The receive side behaves differently: `ManagedRecvTransport` has no gap buffer to retry against, so give-up latches the decorator closed and every subsequent `recv_bytes` returns `TransportError::Closed`.)

Why each attempt failed is in the log: every failed factory call writes a `warn` line `reconnect attempt failed` (`background reconnect attempt failed` from a `Background` worker; target `tst_pipeline::reconnect`, or `tst_pipeline::managed_receive` on the receive side) with the factory's error as `error`, and the give-up line carries the last one as `last_error`.

Fix: increase `max_attempts`, or set it to `None` to retry forever — only safe if your transport factory is itself rate-limited, otherwise a permanent peer outage produces a hot reconnect loop. The default is `Some(10)` with exponential backoff from 100 ms to a 10 s cap: up to 42.7 s of waits plus the ten factory calls before giving up.

**A send blocks for the whole outage with `gap_buffer_capacity` 0**

Under `ReconnectMode::Blocking` a capacity of 0 stages nothing, so the send that meets the outage reconnects on the caller's thread and then sends its message on the new connection, under either `OverflowPolicy`: it returns only when the reconnect has succeeded (with that connection's answer), the policy gives up (`TransportError::Broken`, with the message still yours), or a cancel fires (a cancel ends the backoff wait at once, and an SRT dial in progress too, once its address is resolved; another factory's dial already in progress runs to its own end). Without `max_attempts` that can be as long as the outage.

Fix: if the producer must not wait, use `ReconnectMode::Background`: there a capacity of 0 drops (`DropOldest`, counted in `gap_messages_dropped`) or refuses (`Reject`, `Backpressure`) every message sent during the outage while a worker reconnects, and sends after it has reconnected go to the new connection; with a finite `max_attempts` the first send after the worker gives up returns `Broken` instead (see "`max_attempts` exhausted" above). Otherwise bound the wait with `max_attempts`, or end it from another thread through the cancel handle (an SRT dial in progress ends at once; another factory's dial ends when it returns).

**A `warn` line "peer silent: abandoning the connection" (target `tst_pipeline::reconnect`)**

A managed SRT sender armed with `x-silentpeertimeout` (or `ManagedTransport::with_silent_peer_timeout`) heard nothing from its peer for `window_ms` while it kept sending (`unanswered_ms` is how long it waited), abandoned the connection without waiting for its unsent data and is reconnecting; the reconnect lines that follow are the usual ones. Everything sent between the moment the peer went silent and the trip is lost (when only the answers were lost and the data still reached the peer, only the last few: 3 messages in the measured runs), and no statistic counts it. See [Detecting a silent peer](/docs/guides/srt.md#detecting-a-silent-peer).

Fix: nothing, when the peer had really gone. If it trips while the link is healthy, the window is not longer than the link's round trip plus its jitter: an answer comes a round trip after a send, so every new connection is abandoned before its first answer arrives and the sender reconnects for ever (or gives up at `max_attempts`). Raise the window well above the round trip; a satellite or other long-delay link needs much more than the 1 000 ms floor. A window at or above libsrt's own break (about 5 s unless `peeridletimeo` raises it) never fires first. The measured figures (on Linux loopback, round trips of 50 to 300 ms) are in the SRT guide.

**An SRT URL with `x-silentpeertimeout` is refused (`CONFIG_INVALID` in Python and the JVM, `TST_E_INVALID_CONFIG` in C; the message names the key)**

The key is for managed SRT senders only. A plain sender, every receiver (managed or not, caller or listener) and the low-level builders' `connect()` / `listen()` refuse it, as does a value outside 1 000 to 2 147 483.

Fix: remove the key from that URL, or open the stream with a managed sender (`tst_managed_*sender_open`, `srt.ManagedSender` / `srt.ManagedMuxSender`, `managed_*_sender_from_url`).

**An armed sender never trips**

- A gap of half the window or more between two sends restarts the count, so a sender that sends a burst every half window or more (a low-frame-rate or keyframe-only source), or whose sends each block that long, never trips. Send more often, or raise the window past twice the gap.
- Nothing is detected while the caller sends nothing, nor while a send is parked in a full send buffer (libsrt's own break, about 5 s, ends that).
- The key is read on `srt://` only: on a `udp://`, `tcp://`, `hls(s)://` or `rist://` URL it is ignored, as every key those schemes do not document is, and the sender opens unarmed (`tcps://`, `rtp://` and `whep(s)://` refuse it as an unknown key; an `rtsp(s)://` URL sends it to the server).
- A peer that keeps answering, however rarely, is not silent.

**An armed sender gives up against a server that accepts connections**

An armed sender counts every attempt of an outage until a new connection has answered, so a server that accepts each connection and drops it (mediamtx with `overridePublisher: false` does, 134 ms after the handshake, while it still holds the old publisher), or a peer that completes the handshake and never answers, runs out `max_attempts` as one that refuses the connection would. Against mediamtx with that setting the early re-dials gain nothing until it lets the old publisher go, about 10 s after the silence.

Fix: give the policy enough attempts and backoff for the server's own timeout, or set `max_attempts` to `None`.

**An armed sender re-dials about once a second for ever**

A peer or middlebox that answers the first packet of every connection and then goes silent makes an armed sender re-dial about every window to 1.25 windows plus one backoff step (about 1.1 to 1.35 s at the 1 000 ms floor, derived, not measured), each cycle with one "peer silent" warning. In `Background` mode, and in `Blocking` mode at gap capacity 0, `max_attempts` does not end it: the new connection is read right after its first send, so the answer that follows counts as a recovery. In `Blocking` mode with a gap buffer (the default) the replayed message is not followed by a reading: an answer already in at the caller's next send is that connection's starting value and does not count, so `max_attempts` ends the loop; an answer that comes later is counted, and the re-dials go on as in the other modes. A window shorter than the link's round trip plus its jitter looks the same on a working link: see the "peer silent" entry above.

Fix: if the peer does this, it is the peer's behaviour, not the library's; an unarmed sender (no `x-silentpeertimeout`) waits for libsrt's own break instead, about once every 5.2 s. If the link works, raise the window.

**A send blocks for 15 s at a time while the peer is unreachable**

In `Blocking` mode the reconnect runs inside the send. When the path back from the peer is dead, each re-dial waits the connect timeout (the sender preset's 15 s; measured 15.2 s per re-dial) before it fails, so the send stays inside the reconnect for the whole outage.

Fix: lower `conntimeo` for a faster re-dial cycle, use `ReconnectMode::Background` so the producer does not wait, or bound the outage with `max_attempts`.

**Sends succeed but nothing arrives (Background mode)**

Under `ReconnectMode::Background`, `send_bytes` returns `Ok(())` the instant the worker accepts bytes into the gap buffer — that is not confirmation the sink received them. If the sink stays down long enough for the outage to outlast `gap_buffer_capacity`, the default `OverflowPolicy::DropOldest` silently evicts queued messages to make room for new ones.

Fix: poll `ManagedTransport::stats_handle()`. `reconnecting: true` means a worker is actively trying to reconnect right now; a rising `gap_messages_dropped` / `gap_bytes_dropped` confirms bytes are being lost to eviction, not just delayed (this also counts a queued message that no longer fits the rebuilt transport's `max_payload` — `Blocking` mode would instead surface that one as `TooLarge` synchronously). If `max_attempts` is finite and the worker gave up, the next `send_bytes` call after that surfaces a one-shot `TransportError::Broken` (see the entry above) — that's the signal the outage outlasted the retry budget, not a normal `Ok`. The message text tells you which kind of give-up it was: `"reconnect gave up after N attempts"` means the retry budget ran out normally; `"background reconnect aborted (worker terminated abnormally)"` means the worker itself panicked or hit an unrecoverable poisoned lock. With `OverflowPolicy::Reject`, a later send (after the one-shot `Broken` above) that finds the retained backlog already at capacity is refused with `TransportError::Backpressure` (its own bytes are not queued), and it still starts a fresh reconnect cycle, so the backlog drains once the sink is back.

## Build-script behaviors

**Want to use a system libsrt instead of the vendored copy**

Leave `SRT_FORCE_VENDORED` unset (the default) and ensure `pkg-config --static srt` resolves and `pkg-config srt --modversion` returns 1.5.7 or newer (librist: `librist`, 0.2.20 or newer). With the `mbedtls` feature on, the library must also be built against mbedTLS (`mbedcrypto` in its static link set). The build script probes pkg-config first and uses the system copy when all of that holds. If the probe fails (a `Requires.private` entry without a `.pc`, as mbedTLS often ships, fails it), the version is too old or the crypto backend differs, it falls back to the vendored build; a refusal for version or backend prints a build warning naming the reason.

**Want to force the vendored build for reproducibility**

Set `SRT_FORCE_VENDORED=1` (equivalent: `SRT_NO_PKG_CONFIG=1`). This skips pkg-config entirely and always compiles `crates/srt-sys/vendor/srt` from source. Use this in CI and release builds where you want bit-for-bit reproducibility independent of whatever libsrt is installed on the build host.

**Want to skip the encryption build to iterate faster**

Run `cargo build --no-default-features`. This disables the `mbedtls` feature, drops the mbedTLS submodule from the build, and compiles libsrt with `ENABLE_ENCRYPTION=OFF`. Cold builds become roughly 1-2 minutes faster. Both peers must be built the same way — see [Connection failures](#connection-failures) above for the symptom when they disagree.

## Performance and reliability

**High `pktRcvLossTotal` on a stable network**

SRT reports loss / retransmits on a network you know is healthy. Cause: kernel UDP socket buffer overflow, common above ~25 Mbps. The kernel drops UDP packets before SRT can drain them; SRT sees the gaps as transmission losses and triggers ARQ retransmits.

Diagnosis: `cat /proc/net/udp` (or `ss -unp`) — non-zero `drops` column on the SRT port confirms.

Fix: set `SrtSocketConfig::udp_recv_buffer_bytes = Some(12_500_000)` (or higher) for the receiver. For 100 ms RTT @ 25 Mbps, ~12.5 MB is the recommended floor. Linux clamps to `net.core.rmem_max` — raise with `sysctl -w net.core.rmem_max=33554432` if needed.

**Kernel drops on a `udp://` or `rtp://` receiver with a slow consumer**

A raw `udp://` or `rtp://` receiver has no retransmission, so a burst the kernel socket buffer cannot hold is lost for good: the demuxer reports continuity-counter gaps or corrupt frames, typically above a few Mb/s when the per-packet consumer is slow (a small board, a heavy decode step).

Diagnosis: `ss -uamp` (look at the `d<N>` drop counter in `skmem`) or the `drops` column of `/proc/net/udp` on the receive port.

Fix: raise the receive buffer on the URL, e.g. `rtp://0.0.0.0:5004?rcvbuf=8M` (same key on `udp://`). Linux clamps the request to `net.core.rmem_max`; a warning is logged when that happens — raise it with `sysctl -w net.core.rmem_max=16777216`.

To accept datagrams from one sending host only, add `?source=<ip>` to the `rtp://` receive URL; datagrams from any other IP are dropped silently on every receive path. An RTSP session over UDP is pinned to its server's addresses without a key: its own and the one its SETUP reply names (see [RTSP client](#rtsp-client)). The drop count is `RtpStats::source_rejected`, readable from `RtpRecvTransport::rtp_stats()` (Rust) and from `H264Receiver` `rtp_stats()` in Rust, Python and JVM (`rtpStats().sourceRejected()`). On an MPEG-TS receiver (`rtp://` through a shell, or taken from an RTSP session or a publish mount) read it, with `malformed_packets`, from `rtp_stats()` on Python's `shells.Receiver` / `shells.DemuxReceiver` and `rtpStats()` on the JVM's (`Optional`, empty off RTP, never waiting behind a parked receive); in C from `tst_rtp_receiver_get_source_rejected` and `tst_rtp_demux_receiver_get_source_rejected`.

**An `rtp://` MPEG-TS receiver drops a second sender**

A second encoder sends to the same port (a test sender, a restarted encoder with a new SSRC), and its packets never arrive while the first keeps sending. The MPEG-TS receiver takes one SSRC at a time: packets of another SSRC are dropped and counted in `RtpStats::ssrc_rejected` (`ssrc_rejected` in Python, `ssrcRejected()` on the JVM, read like `source_rejected` above) until the taken SSRC has been quiet for 1 s of reading time. A pause in reading does not count, so a sender restarted during a pause in reading loses what it sent during the pause and the second after it. Fix: one sender per port; to pick the sender by its address instead, add `?source=<ip>`. The H.264 receiver has no such rule (`ssrc_rejected` stays 0): its depacketizer restarts at a new SSRC.

**Every connection on an SRT listener's port stalls, or new callers time out**

Established connections from one listener all stall together (messages arriving late on every receiver, and the senders' `packets_dropped_send` (`pktSndDropTotal`) rising) and new callers time out or wait seconds to connect, while other ports on the host are fine. Cause: the listener's decider (`SrtListenerBuilder::decider`) is slow. It runs on libsrt's receive thread for that port, which reads nothing while it runs: on loopback at the default 120 ms latency, a 200 ms decision delayed deliveries by up to 210 ms and a 2 s one made a sender drop 99 messages. A rejecting decision costs more, as libsrt decides a refused caller again for each copy of its handshake it holds.

Diagnosis: the log shows `SRT listener: a decider took <N> ms` (at most one line per 10 s per listener) for any decision of 50 ms or more.

Fix: decide from state already in memory (a set or map behind a lock the decider only reads, kept current by your own thread). Never block or wait on I/O inside the decider.

## All `UnpairedVideo`, zero `Paired`

**Symptom:** Using `tst_pipeline::Pairer::with_config` with `PairerMode::Realtime`,
the stats report `paired = 0` and `unpaired_video` matches your video event count.
KLV events are present (PMT shows the stream, demux events arrive).

**Most likely cause:** the encoder interleaves the KLV PES *after* its
matching video PES on the wire. Realtime mode's past-only history search
sees no KLV when the video event arrives, so every video pairs as
`UnpairedVideo`. The KLV then arrives, ingests into history, and never
finds a video that needs it (Realtime doesn't look back at past videos).

**Fix:** switch to `PairerMode::Buffered { max_lag: Duration::from_secs(2) }`
and bump `max_buffered_video` to ≈60 (≈2 s @ 30 fps). Buffered mode holds
video briefly to look ahead for KLV; the trade-off is up to
`max_buffered_video` × frame-period of pairing-induced latency.

```rust,ignore
use std::time::Duration;
let mut opts = PairerConfig::default();
opts.mode = PairerMode::Buffered { max_lag: Duration::from_secs(2) };
opts.tolerance = Duration::from_millis(300);
opts.max_buffered_klv = 32;
opts.max_buffered_video = 60; // ≈2 s @ 30 fps
let pairer = Pairer::with_config(video_pid, klv_pid, opts);
```

If `paired` is still zero after switching, the cause is not interleave
order — check the PIDs, tolerance, and `MetadataKind` distribution
(`KlvSyncAuCell` vs `KlvAsync` are both treated as KLV candidates, so
filtering by kind is not the issue).

## UDP / RIST: more than one publisher

**A second encoder's packets appear in my stream**

**Symptom:** a `udp://` or `rist://@` receiver delivers another encoder's
packets beside the publisher's: a second encoder (a misconfigured one, a
test sender) is sending to the same port.

**Diagnosis:** the receiver has no `source` pin. Without one, a UDP or RIST
receiver delivers every sender that reaches it, interleaved, and its
`peer_addr` (`peerAddr()` on the JVM shells, `_peer_addr` in C) names
whichever delivered last, so reading it a few times during the fault can
show more than one address.

**Fix:** add `?source=<ip>` (the publisher's IP, any port) or
`?source=first` (the IP of the first datagram or block delivered, held until
the receiver is closed) to the receive URL. What the pin turns away is
counted in `source_rejected` (`sourceRejected()` on the JVM,
`_get_source_rejected` in C); neither sender is told. Check the key's
spelling: a misspelt key (`?sourse=`) is ignored like any unknown key on
`udp://` and `rist://`, which leaves the receiver without a pin. The pin is
a filter, not authentication: the source address is unverified. On UDP
`source=first` is taken by whichever datagram with a payload arrives first;
on RIST without a key, by whichever sender's block is delivered first; with
a pre-shared key, only by a sender whose data decrypts, and that includes a
recording of the publisher's earlier data replayed from any address.
See [the publisher's address and the `source` pin](/docs/cookbook/receiving/udp.md#the-publishers-address-and-the-source-pin).

## UDP / RIST receive cancellation

**A UDP or RIST `recv` blocks forever and cannot be stopped from another thread (Rust)**

**Symptom:** a thread parked in `UdpRecvTransport::recv_bytes` (or the
Python equivalent) does not return when another thread tries to shut it
down.

**Diagnosis:** you are on a release before 0.7.0, which added these
handles, or you never obtained the cancel handle.
From 0.7.0 every transport has one —
`UdpTransport::cancel_handle()` / `UdpRecvTransport::cancel_handle()`
return a `UdpCancelHandle`, and the RIST pair a `RistCancelHandle`
(`ResourceCancel` / `RtpCancelHandle` / `TcpCancelHandle` are the
siblings). The handle must be obtained BEFORE the transport is moved into
the parked thread; a `recv_bytes` already parked then returns
`TransportError::ExplicitClose` at its next ~100 ms poll tick. Before
0.7.0 there was no handle and the only shutdown was cooperative: a finite
per-call timeout plus a stop flag checked between calls (`recv_timeout`
on `UdpRecvTransport`; the 100 ms `Backpressure` poll on
`RistRecvTransport`). That shape still works and Python still uses it
internally, which is why `tstrans.udp.RecvTransport.close()` and its
rist twin have always ended a parked `recv()` from another thread with
`UdpError(CLOSED)` / `RistError(CLOSED)` — they now fire the real handle
first.

**Fix (Rust, 0.7.0 onward):** obtain `cancel_handle()` before moving the
transport into its thread, then fire `cancel()` from anywhere; the parked
`recv_bytes` returns `ExplicitClose`. **Fix (Python):** call
`cancel_handle().cancel()` (or `close()`) from the stopping thread.
**Fix (older releases, and still valid on any):** use `recv_timeout`
(UDP) or catch
`Backpressure` (RIST) for a bounded per-call deadline and check a stop
flag in the caller loop — the owning thread calls `close()` once it
decides to stop, between `recv` calls:

```rust,ignore
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

let stop = Arc::new(AtomicBool::new(false));
let stop_for_signal = Arc::clone(&stop);

// Signal thread: set the flag. The recv loop notices on the next
// timeout tick (within `timeout_ms`). No reference to the transport
// is needed here — cooperative stop via an AtomicBool.
std::thread::spawn(move || {
    std::thread::sleep(std::time::Duration::from_secs(30));
    stop_for_signal.store(true, Ordering::Release);
});

// Recv loop on the owning thread — the ONLY thread that calls recv or close.
let mut buf = vec![0u8; 65535];
loop {
    if stop.load(Ordering::Acquire) {
        recv_transport.close(); // safe: called by the owning thread
        break;
    }
    match recv_transport.recv_timeout(&mut buf, std::time::Duration::from_millis(200)) {
        Ok(Some(n)) => { /* process buf[..n] */ }
        Ok(None) => continue,  // timeout tick — loop back and check stop
        Err(e) => return Err(e.into()),
    }
}
```

On 0.7.0 and later, interrupting the recv from a thread that does not own
the transport needs no stop flag: the cancel handle above is cloneable and
safe to store and fire from any context. See
[srt-cancel-handle.md](/docs/reference/srt-cancel-handle.md) for the
cancel-handle pattern.

## Why did my RTSP stream end?

**`recv_au()` returned `Ok(None)`, a receiver shell (`DemuxReceiver` / `Receiver` / `RawReceiver`) returned `Ok(None)` / `EndOfStream`, or any of them surfaced an error, and it's not obvious why**

`RtpRecvTransport` and `H264Receiver` built from an RTSP session
(`RtspSession::into_recv_transport` / `into_h264_receiver`) record a
structured `EndReason` the moment the RTSP client's thread
(`tst-rtsp-client`) sees the session end. That thread reads the control
connection all the time, also on a UDP session and before SETUP, so an
end between requests is recorded when it happens. When the control
connection itself ends, an interleaved (TCP) receiver ends with it,
since its media arrives on that connection (a keepalive `454` records
`SessionExpired` but leaves it open). A UDP receiver does not end: it
reads its own socket, keeps returning what arrives there and, with
nothing arriving, waits as any RTP receive does (up to its receive
timeout, if one is set). Its `end_reason()` can name the control
connection's end while it is still receiving, and after a peer close, a
reset, a write stall, a framing violation, a keepalive `454`, a
keepalive ping that could not be encoded, the server's teardown notice or
a `REDIRECT`, `RtspClient::is_session_alive()` returns false. Poll either (or
`RtpRecvTransport::end_reason_handle()`) if a UDP session must stop with
its control connection. The reasons tell apart a handful of cases that
otherwise all look like the same disconnect from the caller's side: the
server closing the control connection (for `rtsps://`, with a
`close_notify`), announcing its own teardown (an `ANNOUNCE` with
`Notice: 5402`) or accepting the client's TEARDOWN (`CleanTeardown`), a
keepalive `454 Session Not Found` (`SessionExpired`), a keepalive ping
that failed to encode, or a control connection that took no more bytes
for 5 s while a keepalive ping's bytes were the oldest queued
(`KeepaliveFailed`), a TCP read or write error, or the same 5 s stall
with a request's bytes oldest (`TransportFailed`), a peer that broke the
message framing (`ProtocolError`), a `REDIRECT` request from the server
(`Redirected`: the location is in the reason, without a user name or
password; the client does not follow it, so connect a new client to it), or a
cancel (`Cancelled`: the
receiver's own `close()` or cancel handle, a dropped client, a TEARDOWN
sent by a client whose cancel had fired, or `close()` after a TEARDOWN
the server refused or did not answer).

End of stream (`Ok(None)` from `recv_au()`, `Err(TransportError::Closed)`
from an interleaved `RtpRecvTransport`, `Ok(None)` / `EndOfStream` from a
receiver shell; `None` / `StopIteration` in Python, `null` / the end of
iteration on the JVM, `TST_E_END_OF_STREAM` in C) means the peer ended
the session in an orderly way, or the server accepted (`2xx` or `454`) a
TEARDOWN that `teardown()`, `teardown_within()` or `close()` sent on a
client whose cancel was not set. CLOSED (`ExplicitClose`,
`RtpError(CLOSED)`, `RtpException(CLOSED)`, `TST_E_CLOSED`) means a
cancel: the receiver itself was cancelled or closed; or its `RtspClient`
was dropped; or the
client's cancel handle had fired before the client sent its TEARDOWN, so
`teardown()` and `close()` on a cancelled client, and the bindings' close
paths on a cancelled session, are a cancel whatever the server then does;
or `close()` stopped the client after a TEARDOWN the server refused or
did not answer. A session that had already ended for its own reason
before the drop or the TEARDOWN (a keepalive answered `454`, a wire
failure, a framing violation, the peer's close) keeps that reason and
that outcome: the first recorded reason wins. A cancelled `recv_au()`
hands out the access units the receiver holds before it reports the
cancel. When the control connection of an interleaved session fails (a
reset, a write stall, a framing violation, or a close after a keepalive
answered `454`), `recv_au()` hands out the access unit that was open and
then returns `Err(TransportError::Broken)` once and
`Err(TransportError::Closed)` on every later call (`RtpError(BROKEN)` in
Python, `RtpException(BROKEN)` on the JVM), as the transport and the
shells report it; `end_reason()` names it. A receiver on a UDP session
has its own socket and is not ended by any of this; its `end_reason()`
reads its session's reason.

Each session of an `RtspClient` has its own reason: a client reused for a
second session after the first one ended reads none for the second until
it ends, and the first session's receivers keep theirs.

Fix: call `end_reason()` on the transport or receiver after a recv
returns `None`/`EndOfStream` or a terminal error, and match on the
result:

```rust,ignore
use tst_core::transport::EndReason;

match transport.end_reason() {
    Some(EndReason::CleanTeardown) => { /* expected — server hung up */ }
    Some(EndReason::SessionExpired) => { /* re-`describe()` + `setup()` */ }
    Some(EndReason::KeepaliveFailed { msg }) => eprintln!("keepalive died: {msg}"),
    Some(EndReason::TransportFailed { msg }) => eprintln!("wire broke: {msg}"),
    Some(EndReason::ProtocolError { msg }) => eprintln!("peer misbehaved: {msg}"),
    // `Debug` hides the location's user name, password and query values; the
    // field holds the location whole, for a caller that follows it.
    Some(reason @ EndReason::Redirected { .. }) => eprintln!("moved: {reason:?}"),
    Some(EndReason::Cancelled) => { /* we asked for this */ }
    // `EndReason` is `#[non_exhaustive]` and shared by every receive
    // surface, so a match outside the crate needs a wildcard arm.
    Some(other) => eprintln!("session ended: {other:?}"),
    None => { /* session hasn't ended, or ended through an uninstrumented path */ }
}
```

`end_reason_handle()` returns a cloneable, `Send + Sync` handle for
polling the same recorded value from a watchdog thread that doesn't
own the transport (mirrors the `cancel_handle()` pattern above). `None`
means either the session hasn't ended yet, or it ended through a path
that records no reason — most notably a plain `rtp://` transport
with no owning `RtspClient`, which only records `Cancelled` (via its
own `close()` / cancel-handle) and nothing else.

If you're wrapping the transport in `DemuxReceiver` / `Receiver` /
`RawReceiver`, obtain `end_reason_handle()` **before** moving the
transport into the shell — the transport itself is unreachable once
the shell owns it, same obtain-before-move rule as `cancel_handle()`:

```rust,ignore
let handle = transport.end_reason_handle();
let mut demux = DemuxReceiver::new(transport);
// ... later, once recv_event() returns Ok(None) or an error ...
match handle.get() { /* same match as above */ }
```

Keep the owning `RtspClient` alive while you receive (in Python a receiver
keeps it alive), and call `teardown()` (or `close()`) to end the stream
cleanly: on a client whose cancel is not set, an accepted reply (`2xx` or
`454`) records `CleanTeardown` and closes an interleaved receiver's queue
before the call returns, and the receiver ends with end of stream after
the packets already queued; dropping the client afterwards changes
nothing. On a client whose cancel had fired, the TEARDOWN records
`Cancelled` before it is written, so the receiver ends with CLOSED when it
ends (the server accepts the TEARDOWN or closes the connection, or the
client is closed or dropped); a refused TEARDOWN leaves it receiving until
then.
Dropping the client without an accepted TEARDOWN ends that receiver with
CLOSED, after the packets already queued: the drop records `Cancelled`
before it writes its own TEARDOWN, so nothing the server does next
changes it, unless the session had already ended for its own reason.

**Python** mirrors this: `tstrans.rtp.RecvTransport`, `tstrans.rtp.H264Receiver`
and the `tstrans.shells` `Receiver` / `DemuxReceiver` each expose
`end_reason()` (a `tstrans.shells.EndReason` member, or `None`) and `end_detail()` (the free-text message for
`KEEPALIVE_FAILED` / `TRANSPORT_FAILED` / `PROTOCOL_ERROR`, and the location
for `REDIRECTED`; `None` otherwise) — both stay readable after `close()`:

```python
from tstrans.rtp import RtspClient, RtspClientConfig
from tstrans.shells import EndReason

with RtspClient.connect_h264(RtspClientConfig("rtsp://cam.local/h264")) as session:
    with session.into_h264_receiver() as rx:
        for au in rx:
            ...
        # loop exited (EOS or a caught error) — ask why
        reason = rx.end_reason()
        if reason == EndReason.SESSION_EXPIRED:
            pass  # re-DESCRIBE + SETUP
        elif reason in (EndReason.KEEPALIVE_FAILED, EndReason.TRANSPORT_FAILED):
            print(f"stream died: {rx.end_detail()}")
```

Set `TSTRANS_LOG=tst_rtp=debug` (`EnvFilter` syntax, same as
`RUST_LOG`) before `import tstrans` to also see the RTSP client's
`tracing` events (targets `tst_rtp::client::*`) on stderr — the same signal
`end_reason()` distills into a single enum member.

**JVM** (`org.tstrans.rtp` / `org.tstrans.shells`) mirrors this too: `Receiver`,
`DemuxReceiver`, and `H264Receiver` each expose `endReason()` (an
`Optional<org.tstrans.shells.EndReason>`, empty while the stream is live) and
`endDetail()` (an `Optional<String>`: the free-text message for
`KEEPALIVE_FAILED` / `TRANSPORT_FAILED` / `PROTOCOL_ERROR`, and the location
for `REDIRECTED`; empty otherwise) —
both stay readable after `close()`:

```java
import org.tstrans.rtp.*;
import org.tstrans.shells.EndReason;

try (RtspSession session = RtspClient.connectH264(cfg);
     H264Receiver rx = session.intoH264Receiver()) {
    for (var au : rx) {
        // ...
    }
    // loop exited (EOS or a caught error) — ask why
    EndReason reason = rx.endReason().orElse(null);
    if (reason == EndReason.SESSION_EXPIRED) {
        // re-DESCRIBE + SETUP
    } else if (reason == EndReason.KEEPALIVE_FAILED || reason == EndReason.TRANSPORT_FAILED) {
        System.out.println("stream died: " + rx.endDetail().orElse(""));
    }
}
```

Set `TSTRANS_LOG=tst_rtp=debug` (`EnvFilter` syntax, same as
`RUST_LOG`) in the process environment before the JVM loads
`libtstjni` (the bridge installs from `JNI_OnLoad`) to also see the
RTSP client's `tracing` events (targets `tst_rtp::client::*`) on stderr.

See the "Python/JVM `tracing` diagnostics bridge + structured
stream-end reason" entry in
[deferred-features.md](/docs/project/deferred-features.md) for the
bindings-parity history.

## RTSP client

These entries are about this library's RTSP client (`RtspClient`,
`rtp.RtspClient` in Python and on the JVM, `tst_rtsp_client_builder_*` in C).

**A UDP session plays nothing, and `source_rejected` climbs**

**Symptom:** SETUP and PLAY succeed over UDP, no media is handed out, and
`RtpStats::source_rejected` (Python `rtp_stats().source_rejected`, JVM
`rtpStats().sourceRejected()`, C
`tst_rtp_demux_receiver_get_source_rejected`) grows; over
`?transport=tcp` the same stream plays.

**Diagnosis:** a session over UDP takes media only from the RTSP server's
own address and from the address its SETUP reply names in `source=`, and
this server's media comes from neither (a relay, a multi-homed host whose
media leaves another interface). Datagrams from any other address are
dropped and counted; the address is compared, never the port.

**Fix:** set the media source to that address
(`RtspClientBuilder::media_source(RtspMediaSource::Ip(addr))`, Python
`media_source="<ip>"`, JVM `mediaSource(MediaSource.ip(addr))`, C
`TST_RTSP_MEDIA_SOURCE_IP`), or take every sender's media with
`RtspMediaSource::Any` (Python `media_source="any"`, JVM
`MediaSource.any()`, C `TST_RTSP_MEDIA_SOURCE_ANY`), or pull over
TCP-interleaved (`?transport=tcp`). UDP does not prove who sent a datagram:
the pin keeps other hosts' media out, it does not stop a spoofed sender.

**A UDP session drops its server's media although the SETUP reply names where it comes from**

**Symptom:** the log shows "SETUP reply source= host gave no address;
taking media from the server's address alone" (target
`tst_rtp::rtsp::client`), and `RtpStats::source_rejected` grows.

**Diagnosis:** the server's SETUP reply names its media host by name
(`source=media.example`), and this host cannot resolve that name to an
address of the control connection's family, or not by the request's
deadline (or 5 s after the reply). The client ignores the name and takes
media from the server's own address alone; media that comes from the
named host is dropped and counted.

**Fix:** as above: a media source of one address or of any sender takes the
media without resolving the name, and so does TCP-interleaved.

**The client dials the user name of an `rtsp://` URL**

**Symptom:** the connect fails to resolve or to reach a host that is the
URL's user name, or a port made of the first digits of its password, and
the log shows "an rtsp URL's path holds '@': if it belongs to a password,
write the password's '/' as %2F".

**Diagnosis:** the password holds a raw `/`. `rtsp://user:123/ss@cam/live`
is a legal URL (RFC 3986) whose host is `user`, whose port is 123 and
whose path is `/ss@cam/live`; the client dials what the URL says.

**Fix:** write the password's `/` as `%2F`:
`rtsp://user:123%2Fss@cam/live`.

**UDP media does not pass a firewall that is open for ports 5004 to 5019**

**Symptom:** a session over UDP sets up and receives nothing behind a
firewall that passes RTP to the client only on 5004 to 5019, the ports this
client used before 0.11.0.

**Diagnosis:** the media ports of a session over UDP are an even pair the
operating system picks (`client_port=` in the SETUP request).

**Fix:** `RtspClientBuilder::udp_port_range(5004, 5019)` (Python
`udp_port_range=(5004, 5019)`, JVM `udpPortRange(5004, 5019)`, C
`tst_rtsp_client_builder_udp_port_range(b, 5004, 5019)`) binds in the
range your firewall passes; the range must hold an even port and the next
one. When no pair of the range is free at SETUP, the default transport
preference sets up over TCP-interleaved, and `?transport=udp` fails the
SETUP with `RtspError::Io(AddrInUse)`.

**`?transport=tcp` (or another client key) has no effect**

**Symptom:** a URL key of the client (`transport`, `rtsp_version`,
`tcp_keepalive`, `recv_timeout`) changes nothing; the server may see it in
the request URIs.

**Diagnosis:** a key the client does not know is the server's and is sent to
it as written, so a misspelt or mis-cased key (`?transprot=tcp`,
`?Transport=tcp`) reaches the server instead of the client. A key written
behind a `#` (`…/live#x?transport=tcp`) is part of the fragment, which is
never sent or read. A `debug` line of target `tst_rtp::url` names the key
of each `key=value` part the client passes on.

**Fix:** spell the key as [URL query keys](/docs/reference/conventions.md#url-query-keys)
lists it, in lower case, before any `#`, or set it on the builder (`transport_preference`, Python
`transport_pref`, JVM `transportPref`, C
`tst_rtsp_client_builder_transport_pref`).

## RTSP server

These entries are about this library's `RtspServer`. The
[publish-ingest recipe](/docs/cookbook/receiving/rtsp-publish-ingest.md) has
the rules they come from.

**A client that forces UDP gets `461` from an `rtsps://` server**

**Symptom:** a reader's or a publisher's SETUP to an `rtsps://` server is
answered `461 Unsupported Transport`. This library's client reports
`RtspError::Protocol { code: 461 }` (C `TST_E_RTSP_PROTOCOL` with `461` in
the last-error text, Python `RtspError` and the JVM `RtspException` of kind
`PROTOCOL`).

**Diagnosis:** an `rtsps://` server allows no media over UDP by default,
since that media would leave the TLS connection unencrypted. It answers
`461` to every SETUP that offers no TCP-interleaved transport, and refuses to
add a multicast mount. A client that asks for UDP first and falls back
(GStreamer's `rtspsrc`) gets TCP-interleaved on the same connection; one that
forces UDP (`?transport=udp`, `TransportPref.UDP`, C transport preference 1)
is refused. On any server, a SETUP whose transports all ask for SRTP
(`RTP/SAVP`) or for `multicast` on a unicast mount is answered `461` too.

**Fix:** let the client use TCP-interleaved (drop `?transport=udp`, or use
the default `TransportPref.AUTO`; GStreamer `protocols=tcp`). If the media may travel
unencrypted, build the server with `allow_udp_media(true)` (Python
`allow_udp_media=True`, JVM `allowUdpMedia(true)`, C
`tst_rtsp_server_builder_allow_udp_media(builder, true)`).

**GStreamer gets `401` with the right password**

**Symptom:** `rtspsrc` or `rtspclientsink` with the right user name and
password stops with `Unauthorized (401)` against a server that asks for
Digest MD5, where ffprobe 6.1 and this library's client authenticate.

**Diagnosis:** GStreamer 1.24 answers a Digest challenge in the RFC 2069
form, without `qop`, and the server refuses such an answer as a downgrade.
Against a Digest SHA-256 challenge GStreamer sends an MD5 response, which
never matches.

**Fix:** build the server with `accept_digest_without_qop(true)` (Python
`accept_digest_without_qop=True`, JVM `acceptDigestWithoutQop(true)`, C
`tst_rtsp_server_builder_accept_digest_without_qop(builder, true)`) and a
Digest MD5 challenge, or use Basic over `rtsps://`. The option gives up
replay protection inside one connection for answers without `qop`.

**A request is answered `551 Option not supported` or `454 Session Not Found`**

**Symptom:** a request that carries `Require` is answered `551` with the
tags in `Unsupported`; a PLAY, PAUSE, RECORD, TEARDOWN or GET_PARAMETER is
answered `454`.

**Diagnosis:** the server supports no `Require` option tag, on any method.
A `454` means the request's `Session` names a session that is not the
connection's (another connection's, or one the server has ended); a request
without a `Session` header is taken for the connection's own session.

**Fix:** drop the `Require` header; send each session's requests on the
connection that set it up, with its id or without a `Session` header.

**A reader is answered `453 Not Enough Bandwidth` and disconnected**

**Symptom:** a reader's SETUP is answered `453` and the server closes the
connection; this library's client reports `RtspError::Protocol { code: 453 }`
(`PROTOCOL` in the bindings, C `TST_E_RTSP_PROTOCOL` from the connect).

**Diagnosis:** the server's reader cap (`max_readers`) is reached: every
reader slot is held by a reader that has set up and not yet ended its
role. A `453` from a mount rule (`Refuse(RefuseStatus::NotEnoughBandwidth)`)
leaves the connection open instead.

**Fix:** retry once a reader has left, or raise `max_readers`. A cap of `0`
admits no reader at all.

**My server refuses its bind URL**

**Symptom:** `RtspServerBuilder::build()` (C
`tst_rtsp_server_builder_start`, Python and JVM `RtspServer.start`) fails
with `InvalidServerConfig` (C `TST_E_INVALID_CONFIG`, kind `CONFIG_INVALID`
in Python and the JVM), and the message names the bind URL.

**Diagnosis:** the bind URL carries a user name or a password
(`rtsp://admin:secret@0.0.0.0:8554`, also `rtsp://admin@…` and an empty
one). The server never read it as a credential, and through 0.10.0 such a
server started with no credential at all. The same error with a message
about the user name means an `auth_basic` user name that contains `:`,
which Basic cannot carry. A message about a path or a query means the bind
URL carries one (`rtsp://0.0.0.0:8554/live`, `rtsp://0.0.0.0:8554?transport=tcp`,
also an empty `?`): through 0.10.0 the server ignored both, so the path
named no mount and `transport=` chose nothing.

**Fix:** take the user info out of the URL and configure the credential with
`auth_basic` / `auth_digest_*` (the config's `auth` in Python and the JVM,
`tst_rtsp_server_builder_auth_*` in C) or a mount rule. For Basic, choose a
user name without `:`. Drop the path and the query from the bind URL: add
mounts with the mount calls, and choose whether media may go over UDP with
`allow_udp_media`.

**The end of a stream is missing for a reader on a slow link**

**Symptom:** after `stop()`, `remove_mount()` or its own half-close a reader
lacks the last seconds, or its read ends with a connection reset. The server
logged "the peer did not acknowledge the last bytes within the undelivered
timeout; connection reset" with the reader's address, and
`ServerStats::connections_reset_undelivered` is above 0.

**Diagnosis:** the link or the reader took longer than `undelivered_timeout`,
10 s by default, to take what the server's kernel still held for it when the
connection ended. On Linux and Android the server then resets the connection.
With the log line "no descriptor or thread left to follow an ended connection
with undelivered bytes" the process had no file descriptor left for the
connection, or could not start the thread that follows ended connections, and
the connection was reset at its end. With "connection reset to make room" as many
ended connections as `max_sessions` were waiting, and this one was the oldest
of the address (or IPv6 /64) that had the most of them. With `max_sessions`
above 256 another one may have been done at that moment and not yet let go.
The reader may have had everything then: the server knows only what has been
acknowledged.

**Fix:** give the end more time: `RtspServerBuilder::undelivered_timeout(Duration::from_secs(60))`
in Rust, `tst_rtsp_server_builder_undelivered_timeout_ms(builder, 60000)` in C,
`RtspServerConfig(undelivered_timeout_ms=60000)` in Python,
`RtspServerConfig.builder().undeliveredTimeoutMs(60_000)` on the JVM; 60 s is
the most. For lines that say "to make room", raise `max_sessions`. A higher count with readers that are not slow is usually players
that stopped reading, or clients that try to hold the server's memory: the
warning names each address.

**A reader is reset after about 30 s**

**Symptom:** a player that was paused, or whose network was down for a while,
finds its connection reset. The server logged "the peer acknowledged nothing
within the write timeout while a write waited; connection reset" (Linux,
Android and macOS) or "no write was taken within the write timeout; connection
reset" (Windows and every other system) with its address, and
`ServerStats::write_timeouts` is above 0.

**Diagnosis:** the server had media or a reply to write, and the peer
acknowledged nothing for `write_timeout`, 30 s by default. The server then
resets the connection. Windows gives the server no count of that: there the
server resets a connection on which no write was taken for that long, which a
peer that reads very slowly can meet too. A player that sends `PAUSE` keeps its
connection under this rule (ffplay 6.1 and GStreamer 1.24 do). mpv 0.37 with
its default settings sends none and stops reading; once the buffers between the
two are full a write waits, and `write_timeout` later the connection is reset.
Measured on Linux 7.0 over loopback without delay, at the default
`write_timeout` and with a mount that queued 2 048 packets (`fanout_capacity`,
256 by default): with a stream of 3 Mbit/s the write began to wait 8 to 13 s
after the pause began and the reset came 38 to 43 s after it (ten runs); with
20 Mbit/s the reset came 33 to 34 s after it (three runs). A link dead for up
to about 14 s is usually survived; a longer outage can be enough, because TCP
sends again at doubling intervals (measured on Linux).

With the log line "the connection held more send memory than its send buffer
allows; connection reset" and `ServerStats::connections_reset_send_memory`
above 0 it was the other check: the peer read in a way that made the kernel
hold far more memory than the bytes that waited. None of the players measured
would have met it, at round trips of up to 600 ms; by calculation a reader on a link with a
round trip of about 2 s could. See
[what a send size means](/docs/reference/resource-policy.md#what-a-send-size-means).

**Fix:** for longer pauses or outages raise the timeout:
`RtspServerBuilder::write_timeout(Duration::from_secs(300))` in Rust,
`tst_rtsp_server_builder_write_timeout_ms(builder, 300000)` in C,
`RtspServerConfig(write_timeout_ms=300000)` in Python,
`RtspServerConfig.builder().writeTimeoutMs(300_000)` on the JVM; 300 s is the
most, and it cannot be turned off. A peer that sends nothing is also ended by
the session idle bound, 90 s at the default: for more than about a minute raise
`session_timeout` as well. For mpv, `--cache=yes` avoids the reset for
as long as its cache has room. The memory check has no setting.

## RTSP push

These entries are about publishing to an RTSP server with `RtspPush`
(`RtspClient.push` in Python and on the JVM). The
[push recipe](/docs/cookbook/sending/rtsp-push.md) has the servers' behaviour
side by side.

**A push ends with a clean end of stream after about 10 s of sending nothing**

**Symptom:** a push that stopped sending media for a while (the encoder
stalled, the application paused its loop) fails on its next send with
`TransportError::Broken` and `BrokenCause::CleanEof` (`RtpError(BROKEN)` in
Python, `RtpException(BROKEN)` on the JVM); `end_reason()` reads
`CleanTeardown`. The server sent no RTSP message first.

**Diagnosis:** the server ended a publisher it heard nothing from. mediamtx
1.21.4 closes a recording publisher after 10 s without a byte (its
`readTimeout`), although its replies advertise `timeout=55`. The client's
default keepalive cadence is half the advertised timeout, 27.5 s there, so
the first ping would come after the close. A client made by
`RtspClient::connect` sends no pings at all.

**Fix:** keep media flowing; any byte resets that server's clock. In Rust,
build the client with `RtspClientBuilder::keepalive_interval` below the
server's timeout (`Duration::from_secs(5)` for mediamtx's 10 s); pings come
only from a builder-made client. In Python pass
`RtspClientConfig(url, keepalive_interval_ms=5000)`, and on the JVM
`RtspClientConfig.builder(url).keepaliveIntervalMs(5000)`, to `push`;
both keep pings on by default and refuse an interval with keepalive off.

**A push to a server that stops reading holds megabytes in the kernel for a while**

**Symptom:** the server stops reading the connection (a stalled process, a
full disk behind it). The push's sends park, and after 5 s without progress
the push ends. Or the caller cancels, closes or drops the push while the
server reads nothing, and `ss -tn` shows the connection in `FIN-WAIT-1`
with a large `Send-Q` for some seconds.

**Diagnosis:** the bytes sit in this machine's kernel, in the connection's
send buffer, which Linux sizes by itself (measured on loopback: about
2.6 MB). The client resets the connection, which frees them, in three cases:
when its own 5 s write stall ends it (a server that stopped reading, or one
that reads so slowly that the kernel takes no byte for 5 s; measured on
loopback at 8 and 16 KB/s); on Linux and Android, when the caller cancelled the
push before ending it (the push's cancel handle, then `close()`; in Python
and on the JVM the session's cancel handle, then its close, or a sender
shell's close after the shell's or the session's cancel handle; in Python a
collection after it too); and, on Linux and Android, when
`undelivered_timeout` (10 s by default) has passed since any other end, such
as a Rust drop. On macOS and Windows any end but the write stall is in order
and leaves them to the system, which can keep them for minutes. A push's `close()` without a cancel first sends its
queued media, so it meets the write stall and resets. Without `sndbuf` the kernel's buffer took about 5 s
of a 4 Mbit/s stream to fill on loopback, so a silent server shows as
stalled only after that.

**Fix:** to stop a push to a server that reads nothing at once and free
the kernel's buffer, fire its cancel handle, then close it. To free it sooner
after any other end, lower `undelivered_timeout` (at least 1 s; Linux and
Android). To bound what is queued, size the buffer:
`RtspClientBuilder::sndbuf(131072)` in Rust,
`RtspClientConfig(url, sndbuf=131072)` in Python,
`RtspClientConfig.builder(url).sndbuf(131072)` on the JVM. Linux caps the
request at `net.core.wmem_max` and then doubles it, so 131072 holds 256 KiB
without a warning under either default of the cap (4 194 304 on kernels
since a 2025 change, 212 992 on older ones); a request above the cap holds
twice the cap and the library logs a warning at every connect. Read the cap
with `sysctl net.core.wmem_max` and raise it to hold more.

**The end of a recording is missing on a slow link**

**Symptom:** the server's recording of an RTSP push stops short of the last
seconds, and its log shows a connection reset. The client logged "the peer did
not acknowledge the last bytes within the undelivered timeout; connection
reset" with the server's address as `peer`, and the push's `undelivered_bytes`
(`undeliveredBytes()`) is above 0.

**Diagnosis:** the link or the server took longer than `undelivered_timeout`,
10 s by default, to take what the kernel still held when the push ended. On
Linux and Android the client then resets the connection. With the log line
"too many ended connections already wait for their peers to acknowledge the last bytes", 64
other ended connections of the process were waiting past their first second,
and this one was reset when its own first second had passed. The `peer` of the
other warnings names the servers that do not read. `undelivered_bytes` counts
what this machine's kernel had not seen acknowledged at the reset; the server
may have read some of it, so a recording can be complete although the count is
above 0. An ended connection also takes in what the server goes on sending
until it is reset.

**Fix:** give the end more time: `RtspClientBuilder::undelivered_timeout(Duration::from_secs(60))`
in Rust, `RtspClientConfig(url, undelivered_timeout_ms=60000)` in Python,
`RtspClientConfig.builder(url).undeliveredTimeoutMs(60_000)` on the JVM; 60 s
is the most. Or leave less in the kernel at the end with a smaller `sndbuf`:
what does not fit there waits in the push's own queue, which `close()` and
`finish()` write before the end. With "too many ended connections", lower
`undelivered_timeout` for the servers that do not read, so that their places
are free sooner.

**The session ends right after `pause()`**

**Symptom:** `pause()` returns `Ok` (the server answered `200`), and the
next send, or `resume()`, finds the session ended: the server closed the
connection without an RTSP message.

**Diagnosis:** a packet reached the server while the push was paused. Data
calls still queue and write their packets after `pause()`, and mediamtx
1.21.4 closes a publisher's connection on any interleaved frame (RTP or RTCP)
between PAUSE and the reply to the next RECORD. `pause()` itself writes the
queue, and a last sender report, before it sends PAUSE, so only sends made
after `pause()` returned can do this.

**Fix:** stop calling `send_*` before `pause()`, and start again after
`resume()` returns. mediamtx also takes the path offline at PAUSE, so its
readers must reconnect after the resume.

**`close()` returns `Protocol { code: 501, .. }` after a push that worked**

**Symptom:** every send succeeded, and `RtspPush::close()` returns
`RtspError::Protocol { code: 501, reason: "Not Implemented" }`
(`teardown()` raises `RtspError(PROTOCOL)` in Python, throws
`RtspException(PROTOCOL)` on the JVM).

**Diagnosis:** the server does not implement TEARDOWN. ffmpeg 6.1 in listen
mode (`-rtsp_flags listen`) answers every TEARDOWN `501` and keeps
recording until the connection closes, which `close()` does after the
TEARDOWN; then the listener writes its output. `close()` had written the
queued media before it sent the TEARDOWN. A `454` from `close()` is
different: it means the server had forgotten the session and queued media
was dropped.

**Fix:** treat a refused TEARDOWN from such a server as the end of the push.
`close()` without the report (Python's and the JVM's `close()`, a
`MuxSender::finish()`) does not surface it.

**ANNOUNCE is refused with `415 Unsupported Media Type`**

**Symptom:** `RtspPush::connect` (`RtspClient.push`) fails with
`RtspError::Protocol { code: 415, .. }` (`PROTOCOL` in the bindings) and
nothing is published.

**Diagnosis:** the server does not take a track the description announces.
This library's `RtspServer` takes one MPEG-TS track, one H.264 track, or H.264
with one KLV track; it answers `415` to an H.265 track and to a track whose
`rtpmap` clock rate is not 90000. mediamtx 1.21.4 takes
MPEG-TS, and H.264 or H.265 with or without KLV.

**Fix:** announce a shape the server takes. To carry H.265 (or audio) to
this library's server, mux it into MPEG-TS and push `PushDescription::Mp2t`
through a `MuxSender`.
