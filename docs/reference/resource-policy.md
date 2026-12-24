# Resource policy

How much memory an RTSP or WHEP server, or an RTSP client, can be made to
hold, which bound limits each queue, and what happens when a queue is full. New server
surfaces are designed against this page: each new queue gets a row in a
queue table before it ships.

## Bounds

| Bound | Default | Where |
|---|---|---|
| Sessions per server | 64 | `RtspServerBuilder::max_sessions` |
| Reader sessions per server | no cap | `RtspServerBuilder::max_readers` |
| Time an ended connection may hold undelivered bytes | 10 s | `RtspServerBuilder::undelivered_timeout` |
| Ended connections followed at once, beside the live ones | 64 | `RtspServerBuilder::max_sessions` |
| Largest elementary access unit | 8 MiB | depacketizer `max_au_bytes` |
| KLV alignment hold | 4 096 units / 4 MiB | publish path |
| On-demand publish mounts not yet taken | 64 | `accept_unregistered_publishers` |
| On-demand publish mounts in the table | 256 | `accept_unregistered_publishers` |
| Application queue of a publish mount | 6 577 frames (about 8.7 MB) | one maximum access unit plus 64 frames |
| Reader fan-out per mount | 256 frames (a value that is not a power of two is rounded up to one) | `RtspServerBuilder::fanout_capacity` |

## Memory a connected publisher can hold

An elementary (H.264, optionally with KLV) publisher's media buffers can
hold, at worst:

| Buffer | Bytes |
|---|---:|
| the access unit being reassembled | 8 388 608 |
| the depacketizer's parameter sets (the announced ones and the ones sent in-band, 2 × 65 536) | 131 072 |
| the re-muxer's packet queue (91 182 × 188 B) | 17 142 216 |
| the re-muxer's PES scratch | 8 388 608 |
| the KLV alignment hold | 4 194 304 |
| the application queue (6 577 × 1 328 B) | 8 734 256 |
| **total** | **46 979 064 (about 47.0 MB)** |

At the default 64 sessions that is about 3.0 GB. These figures are computed
and test-pinned in one place in the source; change a bound there and this
table with it.

The total counts the media buffers only. Each session also holds its RTSP
read buffer, which a request can grow to about 1.1 MB (64 KiB of headers
plus a body of up to 1 MiB), and a publisher whose tracks use UDP holds two
64 KiB receive buffers (RTP and RTCP) per track. Allocator slack and the
parsed SDP come on top.

Nor does it count the mount's reader fan-out. While a reader lags, the
fan-out keeps the newest frames of its ring, and each reader whose write
is stalled keeps one frame more. A frame of an elementary publisher keeps
at most 1 328 bytes allocated (the re-muxed RTP packet, which the
application queue may hold too). A frame of an MPEG-TS publisher keeps
the payload of the publisher's packet it was cut from: its own 1 316
bytes or fewer while the ring holds every frame of that packet, and the
whole payload, at most 65 424 bytes, once that packet's other frames
have left. At the default 256 frames a mount's ring keeps at most
339 968 bytes (256 × 1 328) for an elementary publisher and 401 004
bytes (255 × 1 316 + 65 424) for an MPEG-TS publisher. These figures
count bytes of payload; allocator overhead comes on top.

## Reservations

A reservation is taken before the resource it guards is claimed and is
released by a guard on every terminal path, so a refusal or a failure never
leaks a slot.

**Session slot.** The accept loop reserves one of the `max_sessions` slots
with a compare-exchange before it spawns the session task, so the counter
never exceeds the cap even for a moment. A connection that finds the cap
reached is closed and logged. On success the reservation moves into a
`SessionSlot` guard owned by the session task. The guard's `Drop` releases
the slot on every exit, including a TLS handshake that fails or times out
before any session runs. A connection that has not completed a SETUP is
closed 30 s after its request loop starts (after the TLS handshake on
`rtsps://`), whatever it sends meanwhile, however slowly it reads the
replies and whatever credential it presented, and its slot is released; a
connection whose session ends while it stays open is closed 30 s later
unless it sets up again. Interleaved
frames on a connection that has not announced or set up (no publisher or
reader role) are dropped and do not count as activity for the idle bound.

