"""`RtspClientConfig.media_source`, `udp_port_range`, `sndbuf` and `connect_to`.

The settings read back as native objects (`"setup-reply"`, `"any"` or an
`ipaddress` address; a `(lo, hi)` tuple; a tuple of addresses), refuse a bad value at
construction, and reach the client: a scripted RTSP server on 127.0.0.1
sets up a UDP session and then sends its media from 127.0.0.2, which the
default setting turns away and `"any"` takes; the SETUP's `client_port=`
lies in the range; a `source=` host name in the SETUP reply that does not
resolve is ignored; a client given its address reaches a server whose URL
host does not resolve.

The tests that send from 127.0.0.2 run on Linux, which routes every
127.0.0.0/8 address to the loopback; elsewhere they skip.
"""

import ipaddress
import socket
import struct
import sys
import threading
import time

import pytest

from tstrans.exceptions import RtspError, RtspErrorKind
from tstrans.mpegts import Muxer, MuxerConfigBuilder, Pts90khz
from tstrans.rtp import PushDescription, RtspClient, RtspClientConfig, TransportPref

from _builders.mux_programs import video_only_program

_URL = "rtsp://127.0.0.1:554/live"

_SDP = (
    b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=settings\r\nt=0 0\r\n"
    b"a=control:*\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n"
)

linux_only = pytest.mark.skipif(
    not sys.platform.startswith("linux"),
    reason="sends from 127.0.0.2, which only Linux routes to the loopback",
)


# ---------------------------------------------------------------------------
# The values read back, and the values refused
# ---------------------------------------------------------------------------


def test_media_source_round_trips():
    assert RtspClientConfig(url=_URL).media_source == "setup-reply"
    assert RtspClientConfig(url=_URL, media_source="setup-reply").media_source == "setup-reply"
    assert RtspClientConfig(url=_URL, media_source="any").media_source == "any"
    v4 = RtspClientConfig(url=_URL, media_source="127.0.0.2").media_source
    assert isinstance(v4, ipaddress.IPv4Address) and v4 == ipaddress.IPv4Address("127.0.0.2")
    v6 = RtspClientConfig(url=_URL, media_source=ipaddress.IPv6Address("::1")).media_source
    assert isinstance(v6, ipaddress.IPv6Address) and v6 == ipaddress.IPv6Address("::1")
    obj = RtspClientConfig(url=_URL, media_source=ipaddress.ip_address("10.0.0.5")).media_source
    assert obj == ipaddress.IPv4Address("10.0.0.5")
    assert "media_source=any" in repr(RtspClientConfig(url=_URL, media_source="any"))
    assert "media_source=10.0.0.5" in repr(RtspClientConfig(url=_URL, media_source="10.0.0.5"))


@pytest.mark.parametrize("value", ["", "Any", "setup_reply", "cam.lan", "300.1.1.1", "10.0.0.5:554"])
def test_a_bad_media_source_is_value_error(value):
    with pytest.raises(ValueError, match="media_source"):
        RtspClientConfig(url=_URL, media_source=value)


# An address no datagram can come from (unspecified, multicast, broadcast, also
# written IPv4-mapped) is refused at construction, by the rule the client's
# connect refuses it by; as text and as an ipaddress object.
@pytest.mark.parametrize(
    "value",
    ["0.0.0.0", "::", "239.1.1.1", "ff15::1", "255.255.255.255", "::ffff:255.255.255.255", "::ffff:0.0.0.0"],
)
def test_an_address_no_datagram_can_come_from_is_value_error(value):
    for arg in (value, ipaddress.ip_address(value)):
        with pytest.raises(ValueError, match="no datagram can come from"):
            RtspClientConfig(url=_URL, media_source=arg)


@pytest.mark.parametrize("value", [5, None, b"127.0.0.1", ("127.0.0.1", 554)])
def test_a_media_source_of_another_type_is_type_error(value):
    with pytest.raises(TypeError, match="media_source must be"):
        RtspClientConfig(url=_URL, media_source=value)


