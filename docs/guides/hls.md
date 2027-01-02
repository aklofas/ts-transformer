# HLS Publisher Guide


> **Who this is for:** You want to serve a live (or completed) MPEG-TS
> stream as HLS — `.ts` segments plus a rolling `.m3u8` playlist — to a
> browser-based player or a downstream CDN, with MISB KLV telemetry riding
> along inside the segments.

> **You will learn:**
> - What the HLS publisher is (a segmenter first, an HTTP server second)
> - The minimal Rust and Python publish loops
> - LIVE / EVENT / VOD modes and `finish_serving` semantics
> - How to serve segments in production (reverse proxy / CDN / built-in server)
> - How KLV rides the segments and how a web player reads it
> - Where segments begin (PAT → PMT → IDR when a keyframe comes in time:
>   see [Segment guarantees](#segment-guarantees)) and latency tuning

## What it is

The HLS publisher lives in its own crate, `tst-hls`. It is **segmenter
first**: it takes pre-muxed MPEG-TS bytes (or elementary streams, through
the `MuxPublisher` shell, which begins each segment with PAT and PMT, and on a
keyframe when one comes in time: see [Segment guarantees](#segment-guarantees)),
cuts them into `.ts`
segments, and maintains an RFC 8216 media playlist. The open segment's
file grows in the output directory until it is cut, and `playlist.m3u8` is
rewritten there on every cut, in VOD mode only at `finish` (atomically, so a
reader never sees a torn playlist); the built-in HTTP server renders the
playlist from memory during the run (`no_server()` / `HlsConfig::serve = false` skips the server and writes the files only).
Production deployments usually put a reverse proxy or CDN in front of the
built-in server, or point a static web server at the output directory.

The publisher plugs into the same `tst_core::publisher::Publisher` trait as
any other segmented sink, so the `MuxPublisher` pipeline shell drives it the
same way `MuxSender` drives a transport: push video / KLV / audio, and the
shell muxes + segments + writes the playlist for you.

`tst-hls` is supported: it ships default-on in the Python wheels
(`tstrans.hls`) and behind the opt-in `hls` Cargo feature in the C binding
(`TST_HAS_HLS`), and the JVM binding via `org.tstrans.hls` — see
[Quickstart (Java)](#quickstart-java) below.

## Quickstart (Rust)

Drive the publisher through `MuxPublisher`, pushing elementary streams:

```rust
use std::time::Duration;
use tst_core::mpegts::common::Pts90khz;
use tst_core::mpegts::mux::{KlvStreamType, MuxerConfig, MuxerProgramConfigBuilder, VideoCodec};
use tst_core::publisher::Publisher;
use tst_hls::{HlsMode, HlsPublisherBuilder};
use tst_pipeline::MuxPublisher;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let publisher = HlsPublisherBuilder::new()
        // Default bind is 127.0.0.1:8080 (loopback). Bind all interfaces
        // (0.0.0.0) only behind a reverse proxy or with auth + TLS.
        .output_dir(std::env::temp_dir().join("hls-demo"))
        .segment_duration(Duration::from_secs(4))
        .playlist_window(6)
        .mode(HlsMode::Live)
        .build()?;
    if let Some(addr) = publisher.local_addr() {
        println!("serving http://{addr}/playlist.m3u8");
    }

    // One program: H.264 video + PrivateData KLV. `carries_pts: true` puts a
    // PTS in every KLV PES; hls.js discards a KLV PES that has none.
    let mut program = MuxerProgramConfigBuilder::new(1, 0x1000);
    program.add_video(0x1011, VideoCodec::H264);
    program.add_klv(0x1031, KlvStreamType::PrivateData, true);
    let mut config = MuxerConfig::builder();
    config.add_program(program.build());
    let shell = MuxPublisher::with_config(publisher, config.build()?)?;

    // Your encoder's output: one Annex-B access unit and one KLV local set per tick.
    let (nal_bytes, klv_bytes, pts): (Vec<u8>, Vec<u8>, i64) = (vec![0, 0, 0, 1, 0x65, 0xA5], vec![], 0);

    // A keyframe begins a new segment once the open one has reached
    // segment_duration, the length a segment aims for.
    shell.push_video(&nal_bytes, Pts90khz::new(pts), /* key_frame */ true)?;
    shell.push_klv(&klv_bytes, Pts90khz::new(pts), 0)?;

    // To keep the completed playlist fetchable after the stream ends, use
    // finish_serving() instead of finish(). Dropping the publisher writes no
    // end tag.
    let publisher = shell.finish()?;
    // finish() flushes the final segment and writes the playlist, then tears
    // the server down. In every mode the final playlist ends with
    // #EXT-X-ENDLIST, which tells a client to stop polling; the built-in
    // server is gone by then, so it reaches clients through a static server
    // on output_dir, or through finish_serving().
    publisher.finish()?;
    Ok(())
}
```

Optional builder knobs: `.basic_auth("user", "secret")`,
`.cors_origin("https://ui.example")` (see
[Pages on another origin](#pages-on-another-origin-cors)), `.enable_tls(cert,
key)` (requires the `tls` feature), `.max_segment_duration(dur)` (see
[Segment guarantees](#segment-guarantees)).

An `hls://` or `hlss://` URL with `user:pass@` is refused; put credentials in
the `auth_user` and `auth_pass` query keys.

## Quickstart (Python)

The Python surface mirrors the Rust one. Wheels ship it default-on:

```python
from tstrans.hls import HlsPublisher, MuxPublisher
from tstrans.mpegts import (
    KlvStreamType, MuxerProgramConfigBuilder, Pts90khz, VideoCodec,
)

publisher = (
    HlsPublisher.builder()
    .bind("127.0.0.1:0")               # 0 = ephemeral; read back via local_addr()
    .output_dir("/tmp/hls-demo")
    .segment_duration_ms(4000)
    .build()
)
host, port = publisher.local_addr()   # None with no_server()
print(f"serving http://{host}:{port}/playlist.m3u8")

program = (
    MuxerProgramConfigBuilder(program_number=1, pmt_pid=0x1000)
    .add_video(0x1011, VideoCodec.H264)
    # PrivateData KLV (stream_type 0x06 + KLVA) is the web-friendly carriage.
    .add_klv(0x1031, KlvStreamType.PRIVATE_DATA, carries_pts=True)
    .build()
)

# with_config_hls CONSUMES the publisher.
mp = MuxPublisher.with_config_hls(publisher, program)
mp.push_video(nal, pts=Pts90khz.from_raw(pts), key_frame=True)  # a keyframe past segment_duration begins a segment
mp.push_klv(klv, pts=Pts90khz.from_raw(pts))

pub = mp.finish_into_publisher()   # recover the publisher to finish it cleanly
pub.finish()
```

## Quickstart (Java)

The JVM surface mirrors the Rust and Python ones under `org.tstrans.hls`:

```java
import java.net.InetSocketAddress;
import org.tstrans.hls.HlsMode;
import org.tstrans.hls.HlsPublisher;
import org.tstrans.hls.MuxPublisher;
import org.tstrans.mpegts.KlvStreamType;
import org.tstrans.mpegts.MuxerConfig;
import org.tstrans.mpegts.VideoCodec;

HlsPublisher publisher = HlsPublisher.builder()
    .bind("127.0.0.1:8080")            // loopback by default; front with a proxy to expose
    .outputDir("/var/cache/hls")
    .segmentDurationMs(4000)
    .playlistWindow(6)
    .mode(HlsMode.LIVE)
    .build();
InetSocketAddress addr = publisher.localAddr().orElseThrow(); // empty with noServer()
System.out.println("serving http://" + addr.getHostString() + ":" + addr.getPort() + "/playlist.m3u8");

MuxerConfig program = MuxerConfig.builder()
    .programNumber(1).pmtPid(0x100)
    .addVideo(0x101, VideoCodec.H264)
    .addKlv(0x102, KlvStreamType.SYNCHRONOUS_METADATA, true)
    .build();

MuxPublisher shell = MuxPublisher.withConfigHls(publisher, program); // consumes `publisher`
shell.pushVideo(annexBNal, pts, /*keyFrame=*/ true);   // past segmentDuration, a key frame begins a segment
shell.pushKlv(klvBytes, pts, 0);                        // raw LS bytes; AU-cell added by the muxer

HlsPublisher back = shell.finishIntoPublisher();        // consumes the shell
back.finish();                                          // or back.finishServing() to keep serving
```

## Modes and `finish_serving`

| Mode | Playlist behavior | ENDLIST written? | Disk eviction? |
|---|---|---|---|
| `HlsMode::Live` | Rolling window: the `playlist_window` newest segments, more while dropping the oldest would leave less than three target durations | On `finish` | Yes — a segment that has left the playlist stays on disk, and is still served, for its own length plus that of the longest playlist so far (at least `playlist_window` target durations); a later cut deletes it |
| `HlsMode::Event` | Monotone-growing (no eviction), `#EXT-X-PLAYLIST-TYPE:EVENT` | On `finish` | No |
| `HlsMode::Vod` | Same as Event, tagged `#EXT-X-PLAYLIST-TYPE:VOD`, but no playlist is served (404) or written until `finish`; use EVENT to watch a recording while it is made | On `finish` | No |

`Publisher::finish` writes the terminal playlist and tears the server down (if there is one; a `no_server()` publisher has none and `finish_serving()` is refused).
For EVENT and VOD that is usually **not** what you want — the point of a VOD
is that it stays watchable after the stream ends. Use `finish_serving`
instead: it finalizes the playlist but keeps the built-in HTTP server up,
returning an `HlsServerHandle`.

```rust
// Finish the stream but keep serving the completed VOD/EVENT playlist
// and its segments until the handle is dropped or .shutdown() is called.
let handle = publisher.finish_serving()?;
println!("VOD available at http://{}/playlist.m3u8", handle.local_addr());
// ... hold the handle for as long as clients should be able to fetch ...
handle.shutdown();
```

In Python, `HlsPublisher.finish_serving()` returns the same
`HlsServerHandle` (with `local_addr()`, a `(host, port)` tuple, and
`shutdown()`); on the JVM `finishServing()` returns one whose
`localAddr()` is an `InetSocketAddress`.

## Serving in production

A live stream can be served two ways. The built-in HTTP server renders the
live playlist from memory, and `playlist.m3u8` is also rewritten atomically
in `output_dir` at every cut, so a static origin serves it too. The built-in
server is not meant to face clients directly. It binds loopback
(`127.0.0.1:8080`) by default (call `no_server()` to start none); binding all interfaces (`0.0.0.0`) is an
explicit choice you have to make, and even then the recommended production
shapes are:

- **Reverse-proxy the built-in server** — the shape for a live stream. Keep
  it on loopback and put nginx / a media server / a CDN origin in front for
  caching, TLS termination, auth, and access control.
- **Serve the output directory statically.** `playlist.m3u8` is rewritten in
  `output_dir` on every cut, so a static web server or CDN pointed at the
  directory serves the stream live as well as after it finishes; in VOD mode
  it is written only at `finish`. The newest `segment_*.ts` file is still
  growing until the playlist names it (the finish path writes the
  terminal playlist with `#EXT-X-ENDLIST` in every mode, so clients stop
  reloading it; a publisher that is dropped, or a process that dies, leaves
  a playlist without it). Serve with `Cache-Control:
  no-cache` on the playlist, as for any live HLS origin, and a short
  `max-age` on the segments (see [Cache headers](#cache-headers)).
- Enable `basic_auth` and/or `enable_tls` on the builder if the built-in
  server must face untrusted clients directly, but a reverse proxy is the
  more flexible option.

### Cache headers

The built-in server tells a cache what it may keep:

- **A segment** carries `Cache-Control: max-age=N` and the matching `Expires`,
  where `N` is the target duration times one more than `playlist_window`, in
  seconds: 28 at the defaults (4 × 7). It is the same in LIVE, EVENT and VOD,
  so set `playlist_window` higher to let a cache keep an EVENT or VOD segment
  longer.
- **Everything else** (the playlist, a preflight, every error) carries
  `Cache-Control: no-cache`: a cache asks the server again each time.

**Purge the cache when you restart a publisher.** A publisher started again
in the same `output_dir` begins again at `segment_00000.ts`, so a segment a
cache kept from the run before has the name of a new one. The short lifetime
ends that by itself after `N` seconds; a restart within them can still meet
an old segment. Purge the cache in front of the server at a restart, or
publish under a new URL.

A server or CDN that serves `output_dir` itself sets its own headers. The same
values are safe there; a lifetime of a day on the segments is not, unless each
run has its own directory and URL.

### Pages on another origin (CORS)

A page that plays the stream with hls.js reads the playlist and the segments
with `fetch` or `XMLHttpRequest`, and a browser lets it read them from another
origin (another scheme, host or port) only when the server says so. By default
the server says nothing, which is right when the page and the stream share an
origin, for example behind one reverse proxy. Otherwise name the page's origin:

```rust
let mut builder = HlsPublisherBuilder::new();
builder.cors_origin("https://ui.example");
```

The URL key is `cors_origin` (`hls://0.0.0.0:8080?cors_origin=https://ui.example`),
Python has `cors_origin(...)` on the builder, the JVM `corsOrigin(...)`, and C
`tst_hls_publisher_builder_cors_origin`. The value is `*` (every origin) or one
origin, written exactly as a browser serializes it, because the browser compares
the two texts byte for byte:

- `http://host[:port]` or `https://host[:port]`, scheme and host in lower case;
- an internationalised name in its `xn--` form, an IPv4 host as four decimal
  numbers without leading zeros, an IPv6 host in brackets in its shortest form
  (`[2001:db8::1]`);
- no default port (`:443` on `https`, `:80` on `http`) and no leading zeros in
  another port;
- no path, no trailing slash and nothing else after the port.

Any other text is refused, in a URL when it is parsed and through a setter when
the publisher is built (without the built-in server, `no_server()`, the setter's
text is ignored).

What the server then does:

- **Every response it writes carries `Access-Control-Allow-Origin`** with that
  value, and `Vary: Origin` when it names one origin. The `401` and the `404`
  carry it too, so the page can tell a refused password or a segment that is
  gone from a network failure. The `400` and `431` to a request that does not
  parse carry none.
- **A preflight is answered before authentication.** A browser sends one, an
  `OPTIONS` request, before a cross-origin request with an `Authorization`
  header, and never with credentials. The answer is a `204` that allows `GET`
  and `OPTIONS`, the request headers `Authorization` and `Range`, and may be
  kept for 600 s. It is the same for every path, whether the name exists or
  not, and repeats nothing from the request.
- **Every other request still needs the credentials** of `basic_auth`, an
  `OPTIONS` that is no preflight included. With them such an `OPTIONS` is
  answered `404`, as every method but `GET` and `HEAD` is.

`Access-Control-Allow-Credentials` is never sent, so a password the browser
keeps for the server is of no use to another origin's page: under `basic_auth`
the page sends the `Authorization` header itself (hls.js: `xhrSetup`).

CORS protects a browser's user, not the stream. Any client that is not a
browser ignores it; use `basic_auth` and `hlss://` to keep a stream private.

### What the built-in server bounds

The built-in server holds every client to the bounds of `HttpLimits`. Each
has a default that a public-facing server would also choose; change them
with the URL keys of the same names (see the URL key table in
[conventions](/docs/reference/conventions.md)) or from code. In Rust,
`HlsPublisherBuilder::http_limits` replaces all seven, those a URL named
included, and `config().http_limits` reads the limits in effect, so
`b.http_limits(b.config().http_limits.with_max_connections(8))` changes one
and keeps the others. The JVM does the same: `httpLimits(HttpLimits)`
replaces all seven and `httpLimits()` reads them
(`b.httpLimits(b.httpLimits().withMaxConnections(8))`). Python and C change
one limit at a time: Python `http_limits(max_connections=8)` changes the
limits it is given and keeps the rest (`http_limits_in_effect()` reads them),
and C has one setter per limit (`tst_hls_publisher_builder_max_connections`,
…), each keeping the others, and one getter per limit
(`tst_hls_publisher_builder_get_max_connections`, …). In every binding the
later call wins: a `from_url` (JVM `fromUrl`) replaces the limits set before
it, and a limits call after a `from_url` changes what the URL set. A zero
cap or timeout is refused when the publisher is built. A head limit or send
buffer over its most is refused where it is given: in a URL when the URL is parsed (kind `URL`), through a setter when
the publisher is built (kind `INVALID_CONFIG`); C reports `TST_E_HLS_CONFIG`
on both paths.

| Limit | Default | What it bounds |
|---|---|---|
| `max_connections` | 256 | Connections served at once; one the server has ended and that still holds bytes in its kernel keeps its place. |
| `request_timeout` | 10 s | The TLS handshake, then each request head, each on its own. It is also the keep-alive idle bound: a connection that sends no next request within it is closed, counted from when the last response was handed to the kernel, not from when the client had it. |
| `write_timeout` | 30 s | A write that makes no progress this long resets the connection. |
| `min_send_rate` | 32 KiB a second | The slowest a client may take a response (0 turns the rule off). |
| `send_buffer` | 256 KiB | Each connection's send buffer in the kernel (0 leaves it to the kernel; 1 to 4 095 count as 4 096). |
| `max_header_bytes` | 16 KiB (at most 64 KiB) | The largest request head; a larger one is answered `431`. |
| `max_headers` | 64 (at most 1 024) | The most header lines in one request; more are answered `431`. |

**The cap and eviction.** At `max_connections` a newcomer takes the place of
an idle connection: one waiting for its first request or for the next with
nothing of it in progress (no response being sent or left to write, no bytes
from its client waiting unread in the kernel, none its client has not
acknowledged). Of the client sources with an idle connection, the one that
holds the most places gives its oldest idle connection, which is closed; a
source is an IPv4 address or an IPv6 /64, and an IPv4-mapped address counts as
its IPv4 address. Failing an idle one, the newcomer takes the place of a
stalled connection: one whose client has taken nothing for 3 s (or for half of
`write_timeout`, when that is shorter) while the server has bytes for it; part
of that time may have passed with a place free. Of the sources with a stalled connection, the
newcomer's own left out, the one that holds the most places gives its
connection stalled longest, which is reset, cutting what it was sent. Either
is counted in `connections_evicted`. With neither, the newcomer is closed at
once, with nothing sent (counted in `connections_refused_cap`). There is no
number of places per source to set.

After a newcomer has taken a place, the server gives the connection whose
place was taken a turn to close before it accepts the next one, so it holds
`max_connections` sockets and a few open (measured on Linux against clients
that send nothing, at caps of 64 and 256). A newcomer that finds several ended
connections whose clients have taken every byte takes the place of one, the
oldest, and the others keep theirs (measured on Linux, on loopback, by the
server's own count of its open sockets, in a test build that marked every
connection at the cap as such a one and then connected as many newcomers: 1
over the cap at caps of 100 to 1 600; where the newcomers came right behind
those connections, up to 2 over the cap at 256 and 400, up to 5 at 800 and up to
14 at 1 600, in ten runs each). Clients that connect faster than the server takes them wait,
unaccepted, in the listen queue. A connection that
waits there is not the server's yet: none of the limits above applies to it, no
statistic counts it, and its receive buffer is set to 64 KiB only when it is accepted. The
server asks for a queue of 4 096 connections; the system may cut that (Linux
to `net.core.somaxconn`; macOS to `kern.ipc.somaxconn`, 128 unless it was
raised; a Windows Server 2025 machine held 200 when measured). Until the
accept the system's own receive size applies, so the queue can hold memory in
the kernel: on Linux 7.0, at its default of 131 072 bytes, a waiting
connection whose client had sent all it could held about 114 KiB of it
(measured with 50, on loopback), which for 4 096 of them comes to about
460 MiB (by multiplication, not a bound).
When the server stops, the connections still in the queue end
without an answer, and no statistic counts them. Each newcomer
waits its turn behind those ahead of it, and one that comes to a full queue is
not taken: its client repeats the connect a second or more later, or gives up
(measured on Linux, on loopback, against 2 048 clients that connect, send
nothing and connect again as soon as they are closed, at a cap of 64: 1 984 of
them waited and a client that sent its request with its connect was answered
within 84 ms; with a queue of 1 024, in nine runs 27 of its 900 connects took
a second or more, and in a tenth a connect failed).

A newcomer never takes a stalled place of its own source, so clients that read
nothing and connect again cannot take each other's places before others can.
The cost falls on clients behind the same address as such clients: behind one
NAT or reverse proxy, or on a loopback-only bind, a stalled connection is
displaced by no newcomer and holds its place until `write_timeout` (measured:
an honest client from the address of eight or nine clients that read nothing
and connect again, at a cap of 8 and `write_timeout` 2 s, was served 0 to 5
times of 100, one from another address 67 to 68).

On Linux and macOS a client has taken what it has acknowledged. Elsewhere it
has taken what the kernel took from the server, so a connection is stalled
only while a write waits (never once the server has ended it), and only a
connection never written to is idle, or one whose request waits unread: a
keep-alive connection between two requests keeps its place until
`request_timeout`. The kernel takes bytes in steps, which for a client that
reads slowly can come further apart than the bound (on Linux, where this
reading is not used: 6.5 to 7.7 s behind a 285 kbit/s link), so there such a
client can lose its place, which was not measured.

A client's kernel acknowledges in steps too, and how far apart they come
depends on the round trip. Measured between two Linux network namespaces with
a 1 500-byte MTU, the longest gap between two acknowledgments of an
application that reads 32 KiB a second (`min_send_rate`'s default) was 4.0 s
at a round trip of about 0 ms, 10.8 s at 2 ms, 3.9 s at 10 ms and 1.9 s at 40
ms, and of one that reads 80 KiB every 2 s 7.9, 8.0, 3.9 and 2.0 s; behind a
285 kbit/s link 0.15 s. So while every place is held, a client that reads
below about 1 Mbit/s over a path under about 10 ms, such as a LAN, can be
taken for a stalled one and reset for a newcomer from another source (measured
with four readers of 32 or 64 KiB a second, or of 80 KiB every 2 s, at a cap
of 4 and a newcomer of another source every 100 ms for 70 to 84 s: reset for
newcomers 2 to 14 times at a round trip of about 0 ms, up to 4 times at 2 ms,
up to 5 at 10 ms, never at 40 ms); a cap that the expected viewers never fill
keeps the rule from acting. Under a `write_timeout` below 6 s, a client whose
acknowledgments come further apart than half of it can lose its place; at such
a timeout, a client that reads 32 KiB a second is reset by `write_timeout`
itself (measured: 5.6 to 7.0 s between two writes the kernel took). A client
that pauses longer than the bound while every place is held can lose its
connection to a newcomer from another source; the places of ended connections
whose clients have taken every byte (on Windows once the server's look at its
count has found that), and of idle ones, go first (measured: reset 3.1 s into a
pause; requested again from the start, the segment came whole).

Measured on loopback, 100 requests of an honest client from another address in
each run, at a cap of 8 unless named. Against as many clients as the cap, or
one more, that request a segment, read nothing and connect again after each
reset: with `write_timeout` 2 s, 67 to 68 served (1 to 5 before this rule) and
42 to 59 `hlss://` requests; with the default `write_timeout`, 24 served in 10
s (none before) and 16 to 22 `hlss://` requests; 257 such clients at the
default cap of 256: 98 to 99 served. Against 9 readers of one address taking
their segments and 7 clients of another that read nothing, at a cap of 16: 21
served. Against clients that connect, send nothing and connect again as soon
as they are closed (8 at a cap of 8, 256 at a cap of 64): a client of another
address was served 100 of 100 times whether it waited 1, 10 or 50 ms after its
connect (1, 0 and 0 before, at a cap of 8), and so were 100 of 100 `hlss://`
clients of another address (18 and 1 before). A client of the same address
that has not yet sent its request is closed in its turn: every `hlss://`
client during its TLS handshake, and a plain client that waits a millisecond
or more after its connect (at a cap of 64 against 256, in runs before and
after this rule: 0 to 2 of 100 `hlss://` clients served, 36 to 100 of 100
plain clients that waited 1 ms, 1 of 100 that waited 10 ms, and 300 of 300
that sent their request with their connect).

Still not bounded. A client that sends its requests back to back holds every
place: its connections are never idle (each request carries the acknowledgment
of the answer before) and never stalled (eight connections of one address
sending `HEAD` requests one after another held 8 places of 8 for 10 s on
loopback and 20 s at a 50 ms round trip, and every honest request was refused,
from another address or the same; that is about 20 small requests a second for
each place at a 50 ms round trip, about 5 000 a second at the default cap;
with 100 ms between requests, newcomers got 99 of 100). A client with many
addresses is as many sources, an IPv6 /56 or /48 or a block of IPv4 addresses
as many strangers (nine clients that read nothing and connect again, at a cap
of 8 with `write_timeout` 2 s: 67 to 68 of 100 served from one address, 19 to
28 with the clients over two addresses, 1 to 3 with each on its own IPv4
address; holding every place so takes about `max_connections` new connections
in each stall bound, about 85 a second at the defaults). A NAT or a reverse
proxy is one source, whose keep-alive connections waiting between two requests
are the first a newcomer from elsewhere takes (16 viewers behind one address
and nobody else, pausing 1 s between requests, at a cap of 16: 9 of 169
requests met a connection closed under them, every retry succeeded, and
newcomers of another address got 100 of 100). Viewers behind one address
beyond the cap close each other's idle connections (20 viewers for 16 places:
about one request in three, each retried). A client behind that address that
reads nothing holds its place until `write_timeout`, and no viewer of the same
address takes it, so a viewer that then finds every other place busy is
refused and counted in `connections_refused_cap` (16 viewers and 4 such
clients at a cap of 16: 1 request in about 1 400 failed after one retry). A
client that takes a few bytes within every bound is not stalled and holds its
place until `min_send_rate` judges it (clients that read 1.5 to 2 KB every 0.5
to 2 s over a 1 500-byte link: 8 to 11 of 100 served), or for as long as it
stays just above it (that no newcomer takes its place is read from the code,
not measured). An `hlss://` client is idle during its handshake, so clients
that read nothing and connect again take its place, from any address. On
Windows, where only a connection never written to is idle, one request on each
connection holds its place until `request_timeout`, so about 26 new
connections a second would hold the default 256 (read from the code, not
measured). Keep the default loopback bind, or put a reverse proxy in front of
the server, when clients are not trusted. Behind a proxy, as on a loopback
bind, every client is one source: no newcomer takes a stalled place, and the
proxy's own limits are what keep one client from every place.

**A slow reader.** `min_send_rate` is judged over each `write_timeout`
while a response body is being sent: the kernel must take at least that
many bytes from the server over the window. A player on a link below it
(262 kbit/s of payload at the default: a link must carry about 275 kbit/s
(measured on Linux)) is reset; a player that pauses for less than `write_timeout` and
then reads fast passes, since the judgment is the window's average, and the
time between two requests counts for nothing. Only a response that outlasts
the kernel's buffer and hyper's by a `write_timeout` is judged this way: at
the defaults on Linux a response under about 0.9 MB is not, nor the last
0.9 MB of a larger one.
Once the server has ended the connection (see "A connection the
server ends") the rule holds for what its kernel still has to deliver, however
small the response, where the server can count that: at the default
`send_buffer` that is normally less than the 960 KiB a client must take in 30
s at the default rate, so the client must take all of it within one
`write_timeout`. A keep-alive connection is ended too when its client is
silent for `request_timeout` after a response. So a player that fetches a low
rendition over a slow link passes for the size of its segments, not for its
bit rate, and only if it takes the end of each segment in that time. Set
`min_send_rate` to 0 to turn the rule off; `write_timeout` still resets a
client that takes nothing at all. A client can stay just above the rate while
it makes the server's kernel hold several MB, and with 0 one that takes a few
bytes at a time after the server has ended the connection is not ended. A
client that is reset is counted in `write_timeouts`.

**A short `write_timeout`.** A value of a second or two can reset a client that
is reading. The kernel of a client that reads slowly may announce new room only
in large steps, and between two steps the server sees nothing taken: a macOS
client on loopback that read 512 KiB a second took 261 KB at a time, 0.45 to
0.63 s apart (measured), and one that reads more slowly takes them further
apart. The default, 30 s, is far above that.

**The send buffer.** Each accepted connection's kernel send buffer is set
to `send_buffer`, which limits what the kernel holds for a client that
stops reading, and its receive buffer to 64 KiB, which no setting changes.
256 stalled readers of segments at the default hold about 105 MB in the
process. A request for the playlist holds a copy of the whole playlist until it
is sent, which grows with the stream in EVENT mode and in a finished VOD
playlist: about 32 bytes a segment, 0.7 MB after a day of 4 s segments (by
calculation). In the
kernel, 256 stalled clients at once held 138 to 176 MB at the peak, the most
when they also went on sending requests (measured on Linux 7.0 at a 50 ms
round trip). That is a measurement, not a bound: one fast reader briefly held
3.1 MB alone, and `send_buffer` does not limit a client that makes the kernel
split the send queue into small pieces. Such a client held up to 8.2 MB until
the default limits ended it after 30 s, and one that kept just above
`min_send_rate` held 0.6 to 7.3 MB (3.9 MB on average) and was not ended in
the 130 s measured. A check of the memory each connection holds is to follow
in a later change. With `send_buffer` 0 one client that read fast and then
stopped held 4.3 MB (measured the same way). A client that reads nothing holds
about 410 KB in the process at the default `send_buffer` (hyper's write queue
full), about 160 KB with the kernel's own sizing. Linux doubles the value for
its own bookkeeping and holds about 416 KiB at the default, which carries
about 40 Mbit/s to a client 100 ms away (measured on Linux: 37 to 42 Mbit/s);
where the value is not doubled, about 21 Mbit/s by arithmetic (256 KiB a round
trip; not measured). Raise it for a faster, longer link.

**A connection the server ends.** After a `Connection: close` or HTTP/1.0
response, at the head deadline, after a `431`, or once the client has ended
its side, the server keeps the connection, with its place under the cap,
while its kernel still holds bytes the client has not taken (a lingering
close). It shuts its side first, except on Windows, where a connection shut
first is never reset (`closesocket` resets only a shutdown it starts itself):
there its FIN follows once the client has taken every byte, so a client that
waits for the end of the connection sees it up to 50 ms after the last byte.
The client gets every byte, in order, unless it is reset: when it takes
nothing for `write_timeout`, takes less than `min_send_rate` over one, sends
more than 64 KiB after the end, the network reports the connection gone, or
the server stops, or, at the cap on Linux and macOS, once it has taken nothing
for 3 s (half of `write_timeout` when shorter) and a newcomer of another source
takes its place (see "The cap and eviction"). Once the client has taken every
byte the server closes the connection: at once when the client has ended its
side; otherwise
it goes on reading and discarding what the client sends, within the same
64 KiB, until the client ends its side or 250 ms have passed, and then closes.
A close with bytes from the client unread, or with more of them on their way,
is a reset, and a reset can cost the client bytes it has received and not yet
read. So a client that keeps its side open holds its place for up to 250 ms
more, unless a newcomer at the cap takes it, which closes the connection at
once. On Linux and macOS a newcomer takes the place as soon as the client has
taken every byte; on Windows once the server's look at its count, every 50 ms,
has found that, and a newcomer that comes before it is refused. Before the
close the server reads what has arrived, without a wait: only a client whose
bytes arrive after that last read can be reset by the close. On Windows a
connection whose client has taken every byte, while it is still read on, has
the server's side shut, and is then closed, not reset, also when its client
sends more than 64 KiB or the server stops: neither waits for a last read, and
what the system then does with bytes of the client's that were left unread was
not run there.
On Windows the count of the bytes the client has not taken comes from the
system's TCP statistics and has not been verified on a path that loses
packets: if those count a byte sent again twice, a connection that has had
many sent again is closed as one whose client has taken every byte, and its
place freed while the kernel still holds bytes for the client (they are lost
to the reset if bytes from the client arrive after the server's last read). Where the
server cannot
count what its kernel holds (other than Linux, macOS and Windows 10, version
1703 or later), it shuts its side, the client's end of its side ends the wait
with a close, and the wait ends one `write_timeout` after it began with a
reset (on Windows with a close in order, its side being shut): a client that
takes the whole response but keeps its socket open holds its place until
then, and is counted in `write_timeouts`.

**Descriptors and a disk read.** A connection holds one descriptor, its
socket; one that is being sent a segment holds a second, the open segment
file, so the process needs about twice `max_connections` plus a few, among
them, at the cap, the sockets of connections whose places were just taken (see
"The cap and eviction"). A
connection the server has not accepted yet holds none: at the cap those wait
in the listen queue. A segment is read from disk in chunks of at most 64 KiB
on the server's one thread, so a slow disk read stalls every connection for
the length of that read. When `accept` fails for the one connection it was
taking (for example one reset while it waited), the server tries again at
once. After any other failure (for example the process is out of descriptors)
it waits 50 ms, doubling to 1 s, before it tries again, and resets the wait on
the next success. Both count in `accept_errors`.

**Statistics.** `HlsPublisher.server_stats()` and
`HlsServerHandle.server_stats()` (Python `server_stats()`, JVM
`serverStats()`, C `tst_hls_publisher_get_server_stats` and
`tst_hls_server_handle_get_server_stats`) return the counters of
`HlsServerStats`: `connections_accepted`, `connections_refused_cap`,
`connections_evicted`, `request_timeouts`, `heads_too_large`,
`write_timeouts`, `accept_errors`, `tls_handshake_failures` and
`auth_rejected`. They are counted by the server as it goes, and a read never
waits for a push or cut on another thread: each counter is read on its own,
so a read while the server counts may show one ahead of another, and none
ever decreases. The counters stay readable while a `MuxPublisher` runs the
publisher: in Rust take `HlsPublisher::server_stats_handle()` before the
publisher moves into the shell (an `HlsServerStatsHandle`, which also keeps
answering after the publisher is gone); the bindings' mux publishers read
them directly (Python `MuxPublisher.server_stats()`, JVM
`MuxPublisher.serverStats()`, C `tst_mux_publisher_get_server_stats`). Where
the publisher was built without a server, `server_stats()` is `None` (Rust,
Python), empty (JVM) or `TST_E_HLS_CONFIG` (C). After `finish_serving()` the
handle keeps the counts from before.

**Credentials.** `auth_user` without `auth_pass`, or the reverse, is refused,
as is an empty user name or password or a user name holding a colon (a colon
in the password is fine). In a URL the refusal comes when the URL is parsed,
with kind `URL` (Rust `from_url`, Python `from_url`, C
`tst_hls_publisher_builder_from_url`; the JVM parses the URL in `build()`);
through `basic_auth` it comes when the publisher is built, with kind
`INVALID_CONFIG`. C reports `TST_E_HLS_CONFIG` on both paths. Without a server `basic_auth` is
ignored, so `no_server()` builds with a pair the URL path refuses. The `Basic` scheme in an `Authorization` header is matched
in any letter case. A `HEAD` is served as a `GET` without a body; a `POST`
is answered `404`.

The server has no request-rate limit, and the clients of one address can still
hold every place (see "Still not bounded" under "The cap and eviction"), so
keep the default loopback bind, or put a reverse proxy in front of it, when
the clients are not trusted.

On Unix the `output_dir` must be trusted: owned by the user running the
publisher, not a symbolic link, and not writable by group or others. A
missing directory is created with mode 0700; an existing one that fails the
check makes the publisher return an error instead of writing into it. Files
inside are opened without following symbolic links. The default
`temp_dir()/tstrans-hls` is refused on a shared `/tmp` if another account
created it first, so create your own directory with mode 0700 or set
`output_dir` to a private path. Missing parent directories are also created
with mode 0700. The check refuses a directory owned by another user even when
running as root, so for a container volume point `output_dir` at a fresh
subdirectory the publisher creates. Files are created with mode 0644 at
most (the umask can only narrow it). Another account also needs search
permission on the output directory and every parent: a directory the
publisher creates is 0700, so for a separate static server pre-create a
publisher-owned output directory with mode 0750 or 0755 and give that
reader access, keeping group and other write bits off. Other platforms make
no such check.

The check covers `output_dir` itself, not the directories above it: the
path is resolved by name, symbolic links in parent components included,
when the publisher is built. Keep every parent directory out of other
accounts' reach: owned by the publishing user or root and writable by no
one else, or a sticky-bit directory such as `/tmp`, where only an entry's
owner can rename it. An account that can replace a parent directory can
point the publisher at another directory you own, and the startup cleanup
then deletes that directory's `segment_*.ts` and `playlist.m3u8` files.

Concurrent publishers must each use a **distinct `output_dir`** (and a
distinct bind port if each runs its own server, or `no_server()`) — two publishers writing the
same directory will clobber each other's segment numbering and playlist.

One publisher instance is one presentation. A new instance at the same
output directory deletes the previous files once its server has started (one
whose server cannot bind deletes nothing) and restarts
`#EXT-X-MEDIA-SEQUENCE` at 0, and the segment names begin again at
`segment_00000.ts`. A cache in front of it can then answer with a segment of
the instance before, so serve each instance under a new URL (another port, or
another path of your own web server or proxy), or purge the caches (see
[Cache headers](#cache-headers)). A new output directory alone is not enough
with the built-in server: its URLs do not name the directory.

## KLV ride-along

KLV telemetry travels **inside the segments** as a normal MPEG-TS
elementary stream — there is no separate metadata channel. Choose the
carriage mode when you configure the program's KLV stream:

- **`KlvStreamType::PrivateData`** — PMT `stream_type = 0x06` plus a `KLVA`
  registration descriptor. This is the **web-friendly** path: hls.js ≥ 1.7
  with `enableEmsgKLVMetadata: true` surfaces these as `misbklv` samples.
  Configure the stream with `carries_pts: true`: hls.js discards a KLV PES
  that has no PTS. Pass raw KLV LS bytes to `push_klv`.
- **`KlvStreamType::SynchronousMetadata`** — PMT `stream_type = 0x15`, the
  STANAG-strict carriage. The muxer prepends the 5-byte
  `Metadata_AU_cell` header (ITU-T H.222.0 §2.12.4.2) automatically — you
  still pass raw KLV LS bytes, not a pre-wrapped cell. Use this for STANAG
  4609 / MISB toolchains that expect 0x15.

**hls.js limitation.** hls.js 1.7.0-rc.1 parses a KLV PES only when the
next KLV payload-unit start arrives in the same demux call, and it never
flushes the pending one. The last KLV PES of every fragment is therefore
dropped, and a fragment holding a single KLV PES delivers none. Until that
is fixed upstream, push KLV at a rate that puts several records in every
segment and expect the last record of each fragment to be missing.

For a browser client, use `PrivateData`. For a downstream STANAG toolchain,
use `SynchronousMetadata`. The recipe
[KLV-over-HLS to a browser](/docs/cookbook/sending/hls-klv-to-web.md) shows
the full producer + JavaScript client contract for both hls.js paths.

## Segment guarantees

- **`segment_duration` is at least 500 ms.** Less is refused when the
  publisher is built: the smallest target duration is 1 s, and RFC 8216
  §6.2.1 forbids a new playlist version sooner than half the target after the
  last one.
- **`segment_duration` is the target.** `#EXT-X-TARGETDURATION` advertises
  `ceil(segment_duration)`, and RFC 8216 §4.3.3.1 requires every `#EXTINF`,
  rounded to the nearest integer, to be at most that, so a segment can be up
  to 0.499 s longer than `segment_duration`. When you push through
  `MuxPublisher`, a segment closes on the first keyframe at or after
  `segment_duration` of media (PTS) time, if one comes within those 0.499 s,
  and then holds whole GOPs: with a
  2-second GOP and a 4-second target, every segment is 4.000 s. A 1-second
  GOP does not produce 1-second segments, so the playlist is not rewritten
  more often than RFC 8216 §6.2.1 allows (half the target duration).
- **Without a keyframe in time, a segment is cut before the rounding
  boundary.** When the next access unit, expected after the same gap as the
  last one, would carry the open segment to `segment_duration + 0.499 s`,
  the segment is cut before the current access unit, PAT and PMT are
  re-emitted, and the next segment starts on that non-keyframe access unit.
  The bound holds for a steady frame cadence. A gap that carries an access
  unit to `segment_duration + 0.499 s` or past it closes the segment at the
  previous access unit plus its frame interval, capped below that bound,
  and the playlist marks the next segment with `#EXT-X-DISCONTINUITY`.
  A lone access unit followed by such a gap closes at the cap. A steady
  cadence slower than `segment_duration + 0.499 s` (a target shorter than
  the frame interval) therefore closes every segment at the cap and marks
  each one discontinuous.
  The SHOULD of RFC 8216 §3 (a segment starts on a keyframe) is traded for
  the MUST of §4.3.3.1. A player joining on such a segment waits for the
  next keyframe. **Choose the GOP so that a multiple of it is at least
  `segment_duration` and less than `segment_duration + 0.499 s`**: in a
  stream that starts on a keyframe and keeps a steady cadence, every segment
  then opens PAT → PMT → IDR, decodable from its first byte. A shorter GOP is
  not enough: with a 3-second GOP and a 4-second target the keyframe at 3 s
  comes too early and the one at 6 s too late, so at 25 frames a second the
  segment is cut at 4.480 s, on an access unit that is no keyframe.
- **Segment 0 follows the same rule.** On the first video access unit,
  `MuxPublisher` tells the publisher that keyframes drive segmentation, so
  segment 0 is not cut on the wall clock at `segment_duration` while video
  arrives. Metadata or audio pushed before that access unit
  stays in segment 0 with the first GOP, and the segment closes once its
  media span from the first video access unit reaches `segment_duration`.
  Only a stream without video keeps the wall-clock rule; `MuxPublisher` cuts
  such a stream one push early, as described below for video that stops, when
  the next push would make the segment too long to be listed truly. A
  `cut_segment` of your own does not change that, and none of these cuts
  count in `forced_cuts`.
- **A restarted timeline cuts.** A video access unit more than 1 s before
  the open segment's start (an encoder restart) closes the segment at the
  previous access unit, and the next segment starts on the new timeline. So
  does one that steps back more than 1 s from the access unit pushed last
  without falling behind the segment's start (a source that repeats a
  timeline shorter than the segment), unless it is a picture reordered
  behind a later one: it then lies after the highest access unit pushed
  before the timeline's highest. After a `cut_segment` of your own such a
  step back marks the segment it opens. A restart that lands where a
  reordered picture would, or that follows a timeline's only access unit and
  a `cut_segment` of your own, is not told from reordering. A jump forward
  right behind a `cut_segment` of your own is not marked either, unless the
  publisher has ended a segment by itself since the last video.
  A raw 33-bit PTS wrap is not a restart: spans are measured across it, so
  the wrap alone does not cut and never produces a zero-duration segment.
  The playlist marks the new segment with `#EXT-X-DISCONTINUITY`, as RFC
  8216 §4.3.2.3 requires, and marks a segment after a forward gap in the same
  way. Every LIVE playlist also carries `#EXT-X-DISCONTINUITY-SEQUENCE`,
  which counts the marked segments that have left the window. A raw
  `push_ts` relay marks nothing: the publisher does not read the timestamps
  of a relayed stream.
- **When video stops, the clock cuts.** While KLV or audio goes on, the
  first push at least one target duration after the last video access unit
  closes the open segment, and from then on a segment is cut once it has been
  open for `segment_duration`, so the playlist goes on and no file grows
  without a bound. It is cut one push earlier when the next push, expected
  after the same interval as the last, would find it too long to be listed
  with its true duration. PAT and PMT come first in the new segment, as RFC
  8216 §3.2 asks, but no keyframe does. Each such cut increments the `forced_cuts` stats counter:
  a non-zero value means video stopped. The clock is checked when bytes are
  pushed. `#EXTINF` is then the time the segment was open, or the target when
  that would round above it: the segment that holds the last video is usually
  open for longer than the target, and so is every segment when pushes come
  less often than the target. The first video access unit after the pause,
  keyframe or not, starts a new segment, marked `#EXT-X-DISCONTINUITY` when
  its PTS left the timeline. A video cadence slower than the target counts as
  video that stopped, if something else is pushed between the frames.
- **`max_segment_duration` guards your own cuts.** A raw `push_ts` relay that
  calls `cut_segment` itself is cut without it once a segment is that old
  (default `2 × segment_duration`, must be `≥ segment_duration`), counted in
  `forced_cuts` too. A `MuxPublisher` does not use it: a value
  other than the default logs one warning at the first video access unit, and
  none on a stream without video.
- **`#EXTINF` reflects media (PTS) duration** when driven through
  `MuxPublisher`; the raw `push_ts` relay path falls back to wall-clock,
  held to the target.
- **A duration you state is held to the target too.** When the one given to
  `cut_segment_with_duration` would round above `#EXT-X-TARGETDURATION`, the
  playlist lists the target; the `held_durations` stats counter goes up and
  the first such cut logs a warning. So does a `cut_segment` without a
  duration on a segment that has been open for longer than that. Cut more
  often, or raise `segment_duration`: the segment itself is still longer than
  listed.
- **Raw `push_ts` relays** cut on the wall clock at `segment_duration`. They
  inherit the upstream stream's PSI cadence and keyframe placement: a
  segment starts with PAT, PMT and a keyframe only if the upstream happens
  to put them there.
- **`#EXT-X-TARGETDURATION`** is fixed at `ceil(segment_duration)` and never
  changes after the playlist opens (RFC 8216 requires it immutable).
- **LIVE window floor.** RFC 8216 §6.2.2 requires a live playlist to hold at
  least three target durations; `HlsPublisherBuilder::build()` rejects a
  `playlist_window` too small to meet
  `playlist_window × segment_duration ≥ 3 × ceil(segment_duration)`.
- **How long a removed LIVE segment's file stays.** For the time the
  segment plays plus the time the longest playlist published so far played
  (RFC 8216 §6.2.2), by the segments' real lengths, not the listed ones.
  Budget the disk for the longest pause of the source: a segment that stayed
  open for ten minutes keeps its file for more than twenty, files removed
  after it are not deleted before it, and every segment removed later stays
  for at least those ten minutes, until the publisher ends.

## Latency tuning

Glass-to-glass latency in classic HLS is dominated by segment length and how
many segments a player buffers before it starts:

- **`segment_duration` vs GOP.** A player typically needs a few segments in
  the playlist before it begins, so shorter segments lower startup latency.
  Segments close on a keyframe, so a keyframe-aligned segment can only be as
  fine as your **GOP length**: a 2-second GOP cannot produce 1-second
  segments (a shorter target cuts mid-GOP instead). To cut latency, shorten
  the encoder's GOP first, then `segment_duration` to match.
- **Player buffering.** With hls.js, `liveSyncDurationCount` sets how far
  from the live edge playback starts, as a multiple of the target duration
  (default `3`). Lowering it to `2` trims latency at the cost of less
  rebuffer headroom on a lossy link.
- For sub-two-second latency you want LL-HLS (partial segments), which is
  deferred and couples to a CMAF/fMP4 packaging path — see
  [deferred-features.md](/docs/project/deferred-features.md).

## See also

- [Recipe: Publish MPEG-TS as an HLS stream](/docs/cookbook/sending/hls.md) — the copy-paste sender loop.
- [Recipe: KLV-over-HLS to a browser (hls.js)](/docs/cookbook/sending/hls-klv-to-web.md) — the full web-client contract, both hls.js paths.
- [guides/mpegts-mux.md](/docs/guides/mpegts-mux.md) — the muxer that feeds the segmenter.
- [guides/klv.md](/docs/guides/klv.md) — encoding the KLV that rides the segments.
- [guides/pipeline.md](/docs/guides/pipeline.md) — the `MuxPublisher` shell and its `MuxSender` siblings.