**Session idle bound.** A session is closed when it shows no activity for
its advertised timeout (`session_timeout`, 60 s by default) plus half of it
(that half at least 2 s). Activity is a request or an interleaved frame on
its connection, a publisher's RTP packet of an announced payload type, and
over UDP an RTCP datagram on the session's RTCP port that comes from the
control connection's IP address (the port is not compared) and is a whole
compound packet opening with a sender or receiver report. A reader's report
must also carry a report block on the session's own source, the `ssrc=` of
its SETUP reply. So a reader whose reports carry no block (one that has
received nothing, or is paused) and a multicast reader, whose reports go to
the group, keep their sessions with RTSP requests (GET_PARAMETER or
OPTIONS). Such a datagram moves no other deadline and is counted nowhere.
A UDP reader's RTCP port is read, whatever arrives on it: a flood of
datagrams there costs one pass of the session's loop per datagram and
delays no reply. UDP does not prove who sent a datagram: a host that can send from the
peer's IP address, and for a reader knows the session's SSRC, can keep that
session, and for a reader's session the media the server sends to the
reader's address.

**Reader slot.** With `max_readers` set, a reader's SETUP reserves one
reader slot with the same compare-exchange, after every check of the
request itself and before its transport is allocated (a failure after that
frees the slot). The slot is held by the session while its reader role
lives and released when the role ends: its TEARDOWN, a refusal on its own
mount (a PLAY that finds that mount removed is one), or the end of the
connection. A reader set up again, on its own or another mount, keeps the
slot it holds and reserves no second one. Readers of a multicast mount
count; publishers never take a reader slot. A SETUP that finds the cap
reached is answered `453 Not Enough Bandwidth`, one warning is logged, and
the connection is closed after the reply. With `max_readers` below
`max_sessions` the difference can never be held by readers; a connection
with no session still holds a session slot until its admission deadline,
so a publisher's connection is not promised. `max_readers(0)` refuses
every reader (`max_sessions(0)` counts as 1), and a cap at or above
`max_sessions` protects nothing.

**Publisher slot.** A publish mount allows one publisher at a time. ANNOUNCE
claims the slot (`PublisherSlot`, a generation number under one mutex) and
refuses a second claimant with `403`. RECORD re-checks that the
session still holds the claimed generation and answers `455` if not. The slot is released by
`end_publisher` when the publisher's session ends for any reason, and by the
mount's `close` when `remove_mount`, `stop()` or `Drop` closes the mount;
`close` also marks the slot closed so no later claim can succeed. By default, releasing the slot leaves the application transport open for
another publisher. If the mount's resolved `end_on_publisher_exit` option is
on, a publisher that reached RECORD closes the mount when its session ends:
the application transport reads `Closed` and later ANNOUNCEs receive `403`.
Remove and re-add the mount to admit a new publisher. A claim that never
reached RECORD only rolls back. A closed on-demand mount still counts toward
the 256-mount cap until it is removed.

**Publish idle bound.** `publish_idle_timeout` is off by default; zero leaves
it unset. After RECORD it ends a session that receives no valid RTP packet
for the configured duration, even if RTSP keepalives continue. RTCP does not re-arm it; only an RTP
packet with a decodable header and the announced payload type re-arms it,
whatever its SSRC: a packet a track refuses because another source holds it
re-arms it too. A UDP publisher's RTCP keeps the RTSP session alive (see
the session idle bound above), not this bound.
Rust takes a `Duration`, C seconds, Python and the JVM milliseconds.

## Queues