def test_udp_port_range_round_trips():
    assert RtspClientConfig(url=_URL).udp_port_range is None
    assert RtspClientConfig(url=_URL, udp_port_range=None).udp_port_range is None
    assert RtspClientConfig(url=_URL, udp_port_range=(5004, 5019)).udp_port_range == (5004, 5019)
    # 5006 and 5007 are the one pair of the range.
    assert RtspClientConfig(url=_URL, udp_port_range=(5005, 5007)).udp_port_range == (5005, 5007)
    assert "udp_port_range=(5004, 5019)" in repr(
        RtspClientConfig(url=_URL, udp_port_range=(5004, 5019))
    )
    assert "udp_port_range=None" in repr(RtspClientConfig(url=_URL))


@pytest.mark.parametrize(
    "value",
    [(0, 10), (10, 5), (5005, 5006), (5004, 5004), (65534, 65535 + 1), (-1, 10), (65535, 65535)],
)
def test_a_port_range_that_holds_no_pair_is_value_error(value):
    with pytest.raises(ValueError, match="udp_port_range"):
        RtspClientConfig(url=_URL, udp_port_range=value)


def test_a_port_range_that_is_not_a_pair_is_refused():
    with pytest.raises(ValueError, match="length 2"):
        RtspClientConfig(url=_URL, udp_port_range=(5004,))
    with pytest.raises(TypeError, match="udp_port_range"):
        RtspClientConfig(url=_URL, udp_port_range=5004)


def test_sndbuf_round_trips():
    assert RtspClientConfig(url=_URL).sndbuf is None
    assert RtspClientConfig(url=_URL, sndbuf=None).sndbuf is None
    assert RtspClientConfig(url=_URL, sndbuf=262144).sndbuf == 262144
    assert RtspClientConfig(url=_URL, sndbuf=256 * 1024 * 1024).sndbuf == 256 * 1024 * 1024
    assert "sndbuf=262144" in repr(RtspClientConfig(url=_URL, sndbuf=262144))
    assert "sndbuf=None" in repr(RtspClientConfig(url=_URL))


@pytest.mark.parametrize("value", [0, -1, 256 * 1024 * 1024 + 1])
def test_a_sndbuf_out_of_range_is_value_error(value):
    with pytest.raises(ValueError, match=f"sndbuf.*{value}"):
        RtspClientConfig(url=_URL, sndbuf=value)


def test_connect_to_round_trips():
    assert RtspClientConfig(url=_URL).connect_to is None
    assert RtspClientConfig(url=_URL, connect_to=None).connect_to is None
    given = [ipaddress.ip_address("10.0.0.5"), ipaddress.ip_address("::1")]
    config = RtspClientConfig(url=_URL, connect_to=given)
    assert config.connect_to == tuple(given)
    assert [type(a) for a in config.connect_to] == [ipaddress.IPv4Address, ipaddress.IPv6Address]
    assert 'connect_to=["10.0.0.5", "::1"]' in repr(config)
    assert "connect_to=None" in repr(RtspClientConfig(url=_URL))


@pytest.mark.parametrize("value", ["10.0.0.5", ["10.0.0.5"], [5], b"\x0a\x00\x00\x05", 5])
def test_a_connect_to_of_another_type_is_type_error(value):
    with pytest.raises(TypeError):
        RtspClientConfig(url=_URL, connect_to=value)


@pytest.mark.parametrize(
    ("addrs", "text"),
    [([], "empty"), (["0.0.0.0"], "names no single host"), (["::ffff:0.0.0.0"], "names no single host"),
     (["10.0.0.5", "239.1.1.1"], "names no single host"), (["fe80::1%2"], "scope")],
)
def test_a_connect_to_that_cannot_be_dialled_is_value_error(addrs, text):
    with pytest.raises(ValueError, match=f"connect_to.*{text}"):
        RtspClientConfig(url=_URL, connect_to=[ipaddress.ip_address(a) for a in addrs])


def test_undelivered_timeout_ms_round_trips():
    assert RtspClientConfig(url=_URL).undelivered_timeout_ms is None
    assert RtspClientConfig(url=_URL, undelivered_timeout_ms=None).undelivered_timeout_ms is None
    for ms in (1_000, 60_000):
        config = RtspClientConfig(url=_URL, undelivered_timeout_ms=ms)
        assert config.undelivered_timeout_ms == ms
        assert f"undelivered_timeout_ms={ms}" in repr(config)
    assert "undelivered_timeout_ms=None" in repr(RtspClientConfig(url=_URL))


