# Resource policy

How much memory an RTSP or WHEP server, or an RTSP client, can be made to
hold, which bound limits each queue, and what happens when a queue is full. New server
surfaces are designed against this page: each new queue gets a row in a
queue table before it ships.

## Bounds

| Bound | Default | Where |
|---|---|---|
| Sessions per server | 64 in Rust and C, 100 in Python and the JVM | `RtspServerBuilder::max_sessions` |
| Reader sessions per server | no cap | `RtspServerBuilder::max_readers` |
| Time an ended connection may hold undelivered bytes | 10 s | `RtspServerBuilder::undelivered_timeout` |
| Ended connections followed at once, beside the live ones | as many as the sessions: 64 in Rust and C, 100 in Python and the JVM | `RtspServerBuilder::max_sessions` |
| Time a peer may take nothing while a write to it waits | 30 s | `RtspServerBuilder::write_timeout` |
| Kernel buffers of an RTSP connection that neither plays nor records over it | 64 KiB asked each way | fixed |
| Kernel receive buffer of a publisher's connection | 0: the system's own sizing on Linux and Android with kernel 5.15 or later, 1 MiB there with an older kernel, 2 MiB on every other system | `RtspServerBuilder::publisher_recv_buffer` |
| Kernel send buffer of a reader's connection | 0: the system's own sizing on Linux and Android with kernel 5.15 or later, 1 MiB there with an older kernel, 2 MiB on every other system | `RtspServerBuilder::reader_send_buffer` |
| Kernel memory a connection's send side may take above the size the system reports for its send buffer (on Linux twice the size asked) | 256 KiB, at three checks in a row; Linux and Android only | fixed |
| Largest elementary access unit | 8 MiB | depacketizer `max_au_bytes` |
| KLV alignment hold | 4 096 units / 4 MiB | publish path |
| On-demand publish mounts not yet taken | 64 | `accept_unregistered_publishers` |
| On-demand publish mounts in the table | 256 | `accept_unregistered_publishers` |
| Application queue of a publish mount | 6 577 frames (about 8.7 MB) | one maximum access unit plus 64 frames |
| Reader fan-out per mount | 256 frames, at most 8 192 (a value that is not a power of two is rounded up to one); 56 bytes a frame (64 on macOS) from the start, up to about 1.4 KB while a reader lags, and up to 65 424 bytes more for the whole ring when the publisher sends MPEG-TS | `RtspServerBuilder::fanout_capacity` |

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

At the default 64 sessions of Rust and C that is about 3.0 GB, at the default
100 of Python and the JVM about 4.7 GB. These figures are computed
and test-pinned in one place in the source; change a bound there and this
table with it.

The total counts the media buffers listed only. Each session also holds its RTSP
read buffer, which a request can grow to about 1.1 MB (64 KiB of headers
plus a body of up to 1 MiB; the buffer grows by doubling, so it can take
2 MiB for that), and a publisher whose tracks use UDP holds two
64 KiB receive buffers (RTP and RTCP) per track. Three small media buffers
come on top: the header of the PES in the scratch (14 bytes), the 1 316-byte
buffer the re-muxed packets are cut in, and the KLV unit being reassembled (at
most 65 527 bytes), 66 857 bytes in all. So do the copy of a request's body
while the request is handled (up to 1 MiB), allocator slack and the parsed
SDP.