| Queue | Bound | When full | Counter |
|---|---|---|---|
| Sessions | `max_sessions`, 64 | refuse: the new connection is closed | none; a warning is logged and `ServerStats::active_sessions` reads the occupancy |
| Reader sessions | `max_readers`, no cap by default | refuse: the SETUP is answered `453` and the connection is closed | none; a warning is logged |
| Reader fan-out, per mount | `fanout_capacity` rounded up to a power of two, 256 frames | drop oldest for the lagging reader; other readers are unaffected | `frames_dropped_total` on a local mount, `frames_dropped_readers` on a publish mount |
| Publish-mount application queue | 6 577 frames | drop newest; the publisher is never blocked | `frames_dropped_app` |
| KLV alignment hold | 4 096 units / 4 MiB | drop oldest | `klv_units_dropped` |
| Access unit being reassembled | 8 MiB | drop the access unit | `aus_dropped` |
| On-demand publish queue | 64 mounts | refuse: ANNOUNCE answers `503` and no mount is created | none; a debug line is logged |
| On-demand mounts in the table | 256 | refuse: ANNOUNCE answers `503` until a mount is removed | none; a debug line is logged |

## Ended connections of the RTSP server

A connection that has ended, a reader's or a publisher's, whichever side ended
it, can leave bytes in the kernel that its peer has not acknowledged: the end
of the stream for a slow reader, or up to a whole send buffer for one that
stopped reading. On Linux and Android the server follows such a connection
until the peer has acknowledged everything, and resets it when
`undelivered_timeout` (10 s, 1 s to 60 s) has passed since its end. A peer
that takes a few bytes now and then does not restart the time. On macOS and
Windows the system keeps them as long as it does for any closed socket.

| Queue | Bound | When full | Counter |
|---|---|---|---|
| Bytes an ended connection holds in the kernel | the send buffer the system grants, for `undelivered_timeout` | the connection is reset when the time has passed since its end | `ServerStats::connections_reset_undelivered`; one warning with the peer's address |
| Ended connections followed at once (Linux and Android) | `max_sessions`, 64 | those whose peer has caught up or is gone are let go; if that makes no room, the oldest of the source (IPv4 address, IPv6 /64) with the most is reset before its time; above 256 the first step waits for the next look, see below | the same two |

A held connection takes no session and no reader slot, so `active_sessions`
does not show it, and `stop()` does not wait for it. It is read on, discarding,
up to 1 MiB. One that cannot be held, because the process has no descriptor
or thread left, is reset at its end and counted.

So a server can hold the send buffers of `max_sessions` live and as many ended
connections, one descriptor each. At the defaults that is 128 connections: a
reader that stops reading left about 1.8 MB on Linux with the kernel's own
sizing (measured on loopback), 229 MB for 128 of them, and at the usual
`tcp_wmem` maximum of 4 MiB the most is 512 MiB. That maximum counts the
kernel's own overhead too, so it holds fewer bytes of media: the 1.8 MB took
about 1.7 times as much memory. The limit counts connections and not bytes;
`max_sessions` and `max_readers` are what lowers it.

At the cap each further end first asks every held connection whether it is
done, up to a `max_sessions` of 256. The ending session's thread does that
while other ends wait: about 25 µs with 64 held and 80 µs with 256 (measured on
Linux). Above 256 it asks none of them, and a connection that is done makes
room at the next look, within about 50 ms: about 20 µs with 1,000 held and
50 µs with 4,000, where the last of 64 connections that ended together waited
4 ms. So a server with `max_sessions` above 256 that is at the cap may reset a
connection although another one had just been acknowledged in full. One that is
itself done is never reset or counted, and the new one is always followed.

One source that ends stalled connections as fast as it can loses only its own
as long as it has more of them than any other. Many sources at once can cut
others short. With hostile connections each from a new address, 750 to 1,100 a
second against 64 places, an ended connection keeps its place for only 60 to
85 ms. A healthy reader whose last bytes need longer than that to be
acknowledged is then likely to lose them. Measured on Linux in two runs, every
hostile connection from a new address, `max_sessions` 64:

| Healthy readers: round trip | How they end | Reset |
|---|---|---|
| 200 ms | a TEARDOWN | 39 % and 65 % |
| 200 ms | they shut their sending side | 92 % and 100 % |
| 40 ms | either | none of 1,785 |

