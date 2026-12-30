"""tstrans.rtp — RTP + RTSP bindings.

Available when tstrans was built with the `rtp` cargo feature
(default-on in published wheels). Source-built without `--features rtp`
will fail to import this submodule with a friendly ImportError.

Submodule contents are populated by `tstrans._native.rtp`:
- `Transport`, `RecvTransport` (raw RTP; the TS shells are in
  `tstrans.shells`)
- `RtspClient`, `RtspSession`, `BasicAuth`, `DigestAuth`,
  `RtspClientConfig`, `RtspStats`, `RtspCancelHandle`,
  `DigestAlgorithm`, `TransportPref`, `RtspVersion`
- `RtspServer`, `MountHandle`, `RtspServerConfig`,
  `ServerStats`, `MountStats`, `RtspServerCancelHandle`
- `MountRules`, `MountRule`, `MountPolicy`, `MountCredential`,
  `RefuseStatus`, `AuthScheme`, `MountRuleAuthFailures` (the
  per-mount-path rules table)
- `PublishMount`, `PublishMountStats`, `PublisherInfo`, `PublishShape`,
  `ClockAlignment` (the RTSP publisher role)

`MuxSender`, `DemuxReceiver`, `CancelHandle`, `SocketStats` and the
end-reason enum (`EndReason`) live in `tstrans.shells`.
"""

from __future__ import annotations

import enum
from dataclasses import dataclass, fields as _dataclass_fields
from typing import Optional, Union

try:
    from . import _native
    _rtp = _native.rtp
except (ImportError, AttributeError) as exc:  # pragma: no cover
    raise ImportError(
        "tstrans.rtp is unavailable. Wheels published to PyPI include "
        "RTP by default; if you built tstrans from source, ensure the "
        "`rtp` cargo feature is enabled (it is on by default)."
    ) from exc


class PublishShape(enum.IntEnum):
    """Wire shape a publisher's ANNOUNCE declared. Mirrors
    `tst_rtp::rtsp::server::publish::PublishShape`.

    Returned by `PublisherInfo.shape`. `MP2T` is one MPEG-TS-over-RTP
    track (RFC 2250); `ELEMENTARY` is one H.264 (RFC 6184) video track,
    optionally with one KLV (RFC 6597) track — `PublisherInfo.klv` says
    which. Numeric values are pinned across the C, Python, and JVM
    bindings. Pure Python: it only ever flows Rust→Python as a return value.
    """

    MP2T = 0
    ELEMENTARY = 1


class ClockAlignment(enum.IntEnum):
    """How a publish mount aligns its announced tracks to one clock.
    Mirrors `tst_rtp::rtsp::server::publish::ClockAlignment`.

    Returned by `PublishMountStats.alignment`. Only an elementary
    publisher with a KLV track needs alignment; an MP2T or video-only
    mount reads `NOT_APPLICABLE`. `PENDING`: KLV is held until RTCP
    sender reports arrive for both tracks or the two-second fallback
    engages (also after a source restart). `PROVISIONAL`: aligned by
    first-packet coincidence. `SENDER_REPORT`: aligned through RTCP
    sender reports. Numeric values are pinned across the C, Python, and
    JVM bindings.
    """

    NOT_APPLICABLE = 0
    PENDING = 1
    PROVISIONAL = 2
    SENDER_REPORT = 3


class RefuseStatus(enum.IntEnum):
    """The status line a `MountPolicy.refuse` answers with. Mirrors
    `tst_rtp::RefuseStatus`; the values are the RTSP status codes and are
    pinned across the Python and JVM bindings. Pure Python: pass a member
    to `MountPolicy.refuse`.
    """

    FORBIDDEN = 403
    NOT_FOUND = 404
    NOT_ENOUGH_BANDWIDTH = 453
    SERVICE_UNAVAILABLE = 503