@pytest.mark.parametrize("value", [0, -1, 999, 60_001])
def test_an_undelivered_timeout_ms_out_of_range_is_value_error(value):
    with pytest.raises(ValueError, match=f"undelivered_timeout_ms.*1000.*60000.*{value}"):
        RtspClientConfig(url=_URL, undelivered_timeout_ms=value)


# ---------------------------------------------------------------------------
# The values reach the client: a scripted server
# ---------------------------------------------------------------------------


def _headers(head: str) -> dict:
    """A request head's headers, by lower-cased name."""
    found = {}
    for line in head.split("\r\n")[1:]:
        if ":" in line:
            name, value = line.split(":", 1)
            found[name.strip().lower()] = value.strip()
    return found


def _ts_datagrams() -> list:
    """RTP/MP2T datagrams (payload type 33) of four muxed H.264 access
    units, seven TS packets each."""
    mux = Muxer(MuxerConfigBuilder().add_program(video_only_program()).build())
    for i in range(4):
        mux.push_video(b"\x00\x00\x00\x01\x65\xbb", pts=Pts90khz.from_raw(i * 3000), key_frame=True)
    ts = bytearray()
    scratch = bytearray(188 * 32)
    while (n := mux.pull(scratch)) > 0:
        ts.extend(scratch[:n])
    return [
        struct.pack("!BBHII", 0x80, 33, seq, seq * 3000, 0x5E771) + ts[off:off + 188 * 7]
        for seq, off in enumerate(range(0, len(ts), 188 * 7))
    ]


class _UdpSessionServer:
    """A one-connection RTSP server on 127.0.0.1 that answers OPTIONS,
    DESCRIBE (one MP2T track), SETUP (the client's own Transport, followed
    by `reply_extra`), PLAY and TEARDOWN, and records every request head.
    From the PLAY on it sends the media's datagrams, over and over, from a
    socket bound to `media_from` to the RTP port the SETUP asked for; a
    `media_from` that cannot be bound fails the test."""

    def __init__(self, reply_extra: str = "", media_from: str = "127.0.0.2"):
        self.reply_extra = reply_extra
        self.requests: list = []
        self._stop = threading.Event()
        self._media = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            self._media.bind((media_from, 0))
        except OSError as e:
            self._media.close()
            pytest.fail(f"{media_from} cannot be bound: {e}")
        self._listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._listener.bind(("127.0.0.1", 0))
        self._listener.listen(1)
        self._listener.settimeout(10)
        self.port = self._listener.getsockname()[1]
        self._sender = None
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def url(self, query: str = "") -> str:
        return f"rtsp://127.0.0.1:{self.port}/live{query}"

    def setup_transport(self) -> str:
        setup = next(r for r in self.requests if r.startswith("SETUP "))
        return _headers(setup)["transport"]

    def close(self) -> None:
        self._stop.set()
        self._listener.close()
        self._thread.join(10)
        if self._sender is not None:
            self._sender.join(10)
        self._media.close()

    def _send_media(self, rtp_port: int) -> None:
        datagrams = _ts_datagrams()
        while not self._stop.is_set():
            for d in datagrams:
                self._media.sendto(d, ("127.0.0.1", rtp_port))
            self._stop.wait(0.02)

    def _serve(self) -> None:
        try:
            sock, _ = self._listener.accept()
        except OSError:
            return
        with sock:
            sock.settimeout(10)
            buf = b""
            rtp_port = 0
            try:
                while not self._stop.is_set():
                    while b"\r\n\r\n" not in buf:
                        chunk = sock.recv(8192)
                        if not chunk:
                            return
                        buf += chunk
                    raw, buf = buf.split(b"\r\n\r\n", 1)
                    head = raw.decode("latin-1")
                    self.requests.append(head)
                    method = head.split(" ", 1)[0]
                    fields = _headers(head)
                    extra, body = "", b""
                    if method == "DESCRIBE":
                        body = _SDP
                        extra = f"Content-Type: application/sdp\r\nContent-Length: {len(body)}\r\n"
                    elif method == "SETUP":
                        transport = fields.get("transport", "")
                        ports = transport.split("client_port=", 1)[-1].split(";", 1)[0]
                        rtp_port = int(ports.split("-", 1)[0]) if "client_port=" in transport else 0
                        extra = (
                            "Session: DEADBEEF;timeout=60\r\n"
                            f"Transport: {transport}{self.reply_extra}\r\n"
                        )
                    elif method in ("PLAY", "TEARDOWN"):
                        extra = "Session: DEADBEEF\r\n"
                    sock.sendall(
                        f"RTSP/1.0 200 OK\r\nCSeq: {fields.get('cseq', '1')}\r\n{extra}\r\n".encode()
                        + body
                    )
                    if method == "PLAY" and rtp_port and self._sender is None:
                        self._sender = threading.Thread(
                            target=self._send_media, args=(rtp_port,), daemon=True
                        )
                        self._sender.start()
            except OSError:
                return


