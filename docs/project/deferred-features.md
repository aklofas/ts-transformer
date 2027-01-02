# Deferred features

Things deliberately out of scope today with a clear path back if they
become load-bearing. Each entry records the reason it was deferred and
the trigger that would unblock it.

**Status vocabulary.** Every entry's `Status:` line starts with one of three
words. **Deferred** — not built; the entry records why and the concrete
event that reopens it (a partial ship stays `Deferred` and says what shipped
so far). **Won't-do** — decided against; the entry records the decision and
what would overturn it. **Shipped** — built; the entry moves to the
[Resolved (historical)](#resolved-historical) appendix at the end of this
file and keeps only its closing note. Legacy phrasings on older entries —
`Not implemented`, `Not exposed`, `Not done`, `Not run`, `Not supported`,
`Pass-through`, `Consumer-side dispatch`, `Refused`, `Partially …` — all
mean **Deferred**. An entry whose feature has shipped must never read
`Deferred`.

## HLS fMP4 / CMAF segments + emsg-v1 KLV (MISB ST 1910.1)

- **Status:** Not implemented. `tst-hls` emits MPEG-2 TS (`.ts`) segments
  only. Fragmented-MP4 / CMAF (`.m4s`) segmentation, and carrying KLV in
  CMAF `emsg` v1 boxes per MISB ST 1910.1 (scheme
  `urn:misb:KLV:bin:1910.1`), are not done.
- **Why deferred:** TS segments are the STANAG 4609 lingua franca and ride
  through the existing MPEG-TS muxer unchanged. CMAF/fMP4 is a distinct
  packaging path (init segment + moof/mdat framing) and the emsg-v1 KLV
  binding is a separate wire shape — real work with no current consumer
  driving it. TS-in-HLS covers the shipping use case, including KLV
  ride-along.
  This is unrelated to the MPEG-TS sync-metadata AU cell at
  `mpegts::au_cell` (H.222.0 §2.12.4.2) — different spec, different layer.
- **Trigger to revisit:** Low-latency / LL-HLS demand (CMAF is the natural
  carrier), or a consumer that needs Safari-native timed metadata (Safari
  surfaces `emsg` KLV where it does not surface TS private-data KLV). A
  future HLS pipeline that elects the emsg-box path instead of the
  MPEG-TS path counts.

## LL-HLS protocol (EXT-X-PART / blocking playlist reload / preload hints)

- **Status:** Not implemented. `tst-hls` writes standard RFC 8216 playlists
  (full-segment granularity). The LL-HLS additions — partial segments
  (`#EXT-X-PART`), blocking playlist reload (`_HLS_msn` / `_HLS_part`),
  preload hints (`#EXT-X-PRELOAD-HINT`), and rendition reports — are absent.
- **Why deferred:** LL-HLS meaningfully lowers glass-to-glass latency only
  with a CMAF/fMP4 packaging path (partial segments are typically CMAF
  chunks), so it couples to the fMP4 entry above. The internal
  renderer/dispatcher bones (segmenter, playlist renderer, HTTP dispatcher)
  are in place, so adding the LL-HLS machinery is bounded once the packaging
  path exists.
- **Trigger to revisit:** A consumer needs sub-two-second HLS latency, or
  the fMP4/CMAF path lands (LL-HLS rides with it).

## ID3v2-wrapped KLV (timed-metadata ID3 frames)

- **Status:** Not implemented. KLV rides HLS segments as an MPEG-TS
  elementary stream (`PrivateData` / stream_type 0x06 + KLVA, or
  `SynchronousMetadata` / 0x15). Wrapping KLV in ID3v2 `PRIV`/`GEOB` frames
  on a timed-metadata PID — the shape some web players expect via the
  ID3 event path — is not emitted.
- **Why deferred:** The native private-data KLV path already reaches
  hls.js (`enableEmsgKLVMetadata`; hls.js 1.7.0-rc.1 still drops the last
  KLV PES of every fragment, see the HLS guide) and STANAG toolchains; ID3-wrapping is
  an extra encoding with no current consumer. It is additive, not a
  replacement.
- **Trigger to revisit:** A target player exposes timed metadata only via
  ID3 frames (no raw private-data / emsg path).

## In-memory HLS `SegmentSink`

- **Status:** Not implemented. `tst-hls` writes segments and the playlist
  to a filesystem `output_dir`. There is no pluggable sink to receive
  segment bytes + playlist in memory (for an object store, an embedded
  no-filesystem target, or a custom uploader) instead of touching disk.
- **Why deferred:** The filesystem sink plus the built-in server (or a
  reverse-proxied `output_dir`) covers the shipping deployments. A
  `SegmentSink` trait is a clean extension point but carries no weight
  without a driving consumer.
- **Trigger to revisit:** An embedded / no-filesystem consumer, or one that
  wants to push segments straight to an object store / CDN origin without a
  disk round-trip.

## HLS `#EXT-X-DISCONTINUITY` for a raw `push_ts` relay

- **Status:** Deferred. Through `MuxPublisher` the playlist marks a
  restarted timeline and a forward gap. A raw `push_ts` relay of pre-muxed
  TS does not: the publisher reads no timestamps there, so a source that
  restarts inside the relayed stream leaves the playlist unmarked, although
  RFC 8216 §4.3.2.3 requires the tag. A Rust caller that knows of the break
  can call `Publisher::cut_segment_discontinuous`; the C, Python and Java
  publishers do not expose it.
- **Why deferred:** finding the break needs the publisher to read PCR or PTS
  out of arbitrary TS. A relay that needs the mark can demux and re-mux
  through `MuxPublisher` today.
- **Trigger to revisit:** a consumer relaying pre-muxed TS whose source
  restarts, or one whose player is seen to stall or skip after it.

## Raw TS observation on a receiver shell

- **Status:** Deferred. `DemuxReceiver` counts the aligned TS bytes it feeds
  its demuxer (`ts_bytes_demuxed`), but it offers no hook that hands those
  bytes to the caller, and no built-in recording or forwarding target.
- **Why deferred:** composing `Receiver` with `Demuxer::feed_aligned` already
  gives raw access, with the caller's own loop owning every consumer and
  every error. A callback on the shell ran user code on the library's
  pulling thread, which is the shape this design avoids.
- **Trigger:** a named consumer that the composition cannot serve. Two
  shapes are then acceptable. A `RawTs` event, only as a bounded post-sync
  batch the shell emits: never one event per transport read, because the
  syncer spans reads, and never switched on through `DemuxerConfig`. Or
  tees to built-in native targets only, never a host callback or
  `Publisher`, attached or detached only while no pull is parked, with
  receiver close cancelling the target first.

## Synchronous KLV `Metadata_AU_cell` numbering mode

- **Status:** Deferred decision. The muxer numbers each synchronous-metadata
  (`stream_type 0x15`) AU cell within its PES from 0, which is what
  ITU-T H.222.0 Table 2-156 describes (the count is scoped to one
  `metadata_AU_wrapper`) and what the most widely deployed open-source
  MPEG-TS ingest (mediamtx, via mediacommon) both reads and writes; its
  reader drops any PES whose first cell is not 0. There is no option to
  choose another numbering.
- **Why deferred:** field producers disagree with each other and with that
  reader. One real gimbal encoder in the maintainers' capture set counts
  continuously across PES (and marks every single-cell AU with
  `cell_fragment_indication` `'00'`); ffmpeg emits no AU cell at all for
  synchronous KLV. No reader is known that *requires* cross-PES continuity
  or a non-zero start, so a numbering knob today would reproduce one
  vendor's non-conformant shape for no consumer. tst-core's demuxer
  accepts every one of these shapes, so decoding is unaffected either way.
- **Trigger to revisit:** a consumer whose downstream reader demands
  cross-PES continuity or a particular start value. The knob would then be a
  per-KLV-stream option beside `carries_pts` on `add_klv` (the stream's wire
  shape is chosen there; `av1_carriage` is the precedent for a per-format
  choice where ecosystems disagree), with the per-PES-from-0 default kept.

## Other PMT entries / auxiliary services

- **Status:** SCTE-35 splice info, EMM/ECM (conditional access), and
  data carousels (DSM-CC) are not emitted as typed services. Arbitrary
  private-data PES streams (PMT entry with a caller-chosen
  `stream_type` + descriptors, pass-through payload) are now supported
  via `StreamSpec::Data` / `add_data`.
- **Why deferred:** No shipping consumer asks for any of them. Adding
  them speculatively risks the same wrong-abstraction trap as
  subtitles — each is its own descriptor + stream_type + PES shape.
- **Trigger to revisit:** A consumer asks for one specifically.
- **Scope when added:** Case-by-case; each carries its own
  descriptor + stream_type + PES framing.

## Explicit AC-3 audio descriptor fields (`bsid`, `bsmod`, channel layout, service type)

- **Status:** Deferred. The automatic descriptor declares ≤ 6 channels,
  bsid 8, bsmod 0.
- **Why deferred:** The PMT descriptor cache is built in `Muxer::new`,
  before any syncframe exists, and deriving the fields from the first
  frame would move the PMT.
- **Trigger to revisit:** A consumer with a bsid 6 or associated-service
  stream, and in any case before 1.0.

## Async / reactor exposure

- **Status:** Not implemented; the public API is sync blocking.
- **Why deferred:** Consumers fit ten or fewer SRT connections per
  process; thread-per-connection is straightforward and matches
  `std::net::TcpStream` semantics. A reactor-backed surface is
  significantly more design work than the current consumer base
  justifies.
- **Trigger to revisit:** A consumer needing fifty or more concurrent
  connections, or a binding (UniFFI, JNI) that explicitly wants async
  at the FFI surface.

## Bonding / connection groups (`SRTO_GROUP*`)

- **Status:** Not implemented.
- **Why deferred:** SRT 1.5 supports caller-side bonding for redundant
  uplinks; no shipping consumer uses it today. The bonding API surface
  is large, and a half-finished wrap is worse than no wrap at all.
- **Trigger to revisit:** A dual-radio uplink that wants redundancy at
  the SRT layer rather than at VPN / MPUDP.

## Key rotation (`SRTO_KMREFRESHRATE`, `SRTO_KMPREANNOUNCE`)

- **Status:** Not exposed. Rotation itself is on: with both options
  unset, libsrt generates a fresh stream key every 2^24 packets
  (`HAICRYPT_DEF_KM_REFRESH_RATE`) and pre-announces it to the peer. The
  passphrase derives only the key that wraps those stream keys. What is
  deferred is tuning the rotation interval and the pre-announce window;
  the URL parser recognizes `kmrefreshrate` / `kmpreannounce` and refuses
  them as not yet exposed.
- **Why deferred:** libsrt's default interval suits every shipping
  stream; no consumer has asked for a different one.
- **Trigger to revisit:** A compliance regime that mandates a specific
  rekey interval, or a peer that requires matching values.

## Protocol-version pinning (`SRTO_PEERVERSION`, `SRTO_MINVERSION`)

- **Status:** Not exposed.
- **Why deferred:** libsrt 1.5.7 negotiates with anything 1.3 or
  newer. No current consumer needs to refuse older peers.
- **Trigger to revisit:** Integration with a peer that has a known
  protocol bug below some version.

## Typed packet-filter / FEC builder

- **Status:** Not implemented; spec strings pass through verbatim via
  `PacketFilter::new("fec,cols:N,rows:M,arq:onreq")`.
- **Why deferred:** The raw-string surface is small, well-documented
  by libsrt, and unlikely to grow. A typed builder roughly doubles the
  surface area for marginal benefit over the string form.
- **Trigger to revisit:** libsrt adds a filter type that's hard to
  compose by string.

## Happy-Eyeballs (RFC 8305) connect racing

- **Status:** Not implemented. `SrtSocket::connect_with` dials the host's
  resolved addresses one at a time, sharing the `connect_timeout` budget.
- **Why deferred:** A raced loser can complete its handshake on a dual-stack
  listener and appear there as a brief duplicate caller with the same stream
  ID. Over radio links a handshake routinely outlasts a 250 ms stagger, so
  the duplicate would be common, not rare.
- **Trigger to revisit:** A design that prevents or hides the duplicate
  caller from the listener's side.

## Sub-5 s silent-peer detection beyond the managed SRT sender

- **Status:** Deferred. Shipped so far: a managed SRT sender detects a
  silent peer in its window plus a fraction of it (1.2 to 1.5 s at
  the 1 000 ms floor, both directions muted, measured on Linux
  loopback): the
  `x-silentpeertimeout` URL key (1 000 to 2 147 483 ms), or
  `ManagedTransport::with_silent_peer_timeout` in Rust (see the SRT guide's "Detecting a silent peer" for the measured figures
  and the limits). Not available: detection on the receive side (a managed
  receiver still waits for libsrt's own break, about 5.1 s, which
  `peeridletimeo` cannot shorten), and on transports other than SRT (no
  other transport reports a `Transport::peer_activity` reading, so an armed
  `ManagedTransport` over one never trips).
- **Why deferred:** The send side was the case asked for; a receiver can
  judge silence only against its own reads, which needs a rule of its own.
  The other transports have no counter of the peer's answers that this
  library reads today.
- **Trigger to revisit:** A consumer that needs a receiver to notice a
  silent sender in under 5 s, or a transport other than SRT under a
  managed sender that must fail over sooner than its own error comes.

## SRT listener decider and socket state in the C, Python and JVM bindings

- **Status:** Deferred. Rust has both: a listener's decider
  (`SrtListenerBuilder::decider`), which decides each caller in code at the
  handshake from its stream ID and address, and `SrtSocket::state()`
  (`SrtSocketState`). The C, Python and JVM listeners have no decider (C has
  no listen rules either: see
  [Mount rules and listen rules in the C ABI](#mount-rules-and-listen-rules-in-the-c-abi)),
  and their sockets no `state()`.
- **Why deferred:** The Rust shape ships first. A decider runs on libsrt's
  receive thread for the listener's port, which reads nothing while it runs;
  calling into another language there needs a design of its own, and the
  socket state goes with it.
- **Trigger to revisit:** Scheduled: the bindings follow in a later release (no release fixed).

## Peer-address decisions on RTSP requests

- **Status:** Deferred. Mount rules are keyed by mount path and direction; a
  decision that needs the client's address is made after the request is
  admitted.
- **Why deferred:** The rule table holds precomputed answers because no
  application code may run on the server thread, so it cannot call back into
  the application per request.
- **Trigger to revisit:** A consumer that needs a per-IP decision before a
  session is admitted.

## Publisher address on UDP and RIST receivers

- **Status:** Deferred in part. Shipped: a `udp://` or `rist://@` receiver
  reports the address of the sender of the datagram or block it delivered
  last (`peer_addr` in Rust, Python and C, `peerAddr()` on the JVM shells),
  and a `?source=<ip>` or `?source=first` URL key keeps it to one IP, with
  what it turned away counted in `source_rejected`. Not built: a release
  for the `first` lock, which holds until the receiver is closed; the
  shells' `peer_addr` / `peerAddr()` for SRT, TCP and RTP (empty there: SRT
  and TCP report their peer on the socket or the accepted connection, and
  what an `rtp://` URL's own `?source=` pin turns away is counted in
  `RtpStats::source_rejected`, not by the shells' getter); `first` on
  `rtp://`; a list or prefix of allowed addresses; verification of the
  address.
- **Why deferred:** the address these receivers report is the source
  address the datagrams carry, and they verify nothing about it. The other
  items wait for a caller that needs them.
- **Trigger to revisit:** an embedder that needs a `first` lock to move to
  a new publisher without reopening, an allow list, or the address through
  the shells for SRT, TCP or RTP.

## Nested `#!{…}` access-control form

- **Status:** Deferred. `AccessControl::parse` reads the flat `#!::` form
  and returns `AccessControlError::Unsupported` for the nested form.
- **Why deferred:** The nested grammar adds quoting and recursion for no
  caller we have seen.
- **Trigger to revisit:** A stream ID in that form from a real tool.

## Custom congestion controller selection

- **Status:** `Live` (default) and `File` only.
- **Why deferred:** libsrt's `Live` is the right answer for live
  video. Plugging custom controllers via libsrt's C-callback
  registration is awkward research-tier work.
- **Trigger to revisit:** A research collaboration produces a
  controller that empirically beats `Live` for our workload.

## ST 0102 universal-set form

- **Status:** Deferred, for ST 0102 and VMTI (ST 0903) alike. The Local Set
  form ships in `klv::st0102` and `klv::st0903` (decode + decode_strict +
  encode); the parallel Universal Set form (16-byte UL per item, separate
  from the LS encoding) is not implemented for either.
- **Why deferred:** LS form is the only form on MPEG-TS+KLV streams.
  The Universal Set is for archival / file-based use cases the library
  does not target.
- **Trigger to revisit:** A consumer ingesting archival / file-based
  ST 0102- or VMTI-bearing streams that use the Universal Set encoding.

### VMTI Universal Set form

- **Status:** Deferred — covered by "ST 0102 universal-set form" above.

## ST 0102 country-code validation

- **Status:** Deferred. `klv::st0102` decodes the country coding
  method (Tags 2 / 12) as a typed enum but the country codes
  themselves (Tags 3 / 6 / 13) pass through as `String` verbatim. No
  validation against ISO 3166 / GENC / FIPS 10-4 / STANAG 1059 /
  CAPCO tables.
- **Why deferred:** Tables are large (GENC alone has 250+ codes plus
  admin subdivisions plus version dates plus deprecations),
  version-dependent, and a moving target across spec revisions.
  Pass-through strings sidestep the maintenance burden.
- **Trigger to revisit:** A compliance pipeline that requires
  validating codes against authoritative tables, AND a clear answer
  for which spec revision's table to bake in.

## Typed nested VMTI Local Sets (`VMask`, `VObject`, `VFeature`, `VTracker`, `VChip`)

- **Status:** Pass-through. The five LSes inside each `VTargetPack` —
  `vmask`, `vtracker`, `vchip`, `vchip_series`, `vobject_series` — are
  `Option<Vec<u8>>` raw bytes today.
- **Why deferred:** The structural per-target slice (target ID,
  centroid, bbox, lat/lon, dimensions, color, intensity, detection
  status, algorithm ID, etc.) covers the load-bearing analyst use
  case. Each nested LS is its own per-tag table to write and maintain
  — without a consumer asking for typed access, the table is carrying
  weight without paying for itself.
- **Trigger to revisit:** A consumer asks for typed access to per-
  target classification (VObjectSeries), feature vectors (deferred —
  ST 0903.6 deprecated the VFeature LS at Tag 103), track state
  (VTracker), pixel masks (VMask), or image cutouts (VChip /
  VChipSeries).

## Typed VMTI Algorithm + Ontology Series

- **Status:** Pass-through. `VmtiLs.algorithm_series` and
  `VmtiLs.ontology_series` are `Option<Vec<u8>>` raw bytes today.
- **Why deferred:** Same reasoning as the nested-LS entry above —
  per-tag tables without a driving consumer ask. Algorithm describes
  detector/tracker provenance; Ontology describes class label
  hierarchy.
- **Trigger to revisit:** A consumer asks for typed algorithm
  provenance or class-label hierarchy.

## VMTI standalone-PID demuxer dispatch (`MetadataKind::VmtiLs`)

- **Status:** Consumer-side dispatch. Consumers carrying VMTI on its
  own KLV PID match `data.starts_with(&klv::st0903::VMTI_LS_UL)`
  themselves and call `klv::st0903::decode_standalone` (or
  `decode_standalone_strict`) on the packet, which reads the label and
  the BER outer length and verifies the checksum. The demuxer's
  `MetadataKind` enum has no VMTI-aware variant.
- **Why deferred:** Adding `MetadataKind::VmtiLs` to the demuxer event
  surface makes the demuxer typed-set-aware — and that's a slippery
  slope (do we then add `MetadataKind::SecurityLs`,
  `MetadataKind::Ais`, ...?). Today's pattern keeps the demuxer UL-
  agnostic and pushes dispatch to consumer code, which is where the
  typed-set decision naturally lives.
- **Trigger to revisit:** A consumer with VMTI on its own KLV PID
  asks for ergonomic dispatch, AND we're prepared to commit to a
  `MetadataKind::*` policy across all typed sets.

## Typed ST 0601 nested local sets (ST 1206 / ST 1002 / ST 1601 / ST 1602 / ST 1607 Segment + Amend)

- **Status:** Pass-through. The six remaining named-but-opaque nested
  Local Sets on `UasDatalinkLs` are raw bytes today (`Option<Vec<u8>>`,
  or a list for the multi-use ones):
  tag 95 (`sar_mi_local_set`, ST 1206 SAR Motion Imagery), tag 97
  (`range_image_local_set`, ST 1002 Range Image), tag 98
  (`geo_registration_local_set`, ST 1601 Geo-Registration), tag 99
  (`composite_imaging_local_set`, ST 1602 Composite Imaging), and
  tags 100–101 (`segment_local_sets` / `amend_local_sets`, a list of
  raw bytes per occurrence, ST 1607 Segment and Amend). Tag 73 (RVT /
  ST 0806) is no longer on this list — see the `klv::st0806` entry in
  the Resolved appendix.
- **Why deferred:** Same reasoning as the VMTI nested-LS entry above —
  the substrate supports typing each one, but every set is its own
  per-tag table to write and maintain, and no consumer has asked for
  typed access to any of the six.
- **Trigger to revisit:** A consumer asks for typed access to SAR
  motion imagery, range imagery, geo-registration, composite imaging,
  or segment/amend metadata.

## RVT standalone-PID demuxer dispatch (`MetadataKind::RvtLs`)

- **Status:** Consumer-side dispatch. Consumers carrying a standalone
  RVT LS on its own KLV PID (the ST 0806.4-01/-03 independent form)
  match `data.starts_with(&klv::st0806::RVT_LS_UL.0)` themselves and call
  `klv::st0806::decode_standalone` on the inner bytes. The demuxer's
  `MetadataKind` enum has no RVT-aware variant — same shape as the
  VMTI standalone-PID entry above.
- **Why deferred:** Same slippery-slope reasoning as the VMTI entry:
  adding `MetadataKind::RvtLs` commits the demuxer to a growing per-
  typed-set variant list. Today's pattern keeps the demuxer UL-agnostic
  and pushes dispatch to consumer code, which is where the typed-set
  decision naturally lives.
- **Trigger to revisit:** A consumer with standalone-RVT streams (own
  KLV PID, ST 0806.4-01/-03 form) asks for ergonomic dispatch, AND
  we're prepared to commit to a `MetadataKind::*` policy across all
  typed sets.

## KLV conformance cross-check vs. Python `klvdata`

- **Status:** Default test suite uses synthetic + MISB public fixtures
  as ground truth. No automated cross-decoder agreement check.
- **Why deferred:** Adding Python to CI is marginal value when MISB
  public test vectors are already authoritative ground truth.
- **Trigger to revisit:** a typed-KLV decode/encode disagreement with the
  spec surfaces through a field report or through the soak's rich-KLV
  verdicts (`klv_rich_decode_clean` / `klv_rich_census` /
  `klv_rich_security_nested`), or a release review asks for an
  independent-decoder cross-check.
- **Scope when added:** A `--features conformance` cargo feature plus
  a separate CI job that runs Python with `pip install klvdata`,
  parses each fixture with both decoders, and asserts typed-field
  agreement within tolerance.

## Streaming / chunked KLV decode

- **Status:** Buffer-in / buffer-out. The decoder consumes a complete
  KLV LS in one call.
- **Why deferred:** ST 0601 records are sub-1 KB typical and sub-10 KB
  worst case. A streaming decoder is implementation cost without a
  beneficiary.
- **Trigger to revisit:** Implausible — would require a consumer with
  records over 100 KB.

## `serde` integration for typed KLV records

- **Status:** Not implemented.
- **Why deferred:** Wire format and JSON aren't isomorphic — JSON
  would carry the typed shape but lose unknown-tag pass-through, which
  is the whole point of the ST 0107.5 future-proof skip rule.
- **Trigger to revisit:** A consumer wants typed records as JSON for
  external tooling, with an explicit decision on how unknown tags are
  represented.

## Codec parameter set parsing at the C ABI

- **Status:** Deferred. The Rust core ships `tst_core::codec::h264` and
  `tst_core::codec::h265` with typed parsers for SPS / PPS (H.264) and
  VPS / SPS / PPS (H.265). The C ABI exposure is deferred.
- **Why deferred:** the receiver C ABI is shipped; what is undecided is the
  C shape of a parsed parameter set (one flat `repr(C)` struct per codec vs.
  field getters over an opaque handle) and its growth policy across codec
  revisions. No C consumer has needed the fields yet.
- **Trigger to revisit:** a C or embedded consumer asks for typed SPS / PPS /
  VPS fields at the C boundary (resolution, profile/level, VUI timing for a
  decoder-config negotiation with no Rust layer in the process). The
  receiver C ABI carries raw Annex-B bytes, and
  `tst_annexb_to_length_prefixed` (ABI 0.21) covers the decoder hand-off
  case, so the parsers were left out of it on purpose.

## AV1 full Frame Header parsing

- **Status:** Deferred. `codec::av1::parse_frame_header_light` ships
  surfacing `frame_type` (KEY / INTER / INTRA_ONLY / SWITCH, or
  `Av1FrameHeaderLight::FRAME_TYPE_UNKNOWN` = 255 for a
  `show_existing_frame` header, whose shown frame's type lives in
  reference state the parser does not keep), `show_frame`, and
  `show_existing_frame`. Full Frame Header parsing
  (reference frame management, segmentation, loop filter, film grain,
  per-frame display size) is not in scope.
- **Why deferred:** Crosses into "you want a decoder." The light
  scope covers keyframe detection — the load-bearing use case for
  metadata extraction: keyframe gating reads `frame_type == KEY &&
  show_frame` (a key frame random access point, AV1 §7.6.2); a delayed
  random access point (a key frame with `show_frame = 0`) and the
  `show_existing_frame` header that later shows it (`frame_type` 255) are
  not recognised.
- **Trigger to revisit:** A consumer shipping per-frame display-time,
  per-frame aspect-ratio, or `film_grain_params` consumption.

## AV1 still-picture / AVIF detection helper

- **Status:** Deferred. `Av1SequenceHeader::still_picture` and
  `reduced_still_picture_header` are parsed and surfaced, but no
  consumer-facing helper for "is this an AVIF?" exists yet.
- **Why deferred:** AVIF-in-MPEG-TS isn't a common consumer pattern;
  no consumer ask. Callers that need it can read the two raw flags off
  the parsed Sequence Header today.
- **Trigger to revisit:** A consumer shipping AVIF over SRT.

## AV1 multi-operating-point streams

- **Status:** Deferred. Operating points beyond OP 0 are walked past
  in the Sequence Header parser but not surfaced — `Av1SequenceHeader::level`
  and `tier` reflect OP 0 only.
- **Why deferred:** Single-OP is the common live-streaming pattern.
  Multi-OP (used for scalable encodes) is rare in real-world captures
  and absent from the local corpus.
- **Trigger to revisit:** A real-world capture with multi-OP AV1
  streams, or a consumer shipping scalable AV1.

## `AV1_video_descriptor` (typed PMT descriptor)

- **Status:** Deferred. The muxer auto-emits the AV01 `registration_descriptor`
  (AV1-in-MPEG-2-TS binding §2.1) but not the optional typed
  `AV1_video_descriptor` from binding §2.2.
- **Why deferred:** The registration descriptor alone is sufficient for
  receiver classification — the demuxer routes off `format_identifier =
  "AV01"` today. The typed descriptor adds metadata (profile, level,
  tier, bit depth) that consumers can recover by parsing the Sequence
  Header OBU directly via `codec::av1::parse_sequence_header`.
- **Trigger to revisit:** A consumer that strictly requires the typed
  descriptor for transport-level metadata extraction without parsing
  the elementary stream.

## H.266 APS (Adaptation Parameter Set) parsing

- **Status:** Deferred. APS NALs (type 17 PREFIX_APS_NUT, type 18
  SUFFIX_APS_NUT) pass through as untyped `NalUnit::H266 { nal_type, .. }`
  with raw RBSP payload. VPS / SPS / PPS are typed via `codec::h266`.
- **Why deferred:** APS carries ALF (Adaptive Loop Filter), LMCS
  (Luma Mapping with Chroma Scaling), and scaling-list data — all of
  it useful only for full decode, not stream-level metadata extraction.
- **Trigger to revisit:** A consumer needing typed APS access for
  decoder pipeline introspection.

## H.266 Picture Header (PH_NUT, type 19) parsing

- **Status:** Deferred. Picture Header NALs pass through as untyped
  `NalUnit::H266 { nal_type: 19, .. }` with raw RBSP payload.
- **Why deferred:** Picture Header carries per-picture flags relevant
  to the decoder pipeline (picture_output_flag, GDR fields, partitioning
  overrides) — not load-bearing for stream-level metadata.
- **Trigger to revisit:** A consumer needing per-picture state
  extraction.

## H.266 multi-layer streams (`nuh_layer_id != 0`)

- **Status:** Deferred. The `nuh_layer_id` field is parsed off every
  NAL header but parameter sets aren't tracked per-layer — `parse_parameter_sets`
  fills a single (vps_id → vps, sps_id → sps, pps_id → pps) map across
  all layers.
- **Why deferred:** Multi-layer H.266 (the VVC scalability extension)
  isn't shipped by common encoders today and isn't in the local corpus.
- **Trigger to revisit:** A consumer using H.266 with scalability
  layers (spatial, quality, or multi-view).

## H.266 `stream_type 0x32` (VVC temporal video subsets)

- **Status:** Deferred. Only `stream_type 0x33` (VVC main video stream)
  is recognized as `VideoCodec::H266` by the demuxer.
- **Why deferred:** `stream_type 0x32` is for temporal subsetting in
  scalable VVC video — a rare use case absent from the corpus.
- **Trigger to revisit:** A consumer using temporal subsetting, or a
  capture surfacing 0x32 in the corpus. Workaround today:
  `DemuxerConfig::treat_as` lets callers manually classify the PID.

## AV1 on `0x80` user-private `stream_type`

- **Status:** Deferred. Only the binding-conformant AV1 carriage —
  `stream_type = 0x06` plus AV01 `registration_descriptor` — is
  auto-classified as `VideoCodec::Av1`. Non-conformant captures using
  `stream_type = 0x80` (user-private) require manual classification
  via `DemuxerConfig::treat_as`.
- **Why deferred:** 0x80 is reserved by H.222.0 for user-private use;
  some early AV1 captures used it before the binding settled.
  `DemuxerConfig::treat_as` covers the corner case without baking a
  non-conformant default into the auto-classifier.
- **Trigger to revisit:** A real-world capture stream with `stream_type
  0x80` plus AV01 registration that needs auto-classification (rather
  than a `treat_as` hint).

## SEI parsing for video codecs

- **Status:** Deferred. SEI NALs surface as `NalUnit::H264 { nal_type: 6, .. }`
  / `NalUnit::H265 { nal_type: 39 or 40, .. }` with raw RBSP payload — the same
  pass-through treatment as non-parameter-set NALs today.
- **Why deferred:** SEI parsing would expose HDR mastering display info (SEI 137),
  content light level (SEI 144), picture timing, and recovery-point info. Each
  SEI message type is its own sub-parser. No consumer has asked for any
  specific SEI type yet.
- **Trigger to revisit:** A consumer asks for a specific SEI type — most likely
  HDR mastering display (SEI 137) or content light level (SEI 144) for an HDR
  delivery pipeline.
- **Scope when added:** Case-by-case; each SEI type is a separate parser
  function in the same `codec::h264` / `codec::h265` module namespace.

## Audio frame parsers — AAC LATM and AC-3

- **Status:** Partially shipped. The MP2 (Layer I/II/III) and AAC ADTS
  frame iterators ship (`codec::mpegaudio::frames`, `codec::aac::frames`).
  An **AC-3 (ATSC A/52) syncframe parser ships** as `codec::ac3`
  (`parse_syncframe` / `Ac3SyncInfo`) — used by the muxer to derive the
  `AC-3_audio_stream_descriptor` and by the demuxer to enforce single-
  syncframe alignment. A **LOAS/LATM sync validator ships** as
  `codec::aac::latm` (`validate_latm_sync`). Still deferred: full AAC
  LATM `audioMuxElement` decode (ISO/IEC 14496-3 §1.7), a full AC-3
  block-level frame iterator, and the per-frame counters that come with
  them — LATM/AC-3 PIDs report `Some(StreamCodecStats::Unknown)` through
  the codec-stats fallback rather than `StreamCodecStats::Audio { frames }`.
- **Why deferred (remaining decode):** Neither codec appears in the
  local capture corpus (zero LATM events, zero AC-3 events across 250
  files / 33 GB when the audio parsers shipped). Synthetic-only fixtures would be the
  validation path; we defer the deeper decode until a consumer or
  capture surfaces them so the work is driven by real-world bytes.
- **Trigger to revisit:** A consumer ships a stream needing full LATM
  `audioMuxElement` decode, AC-3 block-level typed frame access, or
  per-frame counters / frame-aligned dispatch on LATM/AC-3 audio, or a
  corpus capture surfaces either need.
- **Scope when added:** the deeper decode extends the existing
  `codec::aac::latm` / `codec::ac3` modules, following the same
  iterator-of-`Result<Frame, CodecParseError>` shape as the existing
  ADTS / MPEG-audio slices, and wires the new iterators into the
  demuxer's per-PID audio counter path the way MP2 and AAC-ADTS are; the
  `StreamCodecStats::Audio { frames }` variant absorbs the counts without
  an ABI change.

### Audio frame iterators for LATM + AC-3

- **Status:** Deferred — covered by "Audio frame parsers — AAC LATM and AC-3" above.

## Non-ATSC AC-3 variants (E-AC-3, DVB-shaped AC-3)

- **Status:** Deferred. `mpegts::mux` emits and `mpegts::demux` recognizes
  ATSC-shaped AC-3 only — `stream_type 0x81`, with `format_identifier =
  "AC-3"` in a registration descriptor (the shape ffmpeg's mpegts muxer
  emits by default). E-AC-3 (`stream_type 0x87`) and DVB-shaped AC-3
  (`stream_type 0x06` + `AC3_descriptor` tag `0x6A` per ETSI TS 101 154
  §5.6) are not classified as `AudioCodec::Ac3` automatically.
- **Why deferred:** Neither variant appears in the local corpus. Adding
  them means either (a) parsing registration descriptors on every
  `stream_type 0x06` PID to disambiguate "AC-3" from "KLVA" / "HDMV" /
  etc. (a structural complication that isn't justified without a corpus
  signal), or (b) adding a new `AudioCodec::EAc3` variant plus the
  corresponding stream_type byte / muxer / demuxer plumbing. A
  `MuxerConfig::ac3_mode: Ac3Mode { Atsc, Dvb }` switch is the
  alternative shape on the mux side; both expand the public API without
  a use case.
- **Workaround:** `DemuxerConfig::treat_as` lets callers map an
  `Unknown(0x87)` PID or a `0x06` PID with the AC-3 registration
  descriptor to `AudioCodec::Ac3`. The library hands back raw PES
  bytes; the caller's decoder handles whatever framing is actually
  present.
- **Trigger to revisit:** A capture surfaces in the corpus or a consumer
  ships either variant.

## Typed audio descriptor helpers in `mpegts::descriptors`

- **Status:** Deferred. Per-stream PMT descriptors are caller-supplied via
  `MuxerConfigBuilder::stream_descriptors_for_audio` (parallel to `_for_video` /
  `_for_klv`). Two auto-emit helpers ship: `add_audio_with_language(pid, codec, lang)` emits an `iso_639_language_descriptor`
  (tag 0x0A); `AudioCodec::Ac3` streams auto-emit a `registration_descriptor`
  with `format_identifier="AC-3"`. Codec-specific helpers (`ac3_audio()` —
  descriptor tag 0x6A in DVB / 0x81 in ATSC; `aac_audio()` — tag 0x7C;
  `mpeg2_audio()`) are not added.
- **Why deferred:** No consumer has asked for typed audio descriptors,
  and the corpus shape is bare PMT entries (no audio descriptors at all
  on AAC / MP2 streams across the local capture set). Callers who need a
  codec-specific audio descriptor today assemble one via
  `user_private_with_tag(tag, payload)` from the existing helper menu and
  attach via `stream_descriptors_for_audio`.
- **Trigger to revisit:** A consumer needs a specific typed audio
  descriptor. (The audio frame parsers — `codec::mpegaudio`, `codec::aac`,
  `codec::ac3` — have shipped without pulling the descriptor helpers in.)

## Heuristic payload-kind detection (`codec::detect`)

- **Status:** Deferred. The demuxer maps `Unknown { stream_type, raw }` for
  PIDs it can't classify from the PMT (unregistered stream_types, missing
  descriptors). No heuristic inspection is applied.
- **Why deferred:** Heuristics (looks-like-ADTS, looks-like-UL+BER,
  looks-like-Annex-B H.264, etc.) are useful for the local-capture
  exploration use case — feeding in an unfamiliar capture and learning what's
  in it — but they add complexity and false-positive risk. A dedicated
  inspection tool is the right home.
- **Trigger to revisit:** A consumer asks for content-type detection on
  `Unknown` PIDs, or a corpus analysis workflow needs stream-kind heuristics
  without PMT descriptors.

## `pipeline::ext::pairing` C ABI exposure

- **Status:** Deferred at the C ABI only. Python (`tstrans.pipeline.Pairer`)
  and JVM (`org.tstrans.pipeline.Pairer`) ship the pairing utility;
  `tstrans.h` has no `tst_pairer_*` family (0 matches).
- **Why deferred:** it is a new C handle family and no C consumer has
  asked for it. The Rust API was designed with FFI in mind: flat
  projection structs (`VideoSample`, `KlvSample`), a tagged-enum
  output (`PairerOutput`) that maps to C discriminator + union, and
  no lifetimes.
- **Trigger to revisit:** decided for 0.7.0 (see the `# capability:` lines in
  `tests/coverage/surface-manifest.toml`): stays deferred because it is a new
  handle family (~7 entry points, a tagged output discriminator + union,
  two projection structs), not a < 1-day addition. Reopens when (a) the
  tst-uniffi design decides `Pairer` is in the mobile surface — then the C
  family lands with it — or (b) a C consumer asks for KLV↔video alignment
  without a Rust layer.
- **Scope when added:** ~7 C entry points + 1 handle type + tagged
  output discriminator. Sketch parallel to the existing
  `tst_demux_receiver_t` shape.

## URL parameter coverage (Group 3 — recognized but unsupported)

- **Status:** Parser recognizes the libsrt URL key by name and rejects
  with `SrtUrlError::UnsupportedKey` carrying its `SRTO_*` name — no silent
  failure; the operator gets a clear "this option exists but isn't yet
  exposed" message. Of the roughly 14 Group 3 keys ffmpeg honors, only
  Category A (5 cheap aliases mapping to existing setters) shipped.
  Category B is `rcvbuf` / `sndbuf` / `messageapi` / `nakreport` /
  `minversion`; Category C is `enforcedencryption` / `kmrefreshrate` /
  `kmpreannounce` / `iptos` / `ipttl` / `snddropdelay` / `transtype` /
  `tsbpdmode`.
- **The list:** `bindtodevice` (`SRTO_BINDTODEVICE`),
  `cryptomode` (`SRTO_CRYPTOMODE`), `drifttracer`
  (`SRTO_DRIFTTRACER`), `enforcedencryption` (`SRTO_ENFORCEDENCRYPTION`),
  `groupconnect` (`SRTO_GROUPCONNECT`), `groupminstabletimeo`
  (`SRTO_GROUPMINSTABLETIMEO`), `iptos` (`SRTO_IPTOS`), `ipttl`
  (`SRTO_IPTTL`), `ipv6only` (`SRTO_IPV6ONLY`), `kmpreannounce`
  (`SRTO_KMPREANNOUNCE`), `kmrefreshrate` (`SRTO_KMREFRESHRATE`),
  `maxrexmitbw` (`SRTO_MAXREXMITBW`), `messageapi` (`SRTO_MESSAGEAPI`),
  `mininputbw` (`SRTO_MININPUTBW`), `minversion` (`SRTO_MINVERSION`),
  `nakreport` (`SRTO_NAKREPORT`), `retransmitalgo`
  (`SRTO_RETRANSMITALGO`), `snddropdelay` (`SRTO_SNDDROPDELAY`), `transtype`
  (`SRTO_TRANSTYPE`), `tsbpdmode` (`SRTO_TSBPDMODE`).
- **Why deferred:** Each key needs a new `SrtSocketBuilder` setter on
  `tst-srt` (the Category C keys `enforcedencryption` / `kmrefreshrate` /
  `kmpreannounce` / `iptos` / `ipttl` / `snddropdelay` / `transtype` /
  `tsbpdmode` also a new `SrtSocketConfig` field) plus its typed wrapper /
  validation and URL parser arm. None has a current consumer ask, and
  landing them together would duplicate work each key's own trigger does
  anyway, so they are unblocked one by one.
- **`rcvbuf` / `sndbuf` (units, not setters):** rejected to avoid a
  foot-gun: libsrt's `SRTO_RCVBUF` / `SRTO_SNDBUF` are byte counts, and
  earlier builder setters were misleadingly named `recv_buf_packets` /
  `send_buf_packets`. The setters are now `recv_buf_bytes` /
  `send_buf_bytes`, so wiring the URL keys is only the parser arms
  (move them from `GROUP3_REJECTED` to the mapped set in `url.rs`).
  Distinct from `udprcvbuf` / `udpsndbuf` (kernel UDP socket buffers via
  `SRTO_UDP_RCVBUF` / `SRTO_UDP_SNDBUF`), which **are** URL keys (and
  the `recv_buffer_size` / `send_buffer_size` ffmpeg aliases).
- **Trigger to revisit:** A consumer asks for a specific key (for
  `rcvbuf` / `sndbuf`: URL-driven buffer sizing). Adding one is
  mechanical: add the builder setter + URL parser arm, then remove the
  key from this list and the parser's `GROUP3_REJECTED` table.

### URL parameter coverage — `rcvbuf` / `sndbuf` (units mismatch)

- **Status:** Deferred — covered by "URL parameter coverage (Group 3 — recognized but unsupported)" above.

### URL parameter coverage — bigger Group 3 keys (Category B/C)

- **Status:** Deferred — covered by "URL parameter coverage (Group 3 — recognized but unsupported)" above.

## URL-vs-builder conflict warning channel

- **Status:** Today the URL parser silently overrides builder values
  on conflict (per the documented "URL wins" rule). There's no
  channel to surface "FYI, your builder said X but the URL changed
  it to Y."
- **Why deferred:** No warning channel exists in the C ABI today —
  `tst_get_last_error_str()` is for failures, not warnings. Adding a
  warning surface is its own design (separate buffer? log callback?
  per-thread storage like the error?). Out of scope for the URL
  parser ship.
- **Trigger to revisit:** A consumer reports a debugging session
  where they spent more than a few minutes wondering why their
  builder values didn't take effect; OR an unrelated request for a
  warning surface lands first.

## URL parser: additional test coverage

- **Status:** Deferred: three test categories.
  1. Property-based roundtrip via `proptest` (random valid URLs
     roundtrip cleanly through parse and apply); `tst-srt` already
     carries the `proptest` dev-dependency, but no URL property test
     uses it.
  2. Concurrent-open smoke (50–100 threads, no shared parser state).
  3. Atomicity-under-load 1000-iteration smoke (the clone-then-mutate
     atomicity invariant defended against future regression).
- **Why deferred:** The shipped parser has a panic-freedom fuzz target
  and a one-shot atomicity test, and its structural invariants (no
  shared mutable state, clone-then-mutate) make 2–3 redundant for now.
- **Trigger to revisit:** the first consumer-reported URL parser bug
  becomes a property test; concurrent-open returns when Group 3 setters
  land (more parser surface, more room for shared state); the atomicity
  smoke returns if the clone-then-mutate invariant is touched (e.g. the
  clone optimized away).

## Errno-based error classification (`SrtErrno` minor codes)

- **Status:** Several `From<RawError> for *Error` impls match libsrt
  error message strings (`raw.message.contains("refused")`,
  `contains("in use")`, `contains("permission")`, `contains("closed")`,
  etc.) instead of the libsrt errno (`SRT_ENOSERVER`, `SRT_ECONNREJ`,
  `SRT_ELARGEMSG`, `SRT_EMSGSIZE`, etc.). The current `SrtErrno` enum
  collapses to major categories only.
- **Why deferred:** String-matching works against libsrt 1.5.7 today;
  the refactor waits until either a libsrt upgrade breaks a string match
  or a user reports a misclassified error. Either trigger is
  well-defined and should reach the maintainer.
- **Trigger to revisit:** libsrt minor-version upgrade (1.5.x → 1.6.x)
  with classification regressions, OR a user-reported wrong-variant.

## `KeyLength` → `Option<KeyLength>` ergonomics

- **Status:** Resolved. `SrtSocketConfig::key_length` is
  `Option<KeyLength>`, and `SRTO_PBKEYLEN` is written only when it is
  `Some`, on callers and listeners alike. Like ffmpeg, which sets
  `SRTO_PBKEYLEN` only when the user passes `?pbkeylen=`, an unset
  length stays 0 so libsrt adopts the peer's value.
- **Why it was deferred:** Low interop impact. A key-length conflict does
  not fail the handshake: libsrt keeps the `SRTO_SENDER` side's length and
  logs a warning.
- **Trigger to revisit:** Fired by a deployment that must get the peer's
  AES-256 without setting `key_length` on our side. The fix applies
  `SRTO_PBKEYLEN` only when `key_length` is `Some`; a passphrase-only
  sender now adopts a peer's AES-256.

## `srt_cleanup()` shutdown hatch

- **Status:** Deferred — the process-exit half shipped in 0.4.0:
  `crates/tst-srt/src/init.rs` registers `srt_cleanup` via `atexit`
  immediately after `srt_startup` (libsrt ≥ 1.5.6 makes exit-without-
  cleanup a deterministic post-main SIGSEGV; the registration is
  load-bearing and panics if it fails — do not remove it). What remains
  deferred is an explicit, caller-invocable cleanup for hosts that
  `dlclose` the library before process exit (plugin hot-reload), where
  `atexit` runs too late.
- **Why deferred:** for every process-lifetime host the `atexit` hook is
  the correct answer; an on-demand hatch needs a "no sockets alive"
  precondition the library cannot verify on the caller's behalf.
- **Trigger to revisit:** A consumer reports problems with libsrt
  init persisting beyond their module's lifetime (e.g. host plugin
  framework with hot-reload),
  (LeakSanitizer is no longer a reason: the asan jobs run leak detection
  against the atexit-cleaned process today).

## Reconnect counters on `ManagedTransport` stats

- **Status:** Partially resolved (0.6.0). Send-side reconnect/gap
  telemetry (`reconnect_attempts`, `reconnect_successes`, `gap_len`,
  `gap_messages_dropped`, `gap_bytes_dropped`, `reconnecting`) now ships
  via `ManagedTransport::stats_handle() -> ManagedStatsHandle` and
  `ManagedTransportStats` — a dedicated accessor, not a field grafted
  onto `SenderStats`, per the design this entry originally called for.
  Receive side: the managed receivers' attempt / success / `reconnecting`
  observers reach the C ABI (`tst_managed_demux_receiver_get_reconnect_stats`,
  ABI 0.21; the gap fields are always 0 — the receive side has no gap
  buffer) through `tst_pipeline::binding::ManagedHandles`. Still deferred:
  a typed stats accessor on `ManagedRecvTransport` itself (it exposes only
  `reconnects_count()`, a bare rebuild tally) and any receive-side
  reconnect stats in Python or the JVM.
- **Why deferred (recv side):** No consumer has asked for receive-side
  reconnect telemetry beyond the existing rebuild counter; the send-side
  pass landed first because it was the one an integrator field report
  and the background-reconnect work both needed.
- **Trigger to revisit:** A consumer running a managed-reconnect
  receive pipeline asks for visibility into how often the link is
  flapping (e.g. for alarm thresholds / backoff tuning) beyond the
  existing rebuild count.

## Typed WebVTT cue substrate (`mpegts::webvtt::format_pes_payload` + `WebVttCue`)

- **Status:** Deferred. WebVTT-in-TS carriage ships (since 0.1.0);
  `Muxer::push_subtitle` accepts pure pass-through
  bytes (caller hand-builds the cue PES payload). A typed substrate
  with `WebVttCue { identifier, start, end, settings, payload }` and
  `format_pes_payload(&WebVttCue) -> Vec<u8>` (write side) +
  `parse_pes_payload(bytes) -> Vec<WebVttCue>` (read side) is not
  shipped.
- **Why deferred:** Mirrors how `klv::st0601` typed builder layered
  on top of the `klv` byte substrate — typed layer is a separate
  piece of work. Downstream consumers (e.g. HLS POI
  injection) can build cue bytes ad-hoc until the typed layer ships.
- **Trigger to revisit:** A consumer asks for typed cue
  parameters / serialization or the second WebVTT consumer
  reimplements the same byte-builder logic.

## Typed DVB-sub data segment / DVB-teletext data unit / CEA-708 cc_data parsers

- **Status:** Deferred. The subtitle support is the carriage layer only — payload
  bytes pass through verbatim. Typed parsers (`subtitle_data_segment`
  per ETSI EN 300 743; `teletext_data_unit` per ETSI EN 300 706;
  `cc_data_pkt` per CEA-708-D) do not exist. (Note: SMPTE ST 334-2
  §5.4 supplies the `cc_data_pkt` *container* byte layout
  [`marker(5)='11111' | cc_valid(1) | cc_type(2) | cc_data_1(8) |
  cc_data_2(8)`] plus the per-frame-rate `cc_count` table, so the
  carriage/container layer is now spec-anchored; only the CEA-708
  caption-text coding model itself remains behind the paywalled
  CEA-708-D/-E.)
- **Why deferred:** No driving consumer for typed access today; the
  typed layer is a separate piece of work per codec.
- **Trigger to revisit:** A consumer asks for typed access to
  specific fields (page composition pixel-data, teletext line
  Hamming-decoded text, CEA-708 caption text channel). Resolving
  this entry will also wire `NonConformantIssue::SubtitleDescriptorMalformed`
  (currently a reserved variant — the classification cascade is
  tag-presence-based via `find_descriptor_tag`, so malformed
  descriptor bodies pass through today).

## WebVTT-in-TS interop

- **Status:** Deferred, for WebVTT-in-TS and CEA-708 alike, and for real
  broadcast fixtures. Both carriages ship and round-trip through the
  library's own mux + demux — WebVTT (registration_descriptor `"VTTC"` +
  single-cue PES, subtitle PID excluded from PCR fallback) and CEA-708
  caption data as a standalone elementary stream
  (registration_descriptor `"GA94"` + private-data PES) — but interop with
  external tools (ffmpeg, hls.js, mediamtx, ATSC decoders, MPEG-2 video
  user_data bridges) has not been empirically verified, and the subtitle
  tests use synthetic-only fixtures (~200 KB from
  `gen-subtitle-fixtures`), no real broadcast captures.
