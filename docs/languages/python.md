# Python bindings (`tstrans`)

> **Who this is for:** You write Python and want to inspect, build,
> stream, or receive MPEG-TS + KLV — offline files *and* live transports
> (UDP, TCP, RTP/RTSP, SRT, RIST).

> **You will learn:**
> - How to install `tstrans` (with or without the pandas extra)
> - How to read a `.ts` file and inspect typed `DemuxEvent` items in ~5 lines
> - How to build a `.ts` file by pushing video + KLV through the `Muxer`
> - How to encode and decode all 4 MISB KLV sets (ST 0601 / 0102 / 0605 / 0903), plus ST 0806 RVT, ST 1010 SDCC error covariance, and the ST 0805 KLV → CoT conversion layer
> - How to send and receive live MPEG-TS over UDP, TCP, RTP/RTSP, SRT, and RIST
> - How to pair video with synchronized KLV via `tstrans.pipeline.Pairer`
> - How to serve a stream to browsers over WebRTC (WHEP) with `tstrans.webrtc`
> - How to drive bulk KLV → pandas DataFrame ETL with the optional `[pandas]` extra
> - The Python-specific gotchas: GIL release, dataclass strictness, optional extras
> - How this binding differs from the Rust core

Start with installation and the first file examples below. For a specific
task, jump to:

- [Read a stream and handle events](#first-receive).
- [Edit metadata while copying video unchanged](#transmux-edit-metadata-copy-everything-else).
- [Send or receive over SRT](#srt-transport-tstranssrt),
  [RTP/RTSP](#rtp-transport-tstransrtp), or [UDP, TCP, and RIST](#udp--tcp--rist-transports).
- [Publish HLS](#hls-publisher-tstranshls).
- [Play a stream in a browser over WebRTC](#webrtc-playback-tstranswebrtc).
- [Pair video with metadata](#pipeline-pairing-tstranspipelinepairer).
- [Analyze data with pandas and NumPy](#pandas--numpy-adapters).

## Install

Install the package from PyPI:

```bash
pip install tstrans
```

Optional extras:

```bash
pip install 'tstrans[pandas]'   # pandas DataFrame adapters + NumPy snapshot views
```

**Python 3.11 or later is required.** To work from a source checkout,
build the wheel with `maturin` or run `maturin develop` in `bindings/python/`.

The compiled extension is imported as `tstrans._native`. Public API lives
on `tstrans` and its topic submodules — `tstrans.io`, `tstrans.mpegts`,
`tstrans.klv`, `tstrans.codec`, the live-transport modules `tstrans.srt`,
`tstrans.rtp`, `tstrans.udp`, `tstrans.tcp`, `tstrans.rist`, the
`tstrans.pipeline` pairer, and the optional `tstrans.pandas`. Don't reach
into `tstrans._native` directly; it may reorganize between versions.

Wheels ship the UDP, TCP, RTP/RTSP, SRT, RIST, and HLS surfaces
on by default. Wheels for Linux x86_64 (manylinux) and macOS arm64 are
required release artefacts; Linux aarch64 and Windows wheels are built on a
best-effort basis. On Intel macOS, `pip` installs the source distribution and
builds it locally, which needs a Rust toolchain plus the build prerequisites
in [Prerequisites](/docs/start/quickstart.md#prerequisites). The HLS publisher
(`tstrans.hls`) imports out of the box from a published wheel (see
[HLS publisher](#hls-publisher-tstranshls) below); it is unavailable only
in a `--no-default-features` source build that omits `hls`.

## Hello world

Use an existing MPEG-TS file named `capture.ts` (or change the path below).
This prints the type of each event as the file is read:

```python
import tstrans

for event in tstrans.io.parse_file("capture.ts"):
    print(type(event).__name__)
```

## First send

Write H.264 video and KLV metadata to a `.ts` file. Supply `nal_bytes` as
`bytes` containing one complete Annex-B access unit from your encoder. The
snippet creates a KLV record with a fixed test timestamp; in an application,
populate that record from your metadata source.

```python
from tstrans.klv import UasDatalinkLs, encode_uas_datalink
from tstrans.mpegts import (
    KlvStreamType,
    Muxer,
    MuxerConfigBuilder,
    MuxerProgramConfigBuilder,
    Pts90khz,
    VideoCodec,
)

prog = (
    MuxerProgramConfigBuilder(program_number=1, pmt_pid=0x100)
    .add_video(0x101, VideoCodec.H264)
    .add_klv(0x102, KlvStreamType.SYNCHRONOUS_METADATA, carries_pts=True)
    .build()
)
cfg = MuxerConfigBuilder().add_program(prog).build()
m = Muxer(cfg)
klv_bytes = encode_uas_datalink(UasDatalinkLs(timestamp_us=0))

with m.write_file("out.ts") as proxy:
    proxy.push_video(nal_bytes, pts=Pts90khz.from_raw(900_000))
    proxy.push_klv(klv_bytes, pts=Pts90khz.from_raw(900_000))
```

`write_file` returns a context manager. Call `push_*` on the `proxy` yielded
by the `with` statement so that each push writes its output to the file.
Leaving the block flushes and finalizes the file automatically.

The muxer's PCR runs 100 ms behind each access unit's decode time;
`MuxerConfigBuilder.pcr_lead_ms(ms)` sets another lead (`0..=1000`).
A producer that replaces another on one channel can set the PAT's
`transport_stream_id(id)` (default 1) and `psi_version_base(v)` (`0..=31`,
default 0), the version the PAT and every PMT start at, so that a receiver
reads its tables as new.

When you need the TS bytes in memory rather than writing to a file, use
`Muxer.pull()` directly. `pull` fills a preallocated `bytearray` and
returns the number of bytes written; drain it in a loop until `pull`
returns 0:

```python
buf = bytearray(188 * 64)   # preallocate one chunk

m.push_video(nal_bytes, pts=Pts90khz.from_raw(900_000))
m.push_klv(klv_bytes, pts=Pts90khz.from_raw(900_000))

packets: list[bytes] = []
while (n := m.pull(buf)) > 0:
    packets.append(bytes(buf[:n]))
```

For the common file-write case, `write_file` (returning a `MuxerFileSink`)
is the canonical path — no manual `pull` loop needed.

`Muxer.reconfigure(config)` swaps the program list of a running muxer, to
add or drop a program or a stream without restarting the output:

```python
m.reconfigure(
    MuxerConfigBuilder()
    .add_program(prog)  # program 1 survives: same handles, no CC jump
    .add_program(
        MuxerProgramConfigBuilder(program_number=2, pmt_pid=0x200)
        .add_video(0x201, VideoCodec.H264)
        .build()
    )
    .build()
)
[cam2] = m.video_handles_for_program(2)
```

Programs match by number and streams by PID: a stream whose PID, stream
type and codec are unchanged keeps its handle, continuity counter and
timers, and the next push carries the new PAT and PMTs. A removed stream's
handle raises `MuxError(INVALID_USAGE)` until a later `reconfigure` reuses
its slot, so re-read handles after each call. A config the call refuses (a PID
that moved program or changed codec, a moved PMT PID, a moved PCR PID while
the old PCR stream stays in the program, a different muxer-wide setting)
raises `MuxError(CONFIG_INVALID)` and leaves the running config and every
handle unchanged. Removing the PCR stream in the same call lets the PCR move
to another stream of the program; its clock carries on.

The muxing shells take the same change for their one program:
`MuxSender.reconfigure(program_config)` on `shells.MuxSender` (also the one
`RtspPushSession.into_mux_sender()` returns) and on `srt.ManagedMuxSender`.
The same rules apply, and `video_handle()` … `data_handle()` then return the
handles of the new configuration:

```python
with MuxSender.open("tcp://127.0.0.1:7000", prog) as tx:
    tx.send_video(nal, pts=Pts90khz.from_raw(0), key_frame=True)
    tx.reconfigure(
        MuxerProgramConfigBuilder(program_number=1, pmt_pid=0x100)
        .add_video(0x101, VideoCodec.H264)  # survives: same handle, no CC jump
        .add_klv(0x102, KlvStreamType.SYNCHRONOUS_METADATA, carries_pts=True)
        .build()
    )
    tx.send_klv(klv, pts=Pts90khz.from_raw(0))  # tx.klv_handle() is no longer None
```

`reconfigure` holds the sender as a send does, with the GIL released: it
first writes what an earlier failed send left, so it can wait in the
transport, and a `close()` on another thread ends it with `CLOSED`. A
refused config raises `MuxError(CONFIG_INVALID)` and changes nothing.

## First receive

Demux a file and dispatch on typed events with a `match` statement:

```python
from tstrans.io import parse_file
from tstrans.mpegts import DemuxEvent

for event in parse_file("capture.ts"):
    match event:
        case DemuxEvent.ProgramMap(programs=pms):
            print(f"PSI: {len(pms)} programs")
        case DemuxEvent.Video(pts=p, codec=c, raw=b) as ev:
            # raw-first: `raw` is the exact encoded access unit. Splitting
            # it into typed NAL/OBU units is opt-in via `ev.parse()`.
            print(f"Video {c.name} pts={p.ms}ms len={len(b)} units={len(ev.parse())}")
        case DemuxEvent.Metadata(pts=p, payload=b):
            print(f"KLV pts={p.ms}ms len={len(b)} (use tstrans.klv to decode)")
```

For a quick summary without iterating every event, use `probe`:

```python
from tstrans.io import probe

r = probe("capture.ts")
print(r.video_codecs, r.audio_codecs, r.has_klv)
```

To pull typed KLV records directly:

```python
from tstrans.io import extract_klv
from tstrans.klv import UasDatalinkLs, parse_klv_universal

# Iterate typed KLV records from a .ts file
for pts, record in extract_klv("capture.ts", parsed=True, with_pts=True):
    if isinstance(record, UasDatalinkLs):
        pos = record.sensor_position()
        if pos is not None:
            print(
                f"{pts.ms}ms platform={record.platform_designation} "
                f"@ {pos.lat_deg:.5f},{pos.lon_deg:.5f} "
                f"alt={pos.alt_m:.1f}m {record.sensor_position_datum().name}"
            )

# Or dispatch a single record by UL
record = parse_klv_universal(raw_klv_bytes)
# record is UasDatalinkLs | SecurityLs | PrecisionTimeStampPack | VmtiLs | None
```

A composite view's height is above the ellipsoid whenever the record
carries an ellipsoid item (Item 104 or 75 for `sensor_position()`,
Item 78 for `frame_center()`) and above mean sea level otherwise:
`sensor_position_datum()` and `frame_center_datum()` return
`AltitudeDatum.HAE` or `AltitudeDatum.MSL`, and `None` exactly when the
view is `None`. The views follow the Rust crate's rules (see
[guides/klv.md](/docs/guides/klv.md#typed-st-0601--uasdatalinkls)).

A standalone VMTI packet (VMTI on its own KLV PID) is decoded with
`decode_vmti_standalone(buf, strict=False)`, which reads the label and
the BER length and verifies the checksum; `decode_vmti` takes an
embedded body (ST 0601 Item 74).

For the common ST-0601-only case there is a dedicated iterator that
also carries each record's file-order KLV index (it counts every KLV
event, so indices line up with a later re-mux pass over the same
file), and the typed sets support copy-update via `with_()` — they
are frozen dataclasses, so attribute assignment raises
`FrozenInstanceError`:

```python
from tstrans.io import iter_uas_datalink

for pts, klv_index, record in iter_uas_datalink("capture.ts"):
    corrected = record.with_(sensor_lat_deg=33.5)  # frozen → copy-update
```

KLV demux events decode in place too: `ev.parse()` on a
`DemuxEvent.Metadata` dispatches by universal label — the KLV counterpart
of the raw-first `Video.parse()` / `Audio.parse()`.

All 4 MISB typed sets (ST 0601 UAS Datalink, ST 0102 Security,
ST 0605 Precision Time Stamp, ST 0903 VMTI) decode with the same
semantics as the Rust crate: lenient mode tolerates broken input and
accumulates per-field errors on `.field_errors`; strict mode raises
`tstrans.exceptions.KlvError`. Symmetric encoders (`encode_*` (lenient default) /
`encode_*_strict_compliance` (opt-in strict)) round-trip parsed records
back to wire bytes.
See the `tstrans.klv` module docstring for the full type listing.

### RVT, SDCC error covariance, and KLV → CoT (ST 0806 / ST 1010 / ST 0805)

Three more typed layers ship alongside the core four: `decode_rvt` /
`decode_rvt_standalone` (+ `encode_rvt` / `encode_rvt_standalone`) for the
ST 0806.4 Remote Video Terminal Local Set (`UasDatalinkLs.rvt` carries the
pass-through Tag 73 bytes); `decode_sdcc_flp` / `encode_sdcc_flp_mode2` for
the general-purpose ST 1010.3 SDCC-FLP error-covariance pack (ST 0601 Tag
102 embeds one occurrence per `UasDatalinkLs.sdcc_flps` entry); and the
one-way `platform_position_xml` / `sensor_point_of_interest_xml` ST 0805.1
KLV → Cursor-on-Target conversion, configured via the `CotConfig` dataclass
(a plain `dataclasses.dataclass`, not a PyO3 type — same pattern as
`DemuxerConfig`). `CotConfig.producer` is an XML attribute *name* stamped
into `<detail><_flow-tags_ .../>`: an ASCII letter or `_` followed by
letters, digits, `_`, `.` or `-`, not starting with `xml`; any other
value raises `ValueError`. A string that XML 1.0 cannot carry raises
`ValueError` too, so every returned document parses. Pass
`require_hae=True` (keyword-only) to either converter to raise
`ValueError` instead of writing an MSL height as the HAE when
`CotConfig.geoid_undulation_m` is not set.

```python
from tstrans.klv import decode_rvt, decode_sdcc_flp, platform_position_xml

if record.rvt is not None:
    rvt = decode_rvt(record.rvt)  # ST 0601 Tag 73 pass-through bytes
    for poi in rvt.points_of_interest:
        print(poi.number, poi.text)

for field in record.sdcc_flps:
    m = decode_sdcc_flp(field.bytes)
    print(m.matrix_size, m.std_devs)

# generated_us is keyword-only and required — no wall-clock sampling,
# see the determinism note in guides/klv.md.
xml = platform_position_xml(record, generated_us=generated_us)
```

`decode_rvt` / `decode_sdcc_flp` raise `tstrans.exceptions.KlvError` on
malformed bytes, same as the core four. `platform_position_xml` /
`sensor_point_of_interest_xml` raise `ValueError` (not `KlvError`) when a
required source KLV tag is absent from `record` or was sent as "no value"
(an Item 104 sent as an IMAPB special ends the platform height's chain).

### DemuxEvent variant reference

The full `DemuxEvent` class hierarchy for `match`/`isinstance` dispatch:

```python
from tstrans.mpegts import Demuxer, DemuxerConfig, DemuxEvent

with open("capture.ts", "rb") as f:
    ts = f.read()

# For files larger than 4 MiB, use the chunk-and-drain loop (see below)
# rather than a single feed() call.
d = Demuxer()
CHUNK = 188 * 1024
for i in range(0, len(ts), CHUNK):
    d.feed(ts[i : i + CHUNK])
    while (ev := d.next_event()) is not None:
        match ev:
            case DemuxEvent.ProgramMap():
                pass  # topology; build config from this if re-muxing
            case DemuxEvent.Video():
                pass  # SamplePayload::Video — raw AU; ev.parse() → NALs/OBUs
            case DemuxEvent.Audio():
                pass  # SamplePayload::Audio — raw frames; ev.parse() → typed
            case DemuxEvent.Subtitle():
                pass  # SamplePayload::Subtitle
            case DemuxEvent.Metadata():
                pass  # KLV — both sync AU-cell and async bare-LS land here
                      # DemuxEvent.Klv is a deprecated alias; prefer .Metadata
            case DemuxEvent.UnknownSample():
                pass  # unrecognized stream_type; verbatim PES payload
            case DemuxEvent.Discontinuity():
                pass  # CC jump or PES overflow on a PID
            case DemuxEvent.NonConformant():
                pass  # spec violation tolerated in lenient mode
            case DemuxEvent.ReconnectDiscontinuity():
                pass  # injected only by ManagedDemuxReceiver after reconnect
d.flush()
while (ev := d.next_event()) is not None:
    pass  # drain trailing AU (unbounded-PES_packet_length)
```

**Sync-ingress ceiling.** `Demuxer.feed()` buffers incoming bytes
in a pre-sync scan window capped at **4 MiB** by default. A single
`feed()` call with a file larger than that cap will raise
`DemuxError` before any events appear. The chunk-and-drain loop above
avoids this regardless of file size. To raise the cap instead (for
small files where a single-call approach is preferred):

```python
from tstrans.mpegts import Demuxer, DemuxerConfig

d = Demuxer(DemuxerConfig(sync_buf_cap=64 * 1024 * 1024))  # 64 MiB
```

**Continuous timestamps across the 33-bit rollover.** `DemuxerConfig.unwrap_timestamps`
(default `False`) opts a `Demuxer` into unwrapping the raw 33-bit 90 kHz
PTS/DTS onto a continuous per-program timeline instead of emitting the raw
wire value (which wraps every ~26.5 h):

```python
from tstrans.mpegts import Demuxer, DemuxerConfig

d = Demuxer(DemuxerConfig(unwrap_timestamps=True))
```

Each sample's signed wrap-aware delta accumulates onto the previous
unwrapped value for its PID, so a genuine out-of-order arrival steps back
by its true distance instead of being mistaken for another wrap. PIDs of
the same program share one running clock and stay directly comparable
across the rollover — this is what lets a consumer pair KLV to video by
PTS on a long-running stream — while independent programs are never
cross-anchored. The accumulators reset alongside the rest of the per-PID
parse state on a sync reset, so a `ManagedDemuxReceiver` reconnect (see
below) restarts the unwrap timeline from the next `ProgramMap`.

## Transmux: edit metadata, copy everything else

`tstrans.io.transmux` bridges a demuxer and a muxer: iterate the source's
events and write back the ones to keep. Video/audio are copied
byte-for-byte via their raw encoded AUs; KLV can be substituted — pair
with `tstrans.klv.patch_uas_datalink` for byte-faithful tag edits. The
output muxer is built lazily from the first `ProgramMap`, so the
source's program topology (PIDs, codecs, program number) is reproduced.

```python
import tstrans.io as tio
from tstrans import klv
from tstrans.mpegts import DemuxEvent

with tio.transmux("in.ts", "out.ts", atomic=True) as tx:
    for ev in tx:
        if isinstance(ev, DemuxEvent.Metadata):
            patched = klv.patch_uas_datalink(
                ev.payload, {"frame_center_lat_deg": 37.7749}
            )
            tx.write_klv(ev, patched)
        else:
            tx.write(ev)  # video/audio copied byte-for-byte
```

Strict by default: streams the muxer cannot represent (DVB
subtitling/teletext, and unknown streams of the six stream types H.222.0's
Table 2-34 names as carrying sections: 0x05, 0x13, 0x16, 0x2C, 0x2F, 0x30)
raise `MuxError` naming the offenders (other section-carried types, the
DSM-CC types 0x0A to 0x0D and 0x17 to 0x19 and SCTE 35's 0x86, are copied
as PES data streams); a config error tied to one PID also sets `MuxError.pid`.
A synchronous KLV event's `metadata_service_id` is passed on, so the
output's AU cells carry the service id the copied PMT entry declares; a
source whose cells carry an id its PMT does not declare makes `transmux`
raise `MuxError` (INVALID_USAGE) at the first such unit.
Other private/application data streams (unknown stream types) pass through
byte-faithfully: `MuxerConfig.from_program_map` reproduces their PMT
entry (raw stream_type byte + descriptor loop verbatim) and each
`DemuxEvent.UnknownSample` payload is re-emitted as-is via
`push_data_to`. Re-muxed data streams always carry PTS and the
demuxer substitutes 0 for a PTS-less source PES, so a source sample
with no PTS re-emerges with a literal PTS of 0.
Pass kinds in `drop=` (e.g. `drop=(StreamKindTag.UNKNOWN,)`) to
exclude streams instead; their events are then skipped by `write`. Only
single-program sources are supported (a second program raises
`ValueError`).
`atomic=True` writes through a same-directory `*.partial` temp file and
`os.replace`s it into place only on clean exit, so no partial output can
appear at the destination. A failed promotion removes the `*.partial`.
Without `atomic=True`, a `dst` that is `src` (or a link to it) raises
`ValueError` instead of truncating the source; the check runs at construction
and again when the output opens, so an alias created in between is caught too.

## SRT transport (`tstrans.srt`)

`tstrans.srt` wraps `tst_pipeline`'s `Sender` / `Receiver` over an SRT
transport plus the low-level `tst_srt` `Builder` / `Socket` / `Listener`,
for streaming pre-muxed MPEG-TS bytes over SRT. Use the raw `Sender` /
`Receiver` when you already hold TS bytes (e.g. from a `Muxer` or a file);
use the `MuxSender` / `DemuxReceiver` convenience shells (next section) to
push elementary streams directly. SRT ships in published wheels
(default-on).

`SrtError` and `SrtErrorKind` live in `tstrans.exceptions`, **not** in
`tstrans.srt` (the same pattern as `tstrans.rtp`):

```python
from tstrans.exceptions import SrtError, SrtErrorKind
```

### Sender hello

Caller mode is the default when `?mode=` is omitted. URL query parameters
(`passphrase`, `latency`, `streamid`, `mss`, `payloadsize`, …) apply
from the SRT URL:

A passphrase must be 10 to 80 bytes, and the receiver must be
configured with the same one (`example-shared-secret` here):

```python
from tstrans.shells import Sender

# mode=caller is the default when ?mode= is omitted.
with Sender.open("srt://host:9000?mode=caller&passphrase=example-shared-secret") as tx:
    tx.send_bytes(ts_bytes)   # pre-muxed TS bytes, any length
    tx.finish()               # send what is left; raises if something was lost
```

`send_bytes` accepts a bytes-like payload of any length; the sender frames
it into 7-packet (1316-byte) SRT bundles internally. Call `flush()` after
the last push to emit a partial bundle, or end with `finish()`: it
flushes, closes the transport without cancelling first and raises the
flush's error, so a transport that queues (an RTSP push) writes what it
holds. Both send a stream of any length that has been aligned since its
first byte, one or two packets included. `finish()` also makes one last
pass over what the sender holds (good packets behind damage are sent once
three consecutive packet starts read `0x47`: two whole packets and the
first byte of a third are enough) and then raises `INPUT_MALFORMED` (the
transport's class) if bytes are left that it could not send as whole TS
packets: a partial last packet, packets behind damage that fewer than
three sync bytes confirm, bytes that are not TS. A `flush()` early in a stream that only looks aligned (a `0x47`
at offset 0, and at 188 when more is held, in front of bytes off that
grid) sends those 188 or 376 bytes although they are not packets and
loses the real packets that start inside them, one for 188 bytes and two
for 376 (and one more for each further 188 non-packet bytes a later push or
flush sends before the sender resyncs); it never happens without a flush or
`finish()` inside the first 376 bytes.
`socket_stats()` returns the
scheme-neutral 16-field `SocketStats`; `srt_stats()` returns the
libsrt-rich `SrtStats` (estimated bandwidth, symmetric send/recv-side loss
split).

### Receiver hello

`Receiver.open` does a one-shot bind + accept (listener mode). Each
`recv_bytes()` returns one 188-byte TS packet (its `max_len` argument is
ignored: `Receiver.recv_bytes(max_len=...)` and
`ManagedReceiver.recv_bytes(max_len=...)` warn `DeprecationWarning`, and
the argument is removed in 0.12.0):

```python
from tstrans.shells import Receiver
from tstrans.exceptions import SrtError, SrtErrorKind

with Receiver.open("srt://:9000?mode=listener") as rx:
    try:
        while True:
            pkt = rx.recv_bytes()   # one 188-byte TS packet per call
            ...                     # process pkt
    except SrtError as e:
        # CLOSED (a cancel or close) and BROKEN (a wire failure) both
        # end the stream; anything else is a real fault.
        if e.kind not in (SrtErrorKind.CLOSED, SrtErrorKind.BROKEN):
            raise
```

A receiving shell hands out packets once four sync bytes 188 bytes apart
have confirmed the alignment. When the transport ends it first delivers the
one to three whole packets it still holds, if every packet boundary present
reads `0x47` (the first byte of a trailing partial packet included): a
stream of one to three packets arrives, and so does the tail after a
mid-stream resync when the receiver had found its start. They come before
the end is reported, also when the transport ends with a `BROKEN` error.
A cancel (`cancel_handle().cancel()`) or `close()` refuses every call after
the one it interrupted, so at a cancel you get at most the first of those
packets, and none after `close()`; the peer's end, a `BROKEN` transport and
a managed receiver's give-up deliver all of them.

The receiving shells (`Receiver`, `DemuxReceiver`) report the address
their open bound: `local_addr()` is `(host, port)` and `local_port()` its
port, for a `udp://`, `rist://@` or `rtp://` bind (the kernel's port when
the URL named 0) and for an `srt://` listener once its caller connected.
They answer `None` for a shell with no address of its own to report: a
`tcp://` / `tcps://` receiver (caller or listener) and every receiver not
made by `open` (from an RTSP session, a publish mount, `srt.Socket` or
`tcp.Transport`). They never wait behind a receive in progress, and raise the
transport's `CLOSED` once the shell is closed. For `srt://` the port is
known only after the accept, so port 0 cannot tell a caller where to
dial: use the low-level path below for that.

### Builder → Socket low-level path

When you need the listener's bound port (e.g. binding to an ephemeral
`:0`), drive the `Builder` → `Listener` → `Socket` path. A `Socket` is
consumed by exactly one of `into_sender()` / `into_receiver()` /
`into_mux_sender(program_config)` / `into_demux_receiver(demux_config=None)`:

```python
from tstrans.srt import Builder

# Caller side: connect, then turn the socket into a Sender.
with Builder("srt://host:9000").caller().latency_ms(200).connect() as sock:
    with sock.into_sender() as tx:
        tx.send_bytes(ts_bytes)
        tx.finish()   # sends what is left and reports a loss

# Listener side: bind an ephemeral port, read it back, accept one peer.
with Builder("srt://127.0.0.1:0?mode=listener").listener().listen() as listener:
    host, port = listener.local_addr()
    print("listening on", port)
    sock = listener.accept()          # blocks for the first peer
    with sock.into_receiver() as rx:
        pkt = rx.recv_bytes()
```

The `Builder` mode setters (`.caller()` / `.listener()`) set only the
Python-side mode; `.listen()` still requires `?mode=listener` in the URL.
URL-provided values win over kwargs / setters. A `Listener` is iterable —
iterating yields accepted `Socket`s until `cancel_handle().cancel()` stops
it.

`Builder.connect_timeout_ms(ms)` (URL key `conntimeo`) is the budget for the
whole connect, shared across the addresses the host resolves to.
`Builder.peer_idle_timeout_ms(ms)` (URL key `peeridletimeo`) is how long a
connected peer may stay silent; libsrt does not detect a silent peer sooner
than about 5 s, whatever the value. The [SRT guide](/docs/guides/srt.md)
has the detail.

`x-silentpeertimeout=<ms>` (1000 to 2147483) on the URL of
`srt.ManagedSender.from_url` or `srt.ManagedMuxSender.from_url` arms
silent-peer detection (Provisional): when the peer has answered none of
the sender's sends for that window, the sender abandons the connection
and reconnects under its policy, instead of waiting for libsrt's own
break. The window must be longer than the link's round trip plus its
jitter: with a shorter one every new connection is abandoned before its
first answer arrives, and a working link reconnects for ever (or gives
up at `max_attempts`); a window at or above libsrt's own break (about
5 s) never fires first. Managed senders only: a value outside the range, a managed
receiver, `shells.Sender.open` / `shells.Receiver.open` on an `srt://`
URL, and the low-level `Builder.connect()` / `listen()` refuse the key
with `SrtError` kind `CONFIG_INVALID` naming it. What a trip loses and
the limits are in
[Detecting a silent peer](/docs/guides/srt.md#detecting-a-silent-peer).

### Listen rules

`listener.rules()` returns a `ListenRules` handle that decides each caller
during the SRT handshake, keyed by the exact stream ID. The default rule is
accept, so a listener you never touch behaves as before. Take the handle
before you block in `accept()`; it is safe to edit from any thread while
another thread is parked there.

```python
from tstrans.srt import Builder, ListenRule, RejectReason

with Builder("srt://127.0.0.1:9000?mode=listener").listener().listen() as listener:
    rules = listener.rules()
    rules.set("publish:amber", ListenRule.accept_with("amber-secret-1"))
    rules.set_default(ListenRule.reject(RejectReason.NOT_FOUND))
    sock = listener.accept()
    # One live publisher per name: refuse the next caller using it.
    if sid := sock.stream_id():
        rules.set(sid, ListenRule.reject(RejectReason.CONFLICT))
```

`rules.remove(stream_id)` returns whether a rule existed, `rules.clear()`
drops every explicit rule, and `len(rules)` counts them. `ListenRule.reject`
takes a code of 1000 or more (`ValueError` below that);
`user_defined(code)` builds an application code of 2000 or more. `set` and
`set_default` raise `SrtError(CONFIG_INVALID)` for a bad passphrase, a reject
code above 2147482647 (which libsrt cannot send), or a NUL byte in a stream
ID or rule key. Every `ListenRules` method raises `SrtError(CLOSED)` once the listener is closed or cancelled, and so does `listener.rules()` itself (also while `close()` runs). A rule installed after
`accept()` returns does not cover a caller whose handshake already
completed, so keep your own check after `accept()` when it matters. A
refused caller's connect fails with `SrtError(CONNECT_FAILED)`, with the
reason name in the message and typed in `err.reject_reason`: a
`RejectReason` member for a code it names (libsrt's own `0..=17`, such as
`BAD_SECRET` for a wrong passphrase, and the predefined ones), the bare
`int` for an application code, `None` for an error that is not a reject.
The listener never hands a refused caller to `accept()`, so its side sees
no reason; the managed opens retry a reject and report none. The semantics, including the passphrase and
key-length rules, are those of the Rust listener in the
[SRT guide](/docs/guides/srt.md#listen-rules).

`AccessControl.parse(stream_id)` reads the `#!::` stream-ID form. It exposes
`user`, `resource`, `host` and `session` (each `None` when absent), `kind` and
`mode` as plain strings, `get(key)` for any key and `items()` for every pair.

```python
from tstrans.srt import AccessControl

ac = AccessControl.parse("#!::u=alice,r=cam1,m=publish")
print(ac.user, ac.resource, ac.mode)
```

### Cancellation and cross-thread close

The library never runs your code on its threads: no callback of yours is ever invoked from a thread the library owns. See [Architecture](/docs/reference/architecture.md) for the rule.

Every transport shell — the four `tstrans.shells` classes over any
transport, the SRT `Listener`, the four `Managed*` shells, and the raw
`udp` / `tcp` / `rist` / `rtp` transports — exposes `close()` that is safe
to call from ANY thread, and a `cancel_handle()` returning the binding's
one `tstrans.shells.CancelHandle`. Both go through one Rust state machine
(`tst_pipeline::binding::Owned`): **cancel first, then free**. A call
parked on another thread (`send_bytes`, `recv_bytes`, `accept`,
`__next__`, `recv`, `recv_au`, `accept_blocking`) is cancelled, and
`close()` returns once that call has returned. After a cancel, every
receive, send, `flush()` and `finish()` on a shell raises `CLOSED`,
buffered data included. `tstrans.rtp.H264Receiver` is the exception: after
a cancel its `recv_au()` still returns the access units it holds, and the
one it can flush, then raises `RtpError(CLOSED)`.

```python
tx = Sender.open("srt://host:9000?mode=caller")
cancel = tx.cancel_handle()
# On another thread:
cancel.cancel()   # wakes tx.send_bytes() → SrtError(kind=CLOSED)
```

What the interrupted call raises is the domain's `CLOSED` kind with the
detail `"cancelled from another thread"` — `SrtError(CLOSED)`,
`RtpError(CLOSED)` (`H264Receiver.recv_au()` raises it once the access
units it holds are handed out; its `None` means the stream ended in
order, never a cancel: the peer ended it, or the server accepted a
TEARDOWN sent by a session whose cancel was not set; a failed
TCP-interleaved session, such as one whose control connection failed,
raises `RtpError(BROKEN)` once and `end_reason()` names it; a UDP
session's receiver is not ended by its control connection),
`UdpError(CLOSED)`, `TcpError(CLOSED)`, `RistError(CLOSED)`. That is the
same on every `tstrans.srt` shell, plain or managed: the plain shells
close the underlying libsrt socket and report the cancel they observed,
not the connection error it provoked. (Through 0.6.x they raised
`SrtError(BROKEN)`.) One caveat remains: a udp/rist `recv()` observes the
cancel at its next ≤100 ms poll slice rather than instantly — that is the
transports' poll cadence, not a missing handle (both gained real cancel
handles in 0.7.0). A call made AFTER `close()` raises `CLOSED` too.

On a `tcp://` or `tcps://` sender your cancel also makes its end reset the
connection when bytes it wrote have not left the machine. `close()` from
the other thread wakes the parked call the same way and closes in order:
what the kernel took is still sent, within the limits of the page linked
below, and what the sender still holds (the
woken call's bytes, a partial bundle) is dropped. To send that too, stop
the sending thread with a flag of your own instead: a send raises
`TcpError(BACKPRESSURE)` after about 100 ms in which the kernel took none
of it, and otherwise returns once all of it is written. That thread then
calls `flush()`, again while it raises `TcpError(BACKPRESSURE)` (what a
flush could not send stays held for the next one), and `finish()`; a
`MuxSender` calls `finish()`. A `finish()` that raises
`TcpError(BACKPRESSURE)` has dropped what it still held, and the
connection still closes in order. See
[A cancelled TCP sender resets](/docs/reference/srt-cancel-handle.md#a-cancelled-tcp-sender-resets).

`is_cancelled()` reads the SHELL's state (0.7.0): every handle from the
same shell, and the shell's own `close()`, flip it — a watchdog holding
one clone sees a cancel issued through another. (Before 0.7.0 it was a
per-clone flag.)

#### Cancelling an open

An open that waits for a peer has no shell, and so no `cancel_handle()`,
until it returns: a listener-mode `srt://` `Receiver.open`,
`DemuxReceiver.open`, `ManagedReceiver.from_url` or
`ManagedDemuxReceiver.from_url` blocks in its first accept until a caller
connects. To cancel one, make a `tstrans.shells.OpenCancel` first, pass it
as the keyword-only `cancel=` and call its `cancel()` from another thread:

```python
from tstrans.shells import OpenCancel, Receiver

oc = OpenCancel()
# On the opening thread:
rx = Receiver.open("srt://:9000?mode=listener", cancel=oc)
# On another thread:
oc.cancel()   # the open raises SrtError(kind=CLOSED) and releases the port
```

The rules:

- One object may be given to any number of opens, one after another or at
  the same time; one `cancel()` ends every open in progress with it.
- `cancel()` is sticky: every later open given the object raises `CLOSED`
  before it parses its URL (so a bad URL is reported as `CLOSED` too) and
  opens nothing. The four shell opens raise the URL's transport error
  class; a shell open given a URL whose scheme this build does not support
  still raises `ValueError`, as there is no transport to name. The managed
  `from_url`s are SRT only and raise `SrtError(CLOSED)` whatever the URL
  says. With an already-cancelled object an open is refused with `CLOSED`
  before its configuration and its URL are looked at. Every open checks
  in one order: the scheme (`ValueError`), the cancelled object
  (`CLOSED`), the muxer or demuxer configuration, the URL, then the
  connect or bind; so `MuxSender.open` refuses a program configuration
  without connecting.
- It ends a listener-mode first accept at any time, and an `srt://`
  caller-mode connect once its address is resolved (the name lookup runs
  on); another scheme's connect runs to its end. An open that finishes after
  the cancel raises `CLOSED` whatever it did, and a connection it had just
  made is closed again: nothing is handed out. A cancelled SRT connect sends
  nothing to the peer, so a listener that had already accepted it keeps that
  connection until its peer idle timeout (5 s by default). The senders' opens (`Sender.open`,
  `MuxSender.open`, `ManagedSender.from_url`,
  `ManagedMuxSender.from_url`) take the argument for this rule and for the
  refusal of an object already cancelled.
- It is not the shell's cancel handle. An open that returned before the
  cancel is untouched by it, and so are a managed receiver's later
  reconnects; from then on the shell's `cancel_handle()` is its cancel.
- `cancel()` and `is_cancelled()` are safe from any thread, any number of
  times; `cancel()` releases the GIL while it closes listening sockets.

Without the argument (or with `cancel=None`) an open behaves as before.
The interpreter-exit hook below ends a parked first accept with or without
it. Ctrl-C does not interrupt an open parked in a first accept: the
`KeyboardInterrupt` is raised only when the call returns. Cancel it from
another thread through `OpenCancel`.

A cancel-first `close()` is abortive by design: for the raw-bytes
`Sender`, a partial 7-packet bundle still in the framing buffer is not
delivered — call `flush()` first when the tail matters, or end with
`finish()`, which on both `Sender` and `MuxSender` sends what is still
buffered and reports the loss it can see (no cancel;
it waits behind a send parked on another thread, and the shell is closed
after it). Dropping a `Managed*` shell without `close()` is abortive
too: the drop cancels first, with the GIL released, rather than retrying
the reconnect policy.

Every native-owning class (`srt.Socket`, `rtp.RtspServer`,
`rtp.RtspSession`, `webrtc.WhepServer`, `hls.MuxPublisher`, the shells and
transports) closes when collected, with the GIL released, so other threads
keep running. The collecting thread itself waits for the native close (an
SRT linger, a TEARDOWN write, a server drain, thread joins); use `with` or call
`close()` to choose when that wait happens. A `MuxPublisher` collected
without `finish_into_publisher()` is abortive: bytes a failed push
retained are discarded and no closing cut is written;
`finish_into_publisher()` then `HlsPublisher.finish()` is the graceful
path.

**Supported teardown is plain process exit.** The binding does not support
`Py_FinalizeEx` followed by re-initialisation, nor sub-interpreters. The
exit handling below assumes the main interpreter exiting once per process:
the flags it sets are never reset. Its 3 s park of a woken worker is a
bound on how long that worker is held, not a promise that the worker's
call or cleanup completes.

**Exit with a shell still open.** You should still `close()` (or use
`with`) every shell, but forgetting to is no longer fatal: at interpreter
exit `tstrans` cancels every shell that is still open before libsrt's own
teardown runs. Without that, a thread left parked in `accept()` or
`recv_bytes()` deadlocks `srt_cleanup`, which joins libsrt's GC thread —
the process hangs instead of exiting. The hook also reaches the first
accept of a managed receiver and any shell opened after the hook ran
(such a shell is born cancelled). A program that closed everything
pays nothing: shells whose cancel already latched are skipped, so neither
the cancel walk nor the settle window runs. Only a shell left open costs
the short settle window (woken threads need a moment to unwind before the
interpreter shuts down). The native library has a guard of its own in its
process-exit handler (it is what covers C, the JVM and Rust); Python's runs
first because the woken threads need the interpreter to still be alive.
The native one then refuses every SRT call that has not started yet, closes
whatever is still open and waits for the calls in flight to return before
libsrt is torn down. That wait is bounded at 2 s — past it the teardown runs
anyway, with the risk every such program carried before the guard existed —
and it does not include the closes themselves: a connected sender with
unsent data takes up to its linger time to close (`?linger=` on the URL;
without the key 5 s on `ManagedSender` and `ManagedMuxSender`, none on `Sender`
and `MuxSender`).

The exit hook's cancel is not yours: a `tcp://` or `tcps://` sender left
open at exit (dropped by an `atexit` handler, or by the interpreter as it
finalises) closes in order, as one collected earlier without `close()`
does: it writes out what it holds and shuts its write side; it does not
reset the connection itself, but anything the receiver sends after the
exit is answered with a reset by the kernel, which drops what it had not
yet sent. It does not wait for its receiver: the kernel
still sends what it held, but nothing waits for the receiver to read it,
so senders left open do not hold the exit one close bound each (over
`tcps://`, TLS records the send buffer has no room for at that moment are
lost, and the receiver reads a truncated stream). An ordinary close you
make (`close()`, a `with` exit, a collection before exit) waits for the
receiver up to twice the round trip (250 ms to 5 s; 250 ms on Android), counted
over
`tcps://` from the last bytes the kernel took and 5 s at most in all, with
the GIL released; close your senders before exit when the receiver must have
taken everything. A sender you
cancelled yourself (`cancel_handle().cancel()`, on a shell or on a
`tcp.Transport`) and then `close()` resets its connection instead when
bytes it wrote have not left the machine; see
[A cancelled TCP sender resets](/docs/reference/srt-cancel-handle.md#a-cancelled-tcp-sender-resets).

A thread whose native call returns after the exit hook has run (a woken
receive, a `next_publisher` slice) does not re-enter Python
right away: it parks for up to 3 s. The process normally ends during that park,
so the call the hook wakes does not raise in the worker, nothing is
printed, and the process exits 0. Code after that call in the worker (a
`finally`, a cleanup) does not run, so `close()` your shells before exit
when the worker has cleanup of its own to do. The exception is an `atexit`
handler registered before `import tstrans` (it runs after the tstrans
hook) that joins such a worker: after the 3 s the worker returns, its call
raises like any cancelled call, its `finally` runs, and the join completes.

**An `rtp.RtspSession` is not reached by the exit hook.** The hook cancels
shells; it does not cancel an RTSP client or send its TEARDOWN, so
`close()` the session (or leave its `with` block) before exit. A session
left open sends its best-effort TEARDOWN only if the interpreter collects it
while finalising, as when it is collected earlier; CPython 3.12 did so for a
module-level session and for one held only by a reference cycle, but
CPython does not promise to collect every object at exit. A receiver taken
from the session (`into_demux_receiver()`, `into_h264_receiver()`) is a
shell, which the hook does cancel. A thread parked in `pause()`, `play()`
or `teardown()` at exit is not woken: a non-daemon thread holds the exit
until its request ends (up to the 10 s request timeout against a server
that does not answer), and a daemon thread is left parked while the process
exits.

**A forked child keeps the sockets it inherits.** A child made with the
`fork` start method (`multiprocessing`, `os.fork()`) has a copy of every
socket open at that moment, and none of the threads that serve them. Until
the child ends or runs another program, a connection the parent closes or
resets stays open to its peer; that includes the reset
`undelivered_timeout_ms` promises. Use the `spawn` or `forkserver` start
method in a program that streams.

### What answers while another thread is parked

A blocking call holds its object for as long as it is parked, so what a
second thread (a watchdog, a UI, a shutdown path) may ask of that object
falls into two groups, and `close()`, which ends the call, stands apart.

**Answers at once, whatever the other thread is doing:**

| Accessor | While a call is parked | Once closed |
|---|---|---|
| `cancel_handle()`, `CancelHandle.cancel()` / `is_cancelled()` | `cancel()` ends the parked call; on an SRT sender with a linger it can itself take that long (see below) | quiet |
| `is_alive()` | `True` — a parked call means the object is open | `False` |
| `repr()` | the open form | the `closed` form |
| `local_addr()` / `local_port()` / `local_addr_port()`, `tcp.Transport.peer_addr()` | the value captured when the object was built | raises `CLOSED` |
| `peer_addr()`, `source_rejected()` on the receiving shells, `udp.RecvTransport` and `rist.RecvTransport` | the publisher's address and the count of what the `source` pin turned away, as they stand (the same count in `stats().source_rejected` waits, like `stats()`) | the shells keep answering; the two transports raise `CLOSED` |
| `rtp_stats()` on the receiving shells (`shells.Receiver`, `shells.DemuxReceiver`) | the RTP counters as they stand; `None` off `rtp://`, RTSP and a publish mount | the last value |
| `RtspPushSession.stats()` | the push's counters as they stand | the last value, also after a conversion |
| `RtspPushSession.close_outcome()` | `None` (no close has finished) | the first close's outcome, also after a conversion |
| `video_handle()` … `data_handle()` on the three `MuxSender` classes | the handles of the current program config: as built, or as the last `reconfigure` left it | `None` |
| `reconnect_attempts()`, `reconnect_stats()` on the managed shells | live counters kept outside the object | `reconnect_attempts()` keeps its last value; `reconnect_stats()` raises `CLOSED` |
| `end_reason()` / `end_detail()` | the recorded reason, or `None`; `H264Receiver` answers `None` while a `recv_au()` is in flight | the reason recorded at close |

**`close()` ends the parked call first**, then takes the object and closes
it, with the GIL released throughout. A call parked in a `tcp`, `udp`,
`rist` or `rtp` transport ends within about 100 ms (a `tcps://` send can
take longer: TLS first tries to write the records it holds); one parked in libsrt
is woken as the socket closes, which on a sender with a linger (5 s by
default on the managed senders) can come only after it, while the peer has
not acknowledged everything; `cancel()` then takes as long. The close itself
can take longer too: a `tcp://` sender's waits for its receiver, up to 5 s
(see
[A cancelled TCP sender resets](/docs/reference/srt-cancel-handle.md#a-cancelled-tcp-sender-resets)).
Once closed, `close()` is quiet.

**Waits for the parked call to return** (with the GIL released, so other
threads keep running): `stats()`, `socket_stats()`, `srt_stats()`,
`depay_stats()`, `H264Receiver.rtp_stats()` and `last_seen()`. These read
counters that live inside the object and have nothing to report without
it. Poll them from the thread that drives the send or receive loop, or
give the receiver a receive deadline (`?recv_timeout=<ms>` on `rtp://` /
`rtsp(s)://`, `?x-recvtimeout=<ms>` on `srt://`) so its blocking call returns
on a cadence. `finish()` and `accept_blocking()` are blocking operations in
their own right.

**`rtp.RtspSession`** answers `cancel_handle()`, `is_torn_down()` and
`stats()` at once, and its `close()` cancels a control call in progress on
another thread before it closes. Its control calls `pause()`, `play()` and
`teardown()` run one at a time: a second one waits its turn, GIL released,
until the call in progress returns or is cancelled (up to that call's
request timeout, 10 s).

**The HLS classes** (`hls.HlsPublisher`, `hls.MuxPublisher`) follow the
same split, with one difference: nothing in them parks. A push is disk
work, so the calls in the second group wait for the push in flight to
finish, not for a peer.

| Accessor | While a push is in flight on another thread | Once finished |
|---|---|---|
| `HlsPublisher.local_addr()` / `local_port()` | the address captured when the publisher was built | raises `HlsError(FINISHED)` |
| `repr()` on both classes | the `open` form | the `finished` form |
| `MuxPublisher.stats()`, `HlsPublisher.server_stats()`, `MuxPublisher.server_stats()` | the counters as they stand, read one by one (a push in flight may show in one before another; none ever decreases) | raises `CLOSED` (`HlsPublisher`: `FINISHED`) |
| `HlsPublisher.stats()` / `hls_stats()` / `render_playlist()`, `MuxPublisher.publisher_stats()` | waits for the push, GIL released | raises `FINISHED` (`MuxPublisher`: `CLOSED`) |
| `push_ts()`, `cut_segment()`, `push_*()` from a second thread | waits its turn, GIL released; calls are serialized, never interleaved | raises `FINISHED` / `CLOSED` |
| `finish()`, `finish_serving()`, `close()`, `finish_into_publisher()` | waits for the push, then consumes the publisher | `close()` is quiet, the others raise |

No `hls` call waits for the publisher while holding the GIL, so a getter
on one thread cannot freeze a push on another (through 0.6.x it could:
any of these calls made during a push deadlocked the interpreter).
`HlsServerHandle` has no call that overlaps another: `shutdown()` takes
the server out before it stops it.

### SRT convenience (`MuxSender` / `DemuxReceiver`)

`tstrans.shells.MuxSender` bundles a `Muxer` + a `Sender`: send encoded elementary
streams and it muxes + sends in one call. `tstrans.shells.DemuxReceiver` bundles a
`Receiver` + a `Demuxer`: iterate to get the same
`tstrans.mpegts.DemuxEvent` subclass instances the offline `Demuxer`
produces. Both release the GIL around the muxer / transport work, and both
are context managers.

```python
from tstrans.shells import MuxSender
from tstrans.mpegts import MuxerProgramConfigBuilder, Pts90khz, VideoCodec

program = (
    MuxerProgramConfigBuilder(program_number=1, pmt_pid=0x1000)
    .add_video(0x1011, VideoCodec.H264)
    .build()
)

with MuxSender.open(
    "srt://host:9000?mode=caller&latency=120", program
) as s:
    pts = 0
    for nal in access_units:
        s.send_video(nal, pts=Pts90khz.from_raw(pts), key_frame=True)
        pts += 3000   # 90 kHz ticks per frame
    s.finish()        # sends what is left; raises if something was lost
```

`pts` is keyword-only on every send method. The send surface: `send_video`
/ `send_klv` / `send_audio` / `send_subtitle` / `send_data` (raw
private-data bytes, passed through verbatim), plus the handle-targeted
`send_*_to` variants for multi-stream programs and the first-of-kind handle
accessors (`video_handle()`, `klv_handle()`, …, `data_handle()`), which
answer from the program config the sender was built from and never wait
behind a parked send. `stats()`
returns a `(SocketStats, MuxerStats)` tuple. There is no `flush()` — bytes
flush per-send and again on `close()`. `close()` cancels first, then
drains best-effort; `finish()` sends what is still buffered and reports the
loss it can see.

**Ending a sender.** `close()` is cancel-first and abandons pending
bytes; `finish()` drains them, raises the error that says why something was left, then closes —
use it when the tail matters. `finish()` does
not cancel a parked send first, so it waits behind one; a second
`finish()` after one that succeeded (or a `finish()` after `close()`) is a
no-op, and the handle still takes a `close()` afterwards. Call it once: the
sender has ended, so after a `finish()` that raised every later one raises
`CLOSED`; there is nothing to retry. `ManagedMuxSender` and
the `rtp://` shells have the same method.

Receiving:

```python
from tstrans.shells import DemuxReceiver
from tstrans.mpegts import DemuxEvent

with DemuxReceiver.open("srt://:9000?mode=listener") as rx:
    for event in rx:
        match event:
            case DemuxEvent.Video(pts=p, raw=b):
                ...   # one encoded access unit
            case DemuxEvent.Metadata(payload=b):
                ...
```

`rx.ts_bytes_demuxed()` returns the aligned TS bytes the receiver fed its
demuxer. It answers while `__next__` is parked and never waits on the receive
slot, and returns the last value after `close()`.

To record or forward the raw packets, compose a `Receiver` with a `Demuxer`.
Each chunk is a whole number of 188-byte packets:

```python
from tstrans import shells
from tstrans.exceptions import TcpError, TcpErrorKind
from tstrans.mpegts import Demuxer

with shells.Receiver.open("tcp://127.0.0.1:9000") as rx:
    demux = Demuxer()
    try:
        while True:
            try:
                chunk = rx.recv_bytes()
            except TcpError as exc:
                if exc.kind == TcpErrorKind.END_OF_STREAM:
                    break
                raise
            recorder.write(chunk)              # your consumer
            demux.feed(chunk)
            while (ev := demux.next_event()) is not None:
                ...
    finally:
        demux.flush()                          # the final unbounded PES
        while (ev := demux.next_event()) is not None:
            ...
```

Flush at the end, also after an error, or the last access unit is lost. A
`DemuxReceiver` resets its demux state across a managed reconnect; this
loop does not, and cannot: the binding `Receiver` (one 188-byte packet per
`recv_bytes()`) and `Demuxer` expose no `reset_sync()`, so neither can be
reset at a reconnect the way the Rust recipe (`reconnects_handle()` plus
`reset_sync()`, in the [pipeline guide](/docs/guides/pipeline.md)) does.
`reconnect_attempts()` counts factory attempts, failures included. Over a
reconnecting source use `ManagedDemuxReceiver`, which drops the spliced
packet itself and exposes `ts_bytes_demuxed()`, or accept that one spliced
packet may reach the demuxer.

`rx.last_seen(pid)` returns when this receiver last emitted an item for
`pid`, as a UTC-aware `datetime`, or `None` if
`pid` was never seen — a cheap staleness check with no snapshot-diffing
required. See the watchdog recipe under [RTP convenience](#rtp-convenience-muxsender--demuxreceiver)
below (the method is identical here).

### SRT managed reconnect

The four `Managed*` shells add automatic reconnect: on a Broken/Closed
transport they re-dial (caller) or re-bind + re-accept (listener) under a
`ReconnectPolicy` and resume, replaying buffered gap data. `ManagedSender`
/ `ManagedReceiver` are the raw-bytes pair; `ManagedMuxSender` /
`ManagedDemuxReceiver` are the convenience pair.

```python
from tstrans.srt import (
    ManagedMuxSender,
    ReconnectPolicy,
    BackoffStrategy,
    OverflowPolicy,
)
from tstrans.mpegts import MuxerProgramConfigBuilder, Pts90khz, VideoCodec

policy = ReconnectPolicy(
    max_attempts=None,                  # None = retry forever; an int caps attempts
    backoff=BackoffStrategy.exponential(base_ms=100, max_ms=10_000),
    gap_buffer_capacity=256,
    overflow_policy=OverflowPolicy.DROP_OLDEST,
)

program = (
    MuxerProgramConfigBuilder(program_number=1, pmt_pid=0x1000)
    .add_video(0x1011, VideoCodec.H264)
    .build()
)

with ManagedMuxSender.from_url(
    "srt://host:9000?mode=caller&latency=120", program, policy=policy
) as s:
    for i, nal in enumerate(access_units):
        s.send_video(nal, pts=Pts90khz.from_raw(i * 3000), key_frame=True)
```

Passing `policy=None` (or omitting it) uses the defaults
(`max_attempts=10`, `BackoffStrategy.exponential(base_ms=100,
max_ms=10_000)`, `gap_buffer_capacity=256`, `OverflowPolicy.DROP_OLDEST`).
`BackoffStrategy.constant(ms)` is the fixed-wait alternative;
`OverflowPolicy` is `DROP_OLDEST` or `REJECT`; `gap_buffer_capacity == 0`
raises `ValueError`.

On the receive side, each reconnect emits exactly one
`DemuxEvent.ReconnectDiscontinuity` before the post-reconnect events —
drop your per-stream caches on receipt and rebuild from the next
`ProgramMap`:

```python
from tstrans.srt import ManagedDemuxReceiver
from tstrans.mpegts import DemuxEvent

with ManagedDemuxReceiver.from_url(
    "srt://host:9000?mode=caller&latency=120", policy=policy
) as rx:
    for event in rx:
        if isinstance(event, DemuxEvent.ReconnectDiscontinuity):
            caches.clear()     # transport rebuilt — re-derive from next ProgramMap
        elif isinstance(event, DemuxEvent.Video):
            ...
```

Unlike the plain `DemuxReceiver` (listener only), `ManagedDemuxReceiver`
accepts `mode=caller` too — it re-dials in caller mode and re-binds +
re-accepts in listener mode. `cancel_handle().cancel()` reaches every
phase of that reconnect: a live receive, the backoff wait between
attempts, and a re-accept parked with no peer in sight (the iterator
raises `SrtError(CLOSED)` promptly in all three). `ManagedReceiver`, the
raw-bytes sibling, covers the same three phases — a parked `recv_bytes`
raises `SrtError(CLOSED)` just as promptly. The first accept, inside
`from_url`, is ended by an `OpenCancel` passed as `cancel=` (see
[Cancelling an open](#cancelling-an-open)) and by the interpreter-exit
hook; the receiver's own cancel handle exists once `from_url` returns.
`cancel_handle()` can be obtained at any time, including while another
thread is parked in `recv_bytes` — every method borrows the object
immutably — and `close()` from that other thread is equivalent to
`cancel()` followed by freeing the shell.

**Stats drift on the managed shells** (mirrors the JVM binding):
`ManagedSender.srt_stats()` and `ManagedReceiver.srt_stats()` raise
`SrtError(IO)` today — the managed transport exposes no SRT-rich shape, so
use `socket_stats()` (the 16-field `SocketStats`) instead.
`ManagedDemuxReceiver.srt_stats()` does NOT throw — it returns a
`SocketStats` (not `SrtStats`). `ManagedReceiver.reconnect_attempts()` is a
success count (excludes the initial accept); `ManagedMuxSender` and
`ManagedDemuxReceiver` `reconnect_attempts()` count every reconnect-factory
invocation — read from the core's own attempt counter since 0.7.0
(`ManagedTransportStats.reconnect_attempts` agrees with it).
`ManagedDemuxReceiver.last_seen(pid)` works the same
as the plain `DemuxReceiver` above, and its `stats()` returns the same
`DemuxReceiverStats` record, counted across reconnects (the packet a
reconnect's splice drops is in `stats()` and not in `ts_bytes_demuxed()`).

`ManagedSender.srt_stats()` and `ManagedReceiver.srt_stats()` are
deprecated: they warn `DeprecationWarning` before raising and are removed
in 0.12.0.

**Why did the managed stream end?** `ManagedDemuxReceiver.end_reason()`
(only this shell exposes it — not `ManagedReceiver`, `ManagedSender`, or
`ManagedMuxSender`) returns a `tstrans.shells.EndReason` once the receive
session has ended, or `None` while it is still live — including mid-reconnect,
which is not itself an ending:

```python
from tstrans.shells import EndReason
from tstrans.srt import ManagedDemuxReceiver

with ManagedDemuxReceiver.from_url("srt://:7000?mode=listener") as rx:
    for event in rx:
        ...
    if rx.end_reason() is EndReason.RECONNECT_EXHAUSTED:
        print("peer never came back within the policy budget")
```

Two of the three members are reachable on the managed-SRT path today:
`RECONNECT_EXHAUSTED` (the reconnect budget ran out — also what a plain
peer close reports under a zero-retry policy, because a peer FIN reaches
the reconnect decorator as a retryable break) and `CANCELLED` (you fired
`cancel_handle()`, or called `close()` from another thread while `__next__`
was parked — `close()` cancels first, the same contract as the JVM and C
receivers). `END_OF_STREAM` is reserved for a future
transport that can signal a clean end-of-stream distinct from budget
exhaustion. The value is recorded first-writer-wins and read from a
lock-free cell captured at construction, so `end_reason()` still answers
after `close()` and is safe to poll from a watchdog thread while another
thread iterates. It is the same `tstrans.shells.EndReason` the RTP receivers
return, one enum for every transport.

**Background reconnect** (`ReconnectMode`): pass `mode=ReconnectMode.BACKGROUND`
on the `ReconnectPolicy` handed to `ManagedSender` / `ManagedMuxSender` to
move the reconnect loop off the caller's thread — a dedicated per-outage
worker owns backoff + the factory call, and while that worker is active (or
the gap buffer still holds a backlog) `send`/`send_video`/… enqueue into the
gap buffer under `overflow_policy` instead of blocking. With no worker and an
empty gap buffer a send goes straight to the transport and can still block on
network I/O:

```python
from tstrans.srt import ManagedMuxSender, ReconnectPolicy, ReconnectMode

policy = ReconnectPolicy(mode=ReconnectMode.BACKGROUND)  # default is BLOCKING

with ManagedMuxSender.from_url(
    "srt://host:9000?mode=caller&latency=120", program, policy=policy
) as s:
    ...
    stats = s.reconnect_stats()   # ManagedTransportStats
    if stats.reconnecting:
        print(f"outage in progress, {stats.gap_len} messages queued")
```

`reconnect_stats()` (also on `ManagedSender`) returns a frozen
`ManagedTransportStats` (`reconnect_attempts`, `reconnect_successes`,
`gap_len`, `gap_messages_dropped`, `gap_bytes_dropped`, `reconnecting`)
regardless of `mode` — `reconnecting` just stays `False` under the
default `BLOCKING` mode, since that mode's reconnect runs synchronously
inside the call that observed the break rather than on a separate
worker. `BACKGROUND` is send-side only: handing it to `ManagedReceiver`
/ `ManagedDemuxReceiver` logs a warning and those classes reconnect on
the caller's thread anyway.

## RTP transport (`tstrans.rtp`)

`tstrans.rtp` wraps `tst_rtp` for two RTP receive shapes: **MPEG-TS-over-RTP
(RFC 2250, PT=33)** via the raw `Transport` / `RecvTransport`
classes, the `tstrans.shells` `Sender` / `Receiver` / `MuxSender` /
`DemuxReceiver` (opened from an `rtp://` URL) and the RTSP client/server, and **H.264-over-RTP
(RFC 6184)** via `H264Receiver` and `RtspClient.connect_h264` (see the
dedicated sub-section below). For the MPEG-TS path: each `send` produces one
RTP datagram (12-byte header + TS payload); each `recv` returns one
datagram's TS payload with the header stripped. The raw `Transport` /
`RecvTransport` are constructed with `__init__`, like `tstrans.udp` RTP ships in
published wheels (default-on). `RtpError` / `RtpErrorKind` and `RtspError` /
`RtspErrorKind` live in `tstrans.exceptions`.

### Transport / RecvTransport hello

```python
from tstrans.rtp import Transport, RecvTransport

# pkt_size caps the TS payload of one datagram (the 12-byte RTP header is
# added on top); ssrc pins the SSRC.
with Transport("rtp://239.0.0.1:5004", pkt_size=1316) as tx:
    tx.send(ts_bytes)        # one UDP datagram per call

# Multicast bind URLs auto-join the group.
with RecvTransport("rtp://239.0.0.1:5004") as rx:
    payload = rx.recv()      # one datagram's TS payload (RTP header stripped)
```

`send` accepts a TS payload up to `pkt_size`; oversize raises
`RtpError(TOO_LARGE)`. `recv()` blocks until a datagram arrives or a
cancel fires. RTP/UDP is connectionless — a remote sender closing does NOT
end a `recv()` loop; stop on a sentinel or via `cancel_handle().cancel()`,
which wakes a parked `send` / `recv` with `RtpError(CLOSED)` within
~100 ms. The `tstrans.shells.CancelHandle` has `cancel()` and
`is_cancelled()` (shared per shell). A literal `rtp://host:0` receiver binds (the kernel
picks an ephemeral port; no RTCP port is bound). The raw `RecvTransport`
exposes no local-address getter, so bind a concrete port there, or open a
`shells.Receiver` / `DemuxReceiver` on the URL, whose `local_port()`
reports the kernel's port. (`H264Receiver.local_addr()` reports its bound
address too.)

### RTP convenience (`MuxSender` / `DemuxReceiver`)

`tstrans.shells.MuxSender` takes the same elementary-stream send surface
over an `rtp://` URL, opened with `MuxSender.open(url, program_config)`
(the TS payload of one datagram is the `?pkt_size=` URL key); `DemuxReceiver` iterates
`DemuxEvent`s and is opened with `DemuxReceiver.open(url, *,
demux_config=None)`. Both also expose `stats()`, `cancel_handle()` and
`close()`: the sender's `stats()` is a `(SocketStats, MuxerStats)` tuple,
the receiver's a `DemuxReceiverStats` (the receive counters by name:
`bytes_received`, `packets_received`, `program_maps_seen`,
`pmt_versions_seen`, `discontinuities`, `nonconformant`; the wire counters
stay `socket_stats()`). The receiver's `rtp_stats()` reads the RTP counters
(`malformed_packets`, `source_rejected`) without waiting for a receive in
progress:

```python
from tstrans.shells import MuxSender, DemuxReceiver
from tstrans.mpegts import (
    DemuxEvent,
    MuxerProgramConfigBuilder,
    Pts90khz,
    VideoCodec,
)

program = (
    MuxerProgramConfigBuilder(program_number=1, pmt_pid=0x1000)
    .add_video(0x1011, VideoCodec.H264)
    .build()
)
with MuxSender.open("rtp://127.0.0.1:5004", program) as s:
    s.send_video(nal, pts=Pts90khz.from_raw(0), key_frame=True)

with DemuxReceiver.open("rtp://0.0.0.0:5004") as rx:
    for event in rx:
        if isinstance(event, DemuxEvent.Video):
            ...
```

To stop a `DemuxReceiver` iteration parked on the next datagram, call
`close()` from another thread — it cancels the in-flight recv first, then
frees the receiver (safe cross-thread).

`rx.last_seen(pid)` returns when this receiver last emitted an item for
`pid`, as a UTC-aware `datetime` (the epoch plus whole microseconds), or
`None` if that PID has never been seen — a per-stream staleness check that
needs no `stats()` snapshot-diffing. A watchdog thread can poll it directly:

```python
import time
from datetime import datetime, timedelta, timezone

STALE_AFTER = timedelta(seconds=5)

def watchdog(rx, pid, stop_event):
    while not stop_event.is_set():
        seen = rx.last_seen(pid)
        if seen is not None and datetime.now(timezone.utc) - seen > STALE_AFTER:
            print(f"pid {pid:#x} has gone quiet")
        time.sleep(1.0)
```

`last_seen_micros(pid)`, the same instant as a Unix-epoch microsecond count,
is deprecated (it warns `DeprecationWarning`) and is removed in 0.12.0.

One caveat: `last_seen()` reads the receiver's per-stream stats
under the same lock the iterating thread holds for the whole of a
blocking `next()`. The watchdog above therefore waits (with the GIL
released — other threads keep running) until the next event, timeout, or
cancel lets the iterator release that lock, and a receiver that has gone
completely quiet with no receive deadline makes the poll block for as
long as the silence lasts. Give the receiver a deadline (`?recv_timeout=<ms>`
on `rtp://` / `rtsp(s)://`, `?x-recvtimeout=<ms>` on `srt://`; the iterator then raises `RtpError(BACKPRESSURE)` /
`SrtError(BACKPRESSURE)` every `<ms>` and the lock cycles), or poll `last_seen()` from the
consuming thread between events. The `end_reason()` getters, by contrast,
are lock-free and safe to poll from a watchdog at any time — see
[What answers while another thread is parked](#what-answers-while-another-thread-is-parked)
for the full split.

The same method exists on every `tstrans.shells.DemuxReceiver` and
`tstrans.srt.ManagedDemuxReceiver`.

### Recv deadlines (`?recv_timeout=` / `timeout_ms`)

Both `RecvTransport.recv()` and `DemuxReceiver` iteration block indefinitely
by default — fine for a live camera, less fine for a quiet socket you
want to notice going quiet. `?recv_timeout=<ms>` on a `rtp://` (or
`rtsp(s)://`) URL arms a persistent receive deadline: a `recv()` /
`next()` call that would otherwise block forever instead raises
`RtpError(BACKPRESSURE)` after `<ms>` milliseconds of silence, and the
receiver stays open — call again to keep waiting:

```python
from tstrans.exceptions import RtpError, RtpErrorKind
from tstrans.shells import DemuxReceiver

with DemuxReceiver.open("rtp://0.0.0.0:5004?recv_timeout=5000") as rx:
    it = iter(rx)
    while True:
        try:
            event = next(it)
        except RtpError as e:
            if e.kind == RtpErrorKind.BACKPRESSURE:
                print("quiet for 5s — still connected, just nothing to say")
                continue
            raise
        ...  # process event
```

`RecvTransport.recv(timeout_ms=...)` and `H264Receiver.recv_au(timeout_ms=...)`
take a per-call override instead (or in addition — the explicit argument
always wins over a configured URL deadline for that one call). `RtspClientConfig`'s
URL accepts the same `?recv_timeout=` key; it carries through
`into_demux_receiver()` / `into_h264_receiver()` automatically.
`BACKPRESSURE` is retryable — the transport and session are both still
alive, unlike `CLOSED` or `BROKEN`.

On `srt://` the same deadline is `?x-recvtimeout=<ms>` (a `ts-transformer`
extension key, see [SRT extension keys](/docs/guides/srt.md#ts-transformer-extension-keys-group-2)); the SRT parser rejects
`?recv_timeout=` as an unknown key. A silent SRT receiver then raises
`SrtError(BACKPRESSURE)` per deadline.

An `rtp://` receive URL also takes `?rcvbuf=` (kernel receive buffer, e.g. `8M` for high-bitrate streams) and `?source=<ip>` (accept datagrams from one sending host only); see [Performance and reliability](/docs/troubleshooting.md#performance-and-reliability).

### RTSP client

`RtspClient.connect(config)` runs OPTIONS / DESCRIBE / SETUP / PLAY and
returns a live `RtspSession`; `RtspSession.into_demux_receiver()` hands you
the RTP data plane as a `DemuxReceiver`. Auth is `BasicAuth(user,
password, realm=None)` or `DigestAuth(user, password, algorithm=...,
realm=None)`. `DigestAuth` never falls back to Basic; `BasicAuth` answers
Digest when the server offers it and Basic otherwise:

```python
from tstrans.rtp import (
    RtspClient,
    RtspClientConfig,
    DigestAuth,
    TransportPref,
)

cfg = RtspClientConfig(
    "rtsp://cam.local:554/stream1",
    auth=DigestAuth("admin", "secret"),     # BasicAuth | DigestAuth | None
    transport_pref=TransportPref.AUTO,      # the URL decides: on rtsp:// UDP first, TCP fallback on 461
)

with RtspClient.connect(cfg) as session:
    with session.into_demux_receiver() as rx:
        for event in rx:
            ...     # DemuxEvent.Video / .Metadata / ...
    # session.play() / session.pause() / session.teardown() drive RTSP state.
```

- **The URL's query.** A query key the client does not know
  (`?channel=1&subtype=0` on a camera) is the server's and is sent in every
  request, as written, so a misspelt client key goes to the server too; a
  raw `@` behind the `?` raises `RtspError(PROTOCOL)` (write `%40`), and a
  fragment in the path or the query is never sent. `repr(RtspClientConfig)`
  shows the server's keys by name, `key=<redacted>`.
- **Media source and UDP ports.** `media_source` (Provisional) chooses the senders a
  session over UDP takes its media from: `"setup-reply"` (the default: the
  server's own address and the address the SETUP reply names in
  `source=`), `"any"` (every sender, every SSRC merged, as before 0.11.0),
  or one IP address as text or an `ipaddress` object (one no datagram can
  come from, unspecified, multicast or broadcast, raises `ValueError`); the property returns
  `"setup-reply"`, `"any"` or an `ipaddress.IPv4Address` / `IPv6Address`.
  What the pin drops is counted in the receiver's
  `rtp_stats().source_rejected`; pinned, a session's receivers take nothing
  before the client's first PLAY (counted in `ssrc_rejected`). A `source=`
  host name that gives the client no address of the control connection's
  family by the request's deadline is ignored with one warning in the log,
  and the server's own address is the one taken. `udp_port_range=(lo,
  hi)` binds the session's media ports in that range (an even RTP port and
  the next one); `None`, the default, lets the operating system pick. A bad
  value raises `ValueError`, another type `TypeError`, at construction. A
  session over TCP-interleaved is affected by neither.
- **The addresses to dial.** `connect_to=` (Provisional) takes the
  `ipaddress` objects to dial, in order, in place of resolving the URL's
  host, which stays the name in the request and the TLS check; the property
  returns them as a tuple, `None` when unset. They share the one
  `connect_timeout_ms`. An empty list, an address that names no single host
  or one with an IPv6 scope raises `ValueError`, text raises `TypeError`. A
  client given addresses resolves no `source=` host name and joins no
  multicast group a SETUP reply names. See
  [Send to an address a stranger named](/docs/cookbook/sending/dial-a-checked-address.md).
- **The send buffer.** `sndbuf=` sizes the
  send buffer (`SO_SNDBUF`) of the control connection, which also carries
  a TCP-interleaved session's media and a push's frames; `None`, the
  default, leaves the system's buffer alone, and a server that stops
  reading leaves about the granted buffer (on Linux the request capped at
  `net.core.wmem_max`, then doubled)
  unsent in the kernel. The client resets the connection when its own 5 s
  write stall ends it (the kernel took no byte for 5 s: a server that
  stopped reading, or one that reads so slowly its window opens less often;
  measured on loopback at 8 and 16 KB/s), and, on Linux and Android, when a push
  session whose `cancel_handle()` fired before its end began ends
  (`close()`, `teardown()`, the `with` exit, collection), or a `Sender` or
  `MuxSender` the push moved into ends after that cancel or its own, while
  the kernel still holds bytes it has not sent: the server reads what had reached it,
  then the reset. What the kernel had not sent is lost, the TEARDOWN with it
  when it was among that, and a server can also read the TEARDOWN and then
  meet the reset (a server that reads normally sees the same when the cancel
  comes right after a burst of media). Any other end,
  a session left open at interpreter exit included, and a cancel followed
  by a `close()` on macOS and Windows, ends it in order; a push's `close()` without a cancel first
  sends its queued media, so to a server that has stopped reading the write
  stall ends it, with a reset. Outside 1 byte to 256 MiB
  raises `ValueError`. `undelivered_timeout_ms=` (1000 to 60000, else
  `ValueError`; `None`, the default, is 10 s) is how long a connection that
  ended in order may hold bytes the server has not acknowledged, counted
  from its end; a server that takes a few bytes now and then does not
  prolong it. When it has passed the connection is reset, one warning is
  logged, and `RtspPushStats.undelivered_bytes` says how many bytes were not
  acknowledged then (the server may have read some of them): raise it for a
  push over a slow link. No call waits for it. After its first second a
  connection needs one of the process's 64 places, and is reset then when
  all are taken. A process that exits
  leaves the bytes to the system. Linux and Android only: on macOS and
  Windows the value is checked and has no effect, and the system keeps what
  it holds.
- **Transport and version.** `transport_pref` and `rtsp_version` override the
  URL's `?transport=` / `?rtsp_version=` when set to a non-default value;
  the defaults (`TransportPref.AUTO`, `RtspVersion.V1_0`) leave the URL in
  charge. Left in charge, an `rtsp://` URL asks for UDP first with TCP
  fallback on 461 and an `rtsps://` URL for TCP-interleaved only, so the
  media stays inside the TLS connection; `?transport=udp` or
  `TransportPref.UDP` asks for UDP.
- **Keepalive, timeouts, user agent.** `keepalive_interval_ms` pins the
  keepalive cadence (default: half the session timeout the server
  advertises); `connect_timeout_ms` bounds the TCP connect and the TLS
  handshake together (default 10 s); `request_timeout_ms` bounds each
  request's write and reply (default 10 s, expiry `RtspError(TIMEOUT)`);
  `user_agent` replaces the `User-Agent` header (one holding a control
  character is refused with `RtspError(PROTOCOL)` before any request is
  written). `None` keeps a default; zero or below, and an interval with
  `keepalive=False`, raise `ValueError`. Push sessions take the same knobs.
- **A poisoned session.** A panic inside a call (a bug) leaves the session
  unusable: every later call that needs it raises `RtspError(CLOSED)`
  naming the poisoning.
- **URL credentials.** With `auth=None` the URL's userinfo answers a
  challenge; a user name without a password (`rtsp://admin@cam/…`) answers
  with an empty password, as `rtsp://admin:@cam/…` does. `auth` overrides it.
  An empty user name (`BasicAuth("", pw)`, `DigestAuth("", pw)` or
  `rtsp://:pw@cam/…`) is no credentials: a challenge then raises
  `RtspError(AUTH_FAILED)`.
- **Passwords stay Rust-side.** `BasicAuth` / `DigestAuth` hold the
  password in Rust memory (never re-exposed); only `user`, `realm`, and
  `algorithm` are readable. `repr()` redacts the secret.
  URL secrets (userinfo passwords and `passphrase`, `secret`, `token`,
  `auth_pass`, `password` query values) and stream-ID values are redacted in
  every `repr()`, `str()` and error message. The redaction is a heuristic
  with one documented gap: a secret holding a quote followed by whitespace or
  `, ; . : ) ] }` can be read as the end of a quoted URL, leaving the rest of
  it visible (see [Secrets in string forms](/docs/reference/binding-authors.md#secrets-in-string-forms)).
- **`DigestAuth` never falls back to Basic.** A server that offers no Digest
  challenge fails the connect with an auth-unsupported error rather than
  receiving the password in Basic form. `BasicAuth` answers Digest when it is
  offered and Basic otherwise.
- **TLS (`rtsps://`) is compiled in** (wheels ship the `tls` feature).
  Server certificates verify against platform native trust roots by
  default; pass `tls_root_certs_pem=<PEM bytes>` to trust a private CA /
  self-signed camera cert instead.
- **Cancellation.** `session.cancel_handle()` returns a `RtspCancelHandle`
  at once from any thread, also while a control call is parked; flip
  `cancel()` to break `pause()` / `play()` / `teardown()` out. The
  interrupted call raises `RtspError(CLOSED)`: a request waiting for its
  reply within 100 ms, a request whose bytes the server is not taking
  only when its write completes, its deadline passes or 5 s without
  progress end the control connection. The control calls run one
  at a time: a second `pause()` / `play()` / `teardown()` from another
  thread waits, GIL released, until the call in progress returns or is
  cancelled. `close()` from another thread cancels a call in progress
  first.
- **`teardown()` reports what the server answered.** A 2xx reply, or
  `454 Session Not Found` (the session is already gone), returns `None`. A
  TEARDOWN the server refuses raises `RtspError` of the status's kind:
  `PROTOCOL`, or `NOT_FOUND` for a 404. A first 401 is answered once with
  the credentials, unless it carries no `WWW-Authenticate` header
  (`PROTOCOL`), the client has no credentials (`AUTH_FAILED`) or its
  challenge offers no scheme the client may answer (`AUTH_REQUIRED`); a
  401 to that retry raises `AUTH_FAILED`. The session counts as torn down either way, so
  a second `teardown()` is a no-op. The reply is awaited up to the request
  timeout (10 s), and the client, its thread and the control connection
  stay until `close()`.
- **`close()` ends the session and its client.** It sends TEARDOWN with
  one 500 ms bound over writing it and its reply, then waits up to 2 s for
  the client's thread; the control connection is closed when it returns,
  unless that wait ran out. It is silent (returns `None` whatever the
  server answered); a call made while another `close()` is running returns
  at once without waiting for it, and a later call is a no-op. Leaving the
  `with` block calls it. A `close()` that overlaps a control call in
  progress on another thread cancels that call, so the session ends as a
  cancel (a live receiver ends `RtpError(CLOSED)`), not as a clean
  teardown. On a TCP-interleaved session, an accepted TEARDOWN ends the
  receiver with end of stream (`StopIteration`, `EndReason.CLEAN_TEARDOWN`);
  a TEARDOWN refused, or not answered within the 500 ms, ends it with
  `RtpError(CLOSED)` (`EndReason.CANCELLED`). Call `teardown()` first when
  you want the server's answer or a longer wait. After `close()`,
  `pause()`, `play()`, `cancel_handle()`, `into_demux_receiver()` and
  `into_h264_receiver()` raise `RtspError(CLOSED)` (take the data plane
  before closing), `teardown()` returns `None`, and a cancel handle taken
  earlier reads `is_cancelled() == True`. A session collected without
  `close()` sends a best-effort TEARDOWN and does not wait for the
  client's thread, once no receiver taken from it is left (a receiver
  holds the client too).
- **Why did the stream end?** When `for event in rx` exits or a call
  raises, `rx.end_reason()` (on `DemuxReceiver`, `Receiver`, and
  `H264Receiver` alike) answers with a `tstrans.shells.EndReason` member —
  `CLEAN_TEARDOWN`, `SESSION_EXPIRED`, `KEEPALIVE_FAILED`,
  `TRANSPORT_FAILED`, `PROTOCOL_ERROR`, `REDIRECTED` (the server sent a
  `REDIRECT`; the client does not follow it), or `CANCELLED` — or `None` if
  the session hasn't ended yet (or ended through a path that records
  no reason, e.g. a plain `rtp://` receiver with no owning
  `RtspClient`). `rx.end_detail()` carries the free-text message for
  the three failure variants and, for `REDIRECTED`, the location the
  server named, without a user name, password or query values. Both stay
  readable after `close()`. Set
  `TSTRANS_LOG=tst_rtp=debug` before `import tstrans` to also see the
  RTSP client's `tracing` events (targets `tst_rtp::client::*`) on
  stderr. Full recipe + the Rust-side rationale: [Why did my RTSP stream end?](/docs/troubleshooting.md#why-did-my-rtsp-stream-end).

### RTSP server

`RtspServer.start(config)` hosts a server; `add_unicast_mount(path,
program_config)` / `add_multicast_mount(path, group, port, *,
program_config=...)` register mounts, and the returned `MountHandle` exposes an
elementary-stream push family (`push_video` / `push_klv` / … / `push_data`,
plus handle-targeted `push_*_to` variants and per-kind handle accessors).
Note that `MountHandle` retains the `push_*` naming convention (buffer op),
while `MuxSender` uses `send_*` (transport-bound op). The `MountHandle` is
`Arc`-shared, so multiple producer threads may push concurrently. A push
raises `RtspError(MOUNT)` when the muxer refuses the frame, and
`RtspError(CLOSED)` from the moment `stop()` begins (also the `with` exit),
after `cancel_handle().cancel()` or the server being collected, and after
`remove_mount(path)` removed the mount (a removed multicast mount stops
sending to its group). `flush()` raises `RtspError(CLOSED)` in the same
cases; the handle's getters, `stats()` and `reset_stats()` keep answering.

```python
from tstrans.rtp import RtspServer, RtspServerConfig
from tstrans.mpegts import MuxerProgramConfigBuilder, Pts90khz, VideoCodec

program = (
    MuxerProgramConfigBuilder(program_number=1, pmt_pid=0x1000)
    .add_video(0x1011, VideoCodec.H264)
    .build()
)

cfg = RtspServerConfig(bind_addr="0.0.0.0:8554")   # defaults: max_sessions=100, …
with RtspServer.start(cfg) as server:
    mount = server.add_unicast_mount("/live", program)
    mount.push_video(nal, pts=Pts90khz.from_raw(0), key_frame=True)
    print(server.local_addr())     # bound (host, port) (useful with port 0)
# __exit__ sends a graceful Notice-5402 teardown to active sessions.
```

`RtspServerConfig` is a frozen dataclass (`bind_addr`, `auth`,
`max_sessions`, `session_timeout_secs`, `fanout_capacity`,
`graceful_shutdown_drain_ms`, `tls_cert`, `tls_key`,
`accept_unregistered_publishers`, `end_publish_mount_on_publisher_exit`,
`publish_idle_timeout_ms`, `allow_udp_media`, `accept_digest_without_qop`,
`max_readers`, `undelivered_timeout_ms`, `write_timeout_ms`,
`publisher_recv_buffer`, `reader_send_buffer`).
`fanout_capacity`, the frames a mount queues for its readers, is 1 to 8192
(256 by default), else `ValueError`. A frame carries up to 1 316 bytes and one
push queues all its frames at once, so set more than the largest key frame
takes (about 390 for one of 500 000 bytes).
For an `rtsps://` server, bind `bind_addr="rtsps://host:port"` and set `tls_cert` /
`tls_key` to PEM certificate-chain / private-key file paths (set
together, or `__post_init__` raises `ValueError`; unreadable paths raise
`RtspError(TLS)` at `start()`). `start()` refuses a `bind_addr` that
carries a user name or a password (`"admin:secret@host:port"`) with
`RtspError(CONFIG_INVALID)`: the server's credential is `auth`, and such an address
started an open server through 0.10.0. A `bind_addr` that carries a path
other than `/` or a query (`"0.0.0.0:8554/live"`, `"…?transport=tcp"`) is
refused the same way: mounts are added with the `add_*_mount` calls, and
`allow_udp_media` decides whether media may go over UDP. An `rtsps://` server sends and takes media
only inside the TLS connection: it answers `461 Unsupported Transport` to a
reader's or a publisher's SETUP that offers no TCP-interleaved transport (clients such as
GStreamer's `rtspsrc` then fall back to TCP-interleaved by themselves), and
`add_multicast_mount` raises `RtspError(MOUNT)` there (a multicast mount
sends to its group without any session). `allow_udp_media=True` allows UDP
media there, unencrypted, as through 0.10.0, and re-opens that clear path;
`allow_udp_media=False` makes a plain `rtsp://` server TCP-only; the default
`None` decides by the bind's scheme. This library's own client
(`RtspClient`) pulls an `rtsps://` URL over TCP-interleaved by default and
never falls back to UDP; `?transport=udp` or `TransportPref.UDP` asks for
UDP, whose media is then unencrypted.

`max_readers` caps the reader sessions at once: a reader holds a slot from
its SETUP to the end of its role (TEARDOWN, a refusal on its own mount, the
end of its connection), readers of a multicast mount count and publishers do
not, and a reader's SETUP over the cap is answered `453 Not Enough
Bandwidth` and its connection closed. Set it below `max_sessions` so readers
cannot use up every connection of a server that also takes publishers. Four
gotchas: `max_readers=0` means no readers at all (an ingest-only server),
while `max_sessions` must be at least 1; a cap at or above `max_sessions`
protects nothing; a connection without a session still holds one of the
`max_sessions` for up to 30 s (on an `rtsps://` server up to 30 s more
before that, for its TLS handshake), so a publisher's connection is not
promised; and `allow_udp_media=True` on an `rtsps://` server re-opens the
unencrypted path whatever the cap: the cap does not change what readers
are sent over. For a credentialed server pass
`auth=BasicAuth("user", "pass", "realm")` — the realm is required
server-side, and a `BasicAuth` user name that contains `:` is refused at
`start()` with `RtspError(CONFIG_INVALID)` (Basic splits user and password at the first
colon, so it could never authenticate). An empty password is a password: the
server then admits `user:` and still challenges a client with no credential. GStreamer 1.24 answers a Digest MD5 challenge without `qop`
(the RFC 2069 form), which the server refuses unless
`accept_digest_without_qop=True`; with it, replay protection inside one
connection is given up for such answers, and GStreamer still cannot answer
a Digest SHA-256 challenge (it answers it with MD5). `server.cancel_handle()` returns an `RtspServerCancelHandle`
for a hard teardown: no Notice 5402 and no drain window. Its `cancel()`
sets a flag and returns. Mount pushes, mount registration and removal,
rule edits and a new `next_publisher` raise `RtspError(CLOSED)` at once; a
parked `next_publisher` raises it within 100 ms, and within 100 ms the
server notices the cancel and ends its sessions, its listener, its
multicast senders and the publish side. A `stop()` after the cancel does
not run the graceful path. A `cancel()` while a `stop()` or the `with`
exit runs closes the publish side and ends, within 100 ms, the connections
the server still reads after their last message, but does not otherwise shorten
that call (its Notice writes, its drain wait and its write-half shutdowns
do not read the cancel): for an end without the Notice, cancel before it.
`RtspServer.stop(drain_ms=...)` takes an argument it ignores (the drain
window is the config's `graceful_shutdown_drain_ms`): passing it warns
`DeprecationWarning`, and the argument is removed in 0.12.0; call `stop()`.

### RTSP publisher ingest

The server's publisher role lets an encoder push into it with ANNOUNCE /
SETUP `mode=record` / RECORD. Each pushed stream reaches the application as
MPEG-TS through an ordinary `tstrans.shells.DemuxReceiver`, and the same mount
keeps serving PLAY readers from the published bytes. A publish mount accepts
one publisher at a time, in one of two shapes (`PublishShape`):

- `MP2T`: one MPEG-TS-over-RTP track. The bytes pass through.
- `ELEMENTARY`: H.264 with an optional KLV track. The server re-muxes them
  into one program (video PID 0x100, KLV PID 0x101).

```python
from tstrans.mpegts import DemuxEvent
from tstrans.rtp import RtspServer, RtspServerConfig

cfg = RtspServerConfig(bind_addr="0.0.0.0:8554")
with RtspServer.start(cfg) as server:
    mount = server.add_publish_mount("/cam1")      # PublishMount
    with mount.into_demux_receiver() as rx:        # take-once
        # Quiet until a publisher records. Ends (StopIteration) when another
        # thread calls server.remove_mount("/cam1") or server.stop().
        for ev in rx:
            if isinstance(ev, DemuxEvent.Video):
                ...
```

The surface:

- `RtspServer.add_publish_mount(path) -> PublishMount` registers a path up
  front. An ANNOUNCE to any other path answers `404`.
  `add_publish_mount(path, end_on_publisher_exit=True)` ends that mount's
  transport when a publisher that reached RECORD leaves (the config field
  `end_publish_mount_on_publisher_exit`, False by default, sets the server
  default; `end_on_publisher_exit=None` inherits it and an explicit `False`
  keeps the mount open even when the default is True); remove the
  mount, then add it again, to accept a new publisher. A closed on-demand
  mount stays in the table, and counts toward the on-demand cap, until
  removed.
- `RtspServerConfig(publish_idle_timeout_ms=N)` ends a recording publisher's
  session after N ms without media. None or 0 leaves it off (the default).
  A negative value raises `ValueError`. Timing starts at RECORD or the last
  valid RTP packet (a decodable header with the announced payload type);
  RTSP keepalives and RTCP do not reset it.
- `RtspServerConfig(accept_unregistered_publishers=True)` lets an ANNOUNCE to
  an unregistered path create a publish mount on demand, and
  `RtspServer.next_publisher(timeout=None) -> PublishMount | None` hands each
  one out, in ANNOUNCE order, to exactly one caller. Up to 64 handles wait in
  that queue and the server holds up to 256 on-demand mounts; an ANNOUNCE
  past either bound answers `503`. Anyone who can reach the port can create
  mounts, so set `auth` where that matters.
- `RtspServer.mount_rules() -> MountRules` is a per-path table, editable while
  the server runs: `set(path, rule)`, `remove(path)`, `set_default(rule)`,
  `clear()`, `set_challenge(scheme, realm)` and `is_closed()`, plus `len(rules)`.
  `auth_failures(path) -> MountRuleAuthFailures | None` and
  `default_auth_failures()` count, per direction (`publish`, `read`), the
  requests a rule refused for the credential they carried (not the first
  challenge every client gets, not a stale nonce, not a `refuse` status); a
  path without a rule of its own returns `None` and counts on the default
  rule. The count is a rate signal: anyone who reaches the port can raise
  it, so a lock-out built on it can be triggered against a name's owner.
  `MountRule(publish=..., read=...)` takes a `MountPolicy`
  (`inherit()`, `open()`, `require(*MountCredential)` or
  `refuse(RefuseStatus.NOT_FOUND)`); `RtspServerConfig(default_mount_rule=...)`
  guards the first ANNOUNCE. A path rule's `Inherit` side uses the table's default rule; the default's `Inherit` uses the server-wide builder setting (`auth_*`). A bad path raises
  `RtspError(MOUNT)`; `MountPolicy.require()` with no credentials raises
  `ValueError` before the server is consulted; a credential with an empty
  username is refused by the server with `RtspError(MOUNT)` (the same rule
  given as the config's `default_mount_rule` is refused by `start()` with
  `RtspError(CONFIG_INVALID)`).
  `set_challenge` sets the scheme and realm of every 401 the server sends,
  also on a server whose config carries `auth`; that credential is then
  checked in the new scheme. A user name that contains `:` cannot
  authenticate while the challenge is Basic. From the moment
  `stop()` begins (also the `with` exit), and after a hard cancel, an edit
  raises `RtspError(CLOSED)`; `len(rules)` still answers. A server nobody edits behaves as before; see the
  [publish-ingest recipe](/docs/cookbook/receiving/rtsp-publish-ingest.md#per-name-credentials-and-refusing-a-publisher)
  for when a change takes effect.
- `RtspServer.remove_mount(path)` removes a mount of any kind. A live
  publisher gets the RTSP Notice 5402 and is disconnected. On-demand mounts
  stay registered after their publisher leaves until this removes them.
- `PublishMount` methods: `mount_path()`, `peer_count()` (PLAY readers),
  `generation()` (publishers that have ended on the mount), `publisher() ->
  PublisherInfo | None`, `stats() -> PublishMountStats`, `cancel()`,
  `into_demux_receiver(demux_config=None)`. The object stays usable after
  the transport is taken, after `remove_mount` and after the server stops.
- `PublisherInfo` fields: `peer` (`(host, port)`), `shape`, `klv`,
  `since` (a UTC-aware `datetime`: when the ANNOUNCE claimed the mount),
  `generation`. `since_unix_ms` (the same instant in milliseconds) is
  deprecated and is removed in 0.12.0.
- `PublishMountStats` mirrors every counter of the Rust snapshot, including
  `source_rejected`, `aus_reordered`, `ssrc_changes`, and `alignment` (a
  `ClockAlignment`: `NOT_APPLICABLE`, `PENDING`, `PROVISIONAL` or
  `SENDER_REPORT`).
- `ServerStats` adds `active_publishers`, `total_rtp_packets_received` and
  `total_rtp_bytes_received`.
- `RtspServerConfig(undelivered_timeout_ms=N)` (1000 to 60000, else
  `ValueError`; `None`, the default, is 10 s) is how long an ended
  connection, a reader's or a publisher's, may hold bytes its peer has not
  acknowledged, counted from its end. When it has passed the server resets
  the connection, logs one warning and counts it in
  `ServerStats.connections_reset_undelivered`, which `stats()` still reads
  after `stop()`. At most `max_sessions` ended connections are followed at
  once. For one more, those whose peer has caught up or is gone are let go;
  if that makes no room, the oldest of the source with the most is reset
  before its time and counted; that can be a healthy end whose
  acknowledgement was still on the way. Above 256 sessions the first step
  waits for the next look at the connections, within about 50 ms, so another
  can be reset in the place of one whose peer has just caught up. `stop()`
  does not wait for the timeout: a reader on a slow link that is to have the
  last of the stream needs a longer one than its last bytes take to arrive. A child made with the `fork` start method delays the reset
  (see "A forked child keeps the sockets it inherits"). Linux and Android
  only: on macOS and Windows the value is checked and has no effect.
- `RtspServerConfig(write_timeout_ms=N)` (1000 to 300000, else `ValueError`;
  `None`, the default, is 30 s; it cannot be turned off) is how long a peer, a
  reader or a publisher, may take nothing while a write to it waits.
  Then the server resets the connection, logs one warning and counts it in
  `ServerStats.write_timeouts`. Linux and macOS go by what the peer has
  acknowledged; on Windows the connection is reset when a write has waited and
  none was taken for this long, and so is that of a reader too slow for one
  write in that time. A player that pauses by not reading, without a `PAUSE`,
  meets it; for a long pause raise `session_timeout_secs` too.
- `RtspServerConfig(publisher_recv_buffer=N, reader_send_buffer=N)` (65536 to
  268435456 bytes, or 0, else `ValueError`; `None`, the default, is 0) size the
  kernel buffer of a connection that carries media itself (TCP-interleaved),
  from the RECORD or the PLAY on. 0 is the system's own sizing on Linux 5.15
  and later, 1 MiB on older Linux and 2 MiB on macOS and Windows. On Linux a
  connection of any size whose send side takes more kernel memory than the
  largest size the system has reported for its send buffer (Linux reports twice
  the size asked) plus 256 KiB, at three checks in a row, each at least a
  second after the one before, is reset, warned of once and counted in
  `ServerStats.connections_reset_send_memory`; on macOS and Windows that count
  reads 0. `stats()` still reads both counts after `stop()`. See [the resource
  policy](/docs/reference/resource-policy.md#live-connections-of-the-rtsp-server).

How each call ends:

| Call | Outcome | Meaning |
|---|---|---|
| `next_publisher(timeout)` | `None` | No mount arrived in time. Always the result when on-demand publishers are off. |
| `next_publisher`, `add_publish_mount`, `remove_mount` | `RtspError(CLOSED)` | The server is stopped (from the moment `stop()` begins) or hard-cancelled. A `next_publisher` parked on another thread wakes with it when `stop()` or the `with` exit runs, and within 100 ms of a hard cancel. |
| `add_publish_mount`, `remove_mount` | `RtspError(MOUNT)` | Duplicate or invalid path, or no mount registered at the path. |
| `into_demux_receiver` | `RtspError(CLOSED)` | The mount's transport was already taken, through this or any other handle to the mount. |
| iterating the receiver | `StopIteration` | End of stream: the mount was removed, the server stopped or was hard-cancelled, or its recording publisher left with end-on-exit on. What was already queued is delivered first. |
| iterating the receiver | `RtpError(CLOSED)` | The application cancelled it: `PublishMount.cancel()` or `DemuxReceiver.close()`. |

Rules the types do not enforce:

- **Receiver across publishers.** With end-on-exit off (the default), the
  receiver outlives publisher churn: between publishers it stays open and
  silent, and the next publisher's bytes arrive as ordinary continuity
  discontinuities when its tracks are the same; with other tracks they
  arrive as a new `DemuxEvent.ProgramMap`, after the previous publisher's
  last units on the PIDs that leave.
- **Every shutdown ends the mounts.** `stop()`, the `with` exit and
  `cancel_handle().cancel()` end every publish mount's receiver and wake a
  parked `next_publisher` with `RtspError(CLOSED)` (the hard cancel within
  100 ms); only the hard cancel skips the Notice 5402 teardown. At
  interpreter exit a server left open is
  hard-cancelled, so a daemon thread parked in `next_publisher` ends.
- **`next_publisher` blocking.** It releases the GIL while it waits. With
  `timeout=None` it waits until a mount arrives or the server stops, in 1 s
  slices that handle pending signals, so Ctrl-C interrupts it. Concurrent
  callers are served one at a time, so a call made while another waits can
  return later than its own `timeout`.
- **Expired handles.** `next_publisher` can return a mount that
  `remove_mount` removed while its handle waited in the queue. Its receiver
  ends at once.

ffmpeg pushes elementary tracks and cannot push KLV over RTSP; GStreamer's
`rtspclientsink` can push MPEG-TS or H.264 + KLV. The
[publisher ingest recipe](/docs/cookbook/receiving/rtsp-publish-ingest.md)
covers the same flow from Rust.

### RTSP push client

`RtspClient.push(config, description)` publishes to an RTSP server: it
connects, sends ANNOUNCE, SETUP `mode=record` for each track and RECORD,
and returns an `RtspPushSession` that sends the media interleaved on the
control connection. The server may be mediamtx, this library's `RtspServer`
(the [publisher ingest](#rtsp-publisher-ingest) above) or any server that
takes RTSP 1.0 RECORD over TCP.

```python
from tstrans.mpegts import Pts90khz
from tstrans.rtp import BasicAuth, PushDescription, RtspClient, RtspClientConfig

cfg = RtspClientConfig("rtsp://media.example:8554/cam1",
                       auth=BasicAuth("publisher", "secret"))
desc = PushDescription.h264_from_key_frame(first_key_frame, klv=True)
with RtspClient.push(cfg, desc) as push:
    for i, (access_unit, klv) in enumerate(frames):
        pts = Pts90khz.from_raw(i * 3000)
        push.send_video(access_unit, pts=pts)   # Annex B, decoding order
        push.send_klv(klv, pts=pts)             # one whole KLV unit
# The with exit writes what is queued, then TEARDOWN.
```

The surface:

- `PushDescription.mp2t()`, `h264(parameter_sets, *, klv=False)`,
  `h264_from_key_frame(annexb, *, klv=False)`, `h265(vps, sps, pps, *,
  klv=False)`, `h265_from_key_frame(annexb, *, klv=False)`, each taking
  any bytes-like object (`bytes`, `bytearray`, `memoryview`). The
  `*_from_key_frame` forms raise `ValueError` when the access unit lacks a
  parameter set; `h264()` given a list without an SPS and a PPS is refused
  by `push` with `RtspError(PROTOCOL)`.
- `RtspPushSession.send_ts(ts)` (whole TS packets, at most 1316 bytes, on an
  MPEG-TS push), `send_video(annexb, *, pts)`, `send_klv(klv, *, pts)`.
- `pause()`, `resume()`, `teardown()`, `close()`, `cancel_handle()`,
  `stats() -> RtspPushStats`, `end_reason() -> Optional[EndReason]`,
  `end_detail()`, `close_outcome() -> Optional[PushCloseOutcome]`,
  `is_session_alive()`, the `session_id` property, and the context
  manager. `stats()`, `end_reason()`, `end_detail()` and `close_outcome()`
  read the push's counters and end without the session: they never wait
  and keep answering after `close()`, `teardown()` and a conversion (for
  the push the sender then owns).
- `PushCloseOutcome` (frozen): `kind` (a `PushCloseKind`: `CLEAN`,
  `CANCELLED`, `MEDIA_LOST`, `TEARDOWN_REFUSED`, `TEARDOWN_TIMED_OUT`,
  `FAILED`), `status` (the RTSP status of a refused TEARDOWN, else
  `None`) and `detail` (the refusal's reason phrase or a failed close's
  text, at most 256 characters with control, bidirectional-format and
  line-separator characters replaced, else empty). `close_outcome()` is `None` until a close has finished (the
  session's `close()` or `teardown()`, or a sender shell's `finish()` or
  `close()`), then the first close's outcome.
- `into_mux_sender(program_config) -> MuxSender` and `into_sender() ->
  Sender` move an MPEG-TS push into a sender shell; the session is closed
  afterwards. Both raise `ValueError` on an elementary push, and
  `into_mux_sender` raises `MuxError(CONFIG_INVALID)` for a refused config,
  each leaving the session as it was. Neither waits for a send, `pause()`
  or `resume()` running on another thread: they raise `RuntimeError`,
  consume nothing and leave the session open; an `is_session_alive()`
  peeking at the session they wait for. A `cancel_handle()` taken from the
  session before the conversion stays the caller's: fired before the
  shell's end (`close()`, the `with` exit, collection), that end counts it
  as the shell's own `cancel_handle()` (see `sndbuf=` for what that
  changes), and once it has fired the shell's sends, `flush()` and
  `finish()` raise `CLOSED` as after the shell's own.
- `RtspPushStats`: `packets_sent`, `bytes_sent`, `sender_reports_sent`,
  `receiver_reports`, `fraction_lost_q8`, `cumulative_lost`,
  `frames_dropped_inbound`, `frames_dropped_at_close` (media a close
  discarded; `teardown()` is the call that reports such a loss),
  `undelivered_bytes` (what the server had not acknowledged when
  the client reset the ended connection, see `undelivered_timeout_ms`; read it from the closed
  session's `stats()`, where it is final within about a tenth of a second
  after that timeout).

How each call ends:

| Call | Outcome | Meaning |
|---|---|---|
| `RtspClient.push` | `RtspError` | A step failed; the connection is closed. The kind, in the order a push meets them: `UNSUPPORTED_TRANSPORT` for `transport_pref=TransportPref.UDP` or a URL carrying `?transport=udp` (refused before any SETUP is written); `PROTOCOL` for `rtsp_version=RtspVersion.V2_0` (no ANNOUNCE written), for a URL that does not parse and for a description that lacks a parameter set; `IO`, `TLS` and `TIMEOUT` for the connection, its TLS handshake and a request left unanswered; for a `401`, which the client answers once with the configured credential: `PROTOCOL` when the `401` carries no `WWW-Authenticate` header, `AUTH_FAILED` when no credential is configured or the retry is answered `401` again (the credential was refused), and `AUTH_REQUIRED` when the challenge offers no scheme the credential may answer (a Basic-only challenge under `DigestAuth`); `NOT_FOUND` for a `404` (no such path) and `PROTOCOL` for any other refused status (a server that does not take the codec answers `415`); for a SETUP reply the client cannot use, `PROTOCOL` (no `Transport` header, a transport that is not interleaved, no session, another session, or a channel pair it cannot take) and `UNSUPPORTED_TRANSPORT` (a `Transport` header whose port or channel pair does not parse). |
| a data call | `RtpError(CLOSED)` | The cancel handle fired, or the session was closed; also a call that was waiting for the session when a `close()`, `teardown()` or conversion on another thread took it (it sends nothing). |
| a data call | `RtpError(BROKEN)` | The server closed the connection, the connection failed or this machine's kernel took no byte of it for 5 s, a keepalive ping was answered `454`, or the server broke the framing. Also a TS payload that is empty or not whole packets, which leaves the session open. |
| `send_ts` | `RtpError(TOO_LARGE)` | More than 1316 bytes; nothing sent. |
| a data call | `ValueError` | A track the push did not announce (`send_klv` without `klv=True`, `send_video` / `send_klv` on an MPEG-TS push, `send_ts` on an elementary one) or an empty access unit or KLV unit; nothing sent. |
| `teardown()` | `RtspError` | The first of these that applies: `CLOSED` on a cancelled push (and on a session already closed); `PROTOCOL` with status `454` when the server had forgotten the session and queued media was dropped, whatever the TEARDOWN is answered; for the TEARDOWN itself, `PROTOCOL` (or `NOT_FOUND` for a 404) when the server refused it, `TIMEOUT` when no reply came within the 500 ms and `IO` when the connection had ended. `None` only when the queued media was written and the server accepted the TEARDOWN. The session is closed either way. |
| `close()`, the `with` exit | `None` | Whatever the server answered. |

Rules the types do not enforce:

- **A send waits only for the queue.** It returns once its packets are
  queued for the client's thread. Against a server that reads slowly it
  waits, GIL released, until room frees, the cancel handle fires (within
  about 100 ms), the session ends, or this machine's kernel has taken no
  byte of the connection for 5 s.
  Keepalive pings go out one at a time, so what waits on such a server's
  connection stays bounded.
  `pause()` and `close()` first wait for the queue the same way.
- **One call at a time.** A second thread's call waits for the one in
  progress; `stats()`, `end_reason()` and `end_detail()` never wait.
  `cancel_handle()` answers at once and is the way to end a waiting send.
  `is_session_alive()` never waits and never raises: a call in progress on
  another thread counts as live, and it reads `False` once the session is
  closed or converted. A `close()` or `teardown()` fires the cancel first
  only when a send, `pause()` or `resume()` on another thread holds the
  session: that call raises `CLOSED`, what is queued is dropped, and the
  session ends as a cancel. A send, `pause()` or `resume()` still waiting
  for the session is not cancelled: it runs nothing and raises `CLOSED`,
  and the close stays clean. A close that finds only an
  `is_session_alive()` peeking at the session waits for it.
- **A panic poisons the session.** A panic inside a call (a bug) leaves
  the session unusable: every later call that needs it raises
  `RtspError(CLOSED)` naming the poisoning, `is_session_alive()` reads
  `False`, `stats()` and `end_reason()` still answer, and `close()` /
  `teardown()` still end the push.
- **Ending a push through a shell.** `MuxSender.finish()` and
  `Sender.finish()` cancel nothing: each writes what the sender holds and
  closes the push, which, while the session is up, writes its queue and
  then sends TEARDOWN. Neither raises the TEARDOWN's answer: a session
  that ended first drops what was queued (a `Sender` whose push the
  server already ended raises the send's error). The session's
  `close_outcome()` says afterwards how that close went (`CLEAN` only when
  the queued media was written and the server accepted the TEARDOWN;
  `MEDIA_LOST`, `TEARDOWN_REFUSED` with the status, `TEARDOWN_TIMED_OUT`,
  `FAILED`), and `end_reason()` and `stats().frames_dropped_at_close` how
  the push ended and what a close dropped. A shell's `close()` cancels
  first, so it can drop packets queued a moment before, and the outcome
  reads `CANCELLED`. Sending through the session's `send_ts` and calling
  `teardown()` raises the same cases instead.
- **Keepalive.** `keepalive=True` (the default) sends a ping at half the
  session timeout the server advertises, or every `keepalive_interval_ms`
  when the config sets it: a `GET_PARAMETER` once the server's `Public`
  header lists it, an `OPTIONS` before that and after a server refuses a
  ping with `405` or `501`. mediamtx 1.21.4 ends a
  recording publisher after 10 s without a byte while it advertises 55 s:
  keep media flowing, or set an interval under 10 s.
- **After `pause()` the data calls still send**, and some servers end the
  session for that (mediamtx 1.21.4 closes the connection).
- **Collection.** A session collected without `close()` sets its cancel,
  discards what is queued and writes TEARDOWN without waiting for the
  reply. Interpreter exit cancels a call parked in a session left open.

The [push recipe](/docs/cookbook/sending/rtsp-push.md) has the MPEG-TS
form through `into_mux_sender`, the Rust and Java twins, and what mediamtx
and ffmpeg do with a push.

### H.264-over-RTP ingest (RFC 6184)

`tstrans.rtp` ships `H264Receiver` and its companions for ingesting bare
H.264 elementary streams over RTP/RTSP (RFC 6184 — single-NALU, STAP-A,
FU-A; packetization modes 0 and 1). This covers cameras that expose H.264
directly rather than wrapping video in MPEG-TS first. The gateway pattern
— receive AUs and re-mux them into MPEG-TS — is the headline use case:

```python
from tstrans.rtp import RtspClient, RtspClientConfig
from tstrans.mpegts import (
    Muxer, MuxerConfigBuilder, MuxerProgramConfigBuilder, VideoCodec, Pts90khz,
)

cfg = RtspClientConfig("rtsp://cam.local/h264")
# connect_h264 runs OPTIONS/DESCRIBE/SETUP/PLAY and stashes the negotiated
# H264DepayConfig (payload type + sprop-parameter-sets NALUs from the SDP).
with RtspClient.connect_h264(cfg) as session:
    # into_h264_receiver() keeps the session alive (pause/play still work).
    with session.into_h264_receiver() as rx:
        prog = (
            MuxerProgramConfigBuilder(program_number=1, pmt_pid=0x100)
            .add_video(0x101, VideoCodec.H264)
            .build()
        )
        mux = Muxer(MuxerConfigBuilder().add_program(prog).build())
        buf = bytearray(1316)
        for au in rx:                              # recv_au(), GIL released
            # au.pts is a 90 kHz presentation timestamp; AUs arrive in decode order.
            # MPEG-TS PTS uses the same clock, so no rescaling is needed.
            mux.push_video(au.annexb, pts=Pts90khz.from_raw(au.pts), key_frame=au.key_frame)
            while (n := mux.pull(buf)) > 0:
                pass   # write buf[:n] to file / SRT / etc.
```

**Types:**

| Name | Notes |
|---|---|
| `H264Receiver` | `listen(url, config=None)` for direct UDP; `into_h264_receiver()` from an RTSP session. `recv_au()` → `H264AccessUnit \| None`; `None` means the peer ended the session or the server accepted the TEARDOWN `teardown()` or `close()` sent on a session whose cancel was not set; a failed session (such as a failed control connection) raises `RtpError(BROKEN)` once, after the access unit that was open, then `RtpError(CLOSED)`, and `end_reason()` names it (these ends reach the receiver on a TCP-interleaved session; on a UDP session it reads its own socket and is not ended by the control connection: bound each wait with `recv_au(timeout_ms=…)` and read `end_reason()`); after a cancel, after a `close()` whose TEARDOWN was refused or not answered, or after a `teardown()` or `close()` on a session whose cancel had fired, it raises `RtpError(CLOSED)` once the access units it holds are handed out (unless the session had already ended for its own reason). Also iterable: `for au in rx` (a failed session raises `RtpError(BROKEN)` instead of ending; a cancelled loop raises `RtpError(CLOSED)`). |
| `H264AccessUnit` | `annexb: bytes`, `pts: int` (90 kHz ticks, i64), `key_frame: bool`, `rtp_timestamp: int`. |
| `H264DepayConfig` | `payload_type=96`, `parameter_set_injection=ParameterSetInjection.BEFORE_IDR`, `initial_parameter_sets=[]`, `max_au_bytes=8388608`. All kwargs. |
| `ParameterSetInjection` | `.NONE` — pass through as received; `.BEFORE_IDR` (default) — give each IDR access unit every cached SPS/PPS it does not carry, one per id, after a leading access unit delimiter and after its own sets of an earlier kind. |
| `H264DepayStats` | `aus_emitted`, `aus_dropped`, `seq_gaps`, `parameter_set_updates`, `ssrc_changes`, … (9 counters). |
| `RtpStats` | `malformed_packets`, `source_rejected`, `ssrc_rejected` (0 on an RTSP session over UDP whose `media_source` is `"any"`, and on an H.264 receiver, except one of a pinned RTSP session over UDP, which counts what comes before the client's first PLAY and, when the SETUP reply named an `ssrc=`, every packet of another SSRC). |

**Integration notes:**

- **`sprop-parameter-sets` handled automatically.** `connect_h264` decodes
  the SDP `a=fmtp` attribute and stores the SPS/PPS NALUs in the
  `H264DepayConfig` stashed on the session, every id it announces. With
  `BeforeIdr` (the default), the depacketizer gives each IDR access unit
  every stored or in-band SPS/PPS it lacks, after a leading access unit
  delimiter, and returns to the announced sets when the sender's SSRC
  changes — a decoder gets a clean start even when the camera omits
  in-band parameter sets.

- **`into_h264_receiver()` — session stays usable.** Unlike the JVM binding,
  the Python `into_h264_receiver()` does **not** consume the session object;
  `session.pause()` / `session.play()` remain available after the receiver is
  created and while it is live.

- **A receiver keeps its session's client alive.** A receiver from
  `into_demux_receiver()` or `into_h264_receiver()` holds the RTSP client
  as the `RtspSession` object does, so
  `RtspClient.connect(cfg).into_demux_receiver()` keeps receiving after the
  session object is collected; the client ends once the session and the
  receiver are both gone (the receiver's `close()` or its collection sends
  the best-effort TEARDOWN). Call the session's `close()` (or leave its
  `with` block) to end the stream: on a session whose cancel was not set, a
  TCP-interleaved receiver then ends with end of stream (`None`,
  `StopIteration`) once the server accepts the TEARDOWN, and with
  `RtpError(CLOSED)` after what is already queued when the server refuses
  it or does not answer within 500 ms. `teardown()` gives the same end of
  stream when the server accepts, but keeps the client: after a TEARDOWN
  it reports refused, the receiver runs on until `close()` or until the
  session and the receiver are both gone. On a session whose cancel handle had
  fired, `teardown()`, `close()` and the `with` exit are a cancel: the
  receiver ends with `RtpError(CLOSED)` after what is already queued,
  whatever the server answers (after `teardown()` alone, once the server
  accepts the TEARDOWN or closes the connection, or at `close()`). A session that had
  already ended for its own reason (a keepalive answered `454`, a wire
  failure, the peer's close) keeps that reason and that outcome. The
  session has one end-reason slot: open a new session (a new client) for
  each stream. A UDP receiver has its own socket and is not ended by any
  of this.

- **B-frame / DTS limitation.** `au.pts` is derived from the RTP timestamp
  (presentation time; AUs arrive in decode order). Most live cameras do not
  use B-frames — PTS = DTS. If the
  source uses B-frames, pass `au.pts` as the PTS and supply a separately-
  derived DTS via the relevant muxer overload.

- **Loss behavior.** A sequence-number gap drops the open AU and increments
  `rx.depay_stats().aus_dropped` and `.seq_gaps`. Loss is whole-AU only.

- **KLV pairing slot.** For a STANAG 4609 gateway, push KLV (from a
  separate UDP feed or a second RTSP m-line) to the same muxer using
  `mux.push_klv(klv_bytes, pts=Pts90khz.from_raw(au.pts), metadata_service_id=0x00)`.
  Pair by PTS using `Pairer` if the feeds are asynchronous.

- **RTCP is not processed on the H.264 path.** No RR/SR is sent, and
  received RTCP is discarded.

- **Stats accessors:** `rx.depay_stats()`, `rx.rtp_stats()`,
  `rx.socket_stats()` (returns a `SocketStats` — not Optional, unlike the
  SRT path).

- **Deadlines and end-of-stream diagnosis.** `rx.recv_au(timeout_ms=...)`
  bounds a single call — see [Recv deadlines](#recv-deadlines-recv_timeout--timeout_ms)
  above. `rx.end_reason()` / `rx.end_detail()` work the same as on
  `DemuxReceiver` / `Receiver` — see
  [Why did the stream end?](#rtsp-client) under RTSP client above.

**Rust twin:** [`examples/receiving/recv_rtsp_h264.rs`](/examples/receiving/recv_rtsp_h264.rs)
and the cookbook recipe [Ingest H.264 from an RTSP camera and remux to MPEG-TS](/docs/cookbook/receiving/recv-rtsp-h264-to-ts.md).

## UDP / TCP / RIST transports

These three are the raw datagram / stream transports — lighter than SRT or
RTP (no muxer shells), used to move pre-muxed TS bytes. Each exposes a
fluent builder. All three ship in published wheels. Their error types
(`UdpError`, `TcpError`, `RistError` and the matching `*ErrorKind`
`IntEnum`s) live in `tstrans.exceptions` and are also re-exported from each
submodule.

### UDP (`tstrans.udp`)

```python
from tstrans.udp import Transport, RecvTransport

# Sender — fixed peer.
with Transport.builder().url("udp://239.0.0.1:5000").ttl(8).build() as tx:
    tx.send(ts_bytes)                       # one datagram; default cap 1316 bytes

# Receiver — bind, then recv (timeout_ms=None blocks).
with RecvTransport.builder().bind_url("udp://@239.0.0.1:5000").build() as rx:
    payload, _addr = rx.recv(timeout_ms=1000)   # raises UdpError(BACKPRESSURE) on timeout — retryable
```

`recv()` returns `(payload, (host, port))`, the second element the
sender's address (see [the publisher's address](#the-publishers-address-and-the-source-pin)
below). Use `udp://@group:port` (the `@` prefix) on
`bind_url` for a multicast join; `RecvTransport.local_port()` (and
`local_addr()`, the `(host, port)` pair) reads back an ephemeral port when
you bind `:0`. `RecvTransport.local_addr_port()` is the deprecated name of
`local_port()`: it warns `DeprecationWarning` and is removed in 0.12.0. `close()` from another thread
ends a parked `recv()` with `UdpError(CLOSED)` within about 100 ms — it
fires the transport's cancel handle first. The handle itself is available
as `rx.cancel_handle()` (a `udp.CancelHandle` with `cancel()` /
`is_cancelled()`): `cancel()` from any thread ends the parked `recv()`
with `UdpError(CLOSED)` ("cancelled from another thread") and makes later
`send()` / `recv()` raise the same, without closing the object; `close()`
afterwards is quiet. `Transport.cancel_handle()` works the same way for
the sender (a UDP `send()` never parks, so the cancel is observed by the
*next* send).

### TCP (`tstrans.tcp`)

`Transport` sends and receives on one handle, one call at a time: a
`send()` or `stats()` waits while another thread is parked in `recv()`. A
`Listener` accepts inbound connections:

```python
from tstrans.tcp import Transport, Listener

# Client.
with Transport.builder().url("tcp://host:5001").nodelay(True).build() as conn:
    conn.send(ts_bytes)
    buf = bytearray(64 * 1024)
    n = conn.recv(buf)                       # bytes read into buf

# Server.
with Listener.builder().bind("0.0.0.0:5001").build() as listener:
    conn = listener.accept_blocking()        # -> Transport
    host, port = conn.peer_addr()            # the client's address
    with conn:
        n = conn.recv(buf := bytearray(64 * 1024))

# Server from a URL; the accepted connection becomes a shell.
with Listener.open("tcp://0.0.0.0:5001?listen=1") as listener:
    rx = listener.accept_blocking().into_demux_receiver()
    for event in rx:
        ...
```

`TransportBuilder.connect_to(addrs)` (Provisional) gives the `ipaddress`
objects to dial, in order, in place of resolving the URL's host; for
`tcps://` the host stays the name the certificate is checked against. An
empty list, an address that names no single host or one with an IPv6 scope
raises `ValueError`, text raises `TypeError`. See
[Send to an address a stranger named](/docs/cookbook/sending/dial-a-checked-address.md).

`Listener.open(url)` binds at once from a `tcp://ip:port?listen=1` (or
`tcps://ip:port?listen=1&cert=<pem>&key=<pem>`) URL and raises
`TcpError(URL)` for a URL without `?listen=1` or with a host name instead
of an IP literal. `Transport.into_receiver()`, `into_demux_receiver(demux_config=None)`,
`into_sender()` and `into_mux_sender(program_config)` consume the
connection into the matching `tstrans.shells` class; the transport raises
`TcpError(CLOSED)` afterwards, and a config that is refused raises before
the connection is taken, so a corrected retry converts the same one. The
shell owns the connection from then on: closing or dropping the converted
`Transport`, or a `cancel_handle()` taken from it earlier, no longer
reaches it (cancel through the shell's own `cancel_handle()`). A conversion
never waits for a `send()` or `recv()` running on another thread: it
raises `RuntimeError` and consumes nothing, and a transport already closed
or cancelled raises `TcpError(CLOSED)`. So does a conversion that a
`close()` or a cancel on another thread overtakes, and the connection then
ends as `close()` ends it. A cancel counts as overtaking only when
it lands after the conversion has first looked for one; a cancel that look
finds raises `CLOSED` too, but the object then still owns the connection, and
its `close()` or its collection ends it.
`peer_addr()` returns `(host, port)` and raises `TcpError(CLOSED)` once the
transport is closed or converted.

`tcp.TlsConfig` and `tcp.ClientCert` are deprecated: nothing accepts
them (the URL and `ListenerBuilder.tls()` below carry TLS), their
constructors warn `DeprecationWarning`, and they are removed in 0.12.0.

`tcps://` is compiled into the published wheels: callers verify against
native trust roots, or a custom CA with `tcps://host:port?ca=<pem path>`;
listeners serve TLS via `Listener.builder().bind("host:0").tls(cert,
key)` (PEM file paths). `Listener.builder().bind("host:0")` plus
`local_port()` gives you an ephemeral port.

`recv()` raises `TcpError(BROKEN)` once the peer closed the connection
(cleanly or not), and `send()` the same when the connection fails under
it. `ListenerBuilder.tls()` raises `TcpError(IO)` at `build()` for a file
that cannot be read or holds a PEM block that does not decode, and
`TcpError(TLS)` for any other certificate or key refusal, a file without a
certificate or a private key included.

`recv(buf)` refuses an empty `bytearray` with `ValueError`, and keeps
`buf` exported while it blocks: a resize of `buf` from another thread in
that window raises `BufferError` there, and the received bytes always
land in the buffer at the length you passed. `Listener.close()` and
`Transport.close()` are safe from another thread — a parked
`accept_blocking()` / `recv()` ends with `TcpError(CLOSED)` within
~100 ms, and so does a `send()` stalled behind a full socket buffer (the
send loop re-checks the cancel at its ~100 ms write-deadline tick; a
`tcps://` send can take longer: TLS first tries to write the records it
holds). `Transport.cancel_handle()` /
`Listener.cancel_handle()` return a `tcp.CancelHandle` (`cancel()` /
`is_cancelled()`) that ends a parked call with `TcpError(CLOSED)` without
freeing the object — the same flag `close()` fires first, as on every
other shell.

### RIST (`tstrans.rist`)

```python
from tstrans.rist import Transport, RecvTransport, EncryptionKey

# Sender.
with Transport.builder().url("rist://host:5004").build() as tx:
    tx.send(ts_bytes)

# Receiver — the @ prefix is REQUIRED on bind_url.
with RecvTransport.builder().bind_url("rist://@0.0.0.0:5004").build() as rx:
    payload = rx.recv(timeout_ms=1000)       # raises RistError(BACKPRESSURE) — retryable

# Encryption forces RistProfile.MAIN.
enc = EncryptionKey.aes256("pre-shared-secret")
tx = Transport.builder().url("rist://host:5004").encryption(enc).build()
```

The `@` prefix on `bind_url` is mandatory (per librist / ffmpeg
convention); omit it on the sender's `url`. Mixing them up raises
`RistError(INVALID_CONFIG)`. `EncryptionKey.aes128` / `aes192` / `aes256`
each force `RistProfile.MAIN` (the profile that carries encryption); the
default is `RistProfile.MAIN`; pass `RistProfile.SIMPLE` to `.profile()` (or `?profile=simple`
on the URL) for a Simple-only peer. Both transports return a `RistStats`
snapshot from `stats()`. `RecvTransport.local_addr()` / `local_port()`
read back the bound address; a `rist://@host:0` bind gets a kernel port in
the Main profile, and the Simple profile refuses port 0 with
`RistError(INVALID_CONFIG)` (its second port cannot follow a kernel-picked
one).

`close()` from another thread ends a parked `recv()` with
`RistError(CLOSED)`, detail "cancelled from another thread", within about
one librist poll window — it fires the transport's cancel handle first.
The handle itself is available as `rx.cancel_handle()` (a
`rist.CancelHandle` with `cancel()` / `is_cancelled()`): `cancel()` from
any thread ends the parked `recv()` the same way and makes later `send()`
/ `recv()` raise the same, without closing the object; `close()`
afterwards is quiet. `Transport.cancel_handle()` works the same way for
the sender (a RIST `send()` never parks — `rist_sender_data_write`
enqueues — so the cancel is observed by the *next* send).

### The publisher's address and the `source` pin

A UDP or RIST receiver reports the address publishing to it, and a `source` key
in its URL keeps it to one IP: `?source=<ip>`, or `?source=first`, which
takes the IP of the first datagram (UDP) or block (RIST) delivered. Neither
is proof of who is sending. The address is the source address the
datagrams carry, and nothing proves the sender can receive there: it can be
forged (an SRT, RTSP or TCP peer address is proven by a handshake, a UDP or
RIST one is not). On UDP, `source=first` is taken by the first datagram with
a payload that reaches the port, whoever sent it; on a RIST receiver
without a key, by the first block delivered, whoever sent it; with a
pre-shared key, only by a sender whose data decrypts, and that includes a
recording of the publisher's earlier data replayed from any address. Either
way it holds until the receiver is closed: there is no release. Use the
address for logging and per-address rules, not as an identity.

A server that gives each stream name its own port can let the first
publisher take the port and then decide whether to keep it. The wait for
that first publisher needs a limit, as any idle port does, and here it
matters more: `recv_bytes()` returns only aligned TS packets (four sync
bytes 188 bytes apart), so a first datagram with a payload that is not TS (a probe, a
stray byte) takes the lock and the receive then returns nothing until the
receiver is closed, unless that sender goes on to send TS. The example
closes the receiver when its idle limit passes and opens the port again:

```python
import threading
from tstrans.exceptions import UdpError, UdpErrorKind
from tstrans.shells import Receiver

def admit_first(port: int, blocked: set[str], idle_s: float) -> tuple[Receiver, bytes] | None:
    """Wait up to idle_s for the first TS packet on a name's port.

    Returns (receiver, packet) once its sender is allowed, or None when
    the sender is refused or nothing came in time; the receiver is then
    closed, and the caller calls again to reopen the port. `blocked` holds
    hosts in the form peer_addr() returns: an IPv4 sender on a dual-stack
    bind reads "10.0.0.5", not "::ffff:10.0.0.5".
    """
    # source=first: the IP of the first datagram with a payload takes the
    # receiver until close(), whoever sent it; every other IP is dropped
    # and counted in source_rejected(), and its sender is not told.
    rx = Receiver.open(f"udp://0.0.0.0:{port}?source=first")
    timed_out = threading.Event()

    def idle() -> None:                      # the server's idle rule
        timed_out.set()
        rx.close()                           # ends a parked recv_bytes()

    timer = threading.Timer(idle_s, idle)
    timer.start()
    try:
        try:
            first = rx.recv_bytes()          # the first TS packet
        finally:
            timer.cancel()
            timer.join()                     # the limit has run or never will
        if timed_out.is_set():
            rx.close()                       # the limit fired as data came
            return None
        addr = rx.peer_addr()
        assert addr is not None              # a packet was delivered
        host, _ = addr                       # what the datagrams carry, unverified
        if host in blocked:
            rx.close()                       # the lock is released only by closing
            return None
        return rx, first                     # open: the caller owns it now
    except UdpError as exc:
        rx.close()                           # quiet if the limit closed it
        if timed_out.is_set() and exc.kind == UdpErrorKind.CLOSED:
            return None                      # the limit closed it
        raise
    except BaseException:
        rx.close()                           # every other failure closes it too
        raise


blocked = {"192.0.2.7"}                      # your rule
while True:
    taken = admit_first(5004, blocked, idle_s=30.0)   # the name's port
    if taken is None:
        continue                             # refused or idle: open again
    rx, ts = taken
    with rx:
        while True:
            recorder.write(ts)               # your consumer
            ts = rx.recv_bytes()
```

After the first packet the data loop has no limit of its own, so a server
that must not wait forever closes the receiver from another thread when the
stream stops progressing.

A refused sender who keeps sending takes every reopened receiver again, so
refusing by `first` works only against a sender that stops.

- **Where.** `peer_addr() -> Optional[Tuple[str, int]]` and
  `source_rejected() -> int` on `shells.Receiver` and `shells.DemuxReceiver`
  (any `udp://` or `rist://` URL), `udp.RecvTransport` and
  `rist.RecvTransport`. The host is the IP as text, unbracketed; a scoped
  IPv6 host carries `%<scope id>` (`"fe80::1%2"`, the form
  `ipaddress.ip_address` parses and `socket.sendto` accepts), and an IPv4
  sender heard on a dual-stack bind is reported in IPv4 form. `peer_addr()`
  is `None` until the first datagram or block is delivered. The builders set
  the pin with `udp.RecvTransportBuilder.source(value)` and
  `rist.RecvTransportBuilder.source(value)` (`"first"` or an IP literal).
  `udp.SocketStats` and `rist.RistStats` gain `source_rejected` too, the
  same count read through `stats()`.
- **Without the key** every sender that reaches the receiver is delivered,
  interleaved, and `peer_addr()` names whichever delivered last.
- **The pin compares the IP address, never the port**, so a publisher that
  restarts, or whose NAT changes its port, continues. If its IP changes,
  its datagrams are turned away and counted, and the receiver delivers
  nothing until it is closed and reopened.
- **`source_rejected()`** counts what the pin turned away: datagrams on
  UDP; on RIST, datagrams from a new sender whose IP the pin refuses,
  datagrams whose source address could not be read, and delivered blocks
  refused on the read path. Neither sender is told. On UDP a datagram turned
  away is in no received counter. On RIST a block refused on the read path
  surfaces from the receive as the same `RistError(BACKPRESSURE)` a quiet
  link gives.
- **An empty UDP datagram** does not change `peer_addr()` and does not take
  a `first` lock; `udp.RecvTransport.recv()` still returns it, with its
  sender.
- An IPv4 sender on a dual-stack (`[::]`) bind is reported and compared in
  IPv4 form.
- **Refusals.** A sender URL with the key is refused, and so is a value that
  is neither an IP literal nor `first`; so is an IPv6 pin on a `udp://`
  receiver bound to an IPv4 address. A misspelt key (`?sourse=`) is ignored
  like any unknown key on `udp://` and `rist://`, which leaves the receiver
  without a pin.
- `peer_addr()` and `source_rejected()` never wait behind a receive parked
  on another thread; `stats()` does (see
  [What answers while another thread is parked](#what-answers-while-another-thread-is-parked)).

## HLS publisher (`tstrans.hls`)

> **Ships in the wheels.** `tstrans.hls` imports out of the box from a
> published wheel (the `hls` feature is default-on). It is unavailable only
> in a `--no-default-features` source build that omits `hls`, where
> `import tstrans.hls` raises `ImportError`. See the
> [HLS guide](/docs/guides/hls.md) for serving guidance, the KLV
> ride-along carriage modes, and latency tuning.

`HlsPublisher` segments pre-muxed MPEG-TS to disk and serves an HTTP
playlist; `MuxPublisher` is the pipeline shell that owns a muxer + an
`HlsPublisher` so you can push elementary streams instead of TS bytes:

```python
from tstrans.hls import HlsPublisher, MuxPublisher
from tstrans.mpegts import MuxerProgramConfigBuilder, Pts90khz, VideoCodec

publisher = (
    HlsPublisher.builder()
    .bind("127.0.0.1:0")               # 0 = ephemeral; read back via local_addr()
    .output_dir("/tmp/hls")
    .segment_duration_ms(2000)
    .build()
)
# .no_server() in place of .bind(...) writes the files and starts no HTTP server.

program = (
    MuxerProgramConfigBuilder(program_number=1, pmt_pid=0x1000)
    .add_video(0x1011, VideoCodec.H264)
    .build()
)

# with_config_hls CONSUMES the publisher.
mp = MuxPublisher.with_config_hls(publisher, program)
mp.push_video(nal, pts=Pts90khz.from_raw(0), key_frame=True)  # a keyframe past segment_duration begins a segment
pub = mp.finish_into_publisher()   # recover the publisher to finish() it cleanly
pub.finish()
```

For B-frame video, `mp.push_video_with_dts(nal, pts=..., dts=..., key_frame=True)` writes
both timestamps into the PES header. It needs exactly one configured video stream, and
`dts <= pts` is the caller's invariant. `rtp.MountHandle.push_video_with_dts` is the same
call on an RTSP mount.

`mp.push_data(data, pts=...)` writes one PES on the program's single data stream
(a pass-through: no framing, `pts` only for a `carries_pts=True` stream), and
`mp.push_video_misp(nal, pts=..., key_frame=..., misp=MispTimestamp.micros(us, status))`
splices an ST 0604 MISP timestamp SEI before the first VCL NAL unit, like
`Muxer.push_video_misp_to`; it needs exactly one configured video stream.
`status` is the ST 0603 Time Status byte, whose bits 4 to 0 are `11111`
(`0x1F` locked, `0x9F` lock unknown); any other byte raises `MuxError`
with kind `MISP_TIME`.

`HlsPublisher.local_addr()` is the server's `(host, port)` and `local_port()`
its port; both are `None` for a publisher built with `.no_server()`.

An unfinished `MuxPublisher` dropped without `finish_into_publisher()`
aborts: nothing is drained and no closing cut is written. The Rust type's
`Drop` drains best-effort; Python's does not.

`push_ts` (on the publisher) requires a 188-multiple and raises
`HlsError(UNALIGNED_PUSH_TS)` otherwise; once consumed (by `finish()` or
`with_config_hls`) further calls raise `HlsError(FINISHED)`.
`HlsMode.LIVE` / `EVENT` / `VOD` selects playlist behavior.

Both classes may be shared between threads — a pusher and a thread that
polls `stats()` or reads `local_addr()`, say. What each call does while a
push is in flight is listed under
[What answers while another thread is parked](#what-answers-while-another-thread-is-parked).

### The built-in server's limits and statistics

The server holds every client to the bounds described in the
[HLS guide](/docs/guides/hls.md#what-the-built-in-server-bounds). The
`hls://` URL keys carry them (`from_url("hls://127.0.0.1:0?max_connections=8")`),
and `HlsPublisherBuilder.http_limits(...)` sets them from keywords
(`max_connections`, `request_timeout_ms`, `write_timeout_ms`,
`min_send_rate`, `send_buffer`, `max_header_bytes`, `max_headers`): a keyword
left out keeps its value, what the URL or an earlier call set, else its
default. The later call wins: a `from_url` after `http_limits(...)` replaces
the limits it set. `http_limits_in_effect()` reads the seven as an `HttpLimits`
(read-only attributes named as the keywords). A value the server cannot run
with raises `HlsError(INVALID_CONFIG)` at `build()`.

`HlsPublisherBuilder.cors_origin("https://ui.example")` lets pages of that
web origin (or of every one, with `"*"`) play the stream from another origin;
see the [HLS guide](/docs/guides/hls.md#pages-on-another-origin-cors).
Text that is not an origin written exactly as a browser serializes it (the
guide has the rule) raises
`HlsError(INVALID_CONFIG)` at `build()` (ignored with `no_server()`), and `HlsError(URL)` from `from_url`
under the URL key `cors_origin`.

`HlsPublisher.server_stats()` returns an `HlsServerStats` (`None` when the
publisher was built with `no_server()`), `MuxPublisher.server_stats()` the
same counters while the shell runs the publisher, and
`HlsServerHandle.server_stats()` the same record after `finish_serving()`,
with the counts from before kept. None of them waits for a push. They raise
`HlsError(FINISHED)` once the publisher is consumed or the server shut down
(`MuxPublisher`: `CLOSED` after `finish_into_publisher()`).

### Keeping a completed VOD / EVENT playlist served

`finish()` writes the terminal playlist and tears the server down, so a VOD
stops being fetchable when the stream ends. Call `finish_serving()` instead
to finalize the playlist but keep the built-in HTTP server up — it returns
an `HlsServerHandle` with `local_addr()` and `shutdown()`:

```python
pub = mp.finish_into_publisher()
handle = pub.finish_serving()      # #EXT-X-ENDLIST written; server keeps serving
host, port = handle.local_addr()
print(f"VOD at http://{host}:{port}/playlist.m3u8")
# ... hold the handle while clients should be able to fetch ...
handle.shutdown()
```

The full `Publisher` ABC surface exposed through `tstrans.hls`:

| Method | Type | Notes |
|---|---|---|
| `push_ts(data: bytes) -> None` | `HlsPublisher` | 188-multiple buffer; raises `HlsError(UNALIGNED_PUSH_TS)` otherwise |
| `cut_segment() -> None` | `HlsPublisher` | Wall-clock segment cut hint; call on keyframe boundaries |
| `cut_segment_with_duration(media_duration_us: int) -> None` | `HlsPublisher` | Media-presentation-time-derived cut; `media_duration_us` is the PTS span of the completed segment in µs (same unit as `PublisherStats.*_us`); used by `MuxPublisher` internally |
| `finish() -> None` | `HlsPublisher` | Flush pending segment + write `#EXT-X-ENDLIST`; terminal |
| `stats() -> PublisherStats` | `HlsPublisher` | Cross-publisher stats snapshot; `MuxPublisher.publisher_stats()` returns the same record, and `MuxPublisher.stats()` the shell's own `MuxPublisherStats` |

## WebRTC playback (`tstrans.webrtc`)

`WhepServer` lets browsers play a mount over WebRTC: a viewer POSTs an SDP
offer to the mount's path (WHEP) and gets H.264 or H.265 video with the KLV
frame-locked to it, in an SEI message inside each access unit and on a `klv`
data channel. Mirrors the Rust `tst_webrtc::WhepServer`; ships in the wheels
(the `webrtc` feature is default-on).

```python
from tstrans.mpegts import Pts90khz
from tstrans.webrtc import MountConfig, WhepServer

# advertise= is the address viewers send media to (see the bullet below).
with WhepServer.bind("whep://0.0.0.0:8889?advertise=192.0.2.10") as server:
    mount = server.add_mount("/cam", MountConfig())
    # A browser POSTs its offer to http://192.0.2.10:8889/cam. pts is in
    # 90 kHz ticks; a KLV record rides the first frame pushed at or after it.
    mount.push_klv(st0601_record, pts=Pts90khz(pts))
    mount.push_video(annexb_access_unit, pts=Pts90khz(pts), key_frame=True)
    print(server.local_addr(), "viewers =", mount.stats().viewers)
```

- **The URL carries every setting.** `WhepServer.bind(url)` takes a
  `whep://` URL whose host is a literal IP; the query keys are `media_port`,
  `advertise`, `max_viewers` (1 to 64, default 10), `token`, `cors_origin`,
  `cert` and `key` (the [URL key table](/docs/reference/conventions.md)).
- **`wheps://` for HTTPS pages.** A page served over HTTPS may only POST its
  offer to an HTTPS endpoint: bind
  `wheps://0.0.0.0:8443?cert=server.crt&key=server.key` (PEM file paths). A
  missing or unreadable file raises `WebrtcError(TLS)` from `bind`, and no
  port is bound.
- **`advertise=` behind NAT.** Viewers send media to the addresses the
  answer offers: the bind address, plus `advertise` when set. A bind on
  `0.0.0.0` or `::` with no `advertise` offers each viewer the local address
  its request arrived on (and loopback), so a server on a LAN needs no address in its URL
  and follows an address change without a rebind. Behind NAT, or behind a
  reverse proxy on the same host, set `advertise=` to the address viewers
  reach (see [Network](/docs/guides/webrtc.md#network-ice-ports-tls)). One
  UDP port (`media_port`, default the signalling port) carries every viewer.
  `local_addr()` (signalling) and `media_addr()` return `(host, port)`
  tuples with the kernel's port when the URL asked for port 0.
- **Mounts.** `add_mount(path)` (or `add_mount(path, MountConfig())`) is an
  elementary H.264 mount with audio dropped and KLV in both carriages; set
  `MountConfig` fields to choose `MountKind.MP2T` (feed MPEG-TS with
  `push_ts`), `VideoCodec.H265`, `AudioPolicy.PASSTHROUGH_OPUS` (elementary
  mounts only), `KlvCarriage.SEI_ONLY` / `DATA_CHANNEL_ONLY`, the per-frame
  SEI budget or the per-viewer queue. Pushes never block: a full queue drops
  the frame and counts it in `MountHandle.stats()`. The pushes take any
  bytes-like input and release the GIL.
- **An MP2T mount runs one frame behind.** Its demuxer emits an access
  unit when the next one starts, so the last access unit of the bytes
  pushed waits for more, and a file's last access unit is never played.
- **Close semantics.** `stop()` closes the server, and is idempotent: every
  mount's pushes then raise `WebrtcError(CLOSED)` and the sessions end.
  `close()` (and leaving a `with` block) stops the server and closes the
  `WhepServer` object, after which every method raises
  `WebrtcError(CLOSED)`; the native server is freed when the last reference
  goes. Dropping the last reference to an unclosed `WhepServer` also stops
  it (bounded, with the GIL released), as with `tstrans.rtp.RtspServer`, so use
  `with` or call `close()`. A `MountHandle` does not keep its server alive:
  hold the server while you push, since
  `WhepServer.bind(url).add_mount(path)` returns a mount whose pushes raise
  `CLOSED` once the unreferenced server is collected.
  `MountHandle.close()` frees only the handle object; the mount keeps
  serving until `remove_mount(path)`, `stop()`, `close()` or the server's
  last reference goes.
- **Errors** are `WebrtcError` with `kind` a `WebrtcErrorKind` {`URL`, `IO`,
  `TLS`, `MOUNT`, `SERVER`, `PUSH`, `INTERNAL`, `CLOSED`}: `URL` for an
  unparsable bind URL, `IO` for a port that cannot be bound, `MOUNT` for a
  refused path or configuration, `PUSH` for a refused input (the other push
  family, an access unit without a NAL unit, a KLV record over 256 KiB),
  `CLOSED` after the mount or server closed. A `metadata_service_id` outside
  0..=255 raises `ValueError`.
- **Stats.** `WhepServer.stats()`, `MountHandle.stats()` and
  `MountHandle.sessions()` (one `SessionStats` per viewer, with
  `connected_for_ms` `None` until the session connects and `remote_addr` a
  `(host, port)` tuple once ICE has selected the viewer's address) are
  snapshots.
  None of the three waits: they read what the media thread last published
  (a session appears before its offer's reply reaches the viewer, and a
  session's own counters can be up to 100 ms old). Once the media thread has
  ended (`stop()` waits up to 2 s for it), `active_sessions` is 0 and no
  session is listed. `SessionStats` also
  carries `data_channel_open` and `klv_dc_skipped_unopened`, the KLV records
  skipped for that viewer before its data channel opened.
- **Operating a running server.** `WhepServer.set_max_viewers(n)` changes
  how many viewers may be connected at once, 0 to 64: 0 refuses every new
  viewer and keeps the connected ones, a lower number ends no session. Above
  64 raises `WebrtcError(SERVER)` ("invalid server config: max_viewers must
  be 0 to 64; got 65"), a negative number raises `ValueError`.
  `WhepServer.end_sessions(path)` closes every viewer session of one mount
  and returns how many were open; the mount stays and admits new viewers.
  It waits up to 2 s for the media thread (the GIL released) and raises
  `WebrtcError(MOUNT)` for an unknown path and `WebrtcError(SERVER)` when the
  media thread does not answer in time. After `stop()`, and once a panic has
  ended the media thread, both raise `WebrtcError(CLOSED)` for any path and
  any `n` from 0 up (a negative `n` is a `ValueError` first), and so does
  `add_mount`; `remove_mount` still removes the mount.

## Pipeline pairing (`tstrans.pipeline.Pairer`)

MPEG-TS programs that carry synchronized KLV (e.g. MISB ST 0601 UAS
Datalink) multiplex video on one PID and KLV on another, both timestamped
against the same 90 kHz clock but arriving in separate PES packets.
`Pairer` — wrapping the Rust core `PairingDemuxer` — correlates the two by
PTS without exposing demux events across the FFI boundary: you feed raw TS
bytes and get back `PairerOutput`s. `Pairer` is **not** a context manager
and is single-threaded (the consumer owns concurrency).

```python
from datetime import timedelta
from tstrans.pipeline import (
    Pairer,
    PairerConfig,
    PairerMode,
    PairerOutput,
    PairingDemuxerConfig,
)

video_pid, klv_pid = 0x101, 0x102

# Realtime nearest-PTS pairing, 100 ms tolerance. config=None → defaults
# (Realtime, 300 ms tolerance, 32/32 buffers).
cfg = PairingDemuxerConfig(
    pairer=PairerConfig(
        mode=PairerMode.Realtime,
        tolerance=timedelta(milliseconds=100),
    ),
)

pairer = Pairer(video_pid, klv_pid, cfg)
outputs = pairer.feed(ts_bytes)
outputs += pairer.flush()              # drain end-of-stream (trailing UnpairedKlv; buffered video too)

for out in outputs:
    match out:
        case PairerOutput.Paired(video=v, klv=k):
            # v.codec, v.raw (bytes); v.parse() returns list[NalUnit] | list[Obu]; k.payload (bytes)
            ...
        case PairerOutput.UnpairedVideo(video=v):
            ...
        case PairerOutput.UnpairedKlv(klv=k):
            ...
        case PairerOutput.PassThrough(event=ev):
            ...   # a tstrans.mpegts.DemuxEvent.* instance (ProgramMap, off-PID, …)

print(pairer.stats())   # {'paired': N, 'unpaired_video': N, 'unpaired_klv': N, 'pass_through': N}
```

The simplest form — `Pairer(video_pid, klv_pid)` — uses all defaults. To
tolerate arrival skew, switch to Buffered mode by passing
`mode=PairerMode.Buffered(max_lag=timedelta(milliseconds=200))` to
`PairerConfig`. Buffered mode holds samples until the lag window closes;
`flush()` releases any samples still waiting when input ends. Call it at
end-of-stream in **either** mode, though: it drains any unused KLV history as
trailing `UnpairedKlv` (e.g. metadata that arrived after the last video access
unit), so skipping it can drop tail metadata. `feed` and `flush`
each return a `list[PairerOutput]`; `feed` raises
`tstrans.exceptions.DemuxError` on non-conformant input. `stats()` and
`demuxer_stats()` return dicts; `reset_stats()` zeroes the pairing
counters without touching demuxer stats.

A signalled discontinuity (a set `discontinuity_indicator` on the video
PID, the KLV PID, or the program's PCR PID when that PID also carries a
stream) starts a new time base in either mode: nothing pairs across it,
with one limit: samples of the old clock still in flight behind the flag
are not marked, so with KLV muxed more than one sample behind its video and
a new clock within the pairing tolerance of the old one, such a KLV sample
can still pair with a new frame.
What the pairer held from before it leaves first: buffered video is paired
against the KLV seen before the boundary or leaves as `UnpairedVideo`, and
KLV that never paired leaves as `UnpairedKlv`. `Pairer` owns its demuxer, so
a reconnect of whatever feeds it bytes is invisible to it, like an encoder
restart that signals nothing: call `flush()` there yourself.

## Language-specific gotchas

- **GIL released in `push_*` methods.** Long-running CPU work (large NAL
  parses, big KLV blobs) doesn't block other Python threads. The
  `push_subtitle*()` methods release it too.
- **Subtitle config dataclasses reject `bool`-as-`int`.** PyO3 strictness
  means `True` is not silently coerced to integer `1` for fields that
  expect an integer codec selector. Same with `bytearray` vs `bytes`.
- **`MuxerFileSink` is a context manager — push on the proxy it
  yields.** Use `with m.write_file("out.ts") as proxy: ...` and route
  every `push_*` through `proxy`. Only proxy pushes drain to the file;
  pushing on the original Muxer (`m.push_video(...)`) inside the block
  bypasses the per-push drain and raises `MuxError(BACKPRESSURE)` once
  `buffer_packets` (default 10 000) accumulate. A short test may therefore
  appear to work even though a longer stream fails. Leaving the `with`
  block flushes and finalizes the file automatically.
- **Video / Audio events are raw-first; parsing is opt-in.** A
  `DemuxEvent.Video` / `DemuxEvent.Audio` carries `.raw` (the exact encoded
  bytes). Call `ev.parse()` to get typed units: for H.264 / H.265 / H.266
  video it's `list[NalUnit]`; for AV1 it's `list[Obu]`; for AAC ADTS it's
  `list[AdtsFrame]`; for MPEG-2 Audio it's `list[Mpeg2AudioFrame]`. For
  subtitles + AAC-LATM + AC-3 there's no typed frame parser yet — use `.raw`
  directly (AC-3 carriage is still sync-validated on demux). The
  free functions `tstrans.codec.split_units(raw, codec)` and
  `tstrans.codec.parse_audio(raw, codec)` do the same split and additionally
  return the conformance-issue list.
- **Bytes-like arguments.** `bytes`-like extraction uses a two-path
  approach: a true `bytes` is borrowed as is, and a `memoryview` or
  `bytearray` is first copied through `bytes()`. The second path predates
  the 3.11 floor; the stable ABI exposes the buffer protocol from 3.11,
  so the copy is no longer forced by the ABI. The Python API is uniform —
  you can pass `bytes`, `bytearray`, a `memoryview`, a NumPy `uint8` array
  or a list of ints and it works. An integer is refused with `TypeError`
  (an `int`, a `bool`, a NumPy integer scalar or 0-d integer array):
  `bytes(5)` would read it as five zero bytes.
- **`tstrans._native` is private.** Use `tstrans.X` (or `tstrans.mpegts.X`
  / `tstrans.klv.X` / ...) — never `tstrans._native.X`. The `_native`
  submodule may reorganize between versions.
- **`TSTRANS_LOG` bridges the Rust core's `tracing` events to stderr.**
  Set it before `import tstrans` (`EnvFilter` syntax, same as
  `RUST_LOG` — e.g. `TSTRANS_LOG=tst_rtp=debug`) to see diagnostics
  (keepalive failures, RTSP client warnings, …) that otherwise vanish silently
  — nothing installs a subscriber inside the extension by default.
  Unset means zero overhead beyond the one env lookup at import time;
  if the embedding process already installed its own `tracing`
  subscriber, this bridge never displaces it.

### Pandas + NumPy adapters

Optional pandas DataFrame adapters and NumPy snapshot views (one
Rust-to-Python `bytes` copy per access; see [Snapshot vs zero-copy](#snapshot-vs-zero-copy)
below) for the `tstrans` Python package. Requires the `[pandas]` extra:

```bash
pip install 'tstrans[pandas]'
```

Without the extra, `tstrans` works as documented in the core modules above. Calling any pandas adapter or any
NumPy `.payload_np` / `.raw_rbsp_np` / `.raw_np` accessor without the
extra raises:

```
ImportError: tstrans pandas adapters require: pip install 'tstrans[pandas]'
```

#### Quick start

```python
import tstrans.io
import tstrans.pandas

# Parse a .ts file into events
events = list(tstrans.io.parse_file("capture.ts"))

# Convert to DataFrame for analysis
df = tstrans.pandas.events_to_dataframe(events)
print(df.kind.value_counts())
#  Sample                  1234
#  Metadata                  56
#  ProgramMap                12
```

#### DataFrame adapters

##### KLV records — `klv_to_dataframe`

```python
from tstrans.io import extract_klv

records = list(extract_klv("capture.ts", parsed=True))
df = tstrans.pandas.klv_to_dataframe(records)
df.head()
```

`klv_to_dataframe` is polymorphic — it dispatches on the record type
and produces a per-set schema. Input must be homogeneous (one set type
per call); mixed input raises `TypeError`. Supported types: `UasDatalinkLs`
(ST 0601), `SecurityLs` (ST 0102), `PrecisionTimeStampPack` (ST 0605),
`VmtiLs` (ST 0903).

KLV DataFrames are indexed by `pd.DatetimeIndex` (with `tz="UTC"`,
named `pts`) derived from the per-record timestamp where present:
ST 0601 / ST 0903 use the `timestamp_us` field (microseconds since
the 1970 UTC epoch), ST 0605 uses its own precision timestamp. If a
record lacks a timestamp the row's index entry is `pd.NaT`; if NO
record in the batch has one the DataFrame falls back to
`pd.RangeIndex`.

**Column shape.** ST 0601 (UasDatalinkLs) flattens to its full set of
~50 scalar fields — fields like `frame_center_lat_deg`,
`frame_center_lon_deg`, `frame_center_elev_m`, `sensor_lat_deg`,
`sensor_lon_deg`, `sensor_alt_m`, `platform_heading_deg`,
`platform_pitch_deg`, `platform_roll_deg` are direct top-level columns
(no dotted composite namespacing). Enum-valued fields collapse to their
variant name string (e.g. `"FullyEncrypted"`). Per-field parse errors
(`KlvFieldError` entries) collapse to a single string `field_errors`
column using a `|` joiner with the per-error format
`tag<N>:<kind>:<message>` — the `|` (not `,`) joiner keeps the column
parseable even when an error `message` contains commas. A column holds
what the record's field holds: an ST 0601 IMAPB item sent as
`IMAP_BELOW_MINIMUM` or `IMAP_ABOVE_MAXIMUM` holds that end of its
range (the signal stays in the `imapb_specials` column), an item sent as
another special or as a sentinel is empty; a VMTI item sent as
`IMAP_BELOW_MINIMUM` or `IMAP_ABOVE_MAXIMUM` holds that end of its range
too, and one sent as another special is empty (the special stays in the
`imapb_specials` column). The
`zero_length_tags` columns list the items sent with a zero length, and
`segment_local_sets` and `amend_local_sets` hold one entry per occurrence
of Items 100 and 101.

**ST 0903 (VmtiLs) supports two modes:**

- `mode="summary"` (default): one row per VMTI record, with a
  `num_targets` column counting `VTargetPack` entries. Indexed by
  `pd.DatetimeIndex` of record timestamps.
- `mode="targets"`: one row per `VTargetPack`, indexed by
  `pd.MultiIndex` with levels `[pts, target_id]`.

```python
# Aggregate targets across the full capture
targets = tstrans.pandas.klv_to_dataframe(vmti_records, mode="targets")
```

##### DemuxEvents — `events_to_dataframe`

```python
df = tstrans.pandas.events_to_dataframe(events)
```

Union schema across all event kinds. Video / Audio / Subtitle events
collapse to `kind="Sample"`; KLV events collapse to `kind="Metadata"`;
ProgramMap / NonConformant / Discontinuity / ReconnectDiscontinuity
keep their own labels. (`Pat` is folded into `ProgramMap` by the
demuxer; it never appears as a separate kind.)

| Column | Type | Description |
|---|---|---|
| kind | str | `Sample` / `Metadata` / `ProgramMap` / `NonConformant` / `Discontinuity` / `ReconnectDiscontinuity` |
| pts_raw | u64 | `Pts90khz.raw` ticks |
| pts_ms | float | `Pts90khz.ms` (PTS in milliseconds) |
| dts_ms | float | DTS in ms (Sample events that carry it; otherwise NaN) |
| pid | u16 | Source PID (NaN for global events) |
| stream_type | str | `StreamKind` variant name (`Video` / `Audio` / `Klv` / `Subtitle`) |
| codec | str | Codec tag (`H264` / `H265` / `H266` / `Av1` / `Aac` / `Mpeg2Audio` / `WebVtt` / ...) |
| payload_len | int | byte length of the event payload — `len(raw)` for video / audio rows, `len(payload)` for KLV / subtitle rows |
| nal_count | int | Video-only — the per-AU unit count, obtained by running the opt-in `event.parse()` on each `_VideoEvent` row (NAL units, or OBUs for AV1). NaN on audio rows and on non-Sample rows |
| random_access | bool | TS adaptation-field RAI bit (video samples) |
| has_codec_parse_error | bool | Vestigial column, always `None` under the raw-first surface — the eager `codec_parse_error` field was dropped; conformance issues now surface via `event.parse(strict=True)` / `tstrans.codec.split_units`. Kept for schema stability. |
| issue | str | `NonConformant` event's issue text |
| issue_kind | str | `NonConformant` event's `.kind` enum variant name |

Payloads themselves stay on the original event objects — they're not
materialised in the DataFrame.

##### NAL / OBU lists — `nals_to_dataframe` / `obus_to_dataframe`

```python
# Extract NALs from a single video Sample (opt-in split via `.parse()`)
sample = next(e for e in events if type(e).__name__ == "_VideoEvent")
df = tstrans.pandas.nals_to_dataframe(sample.parse(), pts=sample.pts.ms)
df.nal_type_name.value_counts()
```

NAL type names are decoded via H.264 §Table 7-1 / H.265 §Table 7-1 /
H.266 V4 §Table 5 lookup keyed on `nal.kind`. Unknown types fall back
to `unknown_{n}`.

Columns: `kind`, `nal_type`, `nal_type_name`, `ref_idc` (H.264 only;
NaN elsewhere), `layer_id` (H.265/H.266 only; NaN on H.264),
`temporal_id_plus1`, `payload_len`, and `pts_ms` if the optional `pts`
argument was supplied.

```python
# AV1 sample (`.parse()` returns the OBU list)
df = tstrans.pandas.obus_to_dataframe(sample.parse(), pts=sample.pts.ms)
```

OBU schema: `obu_type`, `obu_type_name`, `temporal_id`, `spatial_id`
(both from the optional OBU extension; NaN when absent), `payload_len`,
and `pts_ms` if supplied.

##### Audio frames — `audio_frames_to_dataframe`

```python
from tstrans.codec import parse_aac_frames

frames = parse_aac_frames(buf)
df = tstrans.pandas.audio_frames_to_dataframe(frames)
df.plot(x="byte_offset", y="frame_length_bytes")
```

Polymorphic — detects `AdtsFrame` vs `Mpeg2AudioFrame` from the first
element. Mixed-type input raises `TypeError`. Enum-valued fields
collapse to their bare variant name (e.g. `"LC"`, not `"AacProfile.LC"`;
`"III"` for MPEG-2 Audio Layer III; `"JOINT_STEREO"` for the channel
mode). Struct-valued `AacChannelLayout` is kept as its `repr`.

`byte_offset` is the running cumulative offset of each parsed frame
inside the input buffer, computed by summing `frame_length_bytes`
from zero. For inputs produced by `parse_*_frames_with_resync`, this
does NOT account for skipped (garbage) bytes between recovered frames
— if you need absolute offsets across a resync boundary, pre-compute
them from the resync output itself.

#### NumPy snapshot views

Every byte-bearing class (NalUnit, Obu, AdtsFrame, Mpeg2AudioFrame, all
H.264/H.265/H.266 SPS/PPS/VPS/SliceHeaderLight, AV1 sequence/frame
headers) carries a `.payload_np` / `.raw_rbsp_np` / `.raw_np` accessor
that returns a `numpy.ndarray(dtype=uint8)` snapshot — each access
copies from Rust-owned storage into a fresh Python `bytes`, which
NumPy then views without further copy:

```python
import numpy as np
from tstrans.codec import parse_h264_sps

sps = parse_h264_sps(rbsp_bytes)
arr = sps.raw_rbsp_np   # snapshot np.ndarray(dtype=np.uint8)
```

Mapping:

- `.payload_np` — `NalUnit`, `Obu`, `AdtsFrame`, `Mpeg2AudioFrame`
- `.raw_rbsp_np` — H.264 / H.265 / H.266 `Sps` / `Pps` / `Vps` /
  `SliceHeaderLight`
- `.raw_np` — `Av1SequenceHeader`, `Av1FrameHeaderLight` (the field is
  named `raw`, not `raw_rbsp`)

These accessors are **read-only** views — `np.frombuffer` sets
`writeable=False` on Python `bytes`. Mutating attempts raise
`ValueError: assignment destination is read-only` by design.

##### Snapshot vs zero-copy

Each `.payload_np` / `.raw_rbsp_np` / `.raw_np` access materializes a
fresh Python `bytes` from Rust-owned storage (one copy), then NumPy
views that bytes object with no further copy. Per-access cost is
`O(payload_length)`; the view itself is a true zero-copy view over the
bytes object, but the bytes object is freshly allocated each time. For
repeated access on the same frame/NAL, cache the result manually:

```python
arr = nal.payload_np  # one copy from Rust
# use `arr` repeatedly — no further copy
```

Implementing the Python buffer protocol directly on the Rust types would
remove the bytes copy. It is not done because each of the ~15 PyClass
types would need `__getbuffer__` / `__releasebuffer__` magic methods
over stable Rust-owned storage.

For users who don't want the `.payload_np` indirection, the snapshot
is one line of stdlib NumPy:

```python
import numpy as np
arr = np.frombuffer(nal.payload, dtype=np.uint8)
```

Both forms are equivalent.

#### Common recipes

##### Plot platform altitude over time

```python
df = tstrans.pandas.klv_to_dataframe(uas_records)
df["sensor_alt_m"].plot()
# Or, if you want the framed-scene centre instead of the sensor itself:
df["frame_center_elev_m"].plot()
```

##### Filter Sample events by codec

```python
df = tstrans.pandas.events_to_dataframe(events)
h264_samples = df[(df.kind == "Sample") & (df.codec == "H264")]
```

##### NAL type histogram across an entire capture

```python
all_nals = []
for ev in events:
    if type(ev).__name__ == "_VideoEvent":
        all_nals.extend(ev.parse())  # opt-in split of each AU into NAL units
df = tstrans.pandas.nals_to_dataframe(all_nals)
df.nal_type_name.value_counts().plot.bar()
```

##### Audio frame-length over byte offset

```python
frames = list(parse_aac_frames(buf))
df = tstrans.pandas.audio_frames_to_dataframe(frames)
df.set_index("byte_offset")["frame_length_bytes"].plot()
```

#### Troubleshooting

**`TypeError: klv_to_dataframe requires homogeneous record types`** — your
input mixes ST sets (e.g. `UasDatalinkLs` + `SecurityLs`). Split into
per-set lists:

```python
from tstrans.klv import UasDatalinkLs, SecurityLs
uas = [r for r in records if isinstance(r, UasDatalinkLs)]
sec = [r for r in records if isinstance(r, SecurityLs)]
df_uas = tstrans.pandas.klv_to_dataframe(uas)
df_sec = tstrans.pandas.klv_to_dataframe(sec)
```

**KLV DataFrame falls back to `RangeIndex` instead of `DatetimeIndex`** —
none of your records had a populated timestamp. Common with legacy
ST 0102 SecurityLs (no internal timestamp) or partial captures whose
records pre-date the precision-timestamp tag.

**`field_errors` looks empty / non-empty unexpectedly** — lenient KLV
decode (the default) keeps a per-record `field_errors` list of
`KlvFieldError` entries for tags that failed to parse. The DataFrame
collapses these to a `|`-joined string. Empty `field_errors` becomes
the empty string `""`, not `NaN`. If you need a boolean instead, use
`df.field_errors.astype(bool)`.

**`nal_count` is `NaN` on audio rows** — by design.
`audio_frames_to_dataframe` is the audio-frame adapter; `nal_count` is
populated only on video Sample rows. See the column table above.

**`byte_offset` doesn't match the absolute byte position I expected** —
the cumulative offset is a running sum of `frame_length_bytes` starting
at zero, so it represents the offset within the contiguous-frame slice
the adapter saw. For `*_with_resync` flows, gaps caused by skipped
garbage bytes between frames are NOT reflected. Use the resync API
output directly when absolute byte offsets matter.

## Where this binding differs from the Rust core

- **Error kinds are the Rust variant names.** Since 0.7.0 every
  `*ErrorKind` in `tstrans.exceptions` is a per-domain subset of the
  Rust `tst_pipeline::binding::BindingErrorKind` table, spelled as the
  Rust variant in SCREAMING_SNAKE, and `import tstrans` fails (not a
  later `except`) if the two ever disagree. The 0.7.0 old→new table is in
  the CHANGELOG's 0.7.0 "Changed — Python binding" entry; the retired
  spellings were deprecated aliases through 0.7.x and are removed in 0.8.0.
  A poisoned handle raises `RuntimeError`; a panic inside a MUTATING call
  raises `pyo3_runtime.PanicException` and closes the object (later calls
  raise `CLOSED`; before 0.7.0 the object stayed usable); a panic inside a
  read-only accessor leaves it usable.
- **Pipeline-shell naming follows the C-ABI convention, not the Rust
  crate's.** The naming grammar:

  | Concept | Python |
  |---|---|
  | open a shell from a URL | `MuxSender.open(url, program)`: the one constructor; per-transport options are URL keys |
  | a raw transport | `tstrans.<t>.Transport` / `RecvTransport`; there is no `RawSender` / `RawReceiver` |
  | a TS-through shell | `tstrans.shells.Sender` / `Receiver` |
  | a builder | `srt.Builder` and the raw transports' `builder()`, only where the Rust side is a builder |
  | a failure | `<Domain>Error(kind=<Domain>ErrorKind.X)`; the domain is the transport's (or Mux, Demux, Klv, Codec) |
  | end of a receive session | `tstrans.shells.EndReason` |

  The composite shells keep the qualified `MuxSender` / `DemuxReceiver`
  names. All four live in `tstrans.shells`.
- **HLS ships in the wheels.** `tstrans.hls` imports out of the box from a
  published wheel (the `hls` feature is default-on); it raises
  `ImportError` only in a `--no-default-features` source build that omits
  `hls`.
- **RTSP passwords never round-trip to Python.** `BasicAuth` /
  `DigestAuth` hold the password in Rust memory; only `user` / `realm`
  (and `DigestAuth.algorithm`) are readable. `RtspServerConfig.tls_cert` /
  `tls_key` (PEM file paths, set together) light up an `rtsps://` bind.
- **Subtitle Mux API is dataclass-driven.** Rust uses struct-variant
  enums for subtitle codec config; Python wraps each variant as a
  separate dataclass (`DvbSubtitlingConfig`, `DvbTeletextConfig`,
  `Cea708StandaloneConfig`, `WebVttInTsConfig`).
- **`end_detail()` reads the Rust enum field directly, not a
  last-error channel.** The C ABI's `TstStreamEndReason` accessors read
  a recorded `KeepaliveFailed` / `TransportFailed` / `ProtocolError`
  message, or a `Redirected` location, through the shared thread-local last-error channel
  (`tst_get_last_error_str`), resetting it on every call. Python has no
  such channel — `end_detail()` reads the `msg` field straight off the
  Rust `EndReason` value. A recorded end reason is data, not a
  failure, so it never touches `tstrans.exceptions`.
- **`last_seen(pid)` returns a `datetime` or `None`, not `0`, for "never
  seen".** The C ABI has no `Option` in its getter shape, so it uses a
  `0` sentinel of epoch microseconds; Python's `None` is the honest absent
  value.
- **No bindings for low-level `mpegts::demux::low_level::*`.** The Rust
  core exposes extension points there; the Python wrap omits them
  (would need PyO3 wrapping of trait objects).
- **Optional `[pandas]` extra is opt-in.** The `tstrans.pandas`
  submodule is only available if `pip install tstrans[pandas]` was
  used. Importing without the extra raises `ImportError` with a clear
  message.

(For pandas + NumPy specifics, see the
[Pandas + NumPy adapters](#pandas--numpy-adapters) sub-section under
"Language-specific gotchas" above.)

### Moving from 0.8

Deprecated in 0.9.0 and removed in 0.11.0. In 0.9 and 0.10 each old spelling
worked and emitted a `DeprecationWarning`; from 0.11.0 a module name in the
left column raises `AttributeError`, the shell classes have no `from_url`,
and calling `MuxSender(...)` or `DemuxReceiver(...)` raises `TypeError`.

| 0.8 (removed in 0.11.0) | 0.9 and later |
|---|---|
| `tstrans.srt.{Sender, Receiver, MuxSender, DemuxReceiver}`, `tstrans.rtp.{MuxSender, DemuxReceiver}` | `tstrans.shells.*` |
| `tstrans.srt.{CancelHandle, SocketStats}`, `tstrans.rtp.{CancelHandle, SocketStats}` | `tstrans.shells.{CancelHandle, SocketStats}` |
| `tstrans.srt.RecvEndReason`, `tstrans.rtp.StreamEndReason` | `tstrans.shells.EndReason` |
| `tstrans.rtp.Sender` / `Receiver` | `tstrans.rtp.Transport` / `RecvTransport` |
| `Class.from_url(url, ...)`, `MuxSender(url, ...)`, `DemuxReceiver(url, ...)` on a shell | `Class.open(url, ...)` |
| the `pkt_size=` keyword of `MuxSender(url, ...)` over rtp | the `?pkt_size=` URL key (`rtp.Transport` still takes `pkt_size=`) |

A star import does not bring the shell names in: after
`from tstrans.srt import *` (or `from tstrans.rtp import *`) a bare `Sender`
is a `NameError`. Import them from `tstrans.shells`.

`ManagedSender` / `ManagedReceiver` / `ManagedMuxSender` /
`ManagedDemuxReceiver` keep `from_url`: they are SRT-specific.

## Known gap

The NumPy accessors copy once per access; there is no zero-copy
Python-buffer-protocol path (see
[Snapshot vs zero-copy](#snapshot-vs-zero-copy)).