class AuthScheme(enum.IntEnum):
    """The scheme `MountRules.set_challenge` offers a client that must
    authenticate. Mirrors `tst_rtp::AuthScheme`; the values are pinned
    across the Python and JVM bindings.
    """

    BASIC = 0
    DIGEST_MD5 = 1
    DIGEST_SHA256 = 2


# Raw RTP transports (the TS shells over `rtp://` are in `tstrans.shells`).
Transport = _rtp.Transport
RecvTransport = _rtp.RecvTransport

# RtspClient, RtspSession, auth, config, stats.
# BasicAuth + DigestAuth are PyClass-backed dataclass-equivalents living
# in src/rtp/client.rs (NOT pure-Python). Client auth and server auth use
# these same classes.
RtspClient = _rtp.RtspClient
RtspSession = _rtp.RtspSession
RtspClientConfig = _rtp.RtspClientConfig
RtspStats = _rtp.RtspStats
RtspCancelHandle = _rtp.RtspCancelHandle
BasicAuth = _rtp.BasicAuth
DigestAuth = _rtp.DigestAuth
DigestAlgorithm = _rtp.DigestAlgorithm
TransportPref = _rtp.TransportPref
RtspVersion = _rtp.RtspVersion

# Publishing to an RTSP server (RtspClient.push).
PushDescription = _rtp.PushDescription
RtspPushSession = _rtp.RtspPushSession
RtspPushStats = _rtp.RtspPushStats

# RtspServer + MountHandle + server-side stats.
RtspServer = _rtp.RtspServer
MountHandle = _rtp.MountHandle
ServerStats = _rtp.ServerStats
MountStats = _rtp.MountStats
RtspServerCancelHandle = _rtp.RtspServerCancelHandle

# Per-mount-path rules table (RtspServer.mount_rules()).
MountCredential = _rtp.MountCredential
MountPolicy = _rtp.MountPolicy
MountRule = _rtp.MountRule
MountRules = _rtp.MountRules
MountRuleAuthFailures = _rtp.MountRuleAuthFailures

# RTSP publisher role (ANNOUNCE / RECORD ingest on RtspServer).
PublishMount = _rtp.PublishMount
PublishMountStats = _rtp.PublishMountStats
PublisherInfo = _rtp.PublisherInfo

# RFC 6184 — H.264 depacketizer + blocking receiver.
ParameterSetInjection = _rtp.ParameterSetInjection
H264DepayConfig = _rtp.H264DepayConfig
H264AccessUnit = _rtp.H264AccessUnit
H264DepayStats = _rtp.H264DepayStats
RtpStats = _rtp.RtpStats
H264Receiver = _rtp.H264Receiver