- **Why deferred:** Neither marker is normative for this use. `"VTTC"` is
  in no published spec (RFC 8216, draft-pantos-hls-rfc8216bis, Apple HLS
  authoring docs); it is our own internal marker. ATSC A/53 Part 4 §6.2.3
  defines `"GA94"` as the `user_data_identifier` for caption data
  **embedded in MPEG-2 video user_data**, not as a stream-level marker,
  so standalone PES carriage is best-effort. Empirical interop needs a
  fixture corpus per tool and matrix cells; real broadcast captures add
  legal / licensing overhead, and synthetic fixtures plus the ffprobe
  cross-check were enough to ship.
- **Standards-aligned CEA-708 form not implemented (SMPTE ST 334-2 CDP):**
  SMPTE ST 334-2
  (Caption Distribution Packet) + EG 43 §6.7 define the *standards-aligned*
  unit for standalone caption-on-a-PID carriage: a **CDP** (`0x9669`
  header + `ccdata_section` + footer/checksum), NOT the bare
  `cc_data_pkt` stream this library currently emits. The library carries
  raw cc_data verbatim (passthrough), so it neither emits nor parses a
  CDP. Adopting the CDP — wrap caller cc_data in a CDP on mux; strip /
  validate on demux — would be the conformant upgrade; ST 334-2 §5.2-5.6
  gives the full byte layout. Do NOT silently change the wire format: if implemented, the CDP
  form should be a distinct carriage variant, not a mutation of the
  existing raw-cc_data `Cea708Standalone`.