The read buffer starts at 8 KiB, and the server reads at most 4 096 bytes at a
time into it. A publisher that records over the connection itself
(TCP-interleaved) is read in pieces of up to 64 KiB: its buffer grows to 64
KiB with the RECORD, to 128 KiB when more than 61 440 bytes of one frame or
request have waited, and stays so until the connection closes. That is about
54 KiB more for such a publisher than reads of 4 096 bytes take (72 KiB
against 18 KiB). It let a publisher send 9 to 18 % faster on a plain
connection whose link was full (round trips of 50 and 200 ms); over TLS no
gain could be told from noise. These figures come from a trial build with the
same read sizes on Linux 7.0, the rates over loopback with an added delay. The
sizes are the same on every platform and over `rtsps://`, and have no setting.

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
bytes (255 × 1 316 + 65 424) for an MPEG-TS publisher; at the most the
setting takes, 8 192 frames, at most 10 878 976 bytes (8 192 × 1 328) and
10 844 780 bytes (8 191 × 1 316 + 65 424). These figures count bytes of
payload; the ring itself, 56 bytes a frame (64 on macOS) and allocated
whole when the mount is made (14 336 bytes at 256 frames, 458 752 at 8 192;
a seventh more on macOS), and allocator overhead come on top.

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
A request, or an interleaved frame, has to be complete within the same bound
of its first byte: reports and media do not extend that, and a session whose
request or frame is still incomplete then is closed.
A UDP reader's RTCP port is read, whatever arrives on it: a flood of
datagrams there costs one pass of the session's loop per datagram, delays
no reply and, unless they are such reports, does not delay the session's
close at its bound. UDP does not prove who sent a datagram: a host that can send from the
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
| Sessions | `max_sessions`, 64 (Python and the JVM: 100) | refuse: the new connection is closed | none; a warning is logged and `ServerStats::active_sessions` reads the occupancy |
| Reader sessions | `max_readers`, no cap by default | refuse: the SETUP is answered `453` and the connection is closed | none; a warning is logged |
| Reader fan-out, per mount | `fanout_capacity` rounded up to a power of two, 256 frames, at most 8 192 | drop oldest for the lagging reader; other readers are unaffected | `frames_dropped_total` on a local mount, `frames_dropped_readers` on a publish mount |
| Publish-mount application queue | 6 577 frames | drop newest; the publisher is never blocked | `frames_dropped_app` |
| KLV alignment hold | 4 096 units / 4 MiB | drop oldest | `klv_units_dropped` |
| Access unit being reassembled | 8 MiB | drop the access unit | `aus_dropped` |
| On-demand publish queue | 64 mounts | refuse: ANNOUNCE answers `503` and no mount is created | none; a debug line is logged |
| On-demand mounts in the table | 256 | refuse: ANNOUNCE answers `503` until a mount is removed | none; a debug line is logged |
| Bytes waiting in the kernel for a live connection's peer | the connection's send size: 64 KiB asked, or for a reader over TCP `reader_send_buffer` | the write waits; a peer that takes nothing for `write_timeout` is reset | `ServerStats::write_timeouts`; one warning with the peer's address |
| Kernel memory those bytes take | the largest size the system has reported for the send buffer (on Linux twice the size asked) plus 256 KiB | over it at three checks in a row, a second apart, the connection is reset (Linux and Android) | `ServerStats::connections_reset_send_memory`; one warning with the peer's address |

## Live connections of the RTSP server

What the server writes waits in the kernel until the peer acknowledges it, and
what the peer sends waits there until the server reads it. The server bounds
what waits to be sent on every connection, and what waits to be read. One
connection is the exception: a recording publisher's on Linux and Android with
kernel 5.15 or later, whose receive side the system sizes unless
`publisher_recv_buffer` is set. The check of the kernel memory that waiting
bytes take runs on Linux and Android only; on every other system
`ServerStats::connections_reset_send_memory` reads 0.

### A peer that takes nothing

When a write has waited and the peer has taken nothing for
`write_timeout` (30 s, 1 s to 300 s; it cannot be turned off), the server
resets the connection, logs one warning with the peer's address and counts it
in `ServerStats::write_timeouts`. What "taken nothing" means depends on the
system:

- **Linux, Android and macOS** count the bytes the peer has not acknowledged.
  Any byte it acknowledges starts the time again.
- **Windows and every other system** give the server no such count. There the
  connection is reset when a write has waited and none was taken for
  `write_timeout`. A peer that reads, but so slowly that its socket takes no
  write within the timeout, is reset too.

The rule holds for every write: media, replies, the Notice of `stop()` and the
TLS handshake. At the default a connection without a session is closed by the
30 s admission limit first; with a shorter `write_timeout` the reset can come
before it. The server checks once a second (more often for a `write_timeout`
under 10 s): the reset came 30.3 to 31.3 s after the last acknowledgement when
a write already waited (measured on Linux); when none did, the time starts when
the next write begins to wait. On macOS the bytes not acknowledged can go on
falling for about 5 s after a reader has stopped, and the reset then comes that
much later. Over `rtsps://`, when the server is ending the connection for
another reason, such as an idle timeout, and the peer has taken nothing for the
whole `write_timeout` by then, the end is a reset counted in `write_timeouts`,
and the log holds both warnings.