An operator sees
`connections_reset_undelivered` climb by hundreds a second and as many "to
make room" warnings, nearly every one with another address; a healthy player
sees a reset where the end of the stream should be. The levers are
`max_sessions`, which gives each ended connection more time, and a proxy or
firewall in front that limits new connections.

`connections_reset_undelivered` counts connections with bytes not yet
acknowledged when they were reset, and the warning gives the number of those
bytes. It does not say that the peer lacks them: at the cap a healthy end is
counted too when the peer has read everything and its acknowledgement is still
on the way.

`ServerStats::total_rtp_bytes_sent` counts what the operating system took from
the server, so it includes bytes that a reset then discards.

## WHEP server

A `WhepServer` has one media thread that owns every viewer session, and one
accept thread that serves the signalling connections one after another.
Mounts push into a queue shared by the whole server; the media thread fans
each frame out to the viewers' own queues. A viewer queue holds references
to the shared frame, not copies.

| Bound | Default | Where |
|---|---|---|
| Viewers per server, across all mounts | 10 (1 to 64) | `max_viewers` URL key; `WhepServer::set_max_viewers` changes it while the server runs |
| Viewer queue | 2 048 RTP payloads (at least 16) | `MountConfig::viewer_queue_packets` |
| KLV record | 256 KiB | `KLV_DC_LIMIT` |
| KLV records waiting for a frame, per mount | 1 024 records (at most 256 MiB at the record limit) | fixed |
| SCTP send buffer, per viewer | 512 KiB (32 MiB at 64 viewers) | fixed |
| Source addresses before ICE and DTLS complete, per session | 16 | fixed |
| Signalling request | 16 KiB of headers, 64 KiB of body, 5 s to arrive | fixed |

| Queue | Bound | When full | Counter |
|---|---|---|---|
| Viewers | `max_viewers`, 10 | refuse: the offer is answered `503` with `Retry-After: 5` | `ServerStats::sessions_rejected_cap` |
| Media queue, shared by every mount | 4 096 messages | drop newest; the push still returns `Ok`. A dropped frame also drops the mount's later frames until the next keyframe, because they may reference it | `MountStats::viewer_packets_dropped_queue_full` (video payloads and Opus packets), `MountStats::klv_dc_dropped_viewer` (KLV messages) |
| Control queue (offers, DELETEs, statistics reads) | 64 requests | refuse: an offer or DELETE is answered `503`; `stats()` returns the last snapshot it read | none |
| Viewer queue | `viewer_queue_packets`, 2 048 | a frame that does not fit is dropped whole for that viewer, and the viewer waits for the next keyframe. A keyframe larger than the whole queue is admitted when the queue is empty, so the queue can exceed its bound by one keyframe; dropping it would drop every later keyframe of the same size, and the viewer would never start. A viewer whose queue stays full, with nothing written, for 30 s is closed | `SessionStats::packets_dropped_queue_full` and `SessionStats::dc_messages_dropped` per viewer, summed into the mount's two counters above; a closed viewer counts in `ServerStats::sessions_reaped_disconnected` |
| KLV records waiting for a frame | 1 024 per mount | drop oldest | `MountStats::klv_records_dropped_unbound` |
| KLV record above the limit | 256 KiB | refuse: the push returns `PushError::KlvTooLarge` | `MountStats::klv_dc_dropped_oversize` |
| SCTP send buffer | 512 KiB per viewer | the KLV message is dropped for that viewer; the video is sent regardless | `SessionStats::dc_messages_dropped`, `MountStats::klv_dc_dropped_viewer` |
| Source addresses before the handshake | 16 per session | the datagram is dropped | `ServerStats::datagrams_unrouted` |

The viewer cap needs no reservation: the media thread is the only code that
opens a session, so the check and the insert happen on one thread.

## HLS server