- **Trigger to revisit:** a WebVTT or CEA-708 profile joins
  `crates/tst-interop`'s synthetic profile set with `scripts/interop/
  run-matrix.sh` cells (ffmpeg `-c:s webvtt` extraction, hls.js /
  mediamtx playback; `ccextractor` / ffmpeg closed-caption decode) — the
  matrix has 12 profiles and 168 cells, none carrying a subtitle or
  caption stream; a consumer emits WebVTT-in-TS to a third-party player;
  an ATSC-ecosystem consumer asks (also the trigger for the ST 334-2 CDP
  variant); or a consumer reports a real-world bug the synthetic suite
  missed (the trigger for acquiring broadcast captures).

### CEA-708 interop

- **Status:** Deferred — covered by "WebVTT-in-TS interop" above.

### Real-world public-broadcast subtitle fixture acquisition

- **Status:** Deferred — covered by "WebVTT-in-TS interop" above.

## RP 225 registered private information in KLV (in-KLV-stream vendor metadata)

- **Status:** Deferred / future opportunity (not a bug). The library carries vendor/application
  private data **only** as a separate MPEG-TS private-data elementary
  stream (`StreamSpec::Data` / `push_data`, a transport-layer concept).
  It does NOT implement SMPTE RP 225 — the **KLV-layer** mechanism for
  carrying registered private information *inside* a KLV stream via a
  Universal Label whose registry category designator = `0x05`
  ("registered private information") + a SMPTE-RA-registered
  `format_identifier` mapped into UL bytes 9-16.
- **Why deferred:** No driving consumer. The two "private" concepts are
  distinct layers (transport private-data PID vs. KLV registered-private
  UL); the shipped private-data support correctly makes no RP 225 claim. The
  generic KLV substrate (`UniversalLabel::new`,
  `klv::length::{write_ber, write_ber_oid}`) is already sufficient to
  build RP 225 records.
- **Trigger to revisit:** A consumer asks to carry self-identifying
  vendor-private metadata records *inside* the existing KLV elementary
  stream (alongside ST 0601) rather than on a side-channel private-data
  PID. Then add a thin `klv::rp225` UL-builder per RP 225 §3/§4 Tables
  1-3 (structure designator 1 for ASCII-only format_identifiers, 2 =
  BER-OID per §4) over that substrate.

## ARIB STD-B24 / ARIB STD-B37 subtitling

- **Status:** Deferred. Japanese broadcast subtitling carriage is
  not classified by the cascade. ARIB-shaped PIDs surface as
  `Unknown` today.
- **Why deferred:** No consumer ships ARIB content. The PMT shape
  diverges enough from ETSI / Apple forms that adding it is its
  own design.
- **Trigger to revisit:** A Japanese broadcast consumer.

## WebVTT out-of-band for HLS (separate `*.vtt` segment files)

- **Status:** Not in scope. The HLS spec lets subtitles ride
  out-of-band as separate `*.vtt` segment files referenced from a
  `#EXT-X-MEDIA:TYPE=SUBTITLES` entry in the playlist — no MPEG-TS
  involvement.
- **Why deferred:** Not a `ts-transformer` concern. Out-of-band WebVTT
  delivery is an HLS-packager / orchestrator concern outside this
  library.
- **Trigger to revisit:** Never (different layer).

## Caller override of `random_access_indicator` / `decoder_config_flag` on mux

