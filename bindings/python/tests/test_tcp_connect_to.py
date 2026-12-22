"""`TransportBuilder.connect_to`: the caller gives the addresses to dial.

The URL's host ends in `.invalid`, which no resolver answers, so a
connection that opens proves the name was not looked up. Over `tcps://` the
host stays the server name the client sends and checks.
"""

from __future__ import annotations

import ipaddress
import socket
import ssl
import threading
from pathlib import Path

import pytest

from tstrans import tcp
from tstrans.exceptions import TcpError, TcpErrorKind

from _builders.tcp_reader import TcpReader

LOOPBACK = ipaddress.ip_address("127.0.0.1")
WAIT_S = 20.0
FIXTURES = Path(__file__).parent / "fixtures" / "tls"


def _named(reader: TcpReader) -> str:
    """The reader's URL under a host no resolver answers."""
    return reader.url.replace("127.0.0.1", "relay.invalid")


@pytest.mark.parametrize(
    "addrs",
    [
        [LOOPBACK],
        (LOOPBACK,),
        iter([LOOPBACK]),
        [ipaddress.IPv6Address("::ffff:127.0.0.1")],
    ],
    ids=["list", "tuple", "iterator", "ipv4-mapped"],
)
def test_a_given_address_is_dialled_and_the_host_is_not_resolved(addrs) -> None:
    reader = TcpReader(WAIT_S)
    try:
        t = tcp.Transport.builder().url(_named(reader)).connect_to(addrs).build()
        assert t.peer_addr() == ("127.0.0.1", reader.sock.getsockname()[1])
        t.send(b"checked")
        t.close()
        assert reader.to_end() == b"checked"
    finally:
        reader.close()


@pytest.mark.parametrize("host", ["127.0.0.1", "localhost"])
def test_a_host_that_resolves_is_not_dialled_after_the_given_addresses_fail(host) -> None:
    """The host's own address would answer; the dial ends at the list."""
    with socket.create_server(("127.0.0.1", 0)) as srv:
        port = srv.getsockname()[1]
        builder = tcp.Transport.builder().url(f"tcp://{host}:{port}")
        with pytest.raises(TcpError) as failed:
            builder.connect_to([ipaddress.ip_address("::1")]).build()
        assert failed.value.kind == TcpErrorKind.IO, failed.value
        srv.settimeout(0)
        with pytest.raises(BlockingIOError):
            srv.accept()


def test_the_urls_host_stays_the_tls_server_name() -> None:
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(FIXTURES / "cert.pem", FIXTURES / "key.pem")
    names: list = []
    ctx.sni_callback = lambda _sock, name, _ctx: names.append(name)
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(2)
    srv.settimeout(WAIT_S)
    port = srv.getsockname()[1]
    got: list = []

    def serve() -> None:
        for _ in range(2):
            conn, _ = srv.accept()
            conn.settimeout(WAIT_S)
            try:
                with ctx.wrap_socket(conn, server_side=True) as tls:
                    got.append(tls.recv(16))
            except OSError as e:
                got.append(type(e))

    server = threading.Thread(target=serve, daemon=True)
    server.start()
    try:
        ca = FIXTURES / "cert.pem"
        t = (
            tcp.Transport.builder()
            .url(f"tcps://localhost:{port}?ca={ca}")
            .connect_to([LOOPBACK])
            .build()
        )
        t.send(b"ping")
        t.close()
        # The certificate is not for this name, whatever address is dialled.
        with pytest.raises(TcpError) as refused:
            tcp.Transport.builder().url(f"tcps://other.invalid:{port}?ca={ca}").connect_to(
                [LOOPBACK]
            ).build()
        assert refused.value.kind == TcpErrorKind.TLS
        server.join(WAIT_S)
        assert not server.is_alive()
    finally:
        srv.close()
    assert names == ["localhost", "other.invalid"]
    assert got[0] == b"ping"


# Text is refused although it could be parsed: a second parser may read it as
# another address than the caller's check did.
@pytest.mark.parametrize(
    "addrs",
    ["127.0.0.1", ["127.0.0.1"], [2130706433], [LOOPBACK, "::1"], b"\x7f\x00\x00\x01", LOOPBACK, None],
)
def test_anything_but_ipaddress_objects_is_type_error(addrs) -> None:
    with pytest.raises(TypeError):
        tcp.Transport.builder().connect_to(addrs)


@pytest.mark.parametrize(
    "addr",
    ["0.0.0.0", "::", "224.0.0.1", "ff02::1", "255.255.255.255", "::ffff:0.0.0.0"],
)
def test_an_address_that_names_no_single_host_is_value_error(addr) -> None:
    given = ipaddress.ip_address(addr)
    with pytest.raises(ValueError, match="connect_to.*names no single host"):
        tcp.Transport.builder().connect_to([LOOPBACK, given])


def test_an_empty_sequence_is_value_error() -> None:
    with pytest.raises(ValueError, match="connect_to.*empty"):
        tcp.Transport.builder().connect_to([])


def test_an_ipv6_address_with_a_scope_is_value_error() -> None:
    with pytest.raises(ValueError, match="connect_to.*fe80::1%2.*scope"):
        tcp.Transport.builder().connect_to([ipaddress.IPv6Address("fe80::1%2")])


def test_a_refused_list_leaves_the_builder_as_it_was() -> None:
    builder = tcp.Transport.builder().connect_to([LOOPBACK])
    with pytest.raises(ValueError):
        builder.connect_to([])
    assert 'connect_to=["127.0.0.1"]' in repr(builder)


@pytest.mark.parametrize("query", ["", "?end_timeout=20"], ids=["builder", "url"])
def test_an_end_timeout_leaves_the_given_addresses(query) -> None:
    reader = TcpReader(WAIT_S)
    try:
        builder = tcp.Transport.builder().url(_named(reader) + query).connect_to([LOOPBACK])
        if not query:
            builder = builder.end_timeout_ms(20_000)
        t = builder.build()
        assert t.peer_addr() == ("127.0.0.1", reader.sock.getsockname()[1])
        t.close()
    finally:
        reader.close()


def test_an_end_timeout_and_a_given_address_are_each_checked() -> None:
    """The list is refused at its own call, the time at ``build()``, before
    any connect."""
    with socket.create_server(("127.0.0.1", 0)) as srv:
        builder = tcp.Transport.builder().url(f"tcp://127.0.0.1:{srv.getsockname()[1]}")
        builder = builder.end_timeout_ms(0)
        with pytest.raises(ValueError, match="connect_to.*empty"):
            builder.connect_to([])
        with pytest.raises(TcpError, match="end_timeout") as refused:
            builder.connect_to([LOOPBACK]).build()
        assert refused.value.kind == TcpErrorKind.INVALID_CONFIG
        srv.settimeout(0)
        with pytest.raises(BlockingIOError):
            srv.accept()