- **A pause can meet it.** A player that sends `PAUSE` keeps its connection
  under this rule: it is sent no media while it is paused (ffplay 6.1 and
  GStreamer 1.24 send one; ffplay sends nothing more while paused, so the
  session idle bound still ends its pause, after 90 s at the default, and
  that is not this rule). mpv 0.37 with its default settings sends none and
  stops reading; once the buffers between the two are full a write waits, and
  `write_timeout` later the connection is reset. Measured on Linux 7.0 over
  loopback without delay, at the default `write_timeout` and with a mount that
  queued 2 048 packets (`fanout_capacity`, 256 by default): with a stream of
  3 Mbit/s the write began to wait 8 to 13 s after the pause began and the
  reset came 38 to 43 s after it (ten runs); with 20 Mbit/s the reset came 33
  to 34 s after it (three runs). A pause of 33 s at 3 Mbit/s was kept (six
  runs), but the media the mount's queue could not hold meanwhile was dropped:
  in the three runs watched for 40 s after play went on, the picture stood
  still for about 20 s, beginning about 10 s into them.
  With `--cache=yes` mpv goes on reading for as long as its cache has room: no
  write waited in a pause of 75 s (three runs). Raise `write_timeout` for
  longer pauses. A peer that sends nothing while it does not read is ended by
  the session idle bound as well, `session_timeout` plus half of it after the
  last thing it sent (90 s at the default), whatever `write_timeout` is: for a
  pause or an outage longer than that, raise `session_timeout` too.
- **A dead link can meet it.** A link dead for up to about 14 s is usually
  survived: none of 78 such connections was reset, one of 30 was after 16 s,
  and 14 of 30 after 20 s (measured on Linux, round trips of 0 to 200 ms). The
  margin is not 30 s because TCP sends again at doubling intervals, so after
  the link returns nothing is acknowledged until the next attempt.
- **A very slow reader can meet it.** One that takes only about 700 bytes a
  second may be cut: 12 of 13 were (1 448 bytes every 2 s, measured on Linux).
  At that pace macOS counted nothing acknowledged for 39 s, and Windows took no
  write for 48 s. A reader of 64 KiB every 10 s would be cut on macOS at the
  default (34 s), and kept on Linux and Windows (20 s at the longest). One of
  32 KiB a second was kept on both. On macOS it acknowledged nothing for about
  5 s at a time in most runs and for 11.7 s once (the cause is not known); on
  Windows 2.0 s was the longest time without a taken write. Both were measured
  at the 2 MiB that 0 means there too; the figures of the two slower readers
  only at send sizes of up to 1 MiB.

### What a send size means

A send size bounds the bytes that wait, not the memory they take. The server
sends each frame at once (`TCP_NODELAY`, on every connection, without a
setting), because without it the system goes on adding to a waiting segment
and a set size bounded nothing. That costs about 6 % more data segments (1 to
12 % from case to case) to a reader at the default sizes, with no change of
rate or CPU that could be told from noise (measured on Linux).