- **Status:** Deferred.
- **Why deferred:** `Muxer::push_klv_to` hard-codes
  `random_access_indicator=true` (every push is an entry point —
  correct for self-contained ST 0601 LS records) and
  `decoder_config_flag=false` (we do not carry decoder
  configuration). For stateful KLV sets — ST 1206 SAR with delta
  encoding, ST 0902 motion imagery with reference-frame-relative
  VMTI — "entry point" semantics differ; only some pushes would be
  RAI=1. The current ST 0601 typed surface is correctly served by
  the hard-coded defaults.
- **Trigger to revisit:** A typed surface for a stateful set
  lands, OR a consumer emits non-ST-0601 sync KLV that needs
  different semantics. Likely landing shape:
  `Muxer::push_klv_to_with_config(handle, klv, pts,
  SyncKlvConfig { random_access_indicator,
  decoder_config_flag })` — following the workspace
  `_with_config` constructor convention (see `docs/reference/conventions.md`).

## Auto-prepend of access-unit delimiter (AUD) on H.264 / H.265 / H.266

- **Status:** Deferred. Caller is responsible for prepending the
  codec-specific AUD NAL when required. `Muxer::push_video_to`
  passes the caller's NAL stream through verbatim (post-Annex-B
  framing validation).
- **Why deferred:** ffmpeg's `mpegtsenc.c:1907-2069` auto-inserts
  AUD on H.264/H.265 if missing, but the AUD NAL type and content
  differ across codecs (H.264 type 9, H.265 type 35, H.266 type
  20) and the encoder side already emits AUD on most modern
  toolchains (x264 with `--aud`, x265 with `--aud`, libavcodec
  with `flags +aud`). Adding auto-insert means a bit-stream-aware
  filter on every video push and a codec-dispatch table — non-
  trivial without a consumer-driven need.
- **Trigger to revisit:** A consumer reports decoder breakage on
  AUD-required hardware decoder (some HW decoders, libde265 in
  certain configurations, broadcast-grade STBs) when streams
  arrive without AUD. Likely landing shape:
  `MuxerConfig::auto_aud: bool` gate on the muxer, defaulting off,
  with per-codec NAL emission.

## SRT URL `mode=listener` / `mode=rendezvous` dispatch

- **Status:** Partially resolved. The URL parser at `crates/tst-srt/src/url.rs` accepts
  `mode=caller` (the default) and `mode=listener`; `mode=rendezvous` is
  rejected with `SrtUrlError::UnsupportedMode`. Listener dispatch is wired
  on every RECEIVER entry point (C, Python, JVM): the C
  `tst_*receiver_open` family routes a `?mode=listener` URL through the
  listener path and the `_open_listener` variants force it regardless of
  the URL. Every SENDER open now REFUSES a `?mode=listener` URL before
  opening a socket, instead of silently dialling as a caller (the pre-0.7.0
  behaviour, which succeeded whenever a host was present and a listener
  happened to be there): the tst-srt `shells::managed_*_sender_from_url`
  family refuses with `SrtError::Option`, and each binding's PLAIN sender
  open refuses in its own open path (C: `TST_E_INVALID_CONFIG` from
  `require_caller_mode`). The refusal is deliberately NOT in
  `SrtUrl::connect`, which is mode-agnostic by design — the caller chooses
  the direction by calling `connect` or `accept_one`. A listener-mode sender
  remains unimplemented; build a `SrtListener` and wrap the accepted `SrtSocket`
  in `SrtTransport`, as `examples/sending/srt_serve_ts_file.rs` does.
- **Why deferred (sender side):** a listener-mode sender is the
  "player dials in" shape (VLC, ffplay and `srt-live-transmit` default
  to caller mode), which is real but has had no C or binding consumer
  ask for it; the receiver side was the P0 need. A sender
  `_open_listener` family is a small additive C-ABI change mirroring
  the receiver's once someone needs it. Rendezvous needs both ends'
  cooperation and has no consumer.
- **Trigger to revisit:** a C or binding consumer that must serve a
  stream to a caller-mode player — the shape
  `bindings/c/examples/sending/send_srt_ts_file.c` documents as
  unavailable and works around by dialling a listening receiver. For
  rendezvous: a deployment with symmetric NAT on both ends.

## Media over QUIC (MoQ) transport target

- **Status:** Deferred. No MoQ transport exists; the shipped transports
  are SRT, RIST, UDP, TCP / TLS, RTP / RTSP and HLS. The IETF MoQ Transport
  draft (`draft-ietf-moq-transport`) and its MSFTS payload-
  format extension (`draft-gregoire-moq-msfts`, which carries
  MPEG-TS packets over MoQ) are not implemented and have no
  scaffolding in the workspace.
- **Why deferred:** Project scope is SRT-only by design. MoQ
  Transport itself is still a working-group draft; MSFTS is
  `draft-00`, Informational, individual submission, May 2026.
  Both specs are too early to commit binding code to. No
  consumer has asked for browser-reachable delivery, which is
  the natural pull-through for a MoQ binding. The `Transport`
  trait in `tst-pipeline` already cleanly decouples the SRT
  crate from `tst-core`, so this remains an additive future
  move rather than a refactor.
- **Trigger to revisit:** Any of: (1) a consumer asks for
  browser-side delivery that MoQ would enable; (2) MoQ
  Transport reaches WGLC; (3) MSFTS publishes a `-01` revision
  with metadata-stream / sidecar-data signaling (e.g. a
  KLV-aware mapping) or picks up an ISR-aware co-author;
  (4) ffmpeg or gstreamer ship a stable MoQ output that
  becomes a de facto receiver target.
- **Scope when added:** A new `tst-moq` crate parallel to
  `tst-srt`, exposing `MoqTransport` / `MoqRecvTransport`
  implementing the existing traits. Because MSFTS preserves
  TS packets verbatim, the existing `tst-core` mux/demux
  passes through unchanged — KLV-in-TS rides over MoQ
  without codec or framing changes. A QUIC stack dependency
  (likely `quinn`) is the main new build axis. URL surface
  gets a `moq://` family alongside `srt://`.

## iOS (arm64 device + arm64 simulator + x86_64 simulator)

- **Status:** Partial — a C-ABI iOS build spike exists (ABI 0.21, the
  Apple / VideoToolbox consumer surface). `scripts/apple/build-ios.sh` cross-compiles the
  `tst-c` static lib + vendored libsrt + mbedTLS for `aarch64-apple-ios` and
  `aarch64-apple-ios-sim`, and `scripts/apple/make-xcframework.sh` assembles
  `TSTrans.xcframework` (macOS + iOS + iOS-sim), gated by the manual
  `.github/workflows/apple-ios.yml` (`macos-15`). The enabler is
  `crates/srt-sys/build.rs`'s `apply_apple_ios` (sets `CMAKE_SYSTEM_NAME=iOS`
  etc. for `*-apple-ios*` triples). This is the **C-ABI** path; the full
  UniFFI Swift binding is still deferred (below). `tst-c` also builds Linux
  x86_64/aarch64, macOS arm64, and Windows MSVC (see `compatibility.md`).
- **Why the rest is deferred:** the Swift-idiomatic surface (UniFFI-generated
  bindings, an SPM package wrapper, x86_64-simulator/older-arch coverage)
  belongs with `tst-uniffi` so the consumer-facing shape drives it. The
  C-ABI XCFramework above is enough for a C/Swift-shim PoC in the meantime.
- **Trigger to revisit:** The `tst-uniffi` implementation starts (for
  the Swift binding + SPM). The C-ABI XCFramework build is available now.
- **Scope when added:** Three matrix entries (arm64 device,
  arm64 simulator, x86_64 simulator) under a separate iOS-
  specific CI workflow (the existing GHA `macos-15` runner
  can host all three via `xcodebuild` cross-targeting). The
  Rust target triples are `aarch64-apple-ios`,
  `aarch64-apple-ios-sim`, `x86_64-apple-ios`.

## Android (arm64 + x86_64 emulator + armv7)

- **Status:** Deferred. macOS arm64 + Windows MSVC are Tier 1
  (see `compatibility.md`).
- **Why deferred:** Android requires the Android NDK toolchain
  + cross-compile toolchain files for both libsrt and mbedTLS
  (the NDK sysroot, libc shape, and ABI selection per target
  arch). The work is bundled with iOS as part of the future
  `tst-uniffi` work — mobile-binding consumers expect both
  platforms together, and the JNI-style shared-library
  packaging is symmetric.
- **Trigger to revisit:** The `tst-uniffi` implementation
  starts. armv7 specifically is the most-likely-to-stay-
  deferred sub-target — only re-included if a consumer reports
  the device class matters (modern Android devices have been
  arm64 since ~2018).
- **Scope when added:** NDK sysroot + cmake toolchain files
  for libsrt + mbedTLS, plus Rust target triples
  `aarch64-linux-android`, `x86_64-linux-android`, and
  (conditionally) `armv7-linux-androideabi`.

## macOS x86_64 (Intel)

- **Status:** Deferred. macOS arm64 (Apple Silicon) is Tier 1; no
  Intel-Mac artefact is built. The Python wheel was built best-effort for
  v0.1.0 and removed 2026-06-10 — Intel-Mac users `pip install tstrans`
  from the sdist (it builds from source). The JVM fat JAR (`tstrans-jvm`)
  bundles linux-x86_64, linux-aarch64, macos-aarch64 and windows-x86_64
  only — Intel-Mac JVM users build the cdylib from source
  (`cargo build --release -p tst-jni`).
- **Why deferred:** Intel Macs are a declining install base; Apple
  Silicon covers the contributor and laptop case for modern macOS, and
  JVM consumers are overwhelmingly on it. GitHub's `macos-13` Intel
  runners are scarce: a queued best-effort matrix leg never reaches
  `continue-on-error`, so the wheel leg held the PyPI `publish` job
  (whose `needs:` waits for every leg) for hours, and a JVM build leg sat
  queued 40+ minutes blocking `assemble`. The gating `ci.yml` does not
  build macos-x86_64 either.
- **Trigger to revisit:** A consumer on an Intel Mac reports a build
  failure they want fixed or asks for a prebuilt wheel or JVM native
  library, or GitHub macOS-Intel runner availability stops being a
  problem.
- **Scope when added:** A `macos-13` entry (the last Intel-only macOS
  runner; `macos-14`+ are arm64) in `ci.yml` with
  `continue-on-error: true` initially. For the wheel, a standalone job in
  `python-wheels.yml` that `publish` does **not** `needs:`-depend on. For
  the JVM, a separate `jvm-jar.yml` job outside the gating set, its lib
  in the staging download, and `macos-x86_64` added to the
  `NativeLoader` / `build.gradle.kts` triple set.

### macOS Intel (x86_64) JVM native library

- **Status:** Deferred — covered by "macOS x86_64 (Intel)" above.

## Windows MinGW (gcc toolchain)

- **Status:** Deferred. Windows MSVC is Tier 1.
- **Why deferred:** MSVC covers the production Windows case
  (most distributed Windows binaries link MSVCRT). MinGW is
  dev-environment friendly but doubles the Windows CI surface
  (one runner per toolchain) and has its own set of vendored-
  library quirks distinct from MSVC.
- **Trigger to revisit:** A consumer asks for a non-MSVC
  Windows build (e.g., they're shipping a MinGW-based
  application and the toolchain mismatch creates linker
  friction).
- **Scope when added:** A matrix entry using the
  `x86_64-pc-windows-gnu` Rust target on `windows-latest`
  with `continue-on-error: true` initially, mirroring the
  Tier 1 phase-in pattern.

## Multicast receivers that bind the wildcard (Windows; IPv6 groups)

- **Status:** Deferred. A multicast receiver built on tst-core's
  group helper (`rtp://`, `udp://`) binds its group's address off Windows
  for an IPv4 group, so it takes neither unicast sent to its port nor
  another group's traffic on it. Windows cannot bind a multicast address, so
  there every multicast receiver binds the wildcard of the group's family
  and takes other groups' traffic and unicast sent to its port. An IPv6
  group's receiver binds the wildcard on every platform (the helper has no
  `iface` for IPv6, and Linux refuses a link-local group bind without a
  scope id): it takes unicast sent to its port and, outside Linux, other
  groups' traffic.
- **Why deferred:** Filtering on those receivers needs the destination
  address of each datagram, which the receive path does not read.
- **Trigger to revisit:** a Windows or IPv6 deployment that receives two
  groups on one port, or must not take unicast on a multicast receiver's
  port.

## Windows: IPv6 multicast receive

- **Status:** Deferred. `IPV6_MULTICAST_IF` needs an interface *index* on
  Windows; the URL `?iface=` plumbing carries an address string, not an
  index, so IPv6 multicast joins are gated on the Windows CI leg (IPv4
  multicast works). Shares the missing name→index lookup
  with the "UDP multicast: IPv6 interface selection by name" entry.
- **Why deferred:** no Windows consumer joins IPv6 multicast groups; the
  fix is the same interface-index plumbing both entries need.
- **Trigger to revisit:** a consumer needs IPv6 multicast reception on
  Windows (adds interface-index plumbing to the multicast join path and
  un-gates the Windows leg).

## Subtitle codec-specific stats

- **Status:** Deferred. The codec-stats surface
  covers Video / KLV / Audio kinds; subtitle PIDs surface as
  `StreamCodecStats::Unknown`.
- **Why deferred:** Low signal value. The codecs covered by the
  subtitle carriage (DVB-Subtitling, DVB-Teletext, CEA-708,
  WebVTT-in-TS) don't have meaningful per-segment counts distinct
  from the existing unified `items` counter on `StreamStats`. No
  consumer has asked for them.
- **Trigger to revisit:** A consumer asks for e.g. CEA-708
  caption-frame counts, DVB-sub region-update counts, WebVTT
  cue-emit counts, or DVB-teletext page-update counts.
- **Scope when added:** Add a `Subtitle { segments: u64 }` (or
  per-codec field names if the consumer asks for a finer breakdown)
  variant to `StreamCodecStats`. The `#[non_exhaustive]` enum makes
  this additive without a major bump; wire the bump-site at
  `Demuxer::emit_subtitle` alongside the existing `stats_per_stream`
  bump.

## Deep typed-time migration (arithmetic API design + internal sweep + signed-PCR delta type)