def _udp_config(server: _UdpSessionServer, **settings) -> RtspClientConfig:
    return RtspClientConfig(
        url=server.url(),
        transport_pref=TransportPref.UDP,
        keepalive=False,
        **settings,
    )


def _consume_until_first_event(rx, seen: threading.Event) -> None:
    try:
        for _ in rx:
            seen.set()
            return
    except Exception:  # noqa: BLE001 - the cancel at the test's end ends it
        return


@linux_only
@pytest.mark.parametrize(
    ("settings", "delivered"),
    [({}, False), ({"media_source": "setup-reply"}, False), ({"media_source": "any"}, True),
     ({"media_source": "127.0.0.2"}, True)],
    ids=["default", "setup-reply", "any", "ip"],
)
def test_media_from_another_address_is_taken_only_when_the_setting_allows_it(settings, delivered):
    """The SETUP reply names no `source=`, so the default pins the RTSP
    server's own address (127.0.0.1); every datagram comes from 127.0.0.2."""
    server = _UdpSessionServer()
    try:
        with RtspClient.connect(_udp_config(server, **settings)) as session:
            rx = session.into_demux_receiver()
            cancel = rx.cancel_handle()
            seen = threading.Event()
            consumer = threading.Thread(target=_consume_until_first_event, args=(rx, seen), daemon=True)
            consumer.start()
            try:
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    stats = rx.rtp_stats()
                    if seen.is_set() or stats.source_rejected >= 3:
                        break
                    time.sleep(0.01)
                stats = rx.rtp_stats()
                if delivered:
                    assert seen.is_set(), f"no event from 127.0.0.2: {stats}"
                    assert stats.source_rejected == 0, stats
                else:
                    assert stats.source_rejected >= 3, stats
                    assert not seen.is_set(), "an event from 127.0.0.2 was handed out"
            finally:
                cancel.cancel()
                consumer.join(10)
                rx.close()
    finally:
        server.close()


@linux_only
def test_an_unresolvable_source_host_is_ignored_and_the_servers_address_pinned():
    """`source=media.invalid` (RFC 2606's reserved name) cannot resolve: the
    name is ignored, the open succeeds and the session takes media from the
    RTSP server's address alone, so what 127.0.0.2 sends is turned away."""
    server = _UdpSessionServer(reply_extra=";source=media.invalid")
    try:
        with RtspClient.connect(_udp_config(server)) as session:
            rx = session.into_demux_receiver()
            cancel = rx.cancel_handle()
            seen = threading.Event()
            consumer = threading.Thread(target=_consume_until_first_event, args=(rx, seen), daemon=True)
            consumer.start()
            try:
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    if seen.is_set() or rx.rtp_stats().source_rejected >= 3:
                        break
                    time.sleep(0.01)
                stats = rx.rtp_stats()
                assert stats.source_rejected >= 3, stats
                assert not seen.is_set(), "an event from 127.0.0.2 was handed out"
            finally:
                cancel.cancel()
                consumer.join(10)
                rx.close()
    finally:
        server.close()