A peer can still make the system cut the waiting bytes into many small pieces,
each with an overhead of its own: one that did held 61.8 MB on a connection
whose send size was 4.2 MB (measured on Linux 7.0 at a 50 ms round trip,
without the check that follows). So on Linux and Android the server reads once
a second how much memory the kernel holds for a connection's send side. A
connection found above its limit at three checks in a row, each at least a
second after the one before, is reset, logged with the peer's address and
counted in `ServerStats::connections_reset_send_memory`. The limit is the
largest size the system has reported for the send buffer since the server last
set or opened it (Linux reports twice the size asked) plus 256 KiB. After such
a change, as at a PLAY or at the end of a role on a connection that stays, a
larger size from before it still counts until a check finds the queue under the
new limit, because what one role has queued outlives it. What one
connection can make the kernel hold is therefore that limit plus what its peer
adds in the two to three seconds until the third check, more on a loaded
server; a peer that keeps going back under the limit is the exception (see
[What stays open](#what-stays-open)). An ended connection found above the limit
is reset at once. The check has no setting. It needs Linux 4.12 or later, and
has not been run on Android; where the kernel does not give the figure it is
off for the whole server, which a debug line in the log says once.

macOS and Windows offer no figure of that memory, so there is no such check
there. Whether a peer can make a connection hold several times its send size
on those two systems was not measured.

A reader on a long link can be over the limit for a moment. Of 1 605
connections of reading clients measured on Linux 7.0 (ffplay, GStreamer, mpv
and scripted readers, with pauses, lost packets and slow lines, round trips of
0 to 1 000 ms), 48 went more than 256 KiB over their size, all at round trips
of 200 ms or more, for 1.08 s at the longest. Seven of them could have been
over at two checks in a row, none at three. The time over the limit lasts
about one round trip, so by calculation a link with a round trip of about
2 000 ms could meet the rule; none above 1 000 ms was measured.

### What one connection holds in the kernel

Both directions together, for a peer that does not make the system cut its
queue into small pieces, at a 50 ms round trip on Linux 7.0 with a `tcp_rmem`
maximum of 32 MiB and a `tcp_wmem` maximum of 4 MiB:

| Connection | Most held when measured | How long |
|---|---|---|
| without a credential | 0.29 MB | about 30 s, then up to `undelivered_timeout` as an [ended connection](#ended-connections-of-the-rtsp-server) |
| with a session that never plays | 0.26 MB (measured without `TCP_NODELAY`) | until `write_timeout` after a write to it has begun to wait |
| reader over TCP, the system's sizing | 4.4 MB | the same |
| reader over TCP, `reader_send_buffer` 1 MiB | 2.3 MB | the same |
| publisher over TCP, the system's sizing | 32.9 MB | the same |
| publisher over TCP, `publisher_recv_buffer` 1 MiB | 2.2 MB | the same |

The figures are the most seen on trial builds of these rules, three runs a
cell or more; they are not bounds, and the finished server was not measured
again. The two of a reader add the measured halves (0.13 MB received, 4.26 and
2.16 MB to send). A connection takes a role's buffers at the `200` to its
RECORD or PLAY, keeps them through a PAUSE, and goes back to 64 KiB each way
when the role ends and the connection stays. A session whose media goes over
UDP or multicast keeps 64 KiB. So a request body near the 1 MiB limit arrives
through a 64 KiB window, in about 16 round trips (by calculation).

A peer that does make the system cut its queue up holds more on its send side.
In connections traced at a 50 ms round trip without the check, the peer that
did so steadily (one small piece every 1.5 ms, the worst of the paces run)
would have been reset, by calculation, at 6.1 MB with the system's sizing, 4.0
MB with `reader_send_buffer` 1 MiB and 2.1 MB without a credential. These are
the most among the steady peers traced, not a bound. One that cut up a full queue in
one step reached 8.7 and 4.5 MB as a reader, about twice the size the system
reported for the send buffer, within 0.1 s (measured without the check, which
resets it at its third check).

For the whole server, by calculation from the first table, so for peers that
do not make the system cut their queues up (live connections, then as many
ended ones, which hold their send side only). The column without a credential
takes 0.33 MB for each connection, live or ended, a little above the 0.29 MB
measured. For each peer that does, count the figures
of the paragraph above instead.

| `max_sessions` | Without a credential | Readers | Readers at 1 MiB |
|---|---|---|---|
| 16 | 5 + 5 MB | 70 + 68 MB | 37 + 35 MB |
| 64 | 21 + 21 MB | 282 + 273 MB | 147 + 138 MB |
| 100 | 33 + 33 MB | 440 + 426 MB | 230 + 216 MB |
| 256 | 84 + 84 MB | 1.1 + 1.1 GB | 589 + 553 MB |

A connection without a credential can hold more in the process than in the
kernel: a request of about 1.1 MB in a read buffer that takes 2 MiB for it,
about 134 MB for 64 of them (by calculation).

These figures follow the host's limits. The kernel's default maximum of
`net.ipv4.tcp_rmem`, which a publisher's connection reaches, is 6 MiB up to
Linux 6.15 and 32 MiB from 6.16; that of `net.ipv4.tcp_wmem` is 4 MiB in both
(less on a host with little memory). `net.ipv4.tcp_mem` limits the TCP memory
of the whole host. Read your own host's values, and size it for the sum of all
servers on it.

The other systems were measured less:

- **macOS 15:** a connection without a session holds less than 1 MB received
  and unread; with the system's own sizing it was about 4.2 MB. A side of 2 MiB
  held 2.1 to 2.6 MB received, or 2.1 MB to send.
- **Windows:** a receive side of 2 MiB held 4.3 MB, about twice its size
  (measured once), and a send side of 2 MiB 1.9 to 2.1 MB. A receive side that
  was opened keeps its window when the role ends and the connection stays: its
  size reads 64 KiB again, but it still held 2.2 MB. Whether a connection could
  hold more than about 0.6 MB with the system's own sizing was not measured,
  because the test machines have no path with a round trip.

### Choosing the sizes

On a host with little memory, or with `accept_unregistered_publishers` on, set
`publisher_recv_buffer` and `reader_send_buffer` to 1 MiB. With unregistered
publishers and no credential asked, every place can be a publisher's: 64 of
them could hold 2.1 GB with the system's sizing (by calculation). The two
sizes bound kernel memory only: what one publisher's media can make the
process hold is the **total** row of the table under [Memory a connected
publisher can hold](#memory-a-connected-publisher-can-hold).

- **1 MiB** carries about 40 Mbit/s at a 200 ms round trip, and carried a
  50 Mbit/s stream whole at 50 ms, both ways (measured on Linux 7.0). On older
  kernels, 5.15 among them, a publisher's ceiling at 200 ms is about 42 Mbit/s
  by calculation, so it may get less than 40 there. A faster stream on a
  longer link needs a larger size, or 0.
- **2 MiB, what 0 means on macOS and Windows,** carried a 50 Mbit/s stream
  whole at a 200 ms round trip on macOS, both ways, where 1 MiB carried 40
  (measured). By calculation 2 MiB carries about 84 Mbit/s there; on Windows no
  rate was measured over a link with a round trip.
- **What a reader's size keeps out of the kernel** waits in the mount's
  fan-out (`fanout_capacity`), which drops the oldest frames when it is full.
- **The system's limits come first:** Linux cuts a size to `net.core.rmem_max`
  or `net.core.wmem_max`, then doubles it. macOS cuts it to
  `kern.ipc.maxsockbuf` (6 291 456 on the machine measured). On Windows the
  server sets at most 8 388 608, because a much larger size is accepted there
  and may not be applied: 268 435 456 left a receive side at 64 KiB
  (measured). The server keeps a size that was cut and logs one warning for
  each of the two settings, not one a connection, with the size asked, the size
  given and, on Linux and macOS, the limit to raise. In place of a size the
  system refuses it sets 1 MiB on Linux and Android and 2 MiB elsewhere, and
  logs that once for each setting too, unless it refuses that size as well.

macOS and Windows do not take a buffer back into their own sizing once it was
set, so 0 is a fixed 2 MiB there and on every other system but Linux and
Android. Those two cannot either with a kernel before 5.15. There 0 asks for
1 MiB, of which the kernel grants what those two limits allow. At their old
default of 212 992 a publisher got at least about 29, 16 and 8 Mbit/s at round
trips of 50, 100 and 200 ms on Linux 7.0 with those sizes forced and reads of
4 096 bytes (a reader at least 38, 18 and 9); with the larger reads a publisher
got 34 to 50 Mbit/s at 50 ms and still about 10 at 200 ms. No kernel before
5.15 was run. By calculation a publisher's ceiling there is 34, 17 and
8.5 Mbit/s, and on 7.0 the server stayed below its ceiling, so plan for less
than that. For a faster stream raise the two limits, and above 1 MiB set the
sizes too.

### What stays open

- A peer that acknowledges anything at least once in every `write_timeout`, or
  on Windows lets one write be taken in it, keeps its connection and its place
  for as long as it likes, and with them what waits for it: on Linux up to about
  4.4 MB, or what the memory check allows; on macOS and Windows about the send
  size in bytes, with no check of the memory they take. On Linux a peer
  written to stay just inside the memory check could hold about twice the size
  the system reports for the send buffer, about four times a set
  `reader_send_buffer`, for up to two seconds in every three, for as long as
  it likes (by calculation, not run).
- Connections without a credential can hold every place of `max_sessions` for
  30 s each (on an `rtsps://` server up to 30 s more by default, for the TLS handshake),
  and come again.
- On Linux and Android with kernel 5.15 or later a publisher has no bound but
  the system's unless `publisher_recv_buffer` is set.
- On macOS and Windows nothing bounds the kernel memory that the bytes waiting
  for a peer take, only their number, and it was not measured whether a peer
  can make that memory several times the send size.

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
| Bytes an ended connection holds in the kernel | the send size it had (see [Live connections](#live-connections-of-the-rtsp-server)), for `undelivered_timeout` | the connection is reset when the time has passed since its end | `ServerStats::connections_reset_undelivered`; one warning with the peer's address |
| Ended connections followed at once (Linux and Android) | `max_sessions`, 64 (Python and the JVM: 100) | those whose peer has caught up or is gone are let go; if that makes no room, the oldest of the source (IPv4 address, IPv6 /64) with the most is reset before its time; above 256 the first step waits for the next look, see below | the same two |

A held connection takes no session and no reader slot, so `active_sessions`
does not show it, and `stop()` does not wait for it. It is read on, discarding,
up to 1 MiB. One that cannot be held, because the process has no descriptor
or thread left, is reset at its end and counted. While `stop()` or
`remove_mount` runs, the reset of a connection it still has in hand is counted
and logged when it is due, but reaches the peer only when that call returns.

So a server can hold the send buffers of `max_sessions` live and as many ended
connections, one descriptor each. At the defaults that is 128 connections in
Rust and C (200 in Python and the JVM): a reader that stops reading left about 1.8 MB on Linux with the kernel's own
sizing (measured on loopback), 229 MB for 128 of them, and at the usual
`tcp_wmem` maximum of 4 MiB about 512 MiB; the table under [What one
connection holds in the kernel](#what-one-connection-holds-in-the-kernel)
counts 282 + 273 MB for 64 + 64 at a 50 ms round trip, the live ones' received bytes
included. That maximum counts the kernel's own overhead too, so it holds fewer
bytes of media: the 1.8 MB took about 1.7 times as much memory. The limit
counts connections and not bytes; `max_sessions`, `max_readers` and
`reader_send_buffer` are what lowers it. A peer that makes the system cut its
queue into small pieces can hold more: see [What a send size
means](#what-a-send-size-means).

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
160 KB with the kernel's own sizing, beside what the kernel holds. A request
for the playlist holds a copy of the whole playlist until it is sent: a few
hundred bytes in LIVE mode at the default window, but about 32 bytes for each
segment of the stream in EVENT mode and in a finished VOD playlist, so about
0.7 MB a request after a day of 4 s segments (by calculation). The guide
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
| Wait after a failed `accept` | none when it failed for the one connection it was taking; after any other failure (such as no descriptor left) 50 ms, doubling to 1 s | fixed |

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
s (or half of `write_timeout`, when shorter). Still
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
| Connections not accepted yet, in the kernel | 4 096 asked for; the system may cut it (Linux: `net.core.somaxconn`; macOS: `kern.ipc.somaxconn`, 128 by default); what each has received takes kernel memory: about 114 KiB on Linux 7.0 at its default receive size when the client has sent all it can, so about 460 MiB for 4 096 such (measured with 50 on loopback and multiplied, not a bound) | the connect is not taken; the client repeats it a second or more later, or gives up | none |
| Connection places | `max_connections`, 256 | evict: of the client sources (IPv4 address, IPv6 /64) with an idle connection (no request in progress, nothing in its kernel buffer), the one that holds the most places closes its oldest for the newcomer; failing one, of the sources other than the newcomer's with a stalled connection (its client has taken nothing for at least 3 s, or half of `write_timeout` when shorter), the one that holds the most places resets the one stalled longest; with neither, refuse: the newcomer is closed at once, nothing sent | `connections_evicted`, `connections_refused_cap` |
| Kernel send buffer, per connection | `send_buffer`, 256 KiB; the kernel can hold more (see above) | the write waits; a client that takes nothing for `write_timeout`, or less than `min_send_rate` over it, is reset | `write_timeouts` |
| Kernel receive buffer, per connection | 64 KiB, fixed | the client's writes wait | none |
| Request head | `max_header_bytes`, `max_headers` | refuse: answered `431` and the connection closed | `heads_too_large` |
| Handshake, request head, idle keep-alive | `request_timeout`, 10 s | the connection is closed | `request_timeouts`, `tls_handshake_failures` for a failed handshake |
| Connection ended by the server, bytes still in the kernel | the place under the cap, until the client has taken them; where the server cannot count them, at most one `write_timeout` | a client that takes nothing for `write_timeout`, or less than `min_send_rate` over one, is reset; at the cap, on Linux and macOS only, a newcomer of another source takes its place once its client has taken nothing for 3 s (or half of `write_timeout` when shorter) | `write_timeouts`, `connections_evicted` |
| Connection ended by the server, every byte taken, the client's side still open | the place under the cap, 250 ms, while what the client sends is read and discarded (64 KiB over the whole end) | the connection is closed; at the cap, a newcomer takes its place at once (on Windows from the server's next look at its count, up to 50 ms on; one that comes before is refused) | none |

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