The built-in HLS server runs every connection as a task on one thread. A
segment is streamed from its file in chunks of at most 64 KiB, so the
server holds no segment in memory. What it holds for a client is one
request head and, for a client that reads nothing, about 410 KB in the
process at the default `send_buffer` (hyper's write queue full), about
160 KB with the kernel's own sizing, beside what the kernel holds. The guide
([HLS publisher](/docs/guides/hls.md)) describes each bound's behaviour.

| Bound | Default | Where |
|---|---|---|
| Connections served at once | 256 | `HttpLimits::max_connections`, `max_connections` URL key |
| TLS handshake and each request head, also the keep-alive idle time | 10 s | `request_timeout` |
| A write that makes no progress | 30 s | `write_timeout` |
| Slowest a client may take a response | 32 KiB a second over each `write_timeout`; 0 is off | `min_send_rate` |
| Kernel send buffer per connection | 256 KiB (about 416 KiB held on Linux, which doubles it: about 40 Mbit/s to a client 100 ms away (measured on Linux: 37 to 42 Mbit/s)); 0 is the kernel's sizing | `send_buffer` |
| Kernel receive buffer per connection | 64 KiB (Linux doubles it) | fixed |
| Request head | 16 KiB (at most 64 KiB) | `max_header_bytes` |
| Header lines per request | 64 (at most 1 024) | `max_headers` |
| Bytes read from a client after the server ended the connection | 64 KiB | fixed |
| Wait after a failed `accept` | 50 ms, doubling to 1 s | fixed |

At the defaults 256 stalled readers hold about 105 MB in the process; in the
kernel, 256 stalled clients at once held 138 to 176 MB at the peak, the most
when they also went on sending requests (measured on Linux 7.0 at a 50 ms
round trip, not a bound: one fast reader briefly held 3.1 MB alone).
`send_buffer` does not limit a client that makes the kernel split the send
queue into small pieces: one held up to 8.2 MB until it was reset after 30 s, and
one that kept just above `min_send_rate` held 0.6 to 7.3 MB and was not ended
in the 130 s measured. A check of the memory each connection holds is to
follow in a later change. A stalled client holds its share until
`write_timeout` or `min_send_rate` resets it, or until a newcomer of another
source at the cap takes the place of one whose client has taken nothing for 3
s while every place is held (or half of `write_timeout`, when shorter). Still
holding every place: clients that read nothing and connect again from many
addresses, with about `max_connections` new connections in each 3 s (about 85
a second at the defaults); a client that sends its requests back to back on
every connection; clients that take a few bytes within every 3 s, until
`min_send_rate` judges them, or for as long as they stay just above it (that
no newcomer takes their places is read from the code, not measured); and,
behind one NAT or proxy or on a loopback bind, where every client is one
source, stalled clients until `write_timeout` (see "The cap and eviction" in
the HLS guide).

| Queue | Bound | When full | Counter |
|---|---|---|---|
| Connection places | `max_connections`, 256 | evict: of the client sources (IPv4 address, IPv6 /64) with an idle connection (no request in progress, nothing in its kernel buffer), the one that holds the most places closes its oldest for the newcomer; failing one, of the sources other than the newcomer's with a stalled connection (its client has taken nothing for at least 3 s while every place is held, or half of `write_timeout`), the one that holds the most places resets the one stalled longest; with neither, refuse: the newcomer is closed at once, nothing sent | `connections_evicted`, `connections_refused_cap` |
| Kernel send buffer, per connection | `send_buffer`, 256 KiB; the kernel can hold more (see above) | the write waits; a client that takes nothing for `write_timeout`, or less than `min_send_rate` over it, is reset | `write_timeouts` |
| Kernel receive buffer, per connection | 64 KiB, fixed | the client's writes wait | none |
| Request head | `max_header_bytes`, `max_headers` | refuse: answered `431` and the connection closed | `heads_too_large` |
| Handshake, request head, idle keep-alive | `request_timeout`, 10 s | the connection is closed | `request_timeouts`, `tls_handshake_failures` for a failed handshake |
| Connection ended by the server, bytes still in the kernel | the place under the cap, up to `write_timeout` | the connection is reset; at the cap, a newcomer of another source takes its place once its client has taken nothing for 3 s (or half of `write_timeout`) | `write_timeouts`, `connections_evicted` |

## RTSP client

A client that has ended leaves its last bytes with the kernel. On Linux and
Android its thread follows the connection until the server has acknowledged
them; on macOS and Windows the system keeps them as long as it does for any
closed socket.

| Queue | Bound | When full | Counter |
|---|---|---|---|
| Bytes an ended connection holds in the kernel | the send buffer (`sndbuf`), for `undelivered_timeout`, 10 s (1 s to 60 s) | the connection is reset when the time has passed since its end; progress does not restart it | `PushStats::undelivered_bytes` for a push; one warning per connection, but none for one reset because the client's thread panicked |
| Ended connections followed past their first second, per process | 64, fixed | one that still holds bytes when its first second has passed is reset then | the same two |
| Ended connections in their first second | no number: the ends of the last second | nothing is reset | none |

Every ended connection is followed for its first second without a place,
because an ordinary end is over within a round trip. Each of those is a
connection the caller itself opened and held a descriptor for while it lived,
so the caller's own rate of ends bounds them. What ended clients can hold for
their servers is then at most:

- 64 places x the largest send buffer, for `undelivered_timeout` at a time:
  16 MiB with `sndbuf(131072)` (Linux doubles it to 256 KiB), 256 MiB without
  `sndbuf`;
- plus the ends of the last second x the same buffer: at 100 ends a second
  another 25 MiB, or 400 MiB.

Without `sndbuf` Linux sizes the buffer itself, up to the third value of
`net.ipv4.tcp_wmem`: the figures take its default, 4 MiB (less on a machine
with little memory), and grow with it. The buffer counts the kernel's own
overhead too, so it holds fewer bytes of media than that: about 2.6 MB each,
measured on loopback with that default.

Each also costs one sleeping thread and one socket, and until its reset takes
in what the server goes on sending, up to its receive buffer.

The 64 places count connections, not bytes. Connections to servers that have
stopped reading can fill them, however little each holds; a connection that
then needs more than its first second (a slow link, a dropped packet) is reset
before its `undelivered_timeout`. `undelivered_bytes` counts what this
machine's kernel had not seen acknowledged at the reset, and the server may
have read some of it.

## Send-path ladder

A message sent through `MuxSender` meets three bounds in turn, from the
muxer outward. There is no `max_pending_bytes` knob: the first and third
rows already bound what a caller can hold, and the middle row, the bare
shell's retry buffer, never holds more than one call's muxer output.

| Queue | Bound | When full | Counter |
|---|---|---|---|
| Muxer output, per `push_*` call | `MuxerConfig::buffer_packets`, 10 000 TS packets | the push fails with `BufferFull` and nothing is muxed | none; the error is the report |
| `MuxSender` pending chunk queue | one `send_*` call's muxer output, so the row above bounds it | the next `send_*` drains it before muxing; if that drain fails, the call returns `input_consumed: Some(false)` without muxing its input | none |
| `ManagedTransport` gap buffer | `ReconnectPolicy::gap_buffer_capacity`, 256 messages | `overflow_policy`: `DropOldest` evicts the oldest message, `Reject` refuses the new one | `gap_messages_dropped` and `gap_bytes_dropped` in the transport's stats |

`gap_buffer_capacity` counts messages, not bytes. A send larger than the
transport's `max_payload` is refused before it is queued, so the gap buffer
holds at most `gap_buffer_capacity × max_payload` bytes; a caller that needs
a byte ceiling on the send path sizes the capacity from that product. One
exception: under `DropOldest` with a capacity of 1, the message being sent
is never the eviction victim, so for the length of that send the buffer
holds two.

## Adding a queue

State the queue's bound and unit, its full-queue policy and its counter in
the table above before the queue ships. Take a reservation before claiming
any per-session resource. Release it on every terminal transition.