def test_the_udp_port_range_reaches_the_setup():
    # Below the kernel's ephemeral ports, so a port the operating system
    # picked never lands in the range.
    lo, hi = 21000, 21031
    server = _UdpSessionServer(media_from="127.0.0.1")
    try:
        with RtspClient.connect(_udp_config(server, udp_port_range=(lo, hi))):
            pass
        ports = server.setup_transport().split("client_port=", 1)[1].split(";", 1)[0]
        rtp, rtcp = (int(p) for p in ports.split("-"))
        assert lo <= rtp and rtcp <= hi and rtp % 2 == 0 and rtcp == rtp + 1, ports
    finally:
        server.close()


def test_a_busy_port_range_under_transport_udp_is_io():
    """With every pair of the range taken, `TransportPref.UDP` fails the
    open with `IO` before any SETUP is written."""
    held = []
    try:
        while True:
            s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            held.append(s)
            s.bind(("0.0.0.0", 0))
            port = s.getsockname()[1]
            if port % 2 == 0:
                break
        server = _UdpSessionServer(media_from="127.0.0.1")
        try:
            with pytest.raises(RtspError) as failed:
                RtspClient.connect(_udp_config(server, udp_port_range=(port, port + 1)))
            assert failed.value.kind == RtspErrorKind.IO, failed.value
            assert not any(r.startswith("SETUP ") for r in server.requests), server.requests
        finally:
            server.close()
    finally:
        for s in held:
            s.close()


def test_a_given_address_is_dialled_and_the_urls_host_stays_in_the_request():
    """`camera.invalid` resolves nowhere, so the session proves the name was
    not looked up."""
    server = _UdpSessionServer(media_from="127.0.0.1")
    url = server.url().replace("127.0.0.1", "camera.invalid")
    try:
        config = RtspClientConfig(
            url=url,
            transport_pref=TransportPref.UDP,
            keepalive=False,
            connect_to=[ipaddress.ip_address("127.0.0.1")],
        )
        RtspClient.connect(config).close()
        assert server.requests[0].startswith(f"OPTIONS {url} ")
    finally:
        server.close()


# Every call that dials an RTSP server from a config.
_DIALS = [
    pytest.param(RtspClient.connect, id="connect"),
    pytest.param(RtspClient.connect_h264, id="connect_h264"),
    pytest.param(lambda config: RtspClient.push(config, PushDescription.mp2t()), id="push"),
]


@pytest.mark.parametrize("dial", _DIALS)
def test_every_dial_takes_the_given_address(dial):
    """The server hangs up on the first request, which names the URL's
    host; `camera.invalid` resolves nowhere."""
    with socket.create_server(("127.0.0.1", 0)) as srv:
        srv.settimeout(20)
        url = f"rtsp://camera.invalid:{srv.getsockname()[1]}/live"
        first = []

        def serve():
            conn, _ = srv.accept()
            with conn:
                conn.settimeout(20)
                first.append(conn.makefile("rb").readline().decode())

        server = threading.Thread(target=serve, daemon=True)
        server.start()
        config = RtspClientConfig(
            url=url, keepalive=False, connect_to=[ipaddress.ip_address("127.0.0.1")]
        )
        with pytest.raises(RtspError):
            dial(config)
        server.join(20)
        assert first and first[0].split(" ")[1] == url, first


@pytest.mark.parametrize("host", ["127.0.0.1", "localhost"])
@pytest.mark.parametrize("dial", _DIALS)
def test_a_host_that_resolves_is_not_dialled_after_the_given_addresses_fail(dial, host):
    """The host's own address would answer; the dial ends at the list."""
    with socket.create_server(("127.0.0.1", 0)) as srv:
        config = RtspClientConfig(
            url=f"rtsp://{host}:{srv.getsockname()[1]}/live",
            keepalive=False,
            request_timeout_ms=2000,
            connect_to=[ipaddress.ip_address("::1")],
        )
        with pytest.raises(RtspError) as failed:
            dial(config)
        assert failed.value.kind == RtspErrorKind.IO, failed.value
        srv.settimeout(0)
        with pytest.raises(BlockingIOError):
            srv.accept()