- **Status:** All **public** Rust APIs ship with `Pts90khz`: `MuxSender::send_*`,
  `Muxer::push_*`, `pts_to_duration`, `DemuxEvent::{Sample,Metadata}.pts`, and
  `pairing::{VideoSample,KlvSample}.pts` all take/return `Pts90khz`. Internal
  arithmetic (private PES writers in `tst-core::mpegts::mux::pes`, private
  `psi_due`/`pcr_due`/`maybe_emit_psi` helpers, demuxer's `last_pts_by_pid:
  HashMap<u16, i64>` and `last_pcr_27mhz: Option<u64>` state, pairing engines
  that do `.as_ticks()` once before arithmetic) remains raw `i64` / `u64`.
  `NonConformantIssue::PcrAnomaly.delta: i64` remains raw `i64` because it's
  a *signed* 27 MHz delta and the existing `Pcr27mhz(u64)` newtype cannot
  represent it.
- **Why deferred:** Sweeping the internal sites is mechanical (~8-12h),
  but the arithmetic API on `Pts90khz` / `Pcr27mhz` is a real
  design question: what does `pts_a + duration` return? Does `pts_a - pts_b`
  give a typed `Duration90khz` or raw `i64`? What about 33-bit wrap-around
  (`pts + 1` near `2^33`)? Saturate, wrap, or check (and return
  `Option`/`Result`)? Same questions for a hypothetical `Pcr27mhzDelta(i64)`
  signed-delta type. Picking the wrong default poisons every consumer
  arithmetic site. The internal sweep becomes much cheaper if the arithmetic
  API ships first.
- **Trigger to revisit:** (a) the 1.0 API-freeze pass — the
  `api-stability.md` Stable-tier review that precedes 1.0 — where the
  wrap-vs-saturate semantics MUST be decided; earlier only if (b) a
  confirmed arithmetic bug at a raw `i64` / `u64` timing site (fuzz,
  proptest or field) shows typed arithmetic would have caught it. The
  former binding-author-request clauses are dropped: bindings marshal ticks
  as plain integers and never see the newtypes.
- **Scope when added:** (1) Design wrap-vs-saturate semantics on
  `Pts90khz::Add<i64>`, `Sub<Self> -> Duration90khz` (with type definition),
  `Add<Duration90khz>`. Same for `Pcr27mhz`. Decide whether `Duration90khz`
  is its own type or a re-purposed `core::time::Duration`. (2) Add
  `Pcr27mhzDelta(i64)` if signed-delta typing is wanted; migrate
  `PcrAnomaly.delta`. (3) Sweep internal sites listed above. (4) Drop the
  `.as_ticks()` calls in pairing engines (they become typed arithmetic
  directly). (5) Refresh `cargo public-api` baselines; expect intentional
  breaking deltas if `Pcr27mhzDelta` lands. (6) Decide whether the
  fixture-generator `tests/tools/gen_*.rs` migrate too (probably not —
  raw integers are ergonomic for test scaffolding).
- **Effort estimate:** ~4-6h API design + writeup, ~8-12h sweep.

## `private_stream_2` (0xBF) data carriage

- **Status:** Not implemented. `StreamSpec::Data` emits every data
  payload as PES `private_stream_1` (stream_id `0xBD`), which carries a
  full PES header (and optionally a PTS). There is no way to emit
  `private_stream_2` (stream_id `0xBF`) PES packets.
- **Why deferred:** `private_stream_2` packets carry no PES header
  fields at all — per ISO/IEC 13818-1 §2.4.3.7 the packet goes straight
  from `PES_packet_length` to payload bytes — so no PTS is possible,
  ever. We have not seen `0xBF` carriage in any capture; the `0xBD`
  form already covers both timed and untimed (`carries_pts = false`)
  payloads.
- **Trigger to revisit:** A consumer with real `0xBF` streams — either
  needing to mux them or to round-trip them through the demuxer.
- **Scope when added:** A stream_id selector on `StreamSpec::Data`
  (default `0xBD`), validation forcing `carries_pts = false` for
  `0xBF`, and the slimmer header-less PES emission path.

## 204-byte TS packets (Reed-Solomon parity)

- **Status:** Deferred. Every mux, demux and transport path uses
  188-byte packets (`TS_PACKET_SIZE`). A DVB-ASI or broadcast capture
  that carries 16 bytes of Reed-Solomon parity after each packet does
  not keep a sync byte every 188 bytes, so the demuxer and the receive
  shells' sync search cannot hold lock on it; nothing strips the parity.
- **Why deferred:** The parity bytes belong to the physical-layer
  interface, and the IP transports this library carries (SRT, RIST,
  RTP, UDP, TCP, HLS) all use 188-byte packets.
- **Trigger to revisit:** A consumer needing to read 204-byte captures
  directly. The likely shape is an input adapter that detects the
  204-byte stride and drops the parity before the demuxer.

## RTCP statistics reporting (RFC 3550 §6.4 Sender/Receiver Reports)

- **Status:** Partly implemented. An RTSP client's session over UDP reads
  the server's RTCP on the session's RTCP port and sends receiver reports:
  a compound packet (a report block and an SDES CNAME) to the server's
  address at the RTCP port the SETUP reply's `server_port` names, first
  about 2.5 s after the SETUP once the receiver has handed out two packets
  in sequence, then about every 5 s (each randomised by half). A report
  block carries RFC 3550 §A.1 sequence and cycle tracking, the §A.3 loss
  figures, the §A.8 interarrival jitter at 90 kHz and the timing of the
  source's last sender report, for the source whose packets the session's
  receiver hands out. The server's reports are counted in
  `RtpRecvTransport::rtcp_stats()`, and a datagram from another address
  than the session's media source is counted in
  `RtcpStats::source_rejected`. The RTSP push client sends a sender report
  (with an SDES) per track. The interleaved RTSP client counts a peer's
  RTCP, every member of a compound packet; `socket_stats().packets_lost_send`
  takes its value only from a report block about the client's own SSRC, and
  the receive-only client sends no RTP, so no peer reports on it and the
  counter stays 0. A publisher's sender reports place KLV on the video
  timeline of a publish mount. The RTSP server reads a UDP reader's RTCP as
  the session's liveness and for nothing else, and a UDP publisher's as its
  liveness besides the sender reports above (see the session idle bound in
  [the resource policy](/docs/reference/resource-policy.md)). Not built:
  receiver reports from a TCP-interleaved session, a multicast session's
  RTCP (it reads and sends none), RTCP on a bare `rtp://` receiver (it binds
  no companion port), the server acting on a reader's receiver reports
  (statistics, a reader's RTCP BYE), the server's own sender reports to its
  readers, RTCP BYE, the timer
  reconsideration of RFC 3550 §6.3, and a round-trip time (`rtt_us` reports
  0 everywhere: the side that sent the sender report computes it).
- **Why deferred:** Each remaining piece needs a consumer: a server that
  acts on receiver reports, or a deployment where reports over
  TCP-interleaved matter.
- **Trigger to revisit:** A consumer acting on SR/RR values (bitrate
  adaptation, QoS monitoring), or a peer that ends sessions without receiver
  reports over TCP.

## `RtspSession.stats()` / `RtspStats` binding accessor (Python / JVM)

- **Status:** Deferred. Both bindings expose an `RtspSession.stats()` (JVM)
  / `RtspSession.stats()` (Python) accessor returning an `RtspStats`
  record/dataclass, but every field always reports zero — there is no
  Rust-core `RtspSession::stats()` counterpart these call, and no other
  code path ever constructs a non-default `RtspStats`. The accessor is
  kept (removing it would be a binding API break for no gain), but its
  docs on both bindings are explicit that it is reserved, not partially
  wired. The `*_packets_sent` counters were removed in 0.9.0 with the RTCP
  report emitter.
- **Why deferred:** The receive-side statistics now exist in Rust (the
  reception figures a UDP session's receiver reports are built from, and
  `RtpRecvTransport::rtcp_stats()`), but no binding projects them through
  `stats()`; wiring it is binding work, with the C parity work or a later
  package.
- **Trigger to revisit:** A binding consumer who wants the RTCP figures:
  project the receiver's statistics through both bindings' `stats()`
  accessors.

## ST 0605 Nano Precision Time Stamp Pack

- **Status:** Not implemented. The `tst_core::klv::st0605` module
  decodes the Precision Time Stamp Pack (ST 0605.10 §7: Time Status
  byte plus a microsecond `uint64`, 9-byte value). The Nano Precision
  Time Stamp Pack (§8: the same 9-byte layout with a nanosecond
  `uint64`, key `06.0E.2B.34.02.05.01.01.0E.01.03.03.01.00.00.00`) is
  not yet handled — decoding it returns
  `KlvDecodeError::UnexpectedUniversalLabel`.
- **Why deferred:** No capture in the test corpus uses nanosecond-
  resolution timestamps; the standard Precision Time Stamp Pack
  (microsecond resolution) covers all observed real-world payloads.
- **Trigger to revisit:** A consumer produces or ingests ST 0605 Nano
  Precision Time Stamp packs and needs sub-microsecond timestamp fidelity.

## UDP multicast: IPv6 interface selection by name / scope-id

- **Status:** Deferred. `apply_multicast_iface`
  (`crates/tst-core/src/net/udp_socket.rs`) sets `IP_MULTICAST_IF` for an
  IPv4 group from a literal IPv4 address; for an IPv6 group it returns
  `io::ErrorKind::Unsupported` ("IPv6 multicast iface name lookup not
  implemented") because `IPV6_MULTICAST_IF` takes an interface index and
  the name→index lookup (`if_nametoindex`) is not wired. A `?iface=` on an
  IPv6 multicast URL therefore cannot pick the interface; link-local groups
  on multi-homed hosts are unreachable by name.
- **Why deferred:** no consumer joins IPv6 multicast today; the lookup is
  platform-specific (`if_nametoindex` on Unix, `GetAdaptersAddresses` on
  Windows) and is the same plumbing the "Windows: IPv6 multicast receive"
  entry needs.
- **Trigger to revisit:** a consumer joining an IPv6 multicast group on a
  multi-homed host, or the Windows IPv6-multicast gate being lifted (both
  land the index plumbing once).

## `MuxSender` DTS / MISP video variants at the C ABI

- **Status:** Deferred. `MuxSender::send_video_to_with_dts`,
  `send_video_misp_to` and `send_video_misp_to_with_dts`
  (`crates/tst-pipeline/src/mux_sender.rs`) and the RTSP mount's
  `MountHandle::push_video_to_with_dts` are Rust-only beyond the offline
  muxer:
  - **C:** the offline muxer has `tst_muxer_push_video_to_with_dts` and
    `tst_muxer_push_video_misp_to[_with_dts]`, but every live shell —
    `tst_mux_sender_*`, `tst_managed_mux_sender_*`, the per-transport
    `tst_{udp,tcp,rtp,rist}_mux_sender_*` and `tst_rtsp_mount_*` — pushes
    PTS-only video, so B-frame (DTS ≠ PTS) and ST 0604 MISP-stamped video
    cannot be sent through a C shell. The rustdoc on the three methods
    says "open an issue"; this entry is that record.
  - **Python / JVM:** the `MuxSender` shells (`tstrans.shells.MuxSender` /
    `ManagedMuxSender`,
    `org.tstrans.shells.MuxSender`, …) expose no `send_video_misp_to` /
    `sendVideoMispTo`; `Muxer` is the only binding path to an ST 0604
    MISP splice.
  - **RTSP mounts:** the Python and JVM mounts push DTS only through the
    single-stream `push_video_with_dts` (one video stream per mount; no
    `_to_with_dts` form), the C mount push surface stays PTS-only, and no
    language has a MISP mount variant.
- **Why deferred:** Each mirror follows the binding DTS precedent: the
  Rust surface ships first and a binding follows a binding consumer's
  ask. None exists — the integrator that asked for the mount DTS method
  consumes the Rust crates directly. For C it is additive ABI work (a
  minor bump), decided for 0.7.0 (see the `# capability:` lines in
  `tests/coverage/surface-manifest.toml`) to stay deferred: three variants
  across six live shells plus the RTSP mount is 21 entry points with
  per-shell tests, above the < 1-day bar for a ship-now cell.
- **Trigger to revisit:** the first C consumer needing B-frame or ST
  0604-stamped video through a LIVE shell; a Python or JVM consumer
  asking for MISP push through the pipeline-shell layer rather than
  `Muxer`; a Python/JVM/C consumer replaying captures through an RTSP
  mount (DTS mirrors); any consumer wanting ST 0604 MISP timestamps on
  served streams (mirror the `Muxer::push_video_misp_to` signature).
  When one fires, do all three bindings in one pass.

### Binding-side `MuxSender` MISP timestamp mirrors (Python / JVM)

- **Status:** Deferred — covered by "`MuxSender` DTS / MISP video variants at the C ABI" above.

### RTSP mount push-surface parity: DTS in bindings, MISP variants

- **Status:** Deferred — covered by "`MuxSender` DTS / MISP video variants at the C ABI" above.

## RIST: IPv6 receiver bind in the Simple profile

- **Status:** Refused. `RistRecvTransport::listen` (and every builder
  path that reaches `listen_with_config`) returns
  `RistError::InvalidConfig` for an IPv6 bind address in the Simple
  profile, before any librist context or peer creation. Main-profile
  IPv6 receivers work, and IPv6 *senders* work in both profiles. The
  refusal is new with the change that made IPv6 endpoints reach librist
  correctly bracketed at all — before that, an IPv6 RIST URL silently
  resolved to `0.0.0.0:0` and never reached the affected code.
- **Why deferred:** The bug is in librist 0.2.20, not in this
  crate. `rist_receiver_peer_create` creates a second RTCP peer at
  `local_port + 1` and dereferences it *before* its own null check, so
  a failed RTCP-peer creation is a null dereference rather than an
  error return. That failure is reachable on IPv6 because the RTCP
  peer's URL is rebuilt from `p->url`, which librist's URL parser
  clobbered in place when it parsed the data peer: the closing `]` and
  the port were overwritten with NUL, so the stored string is
  `rist://@[::1` and the rebuilt RTCP URL `rist://@[::1:9001` has no
  closing bracket. The parser rejects it, RTCP-peer creation returns
  null, and without the null check that graceful failure is a SIGSEGV
  that takes down the whole process. On IPv4 the clobbered
  `rist://@127.0.0.1` re-parses fine, so the RTCP peer binds `port + 1`
  when that port is free. The null-check half is fixed in the vendored
  build, which compiles a staged copy of the tree with the peer checked
  before use: an IPv4 Simple-profile receiver whose `port + 1` is held
  returns `RistError::PeerCreateFailed`, and an IPv6 bind would fail the
  same way. The guard stays for the address-derivation half, which has no
  fixup here, and because a system librist found through pkg-config still
  dereferences the null peer. The sender path is unaffected
  (`rist_sender_peer_create` null-checks before dereferencing). The
  refusal message names the librist version, so it must be re-checked and
  refreshed at the next vendor bump.
- **Trigger to revisit:** An upstream librist release that fixes both
  halves. On that bump: drop the
  build-time fixup, drop the guard in `listen_with_config`, drop its unit
  test, and add a Simple-profile IPv6 loopback round-trip test
  alongside the existing Main-profile one.

### RIST: IPv6 receiver bind on Windows

- **Status:** Deferred (not supported). An IPv6 `rist://@[addr]:port`
  receiver fails on Windows with `RistError::PeerCreateFailed` (the
  `ipv6_loopback_round_trip` test skips there); IPv6 senders on Windows,
  every IPv4 path, and IPv6 receivers on Linux and macOS work.
- **Why deferred:** A second vendored-librist 0.2.20 defect:
  `rist_parse_address2` accepts the bracketed URL, then
  `rist_peer_create` fails opening the IPv6 bind socket — a Windows-only
  socket-layer limitation in librist, not a host one (a plain
  `UdpSocket::bind("[::1]:0")` succeeds on the same runner). A fix is an
  upstream C patch carried across vendor bumps. It sits beside the
  IPv6-multicast-on-Windows gate.
- **Trigger to revisit:** A librist release that fixes IPv6 receiver
  binds on Windows, or an MSVC debugging pass that isolates the failing
  socket call (an upstream-report candidate). Then drop the
  `cfg!(windows)` skip in `ipv6_loopback_round_trip` and confirm the
  round trip on the Windows CI leg.

## C-ABI H.264 receiver family

- **Status:** Deferred. No C-ABI `H264Receiver` / `H264DepayConfig` /
  `H264Au` family exists; the H.264 ingest path is only available from
  Rust, Python, and JVM.
- **Why deferred:** The C ABI grows additively (currently minor 31);
  adding an H.264-specific receive family would bump it further and
  requires cbindgen-friendly struct definitions (no opaque Rust types
  passed by value). The existing Python + JVM mirrors cover all current
  consumers.
- **Trigger to revisit:** A C or embedded consumer asks for first-party
  H.264 ingest (e.g. a bare-metal pipeline receiving from a STANAG 4609
  RTSP camera). Adding this family needs an additive ABI minor bump.

## Elementary H.264/H.265 RTP sender

- **Status:** Deferred. `tst_rtp::h264::packetizer` (RFC 6184) and
  `tst_rtp::h265::packetizer` (RFC 7798) turn an access unit into RTP
  payloads. The RTSP push client sends them inside an RTSP RECORD session
  (`RtspPush::send_video`, interleaved on the TCP control connection; see
  [Push to an RTSP server](/docs/cookbook/sending/rtsp-push.md)), but no
  plain RTP sender does: `MuxSender<RtpTransport>` and the RTSP mounts send
  MPEG-TS over RTP (RFC 2250, PT 33).
- **Why deferred:** No consumer has asked for it. The STANAG 4609 pipeline
  shape — mux video + KLV + audio into MPEG-TS, then send over RTP —
  is sufficient for all current deployments; bare H.264 RTP output is a
  camera-side concern.
- **Trigger to revisit:** A consumer needs to send bare H.264 or H.265 RTP
  without RTSP (plain RTP over UDP, outside an RTSP RECORD session) to a
  recorder or gateway that does not accept MPEG-TS (the WebRTC crate
  packetizes for its own sessions; a gateway that takes RTSP RECORD is
  served by `RtspPush`).

## RTP interleaved mode 2 (STAP-B / MTAP / FU-B / DON)

- **Status:** Deferred. RFC 6184 §5.7.4–§5.7.5 interleaved mode
  (STAP-B, MTAP16, MTAP24, FU-B, all carrying a Decoding Order Number)
  is rejected at SETUP time with `UnsupportedPacketizationMode(2)`.
  Modes 0 (single-NAL) and 1 (non-interleaved FU-A / STAP-A) work with
  all cameras tested.
- **Why deferred:** Mode 2 requires a full DON-reorder buffer and out-of-
  order packet assembly. No production camera tested in the field uses it;
  all use mode 1.
- **Trigger to revisit:** A specific camera known to advertise mode 2
  appears in a deployment; the DON machinery is designed and fuzz-tested
  before shipping.

## RTP jitter/reorder buffer + H.264-path RTCP

- **Status:** Deferred. The `H264Receiver` processes packets in arrival
  order without a jitter buffer or sequence-number reorder window. The
  MPEG-TS receiver (`RtpRecvTransport`) hands out payloads in arrival order
  too, with no reorder window and no duplicate filter; a plain `rtp://`
  receiver and an RTSP client's TCP-interleaved session take one SSRC at a
  time, and so does an RTSP client's UDP session while it is pinned (to
  its server's addresses by default, or to the one `RtspMediaSource::Ip`
  names), while one whose media source is `Any` takes every SSRC. Of the
  receive paths only an RTSP client's UDP session emits RTCP (receiver
  reports, see RTCP statistics reporting).