# ---------------------------------------------------------------------------
# RtspServerConfig dataclass. Lives Python-side (not PyClass) because
# the underlying Rust builder takes a stream of fluent setter calls rather
# than a typed config struct; the dataclass is the natural Python shape and
# `RtspServer.start(cfg)` reads its attributes in `src/rtp/server.rs`.
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class RtspServerConfig:
    """Configuration for :py:meth:`RtspServer.start`.

    All fields have sensible defaults; in the common case, callers only
    set `bind_addr` (and optionally `auth` for credentialed servers).
    """

    bind_addr: str = "0.0.0.0:8554"
    """Bind URL or `host:port` (the latter assumed `rtsp://`). It says only
    where to listen: `RtspServer.start` refuses one that carries a path
    other than `/`, a query, or a user name or a password."""

    auth: Optional[Union[BasicAuth, DigestAuth]] = None
    """Optional Basic / Digest auth challenge. `None` allows anonymous
    SETUP."""

    max_sessions: int = 100
    """Cap on concurrent client connections."""

    session_timeout_secs: int = 60
    """Advertised session timeout (seconds). Clients are expected to
    keepalive at timeout/2. RTCP from a UDP reader or publisher also keeps
    a session (the rule is the Rust `RtspServerBuilder::session_timeout`'s)."""

    fanout_capacity: int = 256
    """Per-mount broadcast channel capacity (frames): 1 to 8192, else
    `ValueError`. Slow peers drop oldest beyond this; the muxer is never
    back-pressured. The channel holds this many frames rounded up to a power
    of two. A frame carries up to 1 316 bytes of MPEG-TS, and one push queues
    all its frames at once: at the default a push of more than about 337 kB
    can cost a peer the first frames of that very push. Set more frames than
    the largest key frame takes, about 390 for one of 500 000 bytes. The
    channel is allocated whole when a mount is made: 56 bytes a frame
    (64 on macOS), and up to about 1.4 KB a frame while a reader lags. A mount
    whose publisher sends MPEG-TS can then hold up to 65 424 bytes more in
    all."""

    graceful_shutdown_drain_ms: int = 2000
    """Drain window (ms) after `stop()` to let in-flight RTP finish."""

    tls_cert: Optional[str] = None
    """Path to a PEM server certificate chain file (for `rtsps://`
    binds). Set together with `tls_key`. Missing/unreadable paths
    raise `RtspError(TLS)` at `start()`. Path-based to match
    `hls.HlsPublisher`'s `enable_tls(cert, key)` and the tcps://
    listener convention."""

    tls_key: Optional[str] = None
    """Path to a PEM server private key file (for `rtsps://` binds).
    Set together with `tls_cert`."""

    accept_unregistered_publishers: bool = False
    """Accept an ANNOUNCE on a path with no registered mount by creating
    a publish mount there on demand; `RtspServer.next_publisher()` hands
    each one to the application. Off by default. A connected
    elementary publisher can hold about 47 MB at worst, about 4.7 GB at
    this config's default `max_sessions` of 100, so configure `auth` and
    size `max_sessions` before turning this on for a reachable port."""

    default_mount_rule: Optional[MountRule] = None
    """The rule every mount path without its own entry follows, in force
    from the first request (so the window between `start()` and the first
    `RtspServer.mount_rules().set_default(...)` is closed). `None` keeps the
    default of inheriting `auth` for both directions."""

    end_publish_mount_on_publisher_exit: bool = False
    """Server-wide default for publish mounts: when True, a mount's
    receiver ends (end of stream) as soon as a publisher that reached
    RECORD leaves, and the mount refuses later publishers. A publisher that
    never recorded does not end it. Off by default: the mount idles for the
    next publisher. To accept a publisher after the mount ended, remove the
    mount and add it again; an ended on-demand mount stays in the table, and
    counts toward the on-demand cap, until it is removed.
    `RtspServer.add_publish_mount(end_on_publisher_exit=...)` overrides it
    per mount; on-demand mounts always follow it."""

    publish_idle_timeout_ms: Optional[int] = None
    """End a recording publisher's session after this many milliseconds
    without media, timed from RECORD or its last RTP packet. None or 0 (the
    default) leaves it to `session_timeout_secs`. A publisher that has not
    reached RECORD is never ended by it. A value longer than the session
    timeout still matters: a publisher that keeps its session alive with
    RTSP requests while sending no media is ended by this timeout, not the
    session timeout."""

    allow_udp_media: Optional[bool] = None
    """Whether sessions may carry media over UDP: a reader's or a
    publisher's SETUP that offers no TCP-interleaved transport, and
    multicast mounts. A server that does not allow it answers such a SETUP
    `461 Unsupported Transport`. `None` (the default) allows it on an
    `rtsp://` bind and NOT on an `rtsps://` bind, so that an `rtsps://`
    server sends and takes media only inside the TLS connection. `True` on
    an `rtsps://` server lets the media travel unencrypted, as through
    0.10.0; `False` makes a plain server TCP-only."""

    accept_digest_without_qop: bool = False
    """Accept a Digest answer that carries no `qop`: the RFC 2069 form,
    which GStreamer 1.24's `rtspsrc` and `rtspclientsink` send. Applies to
    both Digest schemes, the server's own `auth` credential and every mount
    rule's; the challenge still offers `qop="auth"`, and an answer with
    `qop` is checked as before, its nonce count included. Off by default, so
    such an answer is refused as a downgrade. What is given up, only for a
    client that sends no `qop` and only with this on: replay protection
    inside one connection (such an answer has no nonce count, so a captured
    `Authorization` value for one method and URI can be sent again on the
    same connection while it lives; the nonce is never accepted on another
    connection). GStreamer 1.24 answers a Digest SHA-256 challenge with an
    MD5 response, so this does not help it there."""

    max_readers: Optional[int] = None
    """Cap on reader sessions at once. A reader holds a slot from its
    SETUP to the end of its role (its TEARDOWN, a refusal on its own mount
    or the end of its connection); readers of a multicast mount count,
    publishers do not. A reader's SETUP over the cap is answered
    `453 Not Enough Bandwidth` and its connection is closed after the reply.
    `None` (the default): no cap besides `max_sessions`. `0`: no readers at
    all, an ingest-only server (unlike `max_sessions`, which must be > 0).
    With a cap below `max_sessions` readers cannot use up every connection
    of a server that also takes publishers; a cap at or above
    `max_sessions` protects nothing. A connection without a session still
    holds one of the `max_sessions` for up to 30 s (on an `rtsps://` server
    up to 30 s more before that, for its TLS handshake), so a publisher's
    connection is not promised. `allow_udp_media=True` on an `rtsps://`
    server re-opens the unencrypted path whatever the cap: the cap does not
    change what readers are sent over."""

    undelivered_timeout_ms: Optional[int] = None
    """How long an ended connection, a reader's or a publisher's, may hold
    bytes its peer has not acknowledged, in milliseconds: 1000 to 60000,
    else `ValueError`. `None` (the default) is 10 s. Counted from the end of the connection, whichever side ended it, and a
    peer that takes a few bytes now and then does not prolong it. When it
    has passed the server resets the connection, which discards those bytes,
    logs one warning and counts it in
    `ServerStats.connections_reset_undelivered`. Readers on slow links that
    are to have the last of the stream after `RtspServer.stop()` need a
    longer one than their last bytes take to arrive; `stop()` does not wait
    for it. At most `max_sessions` ended connections are followed at once.
    For one more, those whose peer has caught up or is gone are let go; if
    that makes no room, the oldest of the source (IPv4 address, IPv6 /64)
    with the most is reset before its time and counted. With `max_sessions`
    above 256 the first step waits for the next look at the connections,
    within about 50 ms, so at the limit another can be reset in the place of
    one whose peer has just caught up. A child made with the `fork` start
    method while a connection is open or held has a copy of its socket: until
    it ends or runs another program, the reset is delayed. Linux and Android
    only: elsewhere the value is checked and has no effect."""

    write_timeout_ms: Optional[int] = None
    """How long a peer, a reader or a publisher, may take nothing while a
    write to it waits, in milliseconds: 1000 to 300000, else `ValueError`.
    `None` (the default) is 30 s. It covers every write of the connection:
    media, replies, the Notice of `RtspServer.stop()` and, over `rtsps://`,
    the TLS handshake. When it has passed the server resets the connection,
    which discards the bytes it holds, logs one warning and counts it in
    `ServerStats.write_timeouts`. On Linux and macOS any byte the peer
    acknowledges starts the time again, so a slow reader is kept as long as
    its acknowledgements are less than the timeout apart; on macOS they can be
    further apart than its reads. Windows gives the server no such count:
    there the connection is reset when a write has waited and none was taken
    for this long, and so is that of a peer that reads, but so slowly that the
    socket takes no write within the timeout. A connection
    that waits for nothing, such as one over which no media is sent, is not
    ended by it. An ended connection has `undelivered_timeout_ms` instead. A
    player that sends `PAUSE` keeps its connection under this rule (ffplay 6.1
    and GStreamer 1.24 do). mpv 0.37 with its default settings sends none and
    stops reading: once the buffers between the two are full a write waits,
    and the timeout later the connection is reset; `--cache=yes` puts that off
    for as long as its cache has room. Raise the timeout for longer pauses; a
    player that sends nothing while it is paused is also ended by the session
    timeout (`session_timeout_secs`), which then has to be raised with it."""

    publisher_recv_buffer: Optional[int] = None
    """The size of the socket's receive buffer, in bytes, for a connection a
    publisher records over: 65536 to 268435456, else `ValueError`; or `0`,
    which is what `None` (the default) means. It takes effect at the RECORD,
    when at least one track comes over the connection itself
    (TCP-interleaved). Until then the connection's receive side is asked at
    64 KiB, as both sides of every connection are when it is accepted. With
    `None` and `0` the kernel sizes the buffer itself on Linux 5.15 and later;
    elsewhere it does not take a buffer back into its own sizing, and they are
    a fixed size: 1 MiB on older Linux, 2 MiB on macOS and Windows. A size
    bounds what one publisher can make the kernel hold, and with it the rate
    it can send at: about the size for each round trip. It is what is asked of
    the system: Linux doubles it, after cutting it to `net.core.rmem_max`, and
    macOS cuts it to `kern.ipc.maxsockbuf`; on Windows the server sets at most
    8388608. The server keeps a size that was cut. In place of one the system
    refuses it sets 1 MiB on Linux and 2 MiB elsewhere. It logs one warning of
    each for this setting, not one a connection."""

    reader_send_buffer: Optional[int] = None
    """The size of the socket's send buffer, in bytes, for a connection a
    reader plays over: 65536 to 268435456, else `ValueError`; or `0`, which is
    what `None` (the default) means. It takes effect at the PLAY, when the
    media goes over the connection itself (TCP-interleaved). Until then the
    connection's send side is asked at 64 KiB, as both sides of every
    connection are when it is accepted. With `None` and `0` the kernel sizes
    the buffer itself on Linux 5.15 and later; elsewhere it does not take a
    buffer back into its own sizing, and they are a fixed size: 1 MiB on older
    Linux, 2 MiB on macOS and Windows. A size bounds the bytes that wait in
    the kernel for one reader, and with it the rate the reader can be sent at:
    about the size for each round trip. It is what is asked of the system:
    Linux doubles it, after cutting it to `net.core.wmem_max`, and macOS cuts
    it to `kern.ipc.maxsockbuf`; on Windows the server sets at most 8388608.
    The server keeps a size that was cut. In place of one the system refuses
    it sets 1 MiB on Linux and 2 MiB elsewhere. It logs one warning of each
    for this setting, not one a connection. What a set size keeps out of the
    kernel waits in the mount's queue (`fanout_capacity`), which drops the
    oldest frames when it is full. The kernel's memory for those bytes can be
    more than the size: on Linux a connection found to hold more than 256 KiB
    above the largest size the system has reported for its send buffer since
    the server last set or opened it (Linux reports twice the size asked; a
    larger size from before counts until a check finds the connection under
    the new limit) at three checks in a row, each at least a
    second after the one before, is reset, logged and counted in
    `ServerStats.connections_reset_send_memory`; one that ends above that
    limit is reset at once. This has no setting. macOS and Windows do not
    report that memory and have no such check. The server sends each frame at
    once (`TCP_NODELAY`) on every connection."""

    def __repr__(self) -> str:
        # A bind URL can carry a password or a token; the generated
        # dataclass repr would print it verbatim.
        parts = []
        for f in _dataclass_fields(self):
            value = getattr(self, f.name)
            if f.name == "bind_addr" and isinstance(value, str):
                value = _native._redact_url(value)
            parts.append(f"{f.name}={value!r}")
        return f"{type(self).__name__}({', '.join(parts)})"

    def __post_init__(self) -> None:
        if self.max_sessions <= 0:
            raise ValueError(
                f"RtspServerConfig.max_sessions must be > 0; got {self.max_sessions}"
            )
        if self.max_readers is not None:
            if isinstance(self.max_readers, bool) or not isinstance(self.max_readers, int):
                raise TypeError(
                    f"RtspServerConfig.max_readers must be an int or None; "
                    f"got {type(self.max_readers).__name__}"
                )
            if self.max_readers < 0:
                raise ValueError(
                    f"RtspServerConfig.max_readers must be None or >= 0; "
                    f"got {self.max_readers}"
                )
        if self.session_timeout_secs <= 0:
            raise ValueError(
                f"RtspServerConfig.session_timeout_secs must be > 0; "
                f"got {self.session_timeout_secs}"
            )
        if not 1 <= self.fanout_capacity <= 8192:
            raise ValueError(
                f"RtspServerConfig.fanout_capacity must be between 1 and 8192; "
                f"got {self.fanout_capacity}"
            )
        if self.graceful_shutdown_drain_ms < 0:
            raise ValueError(
                f"RtspServerConfig.graceful_shutdown_drain_ms must be >= 0; "
                f"got {self.graceful_shutdown_drain_ms}"
            )
        if not isinstance(self.accept_unregistered_publishers, bool):
            raise TypeError(
                f"RtspServerConfig.accept_unregistered_publishers must be a bool; "
                f"got {type(self.accept_unregistered_publishers).__name__}"
            )
        if not isinstance(self.end_publish_mount_on_publisher_exit, bool):
            raise TypeError(
                f"RtspServerConfig.end_publish_mount_on_publisher_exit must be a bool; "
                f"got {type(self.end_publish_mount_on_publisher_exit).__name__}"
            )
        if self.allow_udp_media is not None and not isinstance(self.allow_udp_media, bool):
            raise TypeError(
                f"RtspServerConfig.allow_udp_media must be a bool or None; "
                f"got {type(self.allow_udp_media).__name__}"
            )
        if not isinstance(self.accept_digest_without_qop, bool):
            raise TypeError(
                f"RtspServerConfig.accept_digest_without_qop must be a bool; "
                f"got {type(self.accept_digest_without_qop).__name__}"
            )
        if self.publish_idle_timeout_ms is not None:
            if isinstance(self.publish_idle_timeout_ms, bool) or not isinstance(
                self.publish_idle_timeout_ms, int
            ):
                raise TypeError(
                    f"RtspServerConfig.publish_idle_timeout_ms must be an int or None; "
                    f"got {type(self.publish_idle_timeout_ms).__name__}"
                )
            if self.publish_idle_timeout_ms < 0:
                raise ValueError(
                    f"RtspServerConfig.publish_idle_timeout_ms must be None or a non-negative int; "
                    f"got {self.publish_idle_timeout_ms!r}"
                )
        if self.undelivered_timeout_ms is not None:
            if isinstance(self.undelivered_timeout_ms, bool) or not isinstance(
                self.undelivered_timeout_ms, int
            ):
                raise TypeError(
                    f"RtspServerConfig.undelivered_timeout_ms must be an int or None; "
                    f"got {type(self.undelivered_timeout_ms).__name__}"
                )
            if not 1000 <= self.undelivered_timeout_ms <= 60_000:
                raise ValueError(
                    f"RtspServerConfig.undelivered_timeout_ms must be between 1000 and 60000; "
                    f"got {self.undelivered_timeout_ms}"
                )
        if self.write_timeout_ms is not None:
            if isinstance(self.write_timeout_ms, bool) or not isinstance(
                self.write_timeout_ms, int
            ):
                raise TypeError(
                    f"RtspServerConfig.write_timeout_ms must be an int or None; "
                    f"got {type(self.write_timeout_ms).__name__}"
                )
            if not 1000 <= self.write_timeout_ms <= 300_000:
                raise ValueError(
                    f"RtspServerConfig.write_timeout_ms must be between 1000 and 300000; "
                    f"got {self.write_timeout_ms}"
                )
        for name in ("publisher_recv_buffer", "reader_send_buffer"):
            size = getattr(self, name)
            if size is None:
                continue
            if isinstance(size, bool) or not isinstance(size, int):
                raise TypeError(
                    f"RtspServerConfig.{name} must be an int or None; "
                    f"got {type(size).__name__}"
                )
            if size != 0 and not 65_536 <= size <= 268_435_456:
                raise ValueError(
                    f"RtspServerConfig.{name} must be 0 or between 65536 and 268435456; "
                    f"got {size}"
                )
        if self.default_mount_rule is not None and not isinstance(
            self.default_mount_rule, MountRule
        ):
            raise TypeError(
                f"RtspServerConfig.default_mount_rule must be a MountRule or None; "
                f"got {type(self.default_mount_rule).__name__}"
            )
        cert_set = self.tls_cert is not None
        key_set = self.tls_key is not None
        if cert_set != key_set:
            raise ValueError(
                "RtspServerConfig.tls_cert and tls_key must be set together "
                "(both or neither)"
            )