- **Why deferred:** A jitter buffer requires a configurable depth and a
  flush strategy that interacts with the access-unit boundary rules (a
  reordered FU-A fragment may arrive after the next AU's start). The
  design is non-trivial. RTCP SR/RR reception exists on the interleaved
  MPEG-TS path; the RTSP push client emits sender reports and an RTSP
  client's UDP session receiver reports.
- **Large-payload handling (resolved in 0.3.0).** Receive-side
  `max_payload()` now reports each transport's *deliverable ceiling*
  (RTP: 65523; SRT: at least the 1456 live-mode wire max; RIST/UDP:
  65535) instead of the send-side packet-size budget, so the
  `Receiver` / `DemuxReceiver` shells size their buffers to accept any
  legal message from a conformant foreign sender. Full-MTU 7×188 RTP
  bundles, 1456-byte SRT messages, and oversize RIST blocks are all
  delivered intact instead of surfacing `Broken`, being silently
  truncated, or being silently dropped.
  `H264Receiver` was never affected.
- **Trigger to revisit:** A deployment sees significant packet
  reordering (e.g. multi-path satellite link) and requires in-order AU
  reconstruction, or RTCP RR feedback to the sender is needed for
  adaptive bitrate control.

## DTS derivation for B-frame RTSP publishers

- **Status:** Deferred. An elementary H.264 publisher (RTSP ANNOUNCE /
  RECORD) is re-muxed with each access unit's PTS only. RTP timestamps
  are presentation times sent in decode order, so a B-frame arrives with
  a PTS below a frame already muxed; the server counts each one in
  `PublishMountStats::aus_reordered` and still muxes it. With no DTS, the
  muxer clocks each access unit from its PTS. Its PCR never steps back,
  so a reordered frame keeps the PCR of the later-presented frame muxed
  before it: its lead is the muxer's `pcr_lead_ms` (100 ms) minus its
  reorder distance. At 30 fps with two B-frames between references that
  is 33 ms for the first B-frame, where a DTS push would give the full
  100 ms; a frame reordered by more than the lead is muxed after the PCR
  has passed its PTS, and a player slaved to the PCR may show it late.
- **Why deferred:** Deriving DTS needs a reorder window: detect the
  reorder depth from PTS going backwards, then delay each AU by that
  depth and stamp it with the sorted PTS sequence
  (`push_video_to_with_dts`). The depth is not signalled in RTP and can
  change mid-stream, and the window adds latency to every frame. Camera
  and gimbal-payload encoders publishing over RTSP typically send no
  B-frames.
- **Trigger to revisit:** A consumer whose player stalls or shows late
  frames on a B-frame push (for example ffmpeg with libx264's default
  presets, or `-c copy` of a B-frame source).

## PCR inside a single large access unit

- **Status:** Deferred. The muxer writes a PCR on the first TS packet of
  an access unit (and in PCR-only packets between pushes of other PIDs
  or on `tick`), never part-way through one. An access unit that takes
  longer than 100 ms to transmit at the link rate therefore spans a PCR
  gap above H.222.0's limit.
- **Why deferred:** Placing a PCR inside an access unit needs the time at
  which each packet leaves, and the muxer has no bitrate model: its
  output is a function of the pushes alone.
- **Trigger to revisit:** A consumer muxing access units of several
  megabits onto a link slow enough that one unit takes over 100 ms, with
  a receiver that enforces the PCR interval.

## `tick` in the bindings, on RTSP-server mounts and on `MuxPublisher`

- **Status:** Deferred. `Muxer::tick` and `MuxSender::tick` keep the PCR
  interval for a PCR stream below ten access units a second. The C,
  Python and JVM bindings do not expose them, and neither do the
  RTSP-server mounts or `MuxPublisher`, which own their muxer.
- **Why deferred:** Each binding needs three entry points (muxer, sender,
  managed sender), and the mounts and the HLS publisher need a decision
  on who supplies the time. No consumer has a source that sparse.
- **Trigger to revisit:** A binding user, an RTSP mount or an HLS
  publisher carrying video below 10 fps (or another sparse PCR stream)
  whose receiver enforces the 100 ms PCR interval; or one carrying a PCR
  stream slower than one access unit a second, which the muxer takes for
  stopped between its pushes and which then needs `tick` to keep its
  clock.

## `reconfigure` in the C binding

- **Status:** Deferred. Python and the JVM have `Muxer.reconfigure` and
  `MuxSender.reconfigure` (on `shells.MuxSender`, `srt.ManagedMuxSender`
  and a `MuxSender` made by a conversion); the C binding has neither, on
  its muxer or on its mux senders. In no binding do the RTSP mounts or
  `MuxPublisher` have one.
- **Why deferred:** the C binding's catch-up with the Rust surface is a
  package of its own, and `reconfigure` is part of it.
- **Trigger to revisit:** a C user who has to add or withdraw a stream or
  a program on a live muxer or mux sender without restarting the output
  (a sensor announced and withdrawn while the main video runs).

## RTCP receiver reports to RTSP publishers

- **Status:** Deferred. A publisher pushing into `RtspServer` (ANNOUNCE /
  RECORD) gets no RTCP receiver reports back. The server reads the
  publisher's RTCP sender reports, which place KLV on the video clock, and
  over UDP takes a whole report from the publisher's IP address as the
  session's liveness; nothing else of its RTCP is used.
- **Why deferred:** Sending reports needs per-track loss and jitter
  accounting on the ingest path, and nothing consumes it today. A
  TCP-interleaved push has no packet loss to report, and the publishers
  tested (ffmpeg) stream without them.
- **Trigger to revisit:** A publisher that adapts its bitrate from
  receiver reports, or one that ends a session when it receives none. This
  library's own push client (`RtspPush`) counts receiver reports when a
  server sends them (`PushStats::receiver_reports`) and streams without
  them; mediamtx 1.21.4 and ffmpeg 6.1 send none to a TCP publisher
  either.

## Audio and H.265 elementary RTSP publishers

- **Status:** Deferred. A publisher's elementary tracks are accepted as
  one H.264 track (RFC 6184), optionally with one KLV track (RFC 6597).
  An announce carrying audio, H.265, or any other track mix answers
  `415 Unsupported Media Type`. An MPEG-TS-over-RTP publisher may carry
  any of these inside its TS.
- **Why deferred:** Each elementary codec needs an adapter feeding the
  server's re-muxer; for H.265 the RFC 7798 depacketizer exists
  (`tst_rtp::h265::H265Depacketizer`) and the adapter is the missing
  piece; audio needs RFC 3640 or RFC 6416 depacketizers, and adds a
  second clock to align with the
  video beside the KLV one. H.264 plus KLV is the shape camera and
  gimbal-payload encoders push, and MPEG-TS over RTP covers the rest.
- **Trigger to revisit:** A publisher that can push only H.265 or audio
  as elementary tracks and cannot be switched to MPEG-TS over RTP. This
  library's push client can announce H.265 (`VideoTrack::H265`), which
  this server answers `415`; push it to a server that takes H.265
  (mediamtx does), or push MPEG-TS.

## Mount rules and listen rules in the C ABI

- **Status:** Deferred. Rust, Python and JVM give each mount path its own
  publish and read policy through mount rules (`RtspServer::mount_rules()`),
  and each SRT stream ID its own decision through listen rules
  (`SrtListener::rules()`). The **C ABI has neither**: a C server has only
  the server-wide `auth_basic` / `auth_digest_*` credential, so it cannot let
  a client PLAY without also letting it ANNOUNCE, and a C listener cannot
  filter by stream ID. Per-mount publish-mount options
  (`PublishMountConfig`, `add_publish_mount_with`) are likewise Rust, Python
  and JVM only: C has the server-wide builder setter
  `tst_rtsp_server_builder_end_publish_mount_on_publisher_exit` alone.
- **Why deferred:** The rules tables are still `Experimental` (mount
  rules) and `Provisional` (listen rules); a C ABI entry would pin them
  before their signatures settle.
- **Trigger to revisit:** A C consumer that needs either table, or the first
  stable minor of the tables.

## UDP RECORD for the RTSP push client

- **Status:** Deferred. The push client (`RtspPush`, `RtspClient.push` in
  Python and on the JVM) sets every track up as `RTP/AVP/TCP` with
  `mode=record` and sends its media interleaved on the RTSP control
  connection. A `?transport=udp` URL (`TransportPref.UDP` in the bindings)
  is refused with `UnsupportedTransport` before any SETUP is written.
- **Why deferred:** One TCP connection carries the requests and the media,
  so a push needs no other port. UDP RECORD needs a pair of local ports per
  track and RTCP on its own socket. Every server the client was run
  against takes TCP-interleaved RECORD: mediamtx 1.21.4, ffmpeg 6.1 in
  listen mode and this library's `RtspServer`.
- **Trigger to revisit:** A server that takes RECORD only over UDP, or a
  link where head-of-line blocking on TCP costs more latency than a
  consumer can accept.

## Audio tracks in the RTSP push client

- **Status:** Deferred. A `PushDescription` announces one MPEG-TS track, or
  one H.264 or H.265 track with an optional KLV track; it has no audio
  track. Audio reaches a server inside an MPEG-TS push (`PushDescription::Mp2t`
  under a `MuxSender` that muxes the audio stream).
- **Why deferred:** Audio already reaches a server inside an MPEG-TS push.
  An elementary audio track needs its own RTP payload format and SDP lines
  for each codec, and this library's `RtspServer` takes no audio track from
  a publisher either (see "Audio and H.265 elementary RTSP publishers"
  above).
- **Trigger to revisit:** A consumer that must publish audio as an
  elementary track to a server that does not take MPEG-TS over RTP.

## The RTSP push client in the C API

- **Status:** Deferred. Rust (`RtspPush`), Python (`RtspClient.push`,
  `RtspPushSession`) and the JVM (`org.tstrans.rtp.RtspClient.push`,
  `RtspPushSession`) can publish to an RTSP server with ANNOUNCE / RECORD.
  The C ABI cannot: it has no `PushDescription`, no push session and no
  conversion of a push into a C sender shell. The C binding still pulls from
  an RTSP server and serves RTSP, publisher ingest included.
- **Why deferred:** The push adds a description type (MPEG-TS, or H.264 /
  H.265 with their parameter sets and an optional KLV track), a session
  with blocking sends, a cancel and three ways to end, and a conversion into
  the sender shells: a C surface of its own, with its own error mapping and
  free rules, that no C consumer has asked for.
- **Trigger to revisit:** A C or embedded consumer that must publish to an
  RTSP server and cannot send over SRT, RIST, UDP or TCP instead.

## `rcvbuf` on publisher UDP sockets

- **Status:** Deferred. The UDP sockets `RtspServer` binds for a
  publisher's `mode=record` SETUP use the operating system's default
  receive buffer. There is no knob to raise it, unlike `rtp://` and
  `udp://` receivers (`?rcvbuf=`).
- **Why deferred:** The server binds these sockets per SETUP, so the knob
  belongs on the server builder rather than a URL, and no publisher
  push has needed it yet. Publishers that push over TCP-interleaved are
  unaffected.
- **Trigger to revisit:** Kernel UDP receive drops on a publisher's RTP
  socket (for example a high-bitrate push to a small board), visible as
  missing access units with `aus_dropped` rising.

## ST 0604 Commercial Time Stamp (`pic_timing` / `time_code` SEI timecode)

ST 0604 support covers the microsecond Precision Time Stamp and, on H.265,
the Nano Precision Time Stamp via `MispTimestamp::micros` / `::nanos`
and `push_video_misp_to` / `send_video_misp_to`, spliced as SEI into H.264
and H.265 access units. Three ST 0604 variants are deferred: this entry
and the two below.

- **Status:** Deferred. The Commercial Time Stamp (HH:MM:SS:FF timecode,
  ST 0604.6 §9; carried in the H.264 `pic_timing` SEI, payloadType 1, §11.2,
  and the H.265 `time_code` SEI, payloadType 136, §12.3) is not implemented.
- **Why deferred:** It requires coupling the SEI payload to SPS HRD / VUI
  timing parameters (CPB removal delay, coded picture buffer, output
  delay). The library does not own or inspect the encoder; reproducing a
  conformant `pic_timing` SEI from outside the codec pipeline is
  error-prone and would at minimum mean parsing and echoing the SPS HRD
  fields from the caller's video stream. No consumer has requested it.
- **Trigger to revisit:** An integrator requests timecode interop with a
  receiver toolchain that consumes `pic_timing` / `time_code` SEI timecode,
  specifically requiring the SPS/HRD coupling.

### H.262 / MPEG-2 video user_data timestamps (ST 0604 §10)

- **Status:** Deferred. ST 0604.6 §10 embeds the timestamp in MPEG-2
  user_data bytes in H.262 picture headers. The library has no H.262
  video carriage (`VideoCodec::H262` is not a variant; H.262 PIDs demux
  as `Unknown`), and the timestamp rides with that carriage item, not
  independently.
- **Why deferred:** H.262 write-side carriage (a new `VideoCodec`
  variant, PES `stream_id` selection and a sequence/GOP/picture header
  emitter) is a full video-carriage scope item of its own.
- **Trigger to revisit:** MPEG-2 Video (H.262) carriage is prioritized,
  or a consumer asks for read-side H.262 user_data timestamp extraction
  from legacy captures.

### AV1 / H.266 MISP timestamp carriage (ST 0604 future extension)

- **Status:** Deferred. MISB defines no MISP timestamp carriage for AV1
  (no SEI NAL unit; metadata OBUs exist but no SMPTE-registered MISP
  payload) or H.266 (SEI exists, the MISB spec does not reference it);
  an unstandardized shape risks interop failures with receivers awaiting
  the official one.
- **Trigger to revisit:** MISB publishes an AV1 or H.266 MISP carriage
  spec (an ST 0604 revision or a new supplemental spec), or a consumer
  reports a concrete interop agreement with a known receiver on a
  proposed shape.

## EG 0104 legacy "Predator" metadata decode

- **Status:** Deferred. The EG 0104 metadata format is a pre-ST 0601
  legacy format used in early STANAG 4609-era captures ("Predator
  metadata"). It is not an ST 0601 variant — it has a completely
  different tag numbering, encoding rules, and payload shape. No decode
  path exists; an EG 0104-bearing PES surfaces as `Unknown` metadata.
- **Why deferred:** EG 0104 is formally withdrawn in favor of ST 0601;
  no current consumer workflow ingests it. Adding a decoder means
  acquiring the spec (it is a publicly available MISB document) and
  writing a full per-tag decode table that would carry permanent
  maintenance weight for a format with no new producers.
- **Trigger to revisit:** A consumer requests legacy-capture interop
  for EG 0104-bearing `.ts` files, with a concrete corpus of files to
  validate against.

## MISMMS 30-second reporting-cadence tracker (stream-level)

- **Status:** Deferred. `klv::st0601::validate_mismms` is a
  per-record snapshot check — it tells the caller which of the 23
  ST 0902.8 Table 1 items are unmet in a single
  decoded `UasDatalinkLs`. It does not track cadence across records:
  ST 0902.3-04 and ST 1204.1-34 both require stream-level compliance
  (every MISMMS item reported at least once every 30 seconds, and a Core
  Identifier at least every 30 seconds or whenever it changes), and the
  per-record validator cannot check this without state across calls.
- **Why deferred:** Stream-level cadence tracking is consumer-owned
  state (a rolling timestamp window + counter), not a record-level
  decode concern. Adding a stateful `MismmsTracker` struct that the
  caller ticks on each record would expand the API surface meaningfully
  for an audience that today can implement the 30-second window in ten
  lines. No conformance-audit tooling consumer has asked for it.
- **Trigger to revisit:** A conformance-audit pipeline or a recording-
  system consumer asks for a ready-made cadence tracker rather than
  implementing the window themselves.

## Input-consumption detail on binding send errors

- **Status:** Rust-only. `MuxSenderError`/`SenderError` carry
  `input_consumed`, shipped in v0.4.0. The C ABI, Python, and JVM send
  errors expose only the error kind. The Rust binding envelope carries it since 0.9.0 (`BindingError::diagnostics`); exposing it is a host change only.
- **Why deferred:** the C surface needs an ABI minor bump for a new error
  field. The question also arises on the `Managed*` wrappers: a managed send
  can fail after consuming the input, and the muxed bytes stay pending, so
  the missing diagnostic field is the deferral, not an exemption. No binding
  consumer has asked.
- **Trigger to revisit:** a binding consumer hand-rolling retry on the
  bare `Sender`/`MuxSender` shell asks for it.

## HLS: keyframe-aligned segments for a raw `push_ts` relay

- **Status:** Deferred. A `MuxPublisher` signals keyframe-driven
  segmenting on every video access unit it muxes (`Publisher::keyframe_driven`,
  sent when the publisher reports a `segment_duration`), so every segment
  it produces, segment 0 included, is cut by its media-time bound, and on
  the wall clock only while video is missing. A raw `push_ts` relay of
  pre-muxed TS carries no keyframe signal, so it is still cut on the wall
  clock at `segment_duration`, mid-GOP wherever that lands, and inherits
  the upstream's PSI cadence. So is a `MuxPublisher` stream without video.
  Those cuts are not counted in `forced_cuts`.
- **Why deferred:** Keyframe-aligned relay cuts need the publisher to find
  random-access points in arbitrary TS (PES parsing per codec) and to
  derive media durations from PTS it does not otherwise read. A relay that
  needs aligned segments can demux and re-mux through `MuxPublisher` today.
- **Trigger to revisit:** a consumer relaying pre-muxed TS to HLS who needs
  keyframe-aligned segments without re-muxing.

## ASan under the JVM test suite (tst-jni)

- **Status:** Deferred (not run), for the JVM test suite and for pytest
  (tst-py) alike. The nightly sanitizer CI covers the pure-Rust crates
  (`asan`/`tsan` jobs) and the native-linking crates with instrumented
  libsrt/librist/mbedTLS (`asan-native` job); both bindings run over the
  same tst-c-core / tst-srt / tst-rist paths those jobs instrument, so the
  marginal coverage is the thin JNI / PyO3 glue. The Gradle test JVM does
  run HotSpot's built-in JNI checker (`-Xcheck:jni`, gating in ci.yml),
  which targets the JNI-*semantic* bug class actually observed here
  (local-ref exhaustion, handle misuse) — a class ASan would never catch.
- **Why deferred:** ASan in a managed runtime means `LD_PRELOAD`-ing the
  sanitizer runtime into the host process. Under the JVM that needs
  `ASAN_OPTIONS=handle_segv=0` (HotSpot uses SEGV internally for
  safepoints and implicit null checks), JVM-internal allocations report
  as leaks and the interceptors interact poorly with HotSpot's own memory
  management; TSan under a JVM is effectively impractical. Under CPython
  the allocator and extension-module loading generate leak-report noise
  that needs its own suppression curation. Either is high maintenance for
  low marginal coverage.
- **Trigger to revisit:** the first memory-unsafety-shaped bug traced to
  the JNI or PyO3 layer (a crash in native frames, corruption), or either
  binding gaining substantial new `unsafe` surface.

### ASan under pytest (tst-py)

- **Status:** Deferred — covered by "ASan under the JVM test suite (tst-jni)" above.

## Python `transmux`: payload substitution beyond KLV (`write_video` / `write_audio` / …)

- **Status:** `Transmuxer.write(ev)` copies any event to the output
  verbatim and `write_klv(ev, new_bytes)` substitutes a KLV payload;
  no substitution variant exists for the other channel kinds (video /
  audio / subtitle / data pass through unmodified or get dropped via
  `drop=`).
- **Why deferred:** KLV patching (`klv.patch_uas_datalink`-style
  anonymization) is the driving use case; no consumer has asked to
  swap a non-KLV payload mid-transmux. The canonical shape is settled,
  though: mirror `write_klv` — `write_<kind>(ev, new_bytes)` validates
  the event subclass, reuses the event's timing and flags, and routes
  through the same PID→handle dispatch as `write()`. Per-channel
  nuances to decide at build time: video substitution takes wire bytes
  (the `push_video_wire_to` path — byte-faithful, and the caller owns
  carriage-correct framing for AV1 binding-mode) with `dts=None`
  preserved as PTS-only and `ev.key_frame` reused unless overridden
  (a swapped payload can change keyframe-ness — probably a kwarg);
  audio / subtitle / data are plain PTS-preserving swaps through their
  existing `push_*_to` routes.
- **Trigger to revisit:** the first consumer request to modify a
  non-KLV payload in flight.

## Python `transmux` v1 limits: single-program scope, `metadata_service_id` passthrough, audio DTS

- **Status:** Three documented limits (docstrings +
  `docs/languages/python.md` carry them; this entry is their deferral
  record). (1) **Single-program sources only** — a second
  program raises (guards in `io.py`). (2) **`metadata_service_id` is
  not threaded through**: the Rust demux event DOES recover it
  (`MetadataKind::KlvSyncAuCell { metadata_service_id, .. }`), but the
  Python `DemuxEvent.Metadata` flattens the kind to a tag enum and
  drops the AU-cell header fields, so `_push_klv` re-muxes with the
  muxer default (`0`) even though `push_klv_to` already accepts a
  `metadata_service_id=` kwarg. (3) **No audio DTS on the push API**
  — `push_audio` / `push_audio_to` take `(frames, pts)` core-wide, so
  dts≠pts audio cannot round-trip; benign for MP2/AAC/AC-3 where DTS
  always equals PTS.
- **Why deferred:** (1) multi-program needs a remap-policy design
  (program/PID allocation on the way out) with no consumer to shape
  it. (2) is a small, known fix — expose `metadata_service_id` on the
  Python `Metadata` event and pass it in `_push_klv` — but it is a
  binding-surface addition (`.pyi` + stubtest + sibling-binding parity
  question) for a field that is `0x00` in practice (ST 1402.2 App. B).
  (3) would touch the mux push API across Rust + all bindings (the
  video-DTS precedent: targeted-only `*_with_dts` variants) for a
  case no supported audio codec produces.
- **Trigger to revisit:** (1) the first multi-program transmux
  request; (2) the first stream observed with a non-zero
  `metadata_service_id`, or the next binding-surface change that touches
  `DemuxEvent.Metadata` anyway; (3) an audio codec with dts≠pts
  joining the mux surface.

## CoT→KLV reverse conversion

- **Status:** Deferred (not implemented), together with CoT egress.
  `klv::st0805` (and its Python/JVM mirrors) convert a decoded ST 0601
  UAS Datalink LS record to Cursor-on-Target XML strings, one direction
  only: nothing parses a CoT event into (or patches) ST 0601 KLV fields,
  and nothing opens a socket to send the CoT (conventionally UDP
  multicast/broadcast in the ATAK/TAK ecosystem).
- **Why deferred:** ST 0805.1 defines only the KLV→CoT mapping; a reverse
  mapping would be a new design with no spec to anchor field choices
  (CoT's `detail` schema is open-ended per producer). Egress is a
  transport concern: `klv::st0805` stays a pure, `no_std`-clean conversion
  with no I/O, like every other `klv::` submodule (`st0601`, `st0806`,
  `st1010`, …), and a sender belongs in a transport-facing crate or
  binding, as `tst-udp`/`tst-tcp` own TS egress. No consumer has asked
  for either.
- **Trigger to revisit:** A consumer needs to ingest CoT (e.g. from a TAK
  server or another CoT-emitting sensor) and re-encode it as ST 0601 KLV
  for MPEG-TS muxing; or a consumer asks for a wired CoT sender (e.g. a
  `CotSender` that takes a `UasDatalinkLs` and multicasts the Platform
  Position event every N seconds).

### CoT UDP egress

- **Status:** Deferred — covered by "CoT→KLV reverse conversion" above.

## A typed SDCC-FLP builder for ST 0601 Item 102

- **Status:** Not implemented. `UasDatalinkLs::sdcc_flps` (ST 0601 Tag
  102, MULTI-INSTANCE) holds each occurrence as raw pack bytes plus its
  `preceding_tags`, the items the occurrence refines (the "Refined
  Source List" binding, ST 0601.19 §8.102). The encoders write each
  occurrence right after the items its `preceding_tags` name, and
  `encode_strict_compliance` refuses an occurrence it cannot place there,
  whose header ST 1010 does not define, or whose `preceding_tags` name
  an item the ST 0601.19 Table 1 column "SDCC FLP" does not mark Y
  (`decode_strict_compliance` refuses a set with such a pack too; see
  the `SdccFlpField` rustdoc in `klv::st0601::model`). What is not
  built: a typed builder that takes standard deviations and correlations
  for named items and returns the pack and its position; and a check
  that a pack's matrix size equals the number of items it names. The
  lower-level `klv::st1010::encode_sdcc_flp_mode2` writes one
  self-contained pack from caller-supplied slices and knows nothing of
  the Local Set around it. For a tag that repeats (an unknown tag,
  Item 115) `preceding_tags` names tags, not items, so the rows do not
  say which item a pack refines: the encoder writes the pack after the
  first item of that tag its other rows fit, which need not be the one
  it followed, and such a set can end with a pack that is not placed (no
  such tag is one a pack may refine: the strict compliance encoder
  refuses the record). Recording which occurrence a pack
  refines is not built either: it needs a new field on the record, like
  the other record fields this page defers.
- **Why deferred:** A caller that builds a record today pairs the pack
  from `encode_sdcc_flp_mode2` with the `preceding_tags` it refines,
  and the encoder places it. A builder, the matrix-size check and a pack that
  stays with one occurrence of a repeated tag need the model to say
  which item instances a pack refines (a new public field on
  `SdccFlpField` and its Python and JVM records); no consumer has asked
  to construct SDCC-FLP occurrences rather than replay captured ones. A
  relay keeps such a pack with its item meanwhile by forwarding the
  original bytes or by using `patch`, which moves no item.
- **Trigger to revisit:** A consumer constructs ST 0601 records with
  SDCC-FLP occurrences for items it chooses, or reports a pack whose
  matrix does not match the items it names.

## Explicit "unknown" items of the ST 0102 and RVT records

- **Status:** Partly implemented. A zero-length KLV item means "unknown"
  (ST 0107.4-16, -17). `UasDatalinkLs`, `VmtiLs` and `VTargetPack` list
  such an item's tag in `zero_length_tags` and every encoder writes it
  back at its place. `SecurityLs`, `RvtLs`, `RvtPoi` and `RvtAoi` do not:
  their decoders leave the field unset, the same state as an item that
  was never sent, so a re-encode leaves the item out. A zero-length
  nested occurrence inside an RVT set is not kept either. A zero-length
  Item 102, 115, 100 or 101 occurrence is not kept by design: a multi-use
  item is never zero-length (ST 0107.4-19).
- **Why deferred:** Each record needs a field and a signature change in
  its Python and JVM twins, and no consumer has asked to re-emit such an
  item from those sets.
- **Trigger to revisit:** A relay that must re-emit a producer's
  explicit "unknown" items of those sets, or a consumer that needs to
  tell "sent as unknown" from "not sent" there.

## Unknown KLV tags wider than 32 bits: kept, or counted

- **Status:** Not implemented. The lenient KLV decoders (`st0601`
  `decode`, `decode_unchecked`, `decode_strict`; `st0806::decode`;
  `st0903::decode`) step over an unknown item whose BER-OID tag is wider
  than 32 bits (ST 0107.3-04) and drop it: it is not in the record's
  `unknown` list, a re-encode leaves it out, and nothing counts how
  many were skipped; an ST 0601 Item 102 pack's rows end at such an
  item, so a pack that refines items before it has fewer rows than its
  matrix and cannot be placed. `st0601::patch` copies such an item as it was;
  `st0601::decode_strict_compliance` and `st0903::decode_strict` refuse
  it. The Security Metadata Local Set and the VTarget Pack use one-byte
  tags and cannot carry one.
- **Why deferred:** `OwnedRawField::tag` is a `u32`; a lossless form
  needs a wider tag type or a second list in every typed record, and a
  count needs a record field. No producer sends such tags today.
- **Trigger to revisit:** A producer that sends a defined item with a
  tag wider than 32 bits, or a consumer that needs to know a set held
  items it could not keep.

## A datum field on `GeoPoint`

- **Status:** Not implemented. The composite views' `GeoPoint::alt_m`
  is above the ellipsoid or above mean sea level depending on the item
  it came from; `UasDatalinkLs::sensor_position_datum()` and
  `frame_center_datum()` (Python, JVM the same) say which, beside the
  view.
- **Why deferred:** A field on `GeoPoint` changes a public struct, its
  Python and JVM records and every caller that builds one; the two
  accessors answer the question without that.
- **Trigger to revisit:** The next break of `GeoPoint` for another
  reason, or a consumer that passes views around without their record.

## The MSL fallback as a `CotConfig` field

- **Status:** Not implemented. Whether the CoT converters may write an
  MSL height as the HAE is chosen per call: `st0805::MslFallback` and
  `platform_position_xml_with` / `sensor_point_of_interest_xml_with`
  (Python `require_hae=True`, JVM `requireHae` overloads); the existing
  functions keep the pass-through.
- **Why deferred:** A field on `CotConfig` changes a public struct and
  its Python and JVM records; the per-call choice serves the callers
  that need it.
- **Trigger to revisit:** The next break of `CotConfig` for another
  reason.

## ST 0903 VTrack standalone LS

- **Status:** Not implemented, and not planned against the spec
  version this crate targets. MISB ST 0903.4/.5 defined a standalone
  "VTrack LS" + "VTrackItem" pack (track-level reporting, distinct
  from the nested `VTracker` sub-pack on each `VTargetPack` — see the
  "Typed nested VMTI Local Sets" entry above, which is a different
  construct and not affected by this entry). ST 0903.6 — the version
  `klv::st0903` implements — formally **removed VTrack LS** (its own
  Revision History: "Removed VTrack LS"). ST 0903.4-97 and
  ST 0903.5-109 through -115 are marked `(Deprecated)` inline;
  ST 0903.4-95/-96 are tagged `[VTrack related]` instead and fall
  under the revision history's VTrack removal.
- **Why deferred:** This isn't a coverage gap in the ST 0903.6
  decoder — VTrack LS is withdrawn from the spec version this crate
  targets, so `klv::st0903` correctly does not model it. The only
  reason to add it would be to read legacy captures still carrying an
  ST 0903.4/.5-era VTrack LS, which is a distinct (older-spec-version)
  concern from the ST 0903.6 typed layer this crate ships.
- **Trigger to revisit:** A consumer needs to ingest legacy ST
  0903.4/.5 captures that still carry the (now-removed) VTrack LS /
  VTrackItem pack.

## TLS interop cells (`tcps` / `rtsps` / `hlss` vs. third-party clients)

- **Status:** Not implemented. The published interop matrix
  ([`docs/project/validation-evidence.md`](/docs/project/validation-evidence.md),
  driven by `scripts/interop/run-matrix.sh`) exercises `udp`, `tcp`,
  `srt`, `rist`, `hls`, and `rtsp` against real third-party tools, but
  every one of those cells runs in plaintext. The TLS-wrapped transports
  this codebase supports — `tcps://` (raw TCP over TLS), `rtsps://`
  (RTSP over TLS), and HLS served with `tls` enabled — have no
  corresponding matrix cell exchanging encrypted traffic with FFmpeg,
  TSDuck, VLC, mpv, or GStreamer.
- **Why deferred:** Each TLS transport needs its own cert/trust-anchor
  setup per cell (a self-signed cert the harness generates and each peer
  tool has to be told to trust or explicitly told to ignore, with
  different flags per tool), which is real additional harness work
  beyond the plaintext matrix's existing peer-command shapes. SRT's own
  encryption (mbedTLS-backed passphrase encryption, not TLS) already has
  matrix coverage via the `srt/*-encrypted` cells — this gap is
  specifically about the three transports that wrap a *TLS* handshake
  rather than SRT's native encryption.
- **Trigger to revisit:** A consumer asks for interop evidence on an
  encrypted `tcps`/`rtsps`/`hlss` deployment specifically, or the
  harness gains a shared TLS-cert-provisioning helper cheap enough to
  extend to these three transports without a bespoke setup per cell.

## `BrokenCause` (clean-EOF discriminator) bindings parity (C / Python / JVM)

- **Status:** Deferred. `TransportError::Broken` carries a structured
  `cause: BrokenCause` (`CleanEof` for a peer FIN / TLS `close_notify`
  observed as a zero-length read on `tst-tcp`, `Unspecified` otherwise)
  in Rust only. Every C receive path projects a clean peer end
  (TCP FIN, TLS `close_notify`, SRT peer close) to `TST_E_END_OF_STREAM`.
  What C cannot tell apart is a clean close from a read error inside
  `TST_E_TRANSPORT`, and only where the cause is `Unspecified`; the message
  is in the last-error string. The Python / JVM `BROKEN` kinds
  carry only the message, so a binding caller still cannot tell a clean
  peer close from a read error without parsing that string. The Rust binding envelope carries it since 0.9.0 (`BindingError::diagnostics`); exposing it is a host change only.
- **Why deferred:** the field was added additively so the Rust surface
  could drop its string assertion without changing reconnect or
  end-reason behavior; no binding consumer has asked for the
  distinction, and the shells already turn a clean end of stream into
  their own end-of-stream signal on every path a binding consumer
  actually iterates.
- **Trigger to revisit:** the first C / Python / JVM consumer of a plain
  `tcp://` / `tcps://` receiver that needs to branch on a clean peer
  close. The exposure is additive on every surface: a C getter beside
  `tst_get_last_error_str` (or a dedicated errno-style code), a `cause`
  attribute on the Python `BROKEN` error, and a field on the JVM
  exception — no new error kinds.

## `DemuxerStats::unwrap_reanchors` at the C / Python / JVM stats mirrors

- **Status:** Deferred. The Rust `DemuxerStats` has
  `unwrap_reanchors: u64` (new in 0.7.0): the number of
  times the opt-in `unwrap_timestamps` re-anchored a dormant PID onto its
  program clock. The Python `Demuxer.stats()` / `Pairer.demuxer_stats()`
  dicts, the JVM `DemuxerStats` record and the C `TstDemuxReceiverStats`
  do not carry it.
- **Why deferred:** the counter is diagnostic and only meaningful with
  `unwrap_timestamps` on; every binding already exposes that knob, and no
  binding consumer has asked for the count. (The 0.7.0 binding-shared
  layer did not project it.)
- **Trigger to revisit:** the first binding consumer pairing KLV to video
  across a rollover who needs to know a re-anchor happened. Additive on every surface (one
  dict key, one record field, one C struct field behind a size bump).

## JVM raw UDP / TCP / RIST transports

- **Status:** Deferred for the raw transport classes only. The JVM reaches
  UDP, TCP and RIST through the `org.tstrans.shells` classes
  (`Receiver.open("udp://…")`, `DemuxReceiver.open("rist://@…")`,
  `MuxSender.open("tcp://…")`, …). A `udp://` or `rist://@…` receiver
  reports the port it bound with `localPort()`, so it can listen on port 0,
  and `org.tstrans.tcp.Listener` accepts TCP connections and turns each into
  a shell (`Transport.intoReceiver()`, `intoDemuxReceiver()`,
  `intoSender()`). What the JVM does not have are the raw classes Python has
  as `tstrans.udp.Transport` / `RecvTransport`, `tstrans.tcp.Transport.send` /
  `recv` and `tstrans.rist.Transport` / `RecvTransport`: there is no
  `org.tstrans.udp` or `org.tstrans.rist` package, and
  `org.tstrans.tcp.Transport` has no `send` or `recv` of its own.
- **Why deferred:** the shells carry MPEG-TS, which is what every JVM
  consumer so far sends and receives; a raw class would only add a way to
  move bytes that are not TS.
- **Trigger to revisit:** a JVM consumer needs to send or receive bytes
  that are not MPEG-TS over one of these transports.

## JVM per-protocol stats records

- **Status:** Deferred. A JVM shell over `udp://`, `tcp://` or `rist://`
  reports its counters through the scheme-neutral `socketStats()` record;
  the `socketStats()` Javadoc lists which fields each scheme fills. Python
  also has the per-protocol records (`tstrans.udp.SocketStats`,
  `tstrans.tcp.SocketStats`, `tstrans.rist.RistStats`) on its raw
  transports.
- **Why deferred:** the scheme-neutral record carries every counter these
  transports keep; a per-protocol record would repeat them under the
  protocol's own field names.
- **Trigger to revisit:** a JVM consumer that needs a counter by the
  protocol's own field name, or one the scheme-neutral record does not
  carry.

## Bound port of an `srt://` listener shell before its first caller

- **Status:** Deferred in part. Shipped in 0.11.0: the receiving shells'
  `localPort()` / `localAddr()` (JVM) and `local_port()` / `local_addr()`
  (Python) report an `rtp://` receiver's bound port, and an `srt://`
  listener's address once its first caller has connected, beside `udp://`
  and `rist://@…`. Not built: reading the port the kernel picked for an
  `srt://` listener shell on port 0 before that caller connects.
- **Why deferred:** an `srt://` listener shell accepts its one peer inside
  `open`, so the port is known only once a caller has reached it;
  `org.tstrans.srt.Listener.localAddr()` and `tstrans.srt.Listener.local_addr()`
  report a low-level listener's bound address before any accept.
- **Trigger to revisit:** a consumer that opens an `srt://` listener shell
  on port 0 and has to tell its caller the port.

## `org.tstrans.tcp.Transport.intoMuxSender`

- **Status:** Deferred. An accepted TCP connection becomes a `Receiver`, a
  `DemuxReceiver` or a `Sender`; there is no conversion into a `MuxSender`.
- **Why deferred:** nothing muxes onto an accepted connection yet; a server
  that sends TS to a connecting client can mux with
  `org.tstrans.mpegts.Muxer` and send the bytes through `intoSender()`.
- **Trigger to revisit:** a JVM consumer that muxes onto an accepted TCP
  connection.

## Opus in MPEG-TS (tst-core has no Opus stream mapping)

- **Status:** Deferred. The WebRTC mount's `AudioPolicy::PassthroughOpus`
  works on elementary mounts only; `MountConfig::validate` refuses it on a
  `MountKind::Mp2t` mount, and demuxed TS audio is discarded and counted.
- **Why deferred:** the TS demuxer maps MPEG audio, AAC and AC-3 only, so no
  event is one Opus packet to forward. A mount that negotiated an Opus
  track from a TS feed would show a live audio track that never carries a
  packet.
- **Trigger to revisit:** tst-core demuxing Opus in TS (the private-stream
  registration descriptor mapping), or a consumer needing audio from a TS
  feed in the browser.

## WebRTC playback in the C ABI

- **Status:** Deferred. `tst-webrtc` ships in Rust, in Python
  (`tstrans.webrtc`) and in the JVM binding (`org.tstrans.webrtc`);
  `tstrans.h` has no `tst_whep_*` surface and no `TST_HAS_WEBRTC` feature.
  The error-kind table already carries the `WEBRTC_*` rows with C
  projections, so adding the surface changes no kind.
- **Why deferred:** No C consumer has asked for it, and the C binding's
  transport features are opt-in by design; a WHEP server in C would also be
  the first C surface to pull str0m and aws-lc into a C link.
- **Trigger to revisit:** A C consumer asks, or the C-ABI manifest pass
  before 1.0 decides every transport gets a C twin.

## WebRTC ingest (WHIP) and WHIP egress

- **Status:** Deferred. The WebRTC crate is playback only: browsers pull a
  mount over WHEP. There is no WHIP endpoint for a browser or device to
  publish into a mount, and no WHIP client to push a mount out to an SFU or
  a media server.
- **Why deferred:** Ingest needs the receive side of everything the server
  does on the send side (depacketizing, SEI and data-channel KLV
  extraction, an MPEG-TS re-mux), and the RTSP publisher role already
  covers encoder ingest for the STANAG 4609 pipeline.
- **Trigger to revisit:** A consumer needs browser or device publishing, or
  distribution through an SFU.

## WebRTC audio transcoding (AAC to Opus)

- **Status:** Deferred. A mount's audio is dropped (`AudioPolicy::Drop`,
  the default) or passed through as Opus packets the caller already has
  (`AudioPolicy::PassthroughOpus`). The AAC and MPEG audio most MPEG-TS
  feeds carry never reaches a browser.
- **Why deferred:** Transcoding means an AAC decoder and an Opus encoder in
  the tree, native or pure-Rust, with their licences and build matrix; the
  policy enum is `#[non_exhaustive]` so a `Transcode` variant is additive.
- **Trigger to revisit:** A consumer needs audio in the browser from a feed
  that is not already Opus.

## TURN / STUN discovery for WebRTC

- **Status:** Deferred. The server runs ICE-lite and offers host
  candidates only: the bind address plus `advertise=`, or on a wildcard
  bind `advertise=` and loopback, or with no `advertise=` the local address
  the viewer's request arrived on and loopback. It neither discovers its public address
  through STUN nor
  relays through TURN, and offers no ICE over TCP.
- **Why deferred:** A server with a reachable UDP port and a known public
  address needs neither; discovery and relay add a client to the media
  thread's loop and a second network dependency for a deployment class no
  consumer has.
- **Trigger to revisit:** A deployment that cannot set `advertise=` (a
  changing public address, or a NAT that no port mapping reaches).

## WebRTC `advertise=` as a list of IPs or names

- **Status:** Deferred. `advertise=` takes one literal IP address. A server
  that names an address and is reachable on two (a split-horizon deployment
  with an inside and an outside address) offers only one of them, and a
  host name is refused at parse time. A dual-homed host whose viewers reach
  it directly needs no list: a wildcard bind with no `advertise=` offers
  each viewer the address it reached.
- **Why deferred:** One address serves the common NAT case, and every
  candidate the answer carries is checked by every viewer; names would add
  resolution to the bind path.
- **Trigger to revisit:** A split-horizon deployment whose viewers reach
  the server on different addresses that the server cannot see (NAT on both
  sides).

## WebRTC exact media addressing on a wildcard bind

- **Status:** Deferred. A wildcard bind with no `advertise=` offers each
  viewer the address its request arrived on, but the media socket is one
  wildcard UDP socket: a reply leaves by the kernel's route to the viewer,
  with that route's source address. A viewer that reached another address
  of the host (a second address of the same subnet on one interface, or a
  LAN address reached through a VPN that ends on the host) gets replies
  from an address it did not send to, and does not connect. A viewer on the
  host itself connects over loopback and is not affected.
- **Why deferred:** Replying from the address a datagram arrived on needs
  that address for every datagram (`IP_PKTINFO` and its macOS and Windows
  counterparts), which the standard library's sockets do not report: it
  means per-platform socket code or a new dependency in the media loop.
  One address per subnet on each interface, the usual host, needs none.
- **Trigger to revisit:** A deployment whose viewers reach a wildcard-bound
  server on an address that is not the source address of the route back to
  them, and that cannot bind or `advertise=` that address.

## WebRTC IPv4 viewers on a dual-stack `::` bind

- **Status:** Deferred. A `::` bind serves IPv6 viewers. Where the OS makes
  the socket dual-stack, an IPv4 viewer's request and media arrive on
  IPv4-mapped IPv6 addresses, which the media path does not translate: the
  viewer is offered IPv6 loopback only, so a remote one does not connect.
- **Why deferred:** The request that shaped the wildcard bind needed IPv4,
  which a `0.0.0.0` bind serves; mapping addresses in both directions is a
  separate change with its own tests on each OS.
- **Trigger to revisit:** A deployment that has to serve IPv4 and IPv6
  viewers from one server.

## WebRTC Opus RTP timestamps derived from the packet's TOC byte

- **Status:** Deferred. Under `AudioPolicy::PassthroughOpus` the RTP
  timestamp of an Opus packet is its pushed PTS on the 48 kHz clock,
  computed from each PTS on its own. The packet's TOC byte (its frame
  duration) is not read, and no drift between the PTS and the packet
  cadence is corrected.
- **Why deferred:** A source whose PTS is an exact multiple of the frame
  duration (every encoder's normal output) gives the same timestamps
  either way; deriving them from the TOC byte with a resync on drift is a
  second clock to keep right.
- **Trigger to revisit:** An Opus source whose PTS is not an exact multiple
  of the frame duration, visible as audio that drifts or clicks in the
  browser.

## Async KLV PTS on MP2T mounts = the bound frame's PTS

- **Status:** Deferred. A KLV record whose PES carries no PTS (asynchronous
  private-data KLV, the common MPEG-TS shape) reaches an MP2T WebRTC mount
  with PTS 0, binds to the next frame on arrival, and travels with PTS 0 on
  both carriages (the SEI and the `klv` data channel). A page binds records
  to frames by the data-channel message's RTP timestamp or by the frame the
  SEI rides in, never by that PTS, so playback is unaffected; the record's
  own ST 0601 timestamp (tag 2) is the producer time. The interop cell
  `whep/chromium-sei-dc-klv` pins the 0, so a change to the bound frame's
  PTS fails that cell and is re-pinned on purpose.
- **Why deferred:** the demuxer reports a PTS-less PES as 0 and nothing
  downstream can tell it from a real 0.
- **Trigger to revisit:** the demuxer reporting PTS absence, or a consumer
  needing a producer-side PTS on asynchronous records.

## `ManagedTransport` around a segmented publisher

- **Status:** Unsupported. A `MuxSender` over `Segmented<P>` (the HLS
  segment-cutting wrapper) is not supported under `ManagedTransport`.
- **Why deferred:** The cut logic belongs inside the publisher, so a
  managed wrapper sees one transport rather than a cutter in front of it.
  That move is scheduled before 1.0;
  until then the combination is documented as unsupported.
- **Trigger to revisit:** The publisher-side cut logic landing, or a
  consumer that needs reconnecting segmented output earlier.

## Empty reserved config types

- **Status:** Standing choice. Four config types carry no fields today
  and stay `#[non_exhaustive]` so a field can be added without a break.
- **Why deferred:** Removing them and re-adding a type later costs more
  than keeping an empty one; the pre-1.0 policy would allow either.
- **Trigger to revisit:** Maintainer decision; no consumer trigger
  recorded.

## URL schemes are exact lowercase

- **Status:** Deferred. Every transport URL parser matches its scheme
  byte for byte in lowercase (`srt://`, `rtsps://`); `SRT://host` is
  refused as an unknown scheme. The behaviour is documented.
- **Why deferred:** RFC 3986 makes schemes case-insensitive, but a single
  exact form keeps URL dispatch identical across Rust, C, Python and the
  JVM and keeps the shared URL corpus small.
- **Trigger to revisit:** Maintainer decision; no consumer trigger
  recorded.

## `tstrans.h` is not strict ISO C

- **Status:** Deferred. The header declares a frozen struct with no
  members, which strict ISO C does not allow (compilers accept it as an
  extension; `-Wpedantic` reports it).
- **Why deferred:** The struct is part of the frozen ABI, and changing
  its layout is an ABI break.
- **Trigger to revisit:** The 1.0 ABI freeze, where the struct gains a
  member that strict ISO C accepts.

## Windows ownership and ACL checks for native-cache and HLS directories

- **Status:** Deferred. The JVM native-library cache and the HLS output
  directory check owner, mode and symlinks on Unix. Windows applies no
  ACL or reparse-point check, and the cache root's ACL is not hardened.
- **Why deferred:** A per-user temporary directory is the common Windows
  layout. Services that share one temporary directory (LocalSystem) are
  the exposed case, and a correct ACL check needs Windows-specific code
  and runners to prove it.
- **Trigger to revisit:** Pairing the HLS Windows check with the JVM
  cache-root hardening.

## Bounded drain when a RIST sender closes

- **Status:** Deferred. Closing a RIST sender frees librist's queue
  without a final send pass, so packets still queued are lost.
  Flush-then-close races on every platform; callers wait after
  `flush()` before closing.
- **Why deferred:** The drain has to live inside the `tst-rist` close
  (Rust and C) with a documented bound, and the bound is undecided.
- **Trigger to revisit:** A consumer that loses the tail of a RIST
  stream at close.

## Per-viewer WHEP panic containment

- **Status:** Deferred. A panic while serving one WHEP viewer is
  contained around the offer application only; no other part of a
  viewer's handling is wrapped per viewer.
- **Why deferred:** Containing each viewer is a design question for the
  WHEP server (what it reports and does with a viewer ended by a panic).
- **Trigger to revisit:** The WHEP server design, or a panic
  reaching a deployed server.

## Resolved (historical)

Entries whose feature shipped, one line each: the release it landed in and
what closed it. That release's CHANGELOG entry has the detail; nothing below
is a deferral.

### Peer-address decisions at SRT handshake time

Shipped in 0.11.0 as the listener's decider — `SrtListenerBuilder::decider`, shown each caller's stream ID and address at the handshake; see the [SRT guide](/docs/guides/srt.md#deciding-in-code). Not in the bindings; see [SRT listener decider and socket state in the C, Python and JVM bindings](#srt-listener-decider-and-socket-state-in-the-c-python-and-jvm-bindings).

### Stream-ID filtering on `SrtListener`

Shipped in 0.10.0 as listen rules — `SrtListener::rules()`; see the [SRT guide](/docs/guides/srt.md#listen-rules). Not in the C ABI; see [Mount rules and listen rules in the C ABI](#mount-rules-and-listen-rules-in-the-c-abi).

### HLS publisher — SUPPORTED

Shipped 0.3.0 in the `tst-hls` crate, with path traversal (CWE-22), VOD / EVENT serving and the loopback bind default closed and, through `MuxPublisher`, segments opening on PAT and PMT, and on a keyframe when one comes in time (a GOP shorter than the segment duration is not enough); see the [HLS guide](/docs/guides/hls.md#segment-guarantees).

### JVM HLS surface — SHIPPED

Shipped 0.8.0: `org.tstrans.hls` mirrors `tstrans.hls` class for class.

### `klv::st0806` RVT typed layer — SHIPPED

Shipped 0.4.0: the nested (Tag 73) and standalone ST 0806.4 RVT forms, with typed POI / AOI / User Defined sub-sets.

### `no_std` support for `klv`

Shipped 0.1.0 with the tst-core `no_std` baseline; no std-only corner remains under `klv/`.

### Multi-stream `mpegts::mux` — C / JVM binding surface

Shipped 0.1.0: stream handles and `_to` push siblings on the three muxer-owning C handles and the JVM `Muxer`; `Sender` / `RawSender` own no muxer, so they have none.

### AV1-in-MPEG-2-TS binding §3.2 / §3.4 carriage conformance

Shipped 0.1.0: `Av1CarriageMode::Mpeg2TsBinding` is the default and `InteropRawObu` the interop escape hatch, on mux and demux.

### Audio carriage at the `tst-c` C ABI

Shipped 0.1.0: the full audio send surface (caller-framed access units plus one PTS) on every muxing handle and the RTSP mount.

### `pipeline::ext::pairing` — opt-in convenience pairing utility

Shipped 0.1.0 in Rust, Python and the JVM; the C ABI exposure is still deferred — see "`pipeline::ext::pairing` C ABI exposure" above.

### Multi-program demux at the C ABI

Shipped 0.1.0: `PROGRAM_MAP` events and `program_number` on `tst_stream_info_t`.

### Rustdoc lift to docs.rs via `#![doc = include_str!(...)]`

Shipped 0.4.0 in minimal form: every publishable crate ships a README rendered on crates.io and docs.rs; mirroring the `docs/` guides into rustdoc is not planned.

### `SrtListener::accept_timeout` — bounded blocking accept

Shipped 0.1.0; see [`guides/srt.md`](/docs/guides/srt.md) §Blocking semantics.

### Rust-API-only sender pipeline defaults

Shipped 0.1.0: `SrtSocketConfig::{sender,receiver}_defaults` and the merge methods in `tst-srt`; see `docs/guides/srt.md` "Sender / receiver presets".

### Background reconnect — bindings parity (C / Python / JVM) — RESOLVED 2026-08-21

Shipped 0.6.0 (C ABI minor 20): `ReconnectMode::Background` and the send-side reconnect stats in all three bindings; the receive-side residue is "Reconnect counters on `ManagedTransport` stats" above.

### Last-activity-wall-clock gauges per stream (C / Python / JVM) — RESOLVED 2026-08-21

Shipped 0.6.0 (C ABI minor 20): `tst_*_get_stream_last_seen_micros` on six C demux-receiver families (`0` = never seen) and `last_seen_micros` / `lastSeenMicros` on the three Python and JVM receivers (`None` / `null`). Since 0.11.0 the bindings read it as a time type, `last_seen(pid)` (an aware UTC `datetime`) in Python and `lastSeen(int)` (`Optional<Instant>`) on the JVM; the counts are deprecated, removed in 0.12.0.

### Per-stream PMT descriptor surface at the C ABI

Shipped 0.2.0: `tst_mux_config_set_stream_descriptors_for_*` and `tst_stream_info_t.raw_descriptors` (the per-stream `_descriptor` appenders since 0.1.0).

### Pre-emptive close cancellation at the C ABI

Shipped 0.1.0: a `_cancel` entry point on every sender family and receiver handle; since 0.7.0 they read the binding-shared cancel state, and only the first accept of a blocking `_open_listener` stays uncancellable.

### Subtitle carriage at the `tst-c` C ABI

Shipped 0.1.0: one stream constructor per subtitle codec family and the push / send surface on every muxing handle and the RTSP mount.

### Multi-cell fragmented metadata AU cells

Shipped 0.1.0: the demuxer reassembles fragmented AU cells per H.222.0 §2.12.4.2 (typed `MultiCellAuReason` failures, `DemuxerConfig::au_cell_cap_per_pid`); mux-side fragmented output stays out of scope.

### Windows MSVC runtime tests — RESOLVED 2026-05-29

Shipped 0.1.0: windows-msvc runs the runtime suite (the blocker was a `SRTO_LINGER` struct-size bug, fixed per platform) and gates CI since 2026-05-30; RIST on Windows was un-gated 2026-07-26 (librist 0.2.18); IPv6 multicast is "Windows: IPv6 multicast receive" above.

### RTSP server/client deferred test surface (`#[ignore]`d)

Shipped 0.1.0: no `#[ignore]` remains under `crates/tst-rtp/tests`.

### Python-side subtitle muxing

Shipped 0.1.0: `MuxerProgramConfigBuilder.add_subtitle(pid, codec_config)` takes the four `tstrans.mpegts` subtitle config dataclasses.

### RTP H.264 depayloader (RFC 6184)

Shipped 0.3.0 in Rust, Python and the JVM (packetization modes 0 and 1); the rest of RFC 6184 is the C receiver, elementary sender, mode 2 and jitter-buffer entries above.

### RTP receive-deadline bindings parity (C / Python / JVM) — RESOLVED 2026-08-21

Shipped 0.6.0: `?recv_timeout=` on the C RTP opens (expiry = `TST_E_BUFFER_FULL`) and per-call deadlines with a typed kind (`BACKPRESSURE` since 0.7.0) in Python and the JVM.

### `ManagedRecvTransport::max_payload` during reconnect

Shipped 0.3.0: the deliverable ceiling is cached from the last live inner transport.

### Recv-side `pkt_size` knob (inert since the recv-ceiling change)

Shipped 0.3.0: removed from every receive builder and binding; receive URLs reject `?pkt_size=` with a teaching error.

### Python/JVM `tracing` diagnostics bridge + structured stream-end reason — RESOLVED 2026-08-21

Shipped 0.6.0 (C ABI minor 20 for `TstStreamEndReason`): the opt-in `TSTRANS_LOG` bridge and `end_reason()` / `end_detail()` in Python and the JVM; the managed-SRT end-reason mirrors followed in 0.7.0. See [troubleshooting.md](/docs/troubleshooting.md#why-did-my-rtsp-stream-end).

### RTSP keepalive response handling — RESOLVED

Shipped 0.4.0 for TCP-interleaved sessions: keepalive responses are consumed where reads happen (a 401 refreshes the challenge, a 454 marks the session dead), which also ended the TCP-interleaved session death after `CTRL_QUEUE_BOUND + 1` pings; the cadence retunes to the server's `Session` timeout. Since 0.11.0 UDP sessions are covered too: the client's thread reads the control connection all the time, on every session and before SETUP, so a 401 or 454 to a ping is handled without a request in flight and the replies no longer accumulate in the control socket.

### URL parser: strict percent-encoding validation

Shipped: every URL parser decodes query keys and values with the shared `tst_core::url::common::percent_decode`, which rejects a truncated or non-hex escape (`%2`, `%XY`) and escapes that decode to invalid UTF-8 with `UrlError::BadPercentEncoding` (`SrtUrlError::Syntax` on `srt://`). `+` is not decoded as a space; it stays a literal `+`.

### `TcpListener` cross-thread cancel

Shipped 0.7.0: `TcpListener::cancel_handle()` and `close()`.

### Cross-thread receive cancellation for UDP / RIST — RESOLVED 2026-09

Shipped 0.7.0: `UdpCancelHandle` / `RistCancelHandle` on all four transports, Python `CancelHandle`s, and the C `_cancel` entry points below.

<a id="c-abi-cancel-entry-points-for-tcp-udp-rist-transports--resolved-2026-09-arc-2-r4-abi-022"></a>

### C ABI cancel entry points for `tcp://`, `udp://`, `rist://` transports — RESOLVED 2026-09 (ABI 0.22)

Shipped 0.7.0 (C ABI minor 22): non-freeing `tst_{tcp,udp,rist}_*_cancel` on every handle; a parked call returns `TST_E_CLOSED`.

<a id="muxsenderfinish-bindings-parity--resolved-2026-09-arc-2-r3--debt-14-abi-022"></a>

### `MuxSender::finish` bindings parity — RESOLVED 2026-09 (ABI 0.22)

Shipped 0.7.0 (C ABI minor 22): `finish()` on every C, Python and JVM mux sender; `FileTransport::finish` stays Rust-only.

### `SrtSocket::close` Result-type cleanup

Shipped 0.8.0: `tst_srt::SrtSocket::close` and `SrtListener::close` are infallible.

### `MaxBandwidth` variant naming vs libsrt sentinels

Shipped 0.8.0: renamed `InputRelative` (0) and `Infinite` (−1); a stale use fails to compile.

## End reason on the managed byte receivers

- **Status:** Deferred. A reconnecting `Receiver` / `RawReceiver` over
  `ManagedRecvTransport` answers `None` for `end_reason()`, and the C
  managed byte receivers have no end-reason getter at all; the managed demux
  receiver records its own.
- **Why deferred:** the managed demux receiver owns a recorder with
  reconnect semantics, where an inner `TransportFailed` triggers a
  reconnect instead of ending the stream. Forwarding the inner transport's
  handle would contradict that.
- **Trigger to revisit:** a consumer of the C managed byte receiver asks
  for an end reason.

## srt clean-close end reason

- **Status:** Deferred. An `srt://` shell reads `BROKEN` on the first
  receive after the peer closes, then `END_OF_STREAM`; a `tcp://` shell
  reads `END_OF_STREAM` at once.
- **Why deferred:** libsrt reports a peer's close as a broken link and has
  no clean-EOF signal, so the shell cannot tell it from a failure.
- **Trigger to revisit:** libsrt exposing the close reason, or a consumer
  needing `END_OF_STREAM` on srt.

### `?pkt_size=` URL knob for the C TCP openers

Shipped 0.9.0: `tcp://` and `tcps://` URLs accept `?pkt_size=N`, and so do `rist://` URLs; a value outside the bound is refused with a URL error.