class PushCloseKind(enum.IntEnum):
    """How a push's close ended: one member per case of
    `tst_rtp::PushCloseOutcome`. Read through
    `RtspPushSession.close_outcome()`. Pure Python: it only ever flows
    Rust→Python as a return value. The numbers, from 0 in the Rust order,
    are the JVM's `PushCloseOutcome.Kind.code()`."""

    CLEAN = 0
    """The server accepted the TEARDOWN (a 2xx, or 454 for a session it no
    longer knew) and no queued media is known lost."""
    CANCELLED = 1
    """The push's cancel had fired: what was still queued was dropped and
    the TEARDOWN's reply was not awaited. A sender shell's `close()` fires
    it first; its `finish()` does not."""
    MEDIA_LOST = 2
    """The server had forgotten the session and media queued by earlier
    sends was dropped before it was written, whatever the TEARDOWN was
    answered."""
    TEARDOWN_REFUSED = 3
    """The server refused the TEARDOWN; `status` holds its status code."""
    TEARDOWN_TIMED_OUT = 4
    """The TEARDOWN was not written and answered within its 500 ms bound."""
    FAILED = 5
    """The close failed another way, for instance on a connection that had
    ended; `detail` says how."""


@dataclass(frozen=True)
class PushCloseOutcome:
    """How a push's close ended, from `RtspPushSession.close_outcome()`.

    `status` is the RTSP status of a refused TEARDOWN (`TEARDOWN_REFUSED`
    only), else `None`. `detail` is the server's reason phrase of a refused
    TEARDOWN or the text of a `FAILED` close, else empty: at most 256
    characters, each control, bidirectional-format and line-separator
    character replaced by U+FFFD (the server chooses the phrase)."""

    kind: PushCloseKind
    status: Optional[int]
    detail: str


__all__: list[str] = [
    # raw transports
    "Transport",
    "RecvTransport",
    # RTSP client
    "RtspClient",
    "RtspSession",
    "RtspClientConfig",
    "RtspStats",
    "RtspCancelHandle",
    "BasicAuth",
    "DigestAuth",
    "DigestAlgorithm",
    "TransportPref",
    "RtspVersion",
    "PushDescription",
    "PushCloseKind",
    "PushCloseOutcome",
    "RtspPushSession",
    "RtspPushStats",
    # RTSP server
    "RtspServer",
    "MountHandle",
    "ServerStats",
    "MountStats",
    "RtspServerCancelHandle",
    "RtspServerConfig",
    "MountCredential",
    "MountPolicy",
    "MountRule",
    "MountRules",
    "MountRuleAuthFailures",
    "RefuseStatus",
    "AuthScheme",
    # RTSP publisher role
    "PublishMount",
    "PublishMountStats",
    "PublisherInfo",
    "PublishShape",
    "ClockAlignment",
    # RFC 6184 H.264 receiver
    "ParameterSetInjection",
    "H264DepayConfig",
    "H264AccessUnit",
    "H264DepayStats",
    "RtpStats",
    "H264Receiver",
]
